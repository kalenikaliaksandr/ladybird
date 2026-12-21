/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What stands between a frame and where it goes on its way out or in.
//! https://w3c.github.io/webrtc-encoded-transform/#stream-processing

use std::ffi::c_void;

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

/// What a sender does with the frames of its track. A script transform that has no worker to run in drops them.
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

/// A frame on its way to a script transform, lent for a call.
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
}
