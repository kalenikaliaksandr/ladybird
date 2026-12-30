/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::ffi::c_void;

use ak::time::Duration;
use libjs_rust::api::native_steps::OnceSteps as OnceAlgorithm;
use libjs_rust::api::{Trace, Vm};

use crate::bindings::cpp_cell::CppCell;
use crate::bindings::promise::{run_restartable_timer, run_single_shot_timer, timer_steps};

unsafe extern "C" {
    fn web_platform_timer_create_single_shot(
        milliseconds: u64,
        cell: *mut c_void,
        steps: unsafe extern "C" fn(*mut c_void),
    ) -> *mut c_void;
    fn web_platform_timer_stop(timer: *mut c_void);
    fn web_platform_timer_create_restartable(
        cell: *mut c_void,
        steps: unsafe extern "C" fn(*mut c_void, usize),
        data: usize,
        repeating: bool,
    ) -> *mut c_void;
    fn web_platform_timer_restart(timer: *mut c_void, nanoseconds: i64);
}

#[derive(Clone, Trace)]
pub(crate) struct CppTimer(CppCell);

impl CppTimer {
    pub(crate) fn create_single_shot(vm: &Vm, milliseconds: u64, steps: impl OnceAlgorithm) -> Self {
        let cell = timer_steps(vm, steps);
        // SAFETY: The cell is live, and LibWeb returns a live timer.
        Self(unsafe {
            CppCell::from_raw(web_platform_timer_create_single_shot(
                milliseconds,
                cell,
                run_single_shot_timer,
            ))
        })
    }

    pub(crate) fn create_restartable(steps: impl OnceAlgorithm) -> Self {
        Self::create_not_started(steps, false)
    }

    pub(crate) fn create_repeating(steps: impl OnceAlgorithm) -> Self {
        Self::create_not_started(steps, true)
    }

    fn create_not_started(steps: impl OnceAlgorithm, repeating: bool) -> Self {
        let cell = timer_steps(Vm::of_this_thread(), steps);
        // SAFETY: The cell is live, and LibWeb returns a live timer.
        Self(unsafe {
            CppCell::from_raw(web_platform_timer_create_restartable(
                cell,
                run_restartable_timer,
                0,
                repeating,
            ))
        })
    }

    pub(crate) fn restart(&self, delay: Duration) {
        // SAFETY: The timer is live.
        unsafe { web_platform_timer_restart(self.0.as_ptr(), delay.to_nanoseconds()) };
    }

    /// Stops the timer, which runs its steps again if it is restarted.
    pub(crate) fn stop(&self) {
        // SAFETY: The timer is live.
        unsafe { web_platform_timer_stop(self.0.as_ptr()) };
    }
}
