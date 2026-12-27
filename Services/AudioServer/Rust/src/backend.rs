/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The seam between the server and a platform's audio devices, which only a backend opens.

use ak::error::{Error, ErrorOr};
use ak::time::MonotonicTime;
use libaudio_rust::audio_devices::AudioDeviceList;
use libaudio_rust::playback_stream::PlaybackStreamRequestCompletion;
use libaudio_rust::sample_specification::SampleSpecification;
use libcore_rust::event_loop_handle::EventLoopHandle;
use std::rc::Rc;
use std::sync::Arc;

// Fills the whole buffer, which the device starts to play at the given time. It runs on one thread of the backend at a
// time, and may still run once more after the stream is dropped.
pub type RenderCallback = Arc<dyn Fn(&mut [f32], MonotonicTime) + Send + Sync>;

// An open output device, which stops when it is dropped.
pub trait OutputStream: Send + Sync {
    fn sample_specification(&self) -> SampleSpecification;

    // Has the device ask for audio as soon as possible. The completion may run on any thread, as that of a suspension.
    fn resume(&self, completion: PlaybackStreamRequestCompletion);
    // Plays what the device was given already, and then suspends it.
    fn drain_and_suspend(&self, completion: PlaybackStreamRequestCompletion);

    // Called on the thread that opened the stream, where the callback runs once when the device can no longer play the
    // stream.
    fn set_on_lost(&self, _on_lost: Option<Box<dyn FnOnce() + Send>>) {}
}

// Called once with the stream or the reason there is none, on the thread that opened the stream: either before the
// backend returns, or later from that thread's event loop.
pub type OutputStreamCreationCompletion = Box<dyn FnOnce(Result<Arc<dyn OutputStream>, Error>) + Send>;

// Receives whole interleaved frames in the stream's format, the first of which was captured at the given time. It runs on
// a thread of the backend, and is not running once the stream has been dropped.
pub type CaptureCallback = Box<dyn FnMut(&[f32], MonotonicTime) + Send>;

// An open input device, which stops when it is dropped.
pub trait CaptureStream: Send {
    fn sample_specification(&self) -> SampleSpecification;
}

// Called as an OutputStreamCreationCompletion is.
pub type CaptureStreamCreationCompletion = Box<dyn FnOnce(Result<Box<dyn CaptureStream>, Error>) + Send>;

// Called on the thread that asked for the devices once a list is available and again on every change. An error is a report
// that could not be made.
pub type DeviceListCallback = Arc<dyn Fn(ErrorOr<AudioDeviceList>) + Send + Sync>;

pub struct CaptureRequest {
    // The dom_device_id of an input device, or empty for the default one.
    pub device_id: Vec<u8>,
    // The backend honors it by converting where it can.
    pub sample_specification: SampleSpecification,
}

pub trait Backend {
    // The stream is of the default output device, in the device's own format, and starts out suspended.
    fn open_output_stream(
        &self,
        target_latency_ms: u32,
        callback: RenderCallback,
        completion: OutputStreamCreationCompletion,
    );

    fn open_capture_stream(
        &self,
        request: CaptureRequest,
        callback: CaptureCallback,
        completion: CaptureStreamCreationCompletion,
    );

    // Called once.
    fn watch_devices(&self, on_device_list: DeviceListCallback);

    // Whether an output stream keeps a device busy, which is then only to play while something is heard.
    fn plays_on_a_device(&self) -> bool {
        true
    }
}

// The backend of a platform without one.
pub struct UnavailableBackend;

impl Backend for UnavailableBackend {
    fn open_output_stream(&self, _: u32, _: RenderCallback, completion: OutputStreamCreationCompletion) {
        completion(Err(Error::from_string_literal("No platform audio backend")));
    }

    fn open_capture_stream(&self, _: CaptureRequest, _: CaptureCallback, completion: CaptureStreamCreationCompletion) {
        completion(Err(Error::from_string_literal(
            "Audio capture is not supported on this platform",
        )));
    }

    fn watch_devices(&self, on_device_list: DeviceListCallback) {
        on_device_list(Ok(AudioDeviceList::default()));
    }
}

// Makes the backend that opens the platform's devices, before the sandbox applies. Its streams and devices are used on the
// thread of the event loop.
pub fn create_platform_backend(_: EventLoopHandle) -> Rc<dyn Backend> {
    Rc::new(UnavailableBackend)
}
