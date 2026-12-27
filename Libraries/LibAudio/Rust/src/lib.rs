/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#![cfg_attr(not(test), deny(clippy::arithmetic_side_effects))]

pub mod audibility;
pub mod audio_devices;
mod audio_frame_ring;
mod audio_thread;
mod capture_pump;
pub mod channel_map;
pub mod client_audio_devices;
pub mod client_connection;
mod control_loop;
#[cfg(any(target_os = "macos", test))]
pub mod core_audio_channel_layout;
#[cfg(target_os = "macos")]
pub mod core_audio_types;
pub mod ipc_types;
pub mod limits;
pub mod null_playback_stream;
pub mod output_session;
pub mod playback_group_id;
pub mod playback_stream;
pub mod record_stream;
pub mod record_stream_failure;
pub mod remote_playback_stream;
pub mod sample_specification;
pub mod shared_audio_frame_ring;
#[cfg(test)]
mod shared_audio_frame_ring_tests;
pub mod spsc_audio_frame_ring;
#[cfg(all(any(test, feature = "test-support"), cpp_audio_test_support, unix))]
#[allow(clippy::arithmetic_side_effects)]
pub mod test_support;
