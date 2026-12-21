/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;

use ak::time::MonotonicTime;
use libipc_rust::Connection;
use libipc_rust::cpp_connection::ThreadSafeMessagePoster;
use libipc_rust::wire::Misbehavior;
use libmedia_rust::codec_id::CodecID;

use super::ffi::FfiReceivedFrame;
use super::receiver::{FrameOrder, Receiver, ReceiverMedia};
use super::sender::{EncodedVideoFrame, FrameFeed, Sender};
use super::transform::{
    FfiTransformableFrame, FfiTransformableVideo, FrameTransform, TransformedFrame, TransformedVideo,
    hand_frame_to_worker,
};
use super::video_source::VideoSource;
use crate::ipc_types::web_rtcclient_server::messages as webrtc_client;
use crate::ipc_types::web_rtcmedia_client::{self, messages};
use crate::ipc_types::{encoded_frame_feed_client, encoded_frame_feed_server};

type FeedConnection = Connection<encoded_frame_feed_client::Endpoint, encoded_frame_feed_server::Endpoint>;

unsafe extern "C" {
    /// Gives the samples to a `MediaCapture::AudioFrameFanout`, on any thread.
    fn web_rtc_media_thread_deliver_audio(
        output: *mut c_void,
        interleaved_samples: ak::Span<'_, f32>,
        channel_count: u8,
        sample_rate: u32,
        captured_at_nanoseconds: i64,
    );

    // These tell the main thread what the page can see of the frames, and return before it hears of it.
    fn web_rtc_media_thread_did_receive_frame(frame: &FfiReceivedFrame<'_>);
    fn web_rtc_media_thread_did_deliver_frame(
        pc_id: u64,
        receiver_id: u64,
        ssrc: u32,
        rtp_timestamp: u32,
        delivered_at_nanoseconds: i64,
    );
    fn web_rtc_media_thread_did_learn_picture_size(video_source_id: u64, width: i32, height: i32);
    /// Has the main thread get a key frame from a video source that no receiver feeds.
    fn web_rtc_media_thread_request_key_frame_on_main_thread(video_source_id: u64);
}

/// Takes each frame to where the main thread said that frames from its source go.
#[derive(Default)]
pub(super) struct FrameRouter {
    pub(super) encoded_frame_feed: Option<Arc<FeedConnection>>,
    pub(super) webrtc_client: Option<ThreadSafeMessagePoster>,
    pub(super) senders: HashMap<u64, Sender>,
    last_pipeline: u64,
    pub(super) receivers: HashMap<u64, Receiver>,
    pub(super) video_sources: HashMap<u64, VideoSource>,
}

impl FrameRouter {
    pub(super) fn add_sender(&mut self, sender_id: u64, mut sender: Sender) {
        self.last_pipeline += 1;
        sender.pipeline = self.last_pipeline;
        self.senders.insert(sender_id, sender);
    }

    pub(super) fn request_key_frame_for_sender(&self, sender_id: u64) {
        match self.senders.get(&sender_id).map(|sender| sender.feed) {
            Some(FrameFeed::Encoder(encoder_id)) => {
                if let Some(feed) = &self.encoded_frame_feed {
                    let _ = feed.post(encoded_frame_feed_server::messages::RequestVideoKeyframe { encoder_id });
                }
            }
            Some(FrameFeed::VideoSource(source_id)) => self.request_key_frame_from_video_source(source_id),
            Some(FrameFeed::None) | None => {}
        }
    }

    pub(super) fn request_key_frame_from_video_source(&self, source_id: u64) {
        let mut is_fed_by_a_receiver = false;
        for receiver in self.receivers.values() {
            if let ReceiverMedia::Video(video) = &receiver.media
                && video.source_id == source_id
            {
                is_fed_by_a_receiver = true;
                self.request_key_frame_from_remote_end(receiver.pc_id, receiver.id);
            }
        }
        if !is_fed_by_a_receiver {
            // SAFETY: The function takes any ID.
            unsafe { web_rtc_media_thread_request_key_frame_on_main_thread(source_id) };
        }
    }

    fn request_key_frame_from_remote_end(&self, pc_id: u64, receiver_id: u64) {
        if let Some(webrtc_client) = &self.webrtc_client {
            let _ = webrtc_client.try_post(webrtc_client::RequestKeyFrame { pc_id, receiver_id });
        }
    }

    pub(super) fn feed_video_sender_from(&mut self, sender_id: u64, feed: FrameFeed) {
        if let Some(sender) = self.senders.get_mut(&sender_id)
            && sender.feed != feed
        {
            sender.feed = feed;
            sender.wait_for_key_frame();
            self.request_key_frame_for_sender(sender_id);
        }
    }

    pub(super) fn deliver_video_frame(
        &mut self,
        source_id: u64,
        codec: CodecID,
        frame: &EncodedVideoFrame,
        payload: &[u8],
    ) {
        let Some(source) = self.video_sources.get_mut(&source_id) else {
            return;
        };
        if frame.is_key_frame
            && let Some(size) = source.new_picture_size(codec, payload)
        {
            // SAFETY: The function takes any ID and size.
            unsafe { web_rtc_media_thread_did_learn_picture_size(source_id, size.width(), size.height()) };
        }
        let mut key_frame_is_needed = source.play_frame(codec, frame, payload);
        for sender in self.senders.values_mut() {
            if sender.feed != FrameFeed::VideoSource(source_id) {
                continue;
            }
            if sender.can_go_on_with(frame) {
                sender.take_video(self.webrtc_client.as_ref(), codec, frame, payload.to_vec());
            } else {
                key_frame_is_needed = true;
            }
        }
        if key_frame_is_needed {
            self.request_key_frame_from_video_source(source_id);
        }
    }

    pub(super) fn take_transformed_frame(&mut self, transform_id: u64, frame: TransformedFrame) {
        let sender = self
            .senders
            .values_mut()
            .find(|sender| sender.transform.is_script_transform(transform_id));
        if let Some(sender) = sender {
            if frame.sender_pipeline.is_none_or(|pipeline| pipeline == sender.pipeline) {
                sender.send(self.webrtc_client.as_ref(), frame.rtp_timestamp, frame.payload);
            }
            return;
        }

        // A receiver can be given another source under another ID while its transform keeps going, so the frame goes to
        // the one that it came from.
        let receiver_id = self
            .receivers
            .values()
            .find(|receiver| receiver.transform.is_script_transform(transform_id) && receiver.has_received(&frame))
            .map(|receiver| receiver.id);
        if let Some(receiver_id) = receiver_id {
            self.deliver_received_frame(receiver_id, frame);
        }
    }

    fn deliver_received_frame(&mut self, receiver_id: u64, frame: TransformedFrame) {
        let Some(receiver) = self.receivers.get_mut(&receiver_id) else {
            return;
        };
        let pc_id = receiver.pc_id;
        let did_deliver_frame = || {
            let delivered_at = MonotonicTime::now().nanoseconds();
            // SAFETY: The function takes any IDs.
            unsafe {
                web_rtc_media_thread_did_deliver_frame(
                    pc_id,
                    receiver_id,
                    frame.ssrc,
                    frame.rtp_timestamp,
                    delivered_at,
                );
            }
        };
        match (&mut receiver.media, frame.video) {
            (ReceiverMedia::Audio(audio), None) => {
                let output = audio.output.clone();
                if let Some(decoded) = audio.decode(frame.payload_type, frame.rtp_timestamp, frame.payload) {
                    did_deliver_frame();
                    // SAFETY: This holds a reference to the output, which reads the samples during the call.
                    unsafe {
                        web_rtc_media_thread_deliver_audio(
                            output.pointer,
                            ak::Span::new(decoded.samples),
                            decoded.channel_count,
                            decoded.sample_rate,
                            decoded.captured_at.nanoseconds(),
                        );
                    }
                }
            }
            (ReceiverMedia::Video(video), Some(description)) => {
                match video.put_in_order(description.frame_id, description.is_key_frame) {
                    FrameOrder::Follows => {}
                    FrameOrder::IsStale => return,
                    FrameOrder::NeedsKeyFrame { is_time_to_request_one } => {
                        if is_time_to_request_one {
                            self.request_key_frame_from_remote_end(pc_id, receiver_id);
                        }
                        return;
                    }
                }
                let captured_at = video.capture_time_of(frame.rtp_timestamp);
                let source_id = video.source_id;
                did_deliver_frame();
                let video_frame = EncodedVideoFrame {
                    is_key_frame: description.is_key_frame,
                    captured_at,
                };
                self.deliver_video_frame(source_id, description.codec, &video_frame, &frame.payload);
            }
            _ => {}
        }
    }

    fn transform_and_deliver_received_frame(
        &mut self,
        receiver_id: u64,
        sequence_number: u16,
        frame: TransformedFrame,
    ) {
        let Some(receiver) = self.receivers.get(&receiver_id) else {
            return;
        };
        match &receiver.transform {
            FrameTransform::None => self.deliver_received_frame(receiver_id, frame),
            FrameTransform::DropsFrames => {}
            FrameTransform::Script { worker, transform_id } => {
                let transformable_frame = FfiTransformableFrame {
                    payload: ak::Span::new(&frame.payload),
                    ssrc: frame.ssrc,
                    payload_type: frame.payload_type,
                    rtp_timestamp: frame.rtp_timestamp,
                    sequence_number,
                    sender_pipeline: 0,
                    is_video: frame.video.is_some(),
                    video: frame
                        .video
                        .map_or_else(FfiTransformableVideo::default, |video| FfiTransformableVideo {
                            codec: video.codec as u8,
                            is_key_frame: video.is_key_frame,
                            frame_id: video.frame_id,
                            receiver_id,
                        }),
                };
                hand_frame_to_worker(worker, *transform_id, &transformable_frame);
            }
        }
    }
}

impl encoded_frame_feed_client::Handler for FrameRouter {
    fn audio_frame_encoded(
        &mut self,
        message: encoded_frame_feed_client::messages::AudioFrameEncoded,
    ) -> Result<(), Misbehavior> {
        for sender in self.senders.values_mut() {
            if sender.feed == FrameFeed::Encoder(message.encoder_id) {
                sender.take_audio(
                    self.webrtc_client.as_ref(),
                    message.first_sample_index,
                    message.data.clone(),
                );
            }
        }
        Ok(())
    }

    fn video_frame_encoded(
        &mut self,
        message: encoded_frame_feed_client::messages::VideoFrameEncoded,
    ) -> Result<(), Misbehavior> {
        let frame = EncodedVideoFrame {
            is_key_frame: message.is_keyframe,
            captured_at: message.captured_at,
        };
        for sender in self.senders.values_mut() {
            if sender.feed == FrameFeed::Encoder(message.encoder_id) && sender.can_go_on_with(&frame) {
                sender.take_encoded_video(self.webrtc_client.as_ref(), &frame, message.data.clone());
            }
        }
        Ok(())
    }

    fn peer_disconnected(&mut self) {}
}

// Frames of a receiver that the main thread hasn't said anything about yet are dropped. What plays them asks for a key
// frame to start from once it does.
impl web_rtcmedia_client::Handler for FrameRouter {
    fn on_encoded_audio_frame(&mut self, message: messages::OnEncodedAudioFrame) -> Result<(), Misbehavior> {
        let Some(receiver) = self.receivers.get_mut(&message.receiver_id) else {
            return Ok(());
        };
        let ReceiverMedia::Audio(audio) = &mut receiver.media else {
            return Ok(());
        };
        audio.ssrc = Some(message.ssrc);
        // SAFETY: C++ copies the sources during the call.
        unsafe {
            web_rtc_media_thread_did_receive_frame(&FfiReceivedFrame {
                pc_id: message.pc_id,
                receiver_id: message.receiver_id,
                ssrc: message.ssrc,
                rtp_timestamp: message.rtp_timestamp,
                csrcs: ak::Span::new(&message.csrcs),
                audio_level: message.audio_level.map_or(-1, i32::from),
                csrc_levels: ak::Span::new(&message.csrc_levels),
            });
        }
        let frame = TransformedFrame {
            payload: message.payload,
            ssrc: message.ssrc,
            payload_type: message.payload_type,
            rtp_timestamp: message.rtp_timestamp,
            sender_pipeline: None,
            video: None,
        };
        self.transform_and_deliver_received_frame(message.receiver_id, message.sequence_number, frame);
        Ok(())
    }

    fn on_encoded_video_frame(&mut self, message: messages::OnEncodedVideoFrame) -> Result<(), Misbehavior> {
        let Some(receiver) = self.receivers.get_mut(&message.receiver_id) else {
            return Ok(());
        };
        let ReceiverMedia::Video(video) = &mut receiver.media else {
            return Ok(());
        };
        let codec = match message.codec.as_bytes() {
            b"VP8" => Some(CodecID::VP8),
            b"VP9" => Some(CodecID::VP9),
            b"H264" => Some(CodecID::H264),
            _ => None,
        };
        // FIXME: Pass video through SFrame transforms too.
        let is_undeliverable = codec.is_none() || matches!(receiver.transform, FrameTransform::DropsFrames);
        if is_undeliverable && !video.has_warned_about_undeliverable_video {
            video.has_warned_about_undeliverable_video = true;
            ak::dbgln!(
                "WebRTC: Unable to deliver the video of receiver {}",
                message.receiver_id
            );
        }
        let Some(codec) = codec else {
            return Ok(());
        };
        // SAFETY: C++ copies the sources during the call.
        unsafe {
            web_rtc_media_thread_did_receive_frame(&FfiReceivedFrame {
                pc_id: message.pc_id,
                receiver_id: message.receiver_id,
                ssrc: message.ssrc,
                rtp_timestamp: message.rtp_timestamp,
                csrcs: ak::Span::new(&message.csrcs),
                audio_level: -1,
                csrc_levels: ak::Span::default(),
            });
        }
        let frame = TransformedFrame {
            payload: message.payload,
            ssrc: message.ssrc,
            payload_type: message.payload_type,
            rtp_timestamp: message.rtp_timestamp,
            sender_pipeline: None,
            video: Some(TransformedVideo {
                codec,
                is_key_frame: message.is_key_frame,
                frame_id: video.number_next_frame(),
                receiver_id: message.receiver_id,
            }),
        };
        self.transform_and_deliver_received_frame(message.receiver_id, 0, frame);
        Ok(())
    }

    fn on_key_frame_requested(&mut self, message: messages::OnKeyFrameRequested) -> Result<(), Misbehavior> {
        self.request_key_frame_for_sender(message.sender_id);
        Ok(())
    }

    fn peer_disconnected(&mut self) {}
}
