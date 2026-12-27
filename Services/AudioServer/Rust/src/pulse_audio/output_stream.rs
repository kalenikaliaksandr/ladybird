/*
 * Copyright (c) 2023-2026, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::context::Context;
use super::library::*;
use super::stream::{Stream, stream_is_good};
use crate::backend::{OutputStream, OutputStreamCreationCompletion, RenderCallback};
use ak::error::{Error, ErrorOr};
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::playback_stream::PlaybackStreamRequestCompletion;
use libaudio_rust::sample_specification::SampleSpecification;
use libcore_rust::event_loop_handle::EventLoopHandle;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

type LossCallback = Box<dyn FnOnce() + Send>;

// What the callbacks of the stream use, on the main loop thread.
struct RenderState {
    callback: RenderCallback,
    context: Arc<Context>,
    has_started_playback: AtomicBool,
    // Set as soon as the stream is to be corked, from when on it is asked for no more audio.
    is_suspended: AtomicBool,
    on_connection_lost: Mutex<Option<LossCallback>>,
}

impl RenderState {
    // SAFETY: The stream must be alive, and the main loop locked.
    unsafe fn next_write_starts_playing_at(&self, stream: *mut pa_stream) -> MonotonicTime {
        let now = MonotonicTime::now();
        // Asking before the first write has started a corked stream latches a stale time in the smoother.
        if !self.has_started_playback.load(Ordering::Relaxed) {
            return now;
        }
        let mut latency_in_microseconds = 0;
        let mut is_negative = 0;
        // SAFETY: The caller says so.
        let status = unsafe { pa_stream_get_latency(stream, &raw mut latency_in_microseconds, &raw mut is_negative) };
        if status != 0 || is_negative != 0 {
            return now;
        }
        now + Duration::from_microseconds(latency_in_microseconds as i64)
    }

    // SAFETY: The stream must be alive, and the main loop locked.
    unsafe fn write(&self, stream: *mut pa_stream, mut bytes_to_write: usize) {
        // A write requested before the stream failed has nowhere to go.
        // SAFETY: The caller says so.
        if self.is_suspended.load(Ordering::Relaxed) || !unsafe { stream_is_good(stream) } {
            return;
        }
        while bytes_to_write > 0 {
            let mut data: *mut c_void = null_mut();
            let mut byte_count = bytes_to_write;
            // SAFETY: The caller says so. libpulse lends the buffer, which is aligned for its samples, until it is
            // written.
            unsafe {
                let status = pa_stream_begin_write(stream, &raw mut data, &raw mut byte_count);
                assert!(
                    status == 0 && !data.is_null(),
                    "Failed to get the playback stream's write buffer from PulseAudio"
                );
                let sample_count = byte_count.checked_div(size_of::<f32>()).unwrap();
                let buffer = ak::slice_from_raw_parts_mut(data.cast::<f32>(), sample_count);
                (self.callback)(buffer, self.next_write_starts_playing_at(stream));
                let status = pa_stream_write(stream, data, byte_count, None, 0, PA_SEEK_RELATIVE);
                assert!(status == 0, "Failed to write data to PulseAudio playback stream");
            }
            bytes_to_write = bytes_to_write.saturating_sub(byte_count);
        }
    }
}

unsafe extern "C" fn on_write_requested(stream: *mut pa_stream, byte_count: usize, user_data: *mut c_void) {
    // SAFETY: The callback is removed before the state is destroyed, and runs with the main loop locked.
    unsafe { (*user_data.cast::<RenderState>()).write(stream, byte_count) };
}

unsafe extern "C" fn on_playback_started(_: *mut pa_stream, user_data: *mut c_void) {
    // SAFETY: The callback is removed before the state is destroyed.
    let state = unsafe { &*user_data.cast::<RenderState>() };
    state.has_started_playback.store(true, Ordering::Relaxed);
}

unsafe extern "C" fn on_connected_stream_state_changed(stream: *mut pa_stream, user_data: *mut c_void) {
    // SAFETY: The callback is removed before the state is destroyed.
    let state = unsafe { &*user_data.cast::<RenderState>() };
    // Wake anything waiting on an operation, which the stream's failure cancels.
    state.context.signal();
    // SAFETY: The stream lives as long as its callbacks, which run with the main loop locked.
    if unsafe { stream_is_good(stream) } {
        return;
    }
    let on_connection_lost = state.on_connection_lost.lock().unwrap().take();
    if let Some(on_connection_lost) = on_connection_lost {
        on_connection_lost();
    }
}

// Only the control thread uses the stream, whose operations wait for the daemon.
struct DaemonStream {
    // Goes first, along with the callbacks that use the state.
    stream: Stream,
    state: Box<RenderState>,
}

impl DaemonStream {
    // The loss callback is invoked once on the main loop thread if the stream fails or is terminated after it is ready.
    fn open(target_latency_ms: u32, callback: RenderCallback, on_connection_lost: LossCallback) -> ErrorOr<Self> {
        let context = Context::shared()?;
        let sample_specification = context.device_sample_specification();
        let state = Box::new(RenderState {
            callback,
            context: context.clone(),
            has_started_playback: AtomicBool::new(false),
            is_suspended: AtomicBool::new(true),
            on_connection_lost: Mutex::new(Some(on_connection_lost)),
        });
        let stream = Stream::create(context.clone(), c"Audio Stream", sample_specification)?;

        // The daemon keeps as much audio as the target latency, and asks for more once a quarter of it has played.
        let bytes_per_second = u64::from(sample_specification.sample_rate())
            .saturating_mul(u64::from(sample_specification.channel_count()))
            .saturating_mul(size_of::<f32>() as u64);
        let frame_size = u32::from(sample_specification.channel_count()).saturating_mul(size_of::<f32>() as u32);
        let target_length =
            u32::try_from(bytes_per_second.saturating_mul(u64::from(target_latency_ms)) / 1000).unwrap_or(u32::MAX);
        let target_length = target_length.saturating_sub(target_length.checked_rem(frame_size).unwrap());
        let buffer_attributes = pa_buffer_attr {
            maxlength: u32::MAX,
            tlength: target_length,
            prebuf: u32::MAX,
            minreq: target_length / 4,
            fragsize: target_length / 4,
        };

        let lock = context.lock();
        let user_data = (&raw const *state).cast_mut().cast();
        // SAFETY: The main loop is locked, and the callbacks are removed before the state is destroyed.
        let status = unsafe {
            pa_stream_set_write_callback(stream.as_ptr(), Some(on_write_requested), user_data);
            // This is a workaround for an issue with starting the stream corked, see next_write_starts_playing_at().
            pa_stream_set_started_callback(stream.as_ptr(), Some(on_playback_started), user_data);
            pa_stream_connect_playback(
                stream.as_ptr(),
                null(),
                &raw const buffer_attributes,
                PA_STREAM_AUTO_TIMING_UPDATE
                    | PA_STREAM_INTERPOLATE_TIMING
                    | PA_STREAM_ADJUST_LATENCY
                    | PA_STREAM_RELATIVE_VOLUME
                    | PA_STREAM_START_CORKED,
                null(),
                null_mut(),
            )
        };
        stream.wait_until_connected(&lock, status)?;
        // The main loop is locked, so the stream cannot change states before this callback takes over.
        // SAFETY: As above.
        let index = unsafe {
            pa_stream_set_state_callback(stream.as_ptr(), Some(on_connected_stream_state_changed), user_data);
            pa_stream_get_index(stream.as_ptr())
        };
        context.reset_volume_of_sink_input(&lock, index, sample_specification.channel_count())?;
        drop(lock);
        Ok(Self { stream, state })
    }

    fn cork(&self, lock: &super::context::MainLoopLock<'_>, corked: bool, failure: &'static str) -> ErrorOr<()> {
        self.stream.wait_for_operation(
            lock,
            // SAFETY: The main loop is locked.
            |stream, callback, user_data| unsafe { pa_stream_cork(stream, i32::from(corked), callback, user_data) },
            failure,
        )
    }

    fn resume(&self) -> ErrorOr<()> {
        let lock = self.stream.context().lock();
        if !self.state.is_suspended.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        self.cork(&lock, false, "Uncorking PulseAudio stream failed")?;

        // Playback will not begin again without a write, despite the fact that we uncorked.
        // SAFETY: The main loop is locked.
        unsafe {
            let writable_size = pa_stream_writable_size(self.stream.as_ptr());
            if writable_size != usize::MAX {
                self.state.write(self.stream.as_ptr(), writable_size);
            }
        }
        Ok(())
    }

    fn drain_and_suspend(&self) -> ErrorOr<()> {
        let lock = self.stream.context().lock();
        // SAFETY: The main loop is locked.
        if self.state.is_suspended.swap(true, Ordering::Relaxed)
            || unsafe { pa_stream_is_corked(self.stream.as_ptr()) } > 0
        {
            return Ok(());
        }
        self.stream.wait_for_operation(
            &lock,
            // SAFETY: The main loop is locked.
            |stream, callback, user_data| unsafe { pa_stream_drain(stream, callback, user_data) },
            "Draining PulseAudio stream failed",
        )?;
        self.cork(&lock, true, "Corking PulseAudio stream after drain failed")
    }
}

type Request = (fn(&DaemonStream) -> ErrorOr<()>, PlaybackStreamRequestCompletion);

// The control thread ends along with the stream, once it is done with the requests that came before.
struct PulseAudioOutputStream {
    sample_specification: SampleSpecification,
    requests: Sender<Request>,
    // Only used on the thread that opened the stream.
    on_lost: Arc<Mutex<Option<LossCallback>>>,
}

impl PulseAudioOutputStream {
    fn send(&self, request: Request) {
        self.requests
            .send(request)
            .unwrap_or_else(|_| unreachable!("the control thread outlives the stream"));
    }
}

impl OutputStream for PulseAudioOutputStream {
    fn sample_specification(&self) -> SampleSpecification {
        self.sample_specification
    }

    fn resume(&self, completion: PlaybackStreamRequestCompletion) {
        self.send((DaemonStream::resume, completion));
    }

    fn drain_and_suspend(&self, completion: PlaybackStreamRequestCompletion) {
        self.send((DaemonStream::drain_and_suspend, completion));
    }

    fn set_on_lost(&self, on_lost: Option<LossCallback>) {
        let replaced_callback = std::mem::replace(&mut *self.on_lost.lock().unwrap(), on_lost);
        drop(replaced_callback);
    }
}

impl Drop for PulseAudioOutputStream {
    fn drop(&mut self) {
        self.set_on_lost(None);
    }
}

pub(super) fn open(
    event_loop: EventLoopHandle,
    target_latency_ms: u32,
    callback: RenderCallback,
    completion: OutputStreamCreationCompletion,
) {
    let on_lost: Arc<Mutex<Option<LossCallback>>> = Arc::default();
    let on_connection_lost: LossCallback = Box::new({
        let event_loop = event_loop.clone();
        let on_lost = on_lost.clone();
        move || {
            event_loop.deferred_invoke(move || {
                let on_lost = on_lost.lock().unwrap().take();
                if let Some(on_lost) = on_lost {
                    on_lost();
                }
            });
        }
    });
    let control_thread = move || {
        let stream = match DaemonStream::open(target_latency_ms, callback, on_connection_lost) {
            Ok(stream) => stream,
            Err(error) => {
                event_loop.deferred_invoke(move || completion(Err(error)));
                return;
            }
        };
        let (sender, requests) = mpsc::channel::<Request>();
        {
            // With the main loop locked, a loss of the stream can only be reported after the stream is handed over.
            let lock = stream.stream.context().lock();
            if stream.stream.is_good(&lock) {
                let output_stream = PulseAudioOutputStream {
                    sample_specification: stream.stream.context().device_sample_specification(),
                    requests: sender,
                    on_lost,
                };
                event_loop.deferred_invoke(move || completion(Ok(Arc::new(output_stream))));
            } else {
                let error = Error::from_string_literal("PulseAudio stream was lost while it was being created");
                event_loop.deferred_invoke(move || completion(Err(error)));
                return;
            }
        }
        for (operation, completion) in requests {
            completion(operation(&stream));
        }
    };
    std::thread::Builder::new()
        .name("Audio Control".into())
        .spawn(control_thread)
        .expect("the audio control thread starts");
}
