/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What stands between a frame and where it goes on its way out or in.
//! https://w3c.github.io/webrtc-encoded-transform/#stream-processing

use std::ffi::c_void;

use libmedia_rust::codec_id::{ALL_CODEC_IDS, CodecID};

use crate::web_audio::control_message::FfiSharedCppObject;
use crate::web_audio::rendering::node_message::SharedCppObject;

unsafe extern "C" {
    /// Hands the frame to the transformer in the worker, from any thread.
    fn web_rtc_media_thread_transform_frame(worker: *mut c_void, transform_id: u64, frame: &FfiTransformableFrame<'_>);
}

pub(super) enum FrameTransform {
    None,
    // FIXME: An SFrame transform should encrypt or decrypt the frames, rather than drop them.
    DropsFrames,
    Script { worker: SharedCppObject, transform_id: u64 },
}

impl FrameTransform {
    pub(super) fn is_script_transform(&self, id: u64) -> bool {
        matches!(self, Self::Script { transform_id, .. } if *transform_id == id)
    }
}

pub(super) fn hand_frame_to_worker(worker: &SharedCppObject, transform_id: u64, frame: &FfiTransformableFrame<'_>) {
    // SAFETY: This holds a reference to the worker's link, and C++ copies the payload during the call.
    unsafe { web_rtc_media_thread_transform_frame(worker.pointer, transform_id, frame) };
}

/// What a sender or a receiver does with its frames. A script transform that has no worker to run in drops them.
#[repr(C)]
pub struct FfiFrameTransform {
    has_transform: bool,
    script_worker: FfiSharedCppObject,
    script_transform_id: u64,
}

impl FfiFrameTransform {
    /// # Safety
    ///
    /// The worker must be null or a live `HTML::DedicatedWorkerThreadLink`.
    pub(super) unsafe fn acquire(self) -> FrameTransform {
        if !self.has_transform {
            return FrameTransform::None;
        }
        // SAFETY: The caller vouches for the worker.
        match unsafe { self.script_worker.acquire() } {
            Some(worker) => FrameTransform::Script {
                worker,
                transform_id: self.script_transform_id,
            },
            None => FrameTransform::DropsFrames,
        }
    }
}

/// A frame on its way to a script transform or back, lent for a call.
#[repr(C)]
pub struct FfiTransformableFrame<'a> {
    pub(super) payload: ak::Span<'a, u8>,
    pub(super) ssrc: u32,
    pub(super) payload_type: u8,
    pub(super) rtp_timestamp: u32,
    pub(super) sequence_number: u16,
    pub(super) sender_pipeline: u64,
    pub(super) is_video: bool,
    pub(super) video: FfiTransformableVideo,
}

#[repr(C)]
#[derive(Default)]
pub struct FfiTransformableVideo {
    pub(super) codec: u8,
    pub(super) is_key_frame: bool,
    pub(super) frame_id: u64,
    pub(super) receiver_id: u64,
}

/// A frame that has been through the transform of its sender or receiver, if there is one.
pub(super) struct TransformedFrame {
    pub(super) payload: Vec<u8>,
    pub(super) ssrc: u32,
    pub(super) payload_type: u8,
    pub(super) rtp_timestamp: u32,
    /// Which of a sender's tracks the frame is from, if it says. An audio frame doesn't.
    pub(super) sender_pipeline: Option<u64>,
    pub(super) video: Option<TransformedVideo>,
}

#[derive(Clone, Copy)]
pub(super) struct TransformedVideo {
    pub(super) codec: CodecID,
    pub(super) is_key_frame: bool,
    pub(super) frame_id: u64,
    pub(super) receiver_id: u64,
}

pub(super) fn codec_from_ffi(codec: u8) -> Option<CodecID> {
    ALL_CODEC_IDS.into_iter().find(|&candidate| candidate as u8 == codec)
}

impl TransformedFrame {
    /// Copies the frame. None for one that says it is video but not in a codec there is.
    pub(super) fn from_ffi(frame: &FfiTransformableFrame<'_>) -> Option<Self> {
        let video = if frame.is_video {
            Some(TransformedVideo {
                codec: codec_from_ffi(frame.video.codec)?,
                is_key_frame: frame.video.is_key_frame,
                frame_id: frame.video.frame_id,
                receiver_id: frame.video.receiver_id,
            })
        } else {
            None
        };
        Some(Self {
            payload: frame.payload.as_slice().to_vec(),
            ssrc: frame.ssrc,
            payload_type: frame.payload_type,
            rtp_timestamp: frame.rtp_timestamp,
            sender_pipeline: (frame.sender_pipeline != 0).then_some(frame.sender_pipeline),
            video,
        })
    }
}
