/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use ak::time::{Duration, MonotonicTime};
use libaudio_rust::channel_map::ChannelMap;
use libaudio_rust::sample_specification::SampleSpecification;
use libmedia_rust::audio_block::AudioBlock;
use libmedia_rust::audio_decoder::AudioDecoder;
use libmedia_rust::codec_id::CodecID;
use libmedia_rust::coded_frame::CodedFrame;
use libmedia_rust::frame_flags::FrameFlags;
use libmediadecoders_rust::ffmpeg::ffmpeg_audio_decoder::FFmpegAudioDecoder;
use libmediadecoders_rust::ffmpeg::ffmpeg_decoder_shim::FFmpegLibrary;

use super::transform::{FrameTransform, TransformedFrame};
use crate::web_audio::rendering::node_message::SharedCppObject;

const VIDEO_CLOCK_RATE: u32 = 90_000;
const KEY_FRAME_REQUEST_INTERVAL: Duration = Duration::from_milliseconds(500);

pub(super) struct Receiver {
    pub(super) id: u64,
    pub(super) pc_id: u64,
    pub(super) transform: FrameTransform,
    pub(super) media: ReceiverMedia,
}

impl Receiver {
    pub(super) fn has_received(&self, frame: &TransformedFrame) -> bool {
        match &self.media {
            ReceiverMedia::Audio(audio) => frame.video.is_none() && audio.ssrc == Some(frame.ssrc),
            ReceiverMedia::Video(_) => frame.video.is_some_and(|video| video.receiver_id == self.id),
        }
    }
}

pub(super) enum ReceiverMedia {
    Audio(AudioReceiver),
    Video(VideoReceiver),
}

/// Times received media by its RTP timestamps, which keep its frames as far apart as they were captured, from the frame
/// that arrived soonest after it was sent.
#[derive(Default)]
struct ReceivedMediaTiming {
    // RTP timestamps wrap around every 13 hours or so, and are counted on from the first one received.
    last_rtp_timestamp: Option<u32>,
    elapsed_rtp_ticks: i64,
    anchor_rtp_ticks: i64,
    anchor_time: MonotonicTime,
}

impl ReceivedMediaTiming {
    fn capture_time_of(&mut self, rtp_timestamp: u32, clock_rate: u32, arrived_at: MonotonicTime) -> MonotonicTime {
        // A frame that arrives this much later than its RTP timestamp puts it is taken to follow a stall or a jump in the
        // sender's clock, rather than a slow network.
        const MAXIMUM_LATENESS: Duration = Duration::from_milliseconds(500);

        let Some(last_rtp_timestamp) = self.last_rtp_timestamp.replace(rtp_timestamp) else {
            self.anchor_time = arrived_at;
            return arrived_at;
        };
        // Frames are close together, so the difference to the last one is small unless the timestamp wrapped around.
        self.elapsed_rtp_ticks += i64::from(rtp_timestamp.wrapping_sub(last_rtp_timestamp).cast_signed());

        // A frame can't have been captured after it arrived, so one that arrives sooner than the timing so far allows is
        // what the frames after it are timed from.
        let ticks_since_anchor = self.elapsed_rtp_ticks - self.anchor_rtp_ticks;
        let capture_time = self.anchor_time + Duration::from_time_units(ticks_since_anchor, 1, clock_rate);
        if capture_time > arrived_at || arrived_at - capture_time > MAXIMUM_LATENESS {
            self.anchor_rtp_ticks = self.elapsed_rtp_ticks;
            self.anchor_time = arrived_at;
            return arrived_at;
        }
        capture_time
    }
}

pub(super) struct AudioReceiver {
    /// The `MediaCapture::AudioFrameFanout` of the receiver's track, which any thread can give samples.
    pub(super) output: SharedCppObject,
    /// Tells the audio that a transform hands back after the receiver was given another source from the new source's.
    pub(super) ssrc: Option<u32>,
    decoder: Option<PacketDecoder>,
}

struct PacketDecoder {
    codec: CodecID,
    sample_rate: u32,
    decoder: FFmpegAudioDecoder,
    timing: ReceivedMediaTiming,
    samples: Vec<f32>,
}

pub(super) struct DecodedAudio<'a> {
    pub(super) samples: &'a [f32],
    pub(super) channel_count: u8,
    pub(super) sample_rate: u32,
    pub(super) captured_at: MonotonicTime,
}

impl AudioReceiver {
    pub(super) fn new(output: SharedCppObject) -> Self {
        Self {
            output,
            ssrc: None,
            decoder: None,
        }
    }

    pub(super) fn decode(
        &mut self,
        payload_type: u8,
        rtp_timestamp: u32,
        payload: Vec<u8>,
    ) -> Option<DecodedAudio<'_>> {
        let codec = codec_of_audio_payload_type(payload_type);
        if self.decoder.as_ref().is_none_or(|decoder| decoder.codec != codec) {
            self.decoder = PacketDecoder::create(codec);
        }
        self.decoder.as_mut()?.decode(rtp_timestamp, payload)
    }
}

