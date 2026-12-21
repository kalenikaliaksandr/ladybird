/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::collections::HashMap;

use libmedia_rust::codec_id::CodecID;
use libmedia_rust::codec_parameters::ParsedCodec;
use libmedia_rust::codecs::stream_format_tracker::StreamFormatTracker;
use libmedia_rust::gfx::IntSize;
use libmediaclient_rust::remote_live_source::EncodedVideoPoster;

use super::sender::EncodedVideoFrame;

/// Where the frames of a `MediaCapture::EncodedVideoSource` go, besides the senders that take them.
#[derive(Default)]
pub(super) struct VideoSource {
    pub(super) playbacks: HashMap<u64, VideoPlayback>,
    /// Follows the key frames for the size of their pictures, which black frames are sent at in their place.
    format_tracker: Option<Box<StreamFormatTracker>>,
    picture_size: Option<IntSize>,
}

/// A playback of a track of the source, which starts from a key frame and gets no frames while the track is muted.
pub(super) struct VideoPlayback {
    pub(super) poster: EncodedVideoPoster,
    pub(super) track_gives_frames: bool,
    pub(super) needs_key_frame: bool,
}

impl VideoSource {
    /// Gives the frame to the playbacks, and returns whether one is waiting for a key frame.
    pub(super) fn play_frame(&mut self, codec: CodecID, frame: &EncodedVideoFrame, payload: &[u8]) -> bool {
        let mut key_frame_is_needed = false;
        for playback in self.playbacks.values_mut() {
            if !playback.track_gives_frames {
                playback.needs_key_frame = true;
                continue;
            }
            playback.needs_key_frame &= !frame.is_key_frame;
            if playback.needs_key_frame {
                key_frame_is_needed = true;
                continue;
            }
            playback
                .poster
                .post(codec, frame.is_key_frame, frame.captured_at, payload.to_vec());
        }
        key_frame_is_needed
    }

    /// The size of the pictures from this key frame on, if it differs from the size before. The parameter sets that give
    /// a size come with key frames, so the frames between them are left unread.
    pub(super) fn new_picture_size(&mut self, codec: CodecID, key_frame: &[u8]) -> Option<IntSize> {
        if self
            .format_tracker
            .as_ref()
            .is_none_or(|tracker| tracker.codec_id() != codec)
        {
            self.format_tracker = StreamFormatTracker::create(&ParsedCodec::new(codec), &[]).ok();
        }
        let tracker = self.format_tracker.as_mut()?;
        let _ = tracker.apply_frame_data(key_frame);
        let picture_size = tracker.picture_size();
        if picture_size == self.picture_size {
            return None;
        }
        self.picture_size = picture_size;
        picture_size
    }
}
