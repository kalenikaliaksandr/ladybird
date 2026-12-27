/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The clock of mach_absolute_time(), by which the media frameworks say when something is captured or played.

use ak::time::{Duration, MonotonicTime};

#[repr(C)]
#[derive(Default)]
struct MachTimebaseInfo {
    numerator: u32,
    denominator: u32,
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
}

fn host_ticks_to_nanoseconds(ticks: u64, numerator: u32, denominator: u32) -> i64 {
    let nanoseconds = u128::from(ticks)
        .saturating_mul(u128::from(numerator))
        .checked_div(u128::from(denominator))
        .unwrap_or(0);
    i64::try_from(nanoseconds).unwrap_or(i64::MAX)
}

// The two clocks differ by the time that the machine slept, but not across the short distance of the host time from now.
pub fn monotonic_time_of_host_time(host_time: u64) -> MonotonicTime {
    let mut timebase = MachTimebaseInfo::default();
    // SAFETY: The function writes the timebase of the clock to the struct that it is given.
    assert!(unsafe { mach_timebase_info(&raw mut timebase) } == 0);
    let duration_of = |ticks| {
        Duration::from_nanoseconds(host_ticks_to_nanoseconds(
            ticks,
            timebase.numerator,
            timebase.denominator,
        ))
    };
    let now = MonotonicTime::now();
    // SAFETY: The function has no preconditions.
    let host_now = unsafe { mach_absolute_time() };
    now + duration_of(host_time.saturating_sub(host_now)) - duration_of(host_now.saturating_sub(host_time))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_ticks_are_converted_by_the_timebase() {
        // Apple silicon counts 24 million ticks a second, and Intel counts nanoseconds.
        assert_eq!(host_ticks_to_nanoseconds(24, 125, 3), 1000);
        assert_eq!(host_ticks_to_nanoseconds(1000, 1, 1), 1000);
        assert_eq!(host_ticks_to_nanoseconds(1000, 1, 0), 0);
        assert_eq!(host_ticks_to_nanoseconds(u64::MAX, 125, 3), i64::MAX);
    }
}
