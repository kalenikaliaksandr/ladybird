/*
 * Copyright (c) 2022-2025, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::channel_map::channel_map_to_pulse_audio;
use super::context::{Context, MainLoopLock};
use super::library::*;
use ak::error::{Error, ErrorOr};
use libaudio_rust::sample_specification::SampleSpecification;
use std::ffi::{CStr, c_int, c_void};
use std::ptr::{NonNull, null_mut};
use std::sync::Arc;

// A stream of the daemon, whose callbacks are removed before it goes. It must not be dropped on the main loop thread.
pub(super) struct Stream {
    stream: NonNull<pa_stream>,
    context: Arc<Context>,
}

// SAFETY: The stream is only used while the main loop is locked.
unsafe impl Send for Stream {}

unsafe extern "C" fn on_stream_state_changed(_: *mut pa_stream, user_data: *mut c_void) {
    // SAFETY: The stream keeps the context until its callbacks are removed.
    unsafe { &*user_data.cast::<Context>() }.signal();
}

unsafe extern "C" fn on_stream_success(_: *mut pa_stream, _: c_int, user_data: *mut c_void) {
    // SAFETY: The stream keeps the context until the operation is over.
    unsafe { &*user_data.cast::<Context>() }.signal();
}

// SAFETY: The stream must be alive, and the main loop locked.
pub(super) unsafe fn stream_is_good(stream: *const pa_stream) -> bool {
    // SAFETY: The caller says so.
    let state = unsafe { pa_stream_get_state(stream) };
    state == PA_STREAM_CREATING || state == PA_STREAM_READY
}

impl Stream {
    pub(super) fn create(
        context: Arc<Context>,
        name: &CStr,
        sample_specification: SampleSpecification,
    ) -> ErrorOr<Stream> {
        let specification = pa_sample_spec {
            format: PA_SAMPLE_FLOAT32LE,
            rate: sample_specification.sample_rate(),
            channels: sample_specification.channel_count(),
        };
        let channel_map = channel_map_to_pulse_audio(sample_specification.channel_map());

        // Check the sample specification and channel map here. These are also checked by pa_stream_new(),
        // but we can return a more accurate error if we check beforehand.
        // SAFETY: The functions only read what they are lent.
        if unsafe { pa_sample_spec_valid(&raw const specification) } == 0 {
            return Err(Error::from_string_literal("PulseAudio sample specification is invalid"));
        }
        // SAFETY: As above.
        if unsafe { pa_channel_map_valid(&raw const channel_map) } == 0 {
            ak::warnln!(
                "Channel map is incompatible with PulseAudio: {}",
                sample_specification.channel_map()
            );
            return Err(Error::from_string_literal(
                "Channel map is incompatible with PulseAudio",
            ));
        }

        let lock = context.lock();
        // SAFETY: The main loop is locked, and the function only reads what it is lent.
        let stream = unsafe {
            pa_stream_new(
                context.context(),
                name.as_ptr(),
                &raw const specification,
                &raw const channel_map,
            )
        };
        let Some(stream) = NonNull::new(stream) else {
            ak::warnln!(
                "Instantiating PulseAudio stream failed with error: {}",
                context.describe_last_error()
            );
            return Err(Error::from_string_literal("Failed to create PulseAudio stream"));
        };
        // Allows waiting for the stream to become ready or fail.
        // SAFETY: The main loop is locked, and the callback is removed before the stream lets go of the context.
        unsafe {
            pa_stream_set_state_callback(
                stream.as_ptr(),
                Some(on_stream_state_changed),
                Arc::as_ptr(&context).cast_mut().cast(),
            );
        }
        drop(lock);
        Ok(Stream { stream, context })
    }

    pub(super) fn as_ptr(&self) -> *mut pa_stream {
        self.stream.as_ptr()
    }

    pub(super) fn context(&self) -> &Arc<Context> {
        &self.context
    }

    pub(super) fn is_good(&self, _: &MainLoopLock<'_>) -> bool {
        // SAFETY: The stream lives as long as this, and the main loop is locked.
        unsafe { stream_is_good(self.as_ptr()) }
    }

    // The status is that of the call that started to connect the stream.
    pub(super) fn wait_until_connected(&self, lock: &MainLoopLock<'_>, status: c_int) -> ErrorOr<()> {
        if status == 0 {
            // SAFETY: The stream lives as long as this, and the main loop is locked.
            while unsafe { pa_stream_get_state(self.as_ptr()) } == PA_STREAM_CREATING {
                lock.wait();
            }
            if self.is_good(lock) {
                return Ok(());
            }
        }
        ak::warnln!(
            "PulseAudio stream connection failed with error: {}",
            self.context.describe_last_error()
        );
        Err(Error::from_string_literal("Failed to connect the PulseAudio stream"))
    }

    pub(super) fn wait_for_operation(
        &self,
        lock: &MainLoopLock<'_>,
        start: impl FnOnce(*mut pa_stream, pa_stream_success_cb_t, *mut c_void) -> *mut pa_operation,
        failure: &'static str,
    ) -> ErrorOr<()> {
        let operation = start(
            self.as_ptr(),
            on_stream_success,
            Arc::as_ptr(&self.context).cast_mut().cast(),
        );
        self.context.wait_for_operation(lock, operation, failure)?;
        if !self.is_good(lock) {
            return Err(Error::from_string_literal(failure));
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _lock = self.context.lock();
        // SAFETY: The main loop is locked, and nothing uses the stream after this.
        unsafe {
            pa_stream_set_write_callback(self.as_ptr(), None, null_mut());
            pa_stream_set_read_callback(self.as_ptr(), None, null_mut());
            pa_stream_set_started_callback(self.as_ptr(), None, null_mut());
            pa_stream_set_state_callback(self.as_ptr(), None, null_mut());
            pa_stream_disconnect(self.as_ptr());
            pa_stream_unref(self.as_ptr());
        }
    }
}
