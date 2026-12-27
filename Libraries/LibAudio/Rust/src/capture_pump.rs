/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::audio_thread::spawn_audio_thread;
use crate::record_stream::{RecordCallback, RecordStreamEnd, RecordStreamEndCallback};
use crate::sample_specification::SampleSpecification;
use crate::shared_audio_frame_ring::SharedAudioFrameRingReader;
use ak::time::{Duration, MonotonicTime};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

// The server captures in fragments of this length, so the pump need not look more often.
const PUMP_PERIOD: Duration = Duration::from_milliseconds(20);

// A stream as the source it records from knows it.
pub(crate) struct CaptureSubscriber {
    stream_id: u64,
    sample_specification: SampleSpecification,
    // None once nothing more may be delivered.
    callback: Mutex<Option<RecordCallback>>,
    on_ended: Mutex<Option<RecordStreamEndCallback>>,
}

impl CaptureSubscriber {
    pub(crate) fn new(
        stream_id: u64,
        sample_specification: SampleSpecification,
        callback: RecordCallback,
        on_ended: RecordStreamEndCallback,
    ) -> Arc<Self> {
        Arc::new(Self {
            stream_id,
            sample_specification,
            callback: Mutex::new(Some(callback)),
            on_ended: Mutex::new(Some(on_ended)),
        })
    }

    pub(crate) fn stream_id(&self) -> u64 {
        self.stream_id
    }

    // Pump thread.
    fn deliver(&self, interleaved_samples: &[f32], captured_at: MonotonicTime) {
        if let Some(callback) = &mut *self.callback.lock().unwrap() {
            callback(interleaved_samples, self.sample_specification, captured_at);
        }
    }

    // Control thread.
    pub(crate) fn end(&self, end: RecordStreamEnd) {
        // Waits out a delivery in progress, so the owner hears nothing after it is told the stream has ended.
        let callback = self.callback.lock().unwrap().take();
        drop(callback);
        let on_ended = self.on_ended.lock().unwrap().take();
        if let Some(on_ended) = on_ended {
            on_ended(end);
        }
    }

    // Control thread. The pump may be the last to let go of the subscriber, and what the owner's callback captures is
    // not for its thread to destroy.
    pub(crate) fn forget_end_callback(&self) {
        let on_ended = self.on_ended.lock().unwrap().take();
        drop(on_ended);
    }
}

// The ring that the server fills with the frames of a device, for every stream that records from the device.
pub(crate) struct OpenCaptureSource {
    pub(crate) sample_specification: SampleSpecification,
    pub(crate) ring: SharedAudioFrameRingReader,
    pub(crate) subscribers: Mutex<Vec<Arc<CaptureSubscriber>>>,
}

impl OpenCaptureSource {
    fn deliver_available_frames(&self, scratch: &mut Vec<f32>) {
        let channel_count = usize::from(self.sample_specification.channel_count());
        // Frames captured while these are delivered wait for the next pass, so that a slow delivery can't keep the
        // pump from the other sources.
        let mut frames_to_drain = self.ring.frames_available();
        while frames_to_drain > 0 {
            scratch.resize(frames_to_drain.wrapping_mul(channel_count), 0.0);
            // A pop stops where the frames stop following on from each other, so there may be more after it.
            let popped = self.ring.try_pop_captured(scratch);
            if popped.frame_count == 0 {
                break;
            }
            frames_to_drain = frames_to_drain.saturating_sub(popped.frame_count);

            // The streams are gathered after the pop, so every stream registered before these frames were captured
            // receives them.
            let subscribers = self.subscribers.lock().unwrap().clone();
            for subscriber in subscribers {
                subscriber.deliver(
                    &scratch[..popped.frame_count.wrapping_mul(channel_count)],
                    popped.captured_at,
                );
            }
        }
    }
}

struct PumpState {
    sources: Vec<Arc<OpenCaptureSource>>,
    sources_changed: bool,
    should_exit: bool,
}

struct Shared {
    state: Mutex<PumpState>,
    condition: Condvar,
}

// The one thread that delivers what every stream of the process records.
pub(crate) struct CapturePump {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl CapturePump {
    pub(crate) fn start() -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(PumpState {
                sources: Vec::new(),
                sources_changed: false,
                should_exit: false,
            }),
            condition: Condvar::new(),
        });
        let thread = spawn_audio_thread("Audio Capture", {
            let shared = shared.clone();
            move || pump_thread_main(&shared)
        });
        Self {
            shared,
            thread: Some(thread),
        }
    }

    fn change_state(&self, change: impl FnOnce(&mut PumpState)) {
        change(&mut self.shared.state.lock().unwrap());
        self.shared.condition.notify_one();
    }

    pub(crate) fn add_source(&self, source: Arc<OpenCaptureSource>) {
        self.change_state(|state| {
            state.sources.push(source);
            state.sources_changed = true;
        });
    }

    pub(crate) fn remove_source(&self, source: &Arc<OpenCaptureSource>) {
        self.change_state(|state| state.sources.retain(|candidate| !Arc::ptr_eq(candidate, source)));
    }
}

impl Drop for CapturePump {
    fn drop(&mut self) {
        self.change_state(|state| state.should_exit = true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn pump_thread_main(shared: &Shared) {
    let mut scratch = Vec::new();
    let mut state = shared.state.lock().unwrap();
    while !state.should_exit {
        state.sources_changed = false;
        if state.sources.is_empty() {
            state = shared.condition.wait(state).unwrap();
            continue;
        }

        let sources = state.sources.clone();
        drop(state);
        for source in sources {
            source.deliver_available_frames(&mut scratch);
        }
        state = shared.state.lock().unwrap();
        if !state.sources_changed && !state.should_exit {
            state = shared
                .condition
                .wait_timeout(state, PUMP_PERIOD.to_std_duration())
                .unwrap()
                .0;
        }
    }
}
