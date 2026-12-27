/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

mod audio_client;
mod capture_stream;
mod device_watch;
mod output_stream;

use crate::backend::{
    Backend, CaptureCallback, CaptureRequest, CaptureStream, CaptureStreamCreationCompletion, DeviceListCallback,
    OutputStream, OutputStreamCreationCompletion, RenderCallback,
};
use ak::error::{Error, ErrorOr};
use capture_stream::WasapiCaptureStream;
use device_watch::DeviceWatch;
use libcore_rust::event_loop_handle::EventLoopHandle;
use output_stream::WasapiOutputStream;
use std::sync::Arc;
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoIncrementMTAUsage};

// What the dom_device_id of a device starts with, before the ID of its endpoint.
const INPUT_ID_PREFIX: &str = "wasapi:input:";
const OUTPUT_ID_PREFIX: &str = "wasapi:output:";

// Plays and records through the audio clients that Windows has for its endpoints, which it shares with other processes.
pub(crate) struct WasapiBackend {
    device_watch: ErrorOr<&'static DeviceWatch>,
}

impl WasapiBackend {
    pub(crate) fn new(event_loop: EventLoopHandle) -> Self {
        Self {
            device_watch: DeviceWatch::subscribe(event_loop).map_err(error_of),
        }
    }
}

fn error_of(error: windows::core::Error) -> Error {
    std::io::Error::from(error).into()
}

fn create_device_enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    // NB: Every thread of this process that does not ask for an apartment of its own is in the multithreaded apartment
    //     from here on, so any of them may use what another made.
    // SAFETY: This only keeps the apartment for as long as the process runs, and the class is the system's.
    unsafe {
        CoIncrementMTAUsage()?;
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
}

impl Backend for WasapiBackend {
    fn open_output_stream(&self, _: u32, callback: RenderCallback, completion: OutputStreamCreationCompletion) {
        let stream = create_device_enumerator().and_then(|enumerator| WasapiOutputStream::open(&enumerator, callback));
        completion(
            stream
                .map(|stream| -> Arc<dyn OutputStream> { Arc::new(stream) })
                .map_err(error_of),
        );
    }

    fn open_capture_stream(
        &self,
        request: CaptureRequest,
        callback: CaptureCallback,
        completion: CaptureStreamCreationCompletion,
    ) {
        let stream = create_device_enumerator()
            .and_then(|enumerator| WasapiCaptureStream::open(&enumerator, &request, callback));
        completion(
            stream
                .map(|stream| -> Box<dyn CaptureStream> { Box::new(stream) })
                .map_err(error_of),
        );
    }

    fn watch_devices(&self, on_device_list: DeviceListCallback) {
        match &self.device_watch {
            Ok(device_watch) => device_watch.start_reporting(on_device_list),
            Err(error) => on_device_list(Err(*error)),
        }
    }
}
