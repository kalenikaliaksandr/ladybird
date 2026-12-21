/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::collections::HashMap;
use std::sync::Arc;

use libipc_rust::Connection;
use libipc_rust::cpp_connection::ThreadSafeMessagePoster;
use libipc_rust::wire::Misbehavior;

use super::sender::{EncodedVideoFrame, Sender, SenderMedia};
use crate::ipc_types::web_rtcmedia_client;
use crate::ipc_types::{encoded_frame_feed_client, encoded_frame_feed_server};

type FeedConnection = Connection<encoded_frame_feed_client::Endpoint, encoded_frame_feed_server::Endpoint>;

unsafe extern "C" {
    /// Has the main thread get a key frame for a sender that no encoder feeds.
    fn web_rtc_media_thread_request_key_frame_on_main_thread(pc_id: u64, sender_id: u64);
}

/// Takes each frame to where the main thread said that frames from its source go.
#[derive(Default)]
pub(super) struct FrameRouter {
    pub(super) encoded_frame_feed: Option<Arc<FeedConnection>>,
    pub(super) webrtc_client: Option<ThreadSafeMessagePoster>,
    pub(super) senders: HashMap<u64, Sender>,
    last_pipeline: u64,
}

impl FrameRouter {
    pub(super) fn add_sender(&mut self, sender_id: u64, mut sender: Sender) {
        self.last_pipeline += 1;
        sender.pipeline = self.last_pipeline;
        self.senders.insert(sender_id, sender);
    }

    pub(super) fn request_key_frame(&self, pc_id: u64, sender_id: u64) {
        let Some(sender) = self.senders.get(&sender_id) else {
            return;
        };
        match sender.encoder_id {
            Some(encoder_id) => self.request_key_frame_from_encoder(encoder_id),
            // SAFETY: The function takes any IDs.
            None => unsafe { web_rtc_media_thread_request_key_frame_on_main_thread(pc_id, sender_id) },
        }
    }

    fn request_key_frame_from_encoder(&self, encoder_id: u64) {
        if let Some(feed) = &self.encoded_frame_feed {
            let _ = feed.post(encoded_frame_feed_server::messages::RequestVideoKeyframe { encoder_id });
        }
    }

    pub(super) fn feed_video_sender_from(&mut self, sender_id: u64, new_encoder_id: Option<u64>) {
        let Some(sender) = self.senders.get_mut(&sender_id) else {
            return;
        };
        if sender.encoder_id == new_encoder_id {
            return;
        }
        sender.encoder_id = new_encoder_id;
        if let SenderMedia::Video { needs_key_frame, .. } = &mut sender.media {
            *needs_key_frame = true;
        }
        if let Some(encoder_id) = new_encoder_id {
            self.request_key_frame_from_encoder(encoder_id);
        }
    }

    pub(super) fn send_transformed_frame(
        &mut self,
        transform_id: u64,
        pipeline: Option<u64>,
        rtp_timestamp: u32,
        payload: Vec<u8>,
    ) {
        let sender = self
            .senders
            .values_mut()
            .find(|sender| sender.transform.is_script_transform(transform_id));
        if let Some(sender) = sender
            && pipeline.is_none_or(|pipeline| pipeline == sender.pipeline)
        {
            sender.send(self.webrtc_client.as_ref(), rtp_timestamp, payload);
        }
    }
}

impl encoded_frame_feed_client::Handler for FrameRouter {
    fn audio_frame_encoded(
        &mut self,
        message: encoded_frame_feed_client::messages::AudioFrameEncoded,
    ) -> Result<(), Misbehavior> {
        for sender in self.senders.values_mut() {
            if sender.encoder_id == Some(message.encoder_id) {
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
        for sender in self.senders.values_mut() {
            if sender.encoder_id != Some(message.encoder_id) {
                continue;
            }
            if let SenderMedia::Video { needs_key_frame, .. } = &mut sender.media {
                *needs_key_frame &= !message.is_keyframe;
                if *needs_key_frame {
                    continue;
                }
            }
            let frame = EncodedVideoFrame {
                is_key_frame: message.is_keyframe,
                captured_at: message.captured_at,
            };
            sender.take_video(self.webrtc_client.as_ref(), &frame, message.data.clone());
        }
        Ok(())
    }

    fn peer_disconnected(&mut self) {}
}

impl web_rtcmedia_client::Handler for FrameRouter {
    fn on_key_frame_requested(
        &mut self,
        message: web_rtcmedia_client::messages::OnKeyFrameRequested,
    ) -> Result<(), Misbehavior> {
        self.request_key_frame(message.pc_id, message.sender_id);
        Ok(())
    }

    fn peer_disconnected(&mut self) {}
}
