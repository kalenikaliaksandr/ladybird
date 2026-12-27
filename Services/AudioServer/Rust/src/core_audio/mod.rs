/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

mod audio_object;
mod audio_unit;
mod capture_stream;
mod device_watch;
mod frameworks;
mod output_stream;

use crate::backend::{
    Backend, CaptureCallback, CaptureRequest, CaptureStream, CaptureStreamCreationCompletion, DeviceListCallback,
    OutputStream, OutputStreamCreationCompletion, RenderCallback,
};
use capture_stream::CoreAudioCaptureStream;
use libcore_rust::event_loop_handle::EventLoopHandle;
use output_stream::CoreAudioOutputStream;
use std::sync::Arc;

// What the dom_device_id of a device starts with, before its UID.
const INPUT_ID_PREFIX: &[u8] = b"coreaudio:input:";
const OUTPUT_ID_PREFIX: &[u8] = b"coreaudio:output:";

// Plays and records through the audio units that Core Audio has for its devices.
pub(crate) struct CoreAudioBackend {
    event_loop: EventLoopHandle,
}

impl CoreAudioBackend {
    pub(crate) fn new(event_loop: EventLoopHandle) -> Self {
        Self { event_loop }
    }
}

impl Backend for CoreAudioBackend {
    fn open_output_stream(&self, _: u32, callback: RenderCallback, completion: OutputStreamCreationCompletion) {
        let stream = CoreAudioOutputStream::open(callback);
        completion(stream.map(|stream| -> Arc<dyn OutputStream> { Arc::new(stream) }));
    }

    fn open_capture_stream(
        &self,
        request: CaptureRequest,
        callback: CaptureCallback,
        completion: CaptureStreamCreationCompletion,
    ) {
        let stream = CoreAudioCaptureStream::open(&request, callback);
        completion(stream.map(|stream| -> Box<dyn CaptureStream> { Box::new(stream) }));
    }

    fn watch_devices(&self, on_device_list: DeviceListCallback) {
        device_watch::start(self.event_loop.clone(), on_device_list);
    }
}
