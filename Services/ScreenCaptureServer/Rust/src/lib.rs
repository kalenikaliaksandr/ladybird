/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The ScreenCaptureServer, which captures monitors and windows for one renderer. Hub has the user select each source,
//! and the renderer gets the frames of the sources that Hub grants it.

#![cfg_attr(not(test), deny(clippy::arithmetic_side_effects))]

#[cfg(feature = "allocator")]
extern crate ladybird_allocator;

#[path = "../../../../Libraries/RustDemangle.rs"]
mod rust_demangle;

#[path = "../../../../Libraries/RustPanic.rs"]
mod rust_panic;

pub mod backend;
#[path = "../../../../Libraries/LibScreenCapture/ChosenSourcePayload.rs"]
pub mod chosen_source_payload;
mod entry;
pub mod frame_pacing;
pub mod frame_rate;
pub mod frame_storage;
pub mod ipc_types;
#[cfg(any(target_os = "linux", test))]
pub mod pipewire;
pub mod pixels;
pub mod scaling;
#[cfg(target_os = "macos")]
mod screen_capture_kit;
pub mod service;
pub mod synthetic_backend;
#[cfg(any(windows, test))]
pub mod windows_graphics_capture;
