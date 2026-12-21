/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use ak::time::MonotonicTime;
use libipc_rust::cpp_connection::ThreadSafeMessagePoster;

use super::transform::{FfiTransformableFrame, FfiTransformableVideo, FrameTransform, hand_frame_to_worker};
use crate::ipc_types::web_rtcclient_server::messages as webrtc_client;

/// Opus is sent at 48 kHz, which is also its RTP clock rate.
const AUDIO_CLOCK_RATE: u32 = 48_000;
const VIDEO_CLOCK_RATE: u32 = 90_000;
const FIRST_AUDIO_FRAME_DURATION_MICROS: u32 = 20_000;
const FIRST_VIDEO_FRAME_DURATION_MICROS: u32 = 33_333;
const MAXIMUM_FRAME_DURATION_MICROS: u64 = 5_000_000;

pub(super) struct Sender {
    id: u64,
    pub(super) encoder_id: Option<u64>,
    ssrc: u32,
    payload_type: u8,
    pub(super) transform: FrameTransform,
    /// Tells the frames of the sender's track from those of the track it had before, which a transform may hand back
    /// late. The router gives every sender it is given another one.
    pub(super) pipeline: u64,
    next_sequence_number: u16,
    /// The WebRTCClient moves its clock on by a duration after each frame, which is the time from the frame before.
    last_sent_rtp_timestamp: Option<u32>,
    pub(super) media: SenderMedia,
}

pub(super) enum SenderMedia {
    Audio {
        first_sample_index: Option<u64>,
    },
    Video {
        codec: u8,
        first_captured_at: Option<MonotonicTime>,
        next_frame_id: u64,
        /// Set from when an encoder begins to feed the sender until its first key frame.
        needs_key_frame: bool,
    },
}

pub(super) struct EncodedVideoFrame {
    pub(super) is_key_frame: bool,
    pub(super) captured_at: MonotonicTime,
}

impl SenderMedia {
    pub(super) fn audio() -> Self {
        Self::Audio {
            first_sample_index: None,
        }
    }

    pub(super) fn video(codec: u8) -> Self {
        Self::Video {
            codec,
            first_captured_at: None,
            next_frame_id: 0,
            needs_key_frame: true,
        }
    }
}

impl Sender {
    pub(super) fn new(
        id: u64,
        encoder_id: Option<u64>,
        ssrc: u32,
        payload_type: u8,
        transform: FrameTransform,
        media: SenderMedia,
    ) -> Self {
        Self {
            id,
            encoder_id,
            ssrc,
            payload_type,
            transform,
            pipeline: 0,
            next_sequence_number: 0,
            last_sent_rtp_timestamp: None,
            media,
        }
    }

    pub(super) fn take_audio(
        &mut self,
        webrtc_client: Option<&ThreadSafeMessagePoster>,
        first_sample_index_of_packet: u64,
        payload: Vec<u8>,
    ) {
        let SenderMedia::Audio { first_sample_index } = &mut self.media else {
            return;
        };
        let origin = *first_sample_index.get_or_insert(first_sample_index_of_packet);
        // RTP timestamps wrap around.
        let rtp_timestamp = first_sample_index_of_packet.wrapping_sub(origin) as u32;
        self.transform_and_send(webrtc_client, rtp_timestamp, payload, None);
    }

    pub(super) fn take_video(
        &mut self,
        webrtc_client: Option<&ThreadSafeMessagePoster>,
        frame: &EncodedVideoFrame,
        payload: Vec<u8>,
    ) {
        let SenderMedia::Video {
            codec,
            first_captured_at,
            next_frame_id,
            ..
        } = &mut self.media
        else {
            return;
        };
        let elapsed = frame.captured_at - *first_captured_at.get_or_insert(frame.captured_at);
        let rtp_timestamp = elapsed.to_time_units(1, VIDEO_CLOCK_RATE) as u32;
        let video = FfiTransformableVideo {
            codec: *codec,
            is_key_frame: frame.is_key_frame,
            frame_id: *next_frame_id,
        };
        *next_frame_id = next_frame_id.wrapping_add(1);
        self.transform_and_send(webrtc_client, rtp_timestamp, payload, Some(video));
    }

    // https://w3c.github.io/webrtc-encoded-transform/#stream-processing
    // The frame goes through the sender's transform, if it has one, and what the transform writes is what is sent.
    fn transform_and_send(
        &mut self,
        webrtc_client: Option<&ThreadSafeMessagePoster>,
        rtp_timestamp: u32,
        payload: Vec<u8>,
        video: Option<FfiTransformableVideo>,
    ) {
        let sequence_number = self.next_sequence_number;
        self.next_sequence_number = sequence_number.wrapping_add(1);
        match &self.transform {
            FrameTransform::None => self.send(webrtc_client, rtp_timestamp, payload),
            FrameTransform::DropsFrames => {}
            FrameTransform::Script { worker, transform_id } => {
                let frame = FfiTransformableFrame {
                    payload: ak::Span::new(&payload),
                    ssrc: self.ssrc,
                    payload_type: self.payload_type,
                    rtp_timestamp,
                    sequence_number,
                    sender_pipeline: self.pipeline,
                    is_video: video.is_some(),
                    video: video.unwrap_or_default(),
                };
                hand_frame_to_worker(worker, *transform_id, &frame);
            }
        }
    }

    pub(super) fn send(
        &mut self,
        webrtc_client: Option<&ThreadSafeMessagePoster>,
        rtp_timestamp: u32,
        payload: Vec<u8>,
    ) {
        // The WebRTCClient stamps each frame with its own clock and then moves the clock on by the duration given with
        // the frame. Given the time since the frame before, the clock keeps the pace of the frames, one frame late, and
        // goes on past the time that nothing was sent, such as while a track's output was disabled.
        let last_sent_rtp_timestamp = self.last_sent_rtp_timestamp.replace(rtp_timestamp);
        let duration_micros_or = |clock_rate: u32, first_frame_duration_micros: u32| {
            last_sent_rtp_timestamp.map_or(first_frame_duration_micros, |last_sent_rtp_timestamp| {
                let ticks = u64::from(rtp_timestamp.wrapping_sub(last_sent_rtp_timestamp));
                (ticks * 1_000_000 / u64::from(clock_rate)).min(MAXIMUM_FRAME_DURATION_MICROS) as u32
            })
        };
        let Some(webrtc_client) = webrtc_client else {
            return;
        };
        let sender_id = self.id;
        let _ = match self.media {
            SenderMedia::Audio { .. } => webrtc_client.try_post(webrtc_client::AudioTrackEncodedFrame {
                sender_id,
                duration_micros: duration_micros_or(AUDIO_CLOCK_RATE, FIRST_AUDIO_FRAME_DURATION_MICROS),
                payload,
            }),
            SenderMedia::Video { .. } => webrtc_client.try_post(webrtc_client::VideoTrackEncodedFrame {
                sender_id,
                duration_micros: duration_micros_or(VIDEO_CLOCK_RATE, FIRST_VIDEO_FRAME_DURATION_MICROS),
                payload,
            }),
        };
    }
}
