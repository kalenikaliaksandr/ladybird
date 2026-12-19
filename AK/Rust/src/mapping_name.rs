/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Names of the anonymous mappings of the process, which /proc/<pid>/smaps shows as [anon:<name>], so that a memory
//! measurement can tell them apart.

use core::ffi::CStr;

/// Names the anonymous mappings in `size` bytes from `address`. A kernel that cannot name mappings refuses, which
/// changes nothing. A mapping made over the range later has no name, so name it again after such a change.
pub fn name_anonymous_mapping(address: *const u8, size: usize, name: &CStr) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: The kernel only changes the names of the mappings in the range, and copies the name.
    unsafe {
        libc::prctl(
            libc::PR_SET_VMA,
            libc::PR_SET_VMA_ANON_NAME as libc::c_ulong,
            address.addr() as libc::c_ulong,
            size as libc::c_ulong,
            name.as_ptr(),
        );
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = (address, size, name);
}