// RFC 3551, 6: PCMU and PCMA have the static payload types 0 and 8. Opus, the only other codec that is negotiated for
//     audio, has a dynamic payload type.
fn codec_of_audio_payload_type(payload_type: u8) -> CodecID {
    match payload_type {
        0 => CodecID::MuLaw,
        8 => CodecID::ALaw,
        _ => CodecID::Opus,
    }
}

impl PacketDecoder {
    fn create(codec: CodecID) -> Option<Self> {
        // PCMU and PCMA are sampled at 8000 Hz in one channel. Opus always runs at 48 kHz, and the channel count comes from
        // the stream.
        let (sample_rate, channel_map) = match codec {
            CodecID::Opus => (48_000, ChannelMap::stereo()),
            _ => (8_000, ChannelMap::mono()),
        };
        let format = SampleSpecification::new(sample_rate, channel_map);
        match FFmpegAudioDecoder::try_create_with_library(FFmpegLibrary::bundled(), codec, &format, &[]) {
            Ok(decoder) => Some(Self {
                codec,
                sample_rate,
                decoder,
                timing: ReceivedMediaTiming::default(),
                samples: Vec::new(),
            }),
            Err(error) => {
                ak::dbgln!(
                    "WebRTC: Unable to decode received {codec} audio: {}",
                    error.description()
                );
                None
            }
        }
    }

    fn decode(&mut self, rtp_timestamp: u32, payload: Vec<u8>) -> Option<DecodedAudio<'_>> {
        let captured_at = self
            .timing
            .capture_time_of(rtp_timestamp, self.sample_rate, MonotonicTime::now());
        let timestamp = Duration::from_time_units(i64::from(rtp_timestamp), 1, self.sample_rate);
        let packet = CodedFrame::new(
            self.codec,
            timestamp,
            timestamp,
            Duration::zero(),
            FrameFlags::Keyframe,
            payload.into_boxed_slice(),
            None,
        );
        self.decoder.receive_coded_data(&packet).ok()?;
        let mut block = AudioBlock::default();
        self.decoder.write_next_block(&mut block).ok()?;
        if block.is_empty() {
            return None;
        }
        self.samples.resize(block.sample_count(), 0.0);
        block.copy_to_interleaved(&mut self.samples, 0);
        Some(DecodedAudio {
            samples: &self.samples,
            channel_count: block.channel_count(),
            sample_rate: block.sample_rate(),
            captured_at,
        })
    }
}

pub(super) struct VideoReceiver {
    /// The source that the receiver's track and that track's clones share.
    pub(super) source_id: u64,
    /// Frames are numbered as they arrive. Each one but a key frame needs the one before it, so when a transform doesn't
    /// hand a frame back, the ones after it are of no use until the next key frame.
    next_frame_id: u64,
    last_delivered_frame_id: Option<u64>,
    /// A request for a key frame can be lost, so it is made again for as long as none comes.
    last_key_frame_request_time: Option<MonotonicTime>,
    timing: ReceivedMediaTiming,
    pub(super) has_warned_about_undeliverable_video: bool,
}

pub(super) enum FrameOrder {
    Follows,
    IsStale,
    NeedsKeyFrame { is_time_to_request_one: bool },
}

impl VideoReceiver {
    pub(super) fn new(source_id: u64) -> Self {
        Self {
            source_id,
            next_frame_id: 0,
            last_delivered_frame_id: None,
            last_key_frame_request_time: None,
            timing: ReceivedMediaTiming::default(),
            has_warned_about_undeliverable_video: false,
        }
    }

    pub(super) fn number_next_frame(&mut self) -> u64 {
        let frame_id = self.next_frame_id;
        self.next_frame_id += 1;
        frame_id
    }

    /// The WebRTCClient only lets through frames that follow on from each other, and a transform is free to undo that:
    /// its script may drop a frame, or fall behind until frames are dropped for it.
    pub(super) fn put_in_order(&mut self, frame_id: u64, is_key_frame: bool) -> FrameOrder {
        let last_frame_id = self.last_delivered_frame_id;
        if last_frame_id.is_some_and(|last_frame_id| frame_id <= last_frame_id) {
            return FrameOrder::IsStale;
        }
        if !is_key_frame && last_frame_id.is_none_or(|last_frame_id| frame_id != last_frame_id + 1) {
            let now = MonotonicTime::now();
            let is_time_to_request_one = self
                .last_key_frame_request_time
                .is_none_or(|last_request_time| now - last_request_time >= KEY_FRAME_REQUEST_INTERVAL);
            if is_time_to_request_one {
                self.last_key_frame_request_time = Some(now);
            }
            return FrameOrder::NeedsKeyFrame { is_time_to_request_one };
        }
        self.last_delivered_frame_id = Some(frame_id);
        self.last_key_frame_request_time = None;
        FrameOrder::Follows
    }

    pub(super) fn capture_time_of(&mut self, rtp_timestamp: u32) -> MonotonicTime {
        self.timing
            .capture_time_of(rtp_timestamp, VIDEO_CLOCK_RATE, MonotonicTime::now())
    }
}
