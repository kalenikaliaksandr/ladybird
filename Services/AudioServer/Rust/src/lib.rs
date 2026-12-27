/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The AudioServer plays and records audio for the processes that render the pages of a tab, which reach the audio devices
// only through it.

#![cfg_attr(not(test), deny(clippy::arithmetic_side_effects))]

#[cfg(feature = "allocator")]
extern crate ladybird_allocator;

#[path = "../../../../Libraries/RustDemangle.rs"]
mod rust_demangle;

#[path = "../../../../Libraries/RustPanic.rs"]
mod rust_panic;

pub mod backend;
mod capture_activity;
mod capture_devices;
mod control_connection;
#[cfg(target_os = "macos")]
mod core_audio;
mod entry;
mod ipc_types;
mod null_backend;
pub mod playback_stream_mixer;
#[cfg(feature = "pulseaudio")]
mod pulse_audio;
#[cfg(all(test, unix))]
mod remote_playback_stream_tests;
mod server_connection;
mod tabs;
#[cfg(any(test, feature = "test-support"))]
#[allow(clippy::arithmetic_side_effects)]
pub mod test_support;
#[cfg(windows)]
mod wasapi;
