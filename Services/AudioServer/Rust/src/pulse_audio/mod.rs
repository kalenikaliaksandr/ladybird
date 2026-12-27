/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

mod capture_stream;
mod channel_map;
mod context;
mod device_watch;
mod library;
mod output_stream;
mod stream;

use crate::backend::{
    Backend, CaptureCallback, CaptureRequest, CaptureStreamCreationCompletion, DeviceListCallback,
    OutputStreamCreationCompletion, RenderCallback,
};
use libcore_rust::event_loop_handle::EventLoopHandle;

// What the dom_device_id of a device starts with, before its name.
const SOURCE_ID_PREFIX: &[u8] = b"pulse:source:";
const SINK_ID_PREFIX: &[u8] = b"pulse:sink:";

// Plays and records through the PulseAudio daemon, or whatever speaks its protocol. Every wait for the daemon is on a
// thread of its own, which reports back on the event loop.
pub(crate) struct PulseAudioBackend {
    event_loop: EventLoopHandle,
}

impl PulseAudioBackend {
    pub(crate) fn new(event_loop: EventLoopHandle) -> Self {
        Self { event_loop }
    }
}

impl Backend for PulseAudioBackend {
    fn open_output_stream(
        &self,
        target_latency_ms: u32,
        callback: RenderCallback,
        completion: OutputStreamCreationCompletion,
    ) {
        output_stream::open(self.event_loop.clone(), target_latency_ms, callback, completion);
    }

    fn open_capture_stream(
        &self,
        request: CaptureRequest,
        callback: CaptureCallback,
        completion: CaptureStreamCreationCompletion,
    ) {
        capture_stream::open(self.event_loop.clone(), request, callback, completion);
    }

    fn watch_devices(&self, on_device_list: DeviceListCallback) {
        device_watch::start(self.event_loop.clone(), on_device_list);
    }
}
