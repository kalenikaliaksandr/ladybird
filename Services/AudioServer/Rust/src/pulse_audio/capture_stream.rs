/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::SOURCE_ID_PREFIX;
use super::context::Context;
use super::library::*;
use super::stream::Stream;
use crate::backend::{CaptureCallback, CaptureRequest, CaptureStream, CaptureStreamCreationCompletion};
use ak::error::ErrorOr;
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::sample_specification::SampleSpecification;
use libcore_rust::event_loop_handle::EventLoopHandle;
use std::ffi::{CString, c_void};
use std::ptr::null;
use std::sync::Mutex;

const FRAGMENTS_PER_SECOND: u32 = 50;

// What the callback of the stream uses, on the main loop thread.
struct CaptureState {
    sample_specification: SampleSpecification,
    callback: Mutex<CaptureCallback>,
}

impl CaptureState {
    fn duration_of(&self, byte_count: usize) -> Duration {
        let bytes_per_second = self
            .sample_specification
            .sample_rate()
            .wrapping_mul(u32::from(self.sample_specification.channel_count()))
            .wrapping_mul(size_of::<f32>() as u32);
        Duration::from_time_units(byte_count as i64, 1, bytes_per_second)
    }

    // SAFETY: The stream must be alive, and the main loop locked.
    unsafe fn deliver_available_audio(&self, stream: *mut pa_stream) {
        let mut callback = self.callback.lock().unwrap();
        let now = MonotonicTime::now();

        // A record stream's latency is how long ago the oldest audio still to be read was captured, which covers the
        // source's and the transport's latency, such as a Bluetooth headset's, as well as what is waiting to be read.
        // Until the server has reported its timing, only what is waiting is known.
        let mut latency_before_readable_audio = Duration::zero();
        let mut latency_in_microseconds = 0;
        let mut is_negative = 0;
        // SAFETY: The caller says so.
        let (readable_size, status) = unsafe {
            (
                pa_stream_readable_size(stream),
                pa_stream_get_latency(stream, &raw mut latency_in_microseconds, &raw mut is_negative),
            )
        };
        if readable_size != usize::MAX && status == 0 && is_negative == 0 {
            let latency = Duration::from_microseconds(latency_in_microseconds as i64);
            latency_before_readable_audio = (latency - self.duration_of(readable_size)).max(Duration::zero());
        }

        loop {
            // SAFETY: The caller says so.
            let readable_size = unsafe { pa_stream_readable_size(stream) };
            if readable_size == 0 || readable_size == usize::MAX {
                break;
            }
            // What is still to be read was captured just before now, the last of it most recently.
            let captured_at = now - latency_before_readable_audio - self.duration_of(readable_size);

            let mut data: *const c_void = null();
            let mut byte_count = 0;
            // SAFETY: The caller says so.
            let status = unsafe { pa_stream_peek(stream, &raw mut data, &raw mut byte_count) };
            // The buffer can be empty despite what the readable size says; there is no fragment to drop in this case.
            if status != 0 || byte_count == 0 {
                break;
            }
            // A null data pointer with a nonzero length indicates a hole in the stream (e.g. caused by an overrun);
            // dropping the fragment skips past the missing data.
            if !data.is_null() {
                let sample_count = byte_count.checked_div(size_of::<f32>()).unwrap();
                // SAFETY: libpulse lends the fragment, which is aligned for its samples, until it is dropped.
                callback(
                    unsafe { ak::slice_from_raw_parts(data.cast(), sample_count) },
                    captured_at,
                );
            }
            // SAFETY: The caller says so.
            unsafe { pa_stream_drop(stream) };
        }
    }
}

unsafe extern "C" fn on_data_available(stream: *mut pa_stream, _: usize, user_data: *mut c_void) {
    // SAFETY: The callback is removed before the state is destroyed, and runs with the main loop locked.
    unsafe { (*user_data.cast::<CaptureState>()).deliver_available_audio(stream) };
}

struct PulseAudioCaptureStream {
    // Goes first, along with the callback that uses the state.
    _stream: Stream,
    state: Box<CaptureState>,
}

impl CaptureStream for PulseAudioCaptureStream {
    fn sample_specification(&self) -> SampleSpecification {
        self.state.sample_specification
    }
}

fn connect(request: &CaptureRequest, callback: CaptureCallback) -> ErrorOr<PulseAudioCaptureStream> {
    let sample_specification = request.sample_specification;
    // Unrecognized or empty ids fall through to the server's default source.
    let device_name = request
        .device_id
        .strip_prefix(SOURCE_ID_PREFIX)
        .and_then(|name| CString::new(name).ok());

    let context = Context::shared()?;
    let state = Box::new(CaptureState {
        sample_specification,
        callback: Mutex::new(callback),
    });
    let stream = Stream::create(context.clone(), c"Audio Record Stream", sample_specification)?;
    let buffer_attributes = pa_buffer_attr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: u32::MAX,
        minreq: u32::MAX,
        fragsize: sample_specification
            .sample_rate()
            .checked_div(FRAGMENTS_PER_SECOND)
            .unwrap()
            .wrapping_mul(u32::from(sample_specification.channel_count()))
            .wrapping_mul(size_of::<f32>() as u32),
    };

    let lock = context.lock();
    // SAFETY: The main loop is locked, and the callback is removed before the state is destroyed.
    let status = unsafe {
        pa_stream_set_read_callback(
            stream.as_ptr(),
            Some(on_data_available),
            (&raw const *state).cast_mut().cast(),
        );
        pa_stream_connect_record(
            stream.as_ptr(),
            device_name.as_ref().map_or(null(), |name| name.as_ptr()),
            &raw const buffer_attributes,
            PA_STREAM_AUTO_TIMING_UPDATE | PA_STREAM_INTERPOLATE_TIMING | PA_STREAM_ADJUST_LATENCY,
        )
    };
    stream.wait_until_connected(&lock, status)?;
    drop(lock);
    Ok(PulseAudioCaptureStream { _stream: stream, state })
}

pub(super) fn open(
    event_loop: EventLoopHandle,
    request: CaptureRequest,
    callback: CaptureCallback,
    completion: CaptureStreamCreationCompletion,
) {
    let connection_thread = move || {
        let stream = connect(&request, callback);
        event_loop.deferred_invoke(move || {
            completion(stream.map(|stream| -> Box<dyn CaptureStream> { Box::new(stream) }));
        });
    };
    std::thread::Builder::new()
        .name("Audio Capture".into())
        .spawn(connection_thread)
        .expect("the audio capture thread starts");
}
