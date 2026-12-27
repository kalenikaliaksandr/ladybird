/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

pub mod clients;

use crate::backend::{
    Backend, CaptureCallback, CaptureRequest, CaptureStream, CaptureStreamCreationCompletion, DeviceListCallback,
    OutputStream, OutputStreamCreationCompletion, RenderCallback,
};
use ak::error::Error;
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::channel_map::ChannelMap;
use libaudio_rust::playback_stream::PlaybackStreamRequestCompletion;
use libaudio_rust::sample_specification::SampleSpecification;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Default)]
pub struct FakeDeviceState {
    pub is_playing: bool,
    pub fails_to_resume: bool,
    pub resume_count: usize,
    pub drain_count: usize,
    // What the device claims to hold ahead of the next render.
    pub latency: Duration,
}

// A device stream the test drives by hand: it records control calls and renders a callback on demand.
pub struct FakeDevice {
    state: Mutex<FakeDeviceState>,
    callback: RenderCallback,
    on_lost: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl FakeDevice {
    pub const SAMPLE_RATE: u32 = 48000;
    pub const CHANNEL_COUNT: usize = 2;

    // Starts out suspended.
    pub fn create(callback: RenderCallback) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            callback,
            on_lost: Mutex::new(None),
        })
    }

    pub fn state(&self) -> MutexGuard<'_, FakeDeviceState> {
        self.state.lock().unwrap()
    }

    pub fn is_playing(&self) -> bool {
        self.state().is_playing
    }

    // The device goes away, the way a PulseAudio stream does when its daemon restarts.
    pub fn lose_output(&self) {
        let on_lost = self.on_lost.lock().unwrap().take();
        if let Some(on_lost) = on_lost {
            on_lost();
        }
    }

    // One device callback worth of output.
    pub fn render(&self, frame_count: usize) -> Vec<f32> {
        let mut buffer = vec![0.0; frame_count * Self::CHANNEL_COUNT];
        let buffer_starts_playing_at = MonotonicTime::now() + self.state().latency;
        (self.callback)(&mut buffer, buffer_starts_playing_at);
        buffer
    }
}

impl OutputStream for FakeDevice {
    fn sample_specification(&self) -> SampleSpecification {
        SampleSpecification::new(Self::SAMPLE_RATE, ChannelMap::stereo())
    }

    fn resume(&self, completion: PlaybackStreamRequestCompletion) {
        {
            let mut state = self.state();
            state.resume_count += 1;
            state.is_playing = !state.fails_to_resume;
        }
        completion(if self.is_playing() {
            Ok(())
        } else {
            Err(Error::from_string_literal("The fake device stream failed to resume"))
        });
    }

    fn drain_and_suspend(&self, completion: PlaybackStreamRequestCompletion) {
        {
            let mut state = self.state();
            state.drain_count += 1;
            state.is_playing = false;
        }
        completion(Ok(()));
    }

    fn set_on_lost(&self, on_lost: Option<Box<dyn FnOnce() + Send>>) {
        *self.on_lost.lock().unwrap() = on_lost;
    }
}

// A capture stream the test feeds by hand.
pub struct FakeCaptureDevice {
    callback: Mutex<Option<CaptureCallback>>,
}

struct FakeCaptureStream {
    device: Arc<FakeCaptureDevice>,
}

impl FakeCaptureDevice {
    // One device callback worth of input, every sample set to the value.
    pub fn capture_at(&self, frame_count: usize, value: f32, captured_at: MonotonicTime) {
        let samples = vec![value; frame_count * FakeDevice::CHANNEL_COUNT];
        if let Some(callback) = &mut *self.callback.lock().unwrap() {
            callback(&samples, captured_at);
        }
    }

    pub fn capture(&self, frame_count: usize, value: f32) {
        self.capture_at(frame_count, value, MonotonicTime::now());
    }

    pub fn is_open(&self) -> bool {
        self.callback.lock().unwrap().is_some()
    }
}

impl CaptureStream for FakeCaptureStream {
    fn sample_specification(&self) -> SampleSpecification {
        SampleSpecification::new(FakeDevice::SAMPLE_RATE, ChannelMap::stereo())
    }
}

impl Drop for FakeCaptureStream {
    fn drop(&mut self) {
        *self.device.callback.lock().unwrap() = None;
    }
}

pub struct PendingCaptureOpen {
    callback: CaptureCallback,
    completion: CaptureStreamCreationCompletion,
}

impl PendingCaptureOpen {
    pub fn succeed(self) -> Arc<FakeCaptureDevice> {
        let device = Arc::new(FakeCaptureDevice {
            callback: Mutex::new(Some(self.callback)),
        });
        (self.completion)(Ok(Box::new(FakeCaptureStream { device: device.clone() })));
        device
    }

    pub fn fail(self) {
        (self.completion)(Err(Error::from_string_literal("No such device")));
    }
}

// Devices that the test plays and captures with by hand. The input device "missing" does not open, and the opens of the
// device "slow" wait for the test to settle them.
#[derive(Default)]
pub struct FakeBackend {
    pub capture_devices: RefCell<Vec<Arc<FakeCaptureDevice>>>,
    pub capture_open_count: Cell<usize>,
    pub pending_capture_opens: RefCell<VecDeque<PendingCaptureOpen>>,
}

impl Backend for FakeBackend {
    fn open_output_stream(&self, _: u32, callback: RenderCallback, completion: OutputStreamCreationCompletion) {
        completion(Ok(FakeDevice::create(callback)));
    }

    fn open_capture_stream(
        &self,
        request: CaptureRequest,
        callback: CaptureCallback,
        completion: CaptureStreamCreationCompletion,
    ) {
        self.capture_open_count.set(self.capture_open_count.get() + 1);
        let pending = PendingCaptureOpen { callback, completion };
        match request.device_id.as_slice() {
            b"missing" => pending.fail(),
            b"slow" => self.pending_capture_opens.borrow_mut().push_back(pending),
            _ => {
                let device = pending.succeed();
                self.capture_devices.borrow_mut().push(device);
            }
        }
    }

    fn watch_devices(&self, _: DeviceListCallback) {}
}
