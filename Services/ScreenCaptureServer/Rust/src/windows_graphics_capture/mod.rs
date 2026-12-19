/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Capturing the windows and monitors that the user chose in the browser's picker with Windows.Graphics.Capture.

#[cfg(windows)]
mod capture_backend;
#[path = "../../../../../Libraries/LibScreenCapture/ChosenSourcePayload.rs"]
pub mod chosen_source_payload;
#[cfg(windows)]
mod conversion;
#[cfg(windows)]
mod device;
mod pacing;
pub mod pixels;
#[cfg(windows)]
mod source;
mod source_watch;
#[cfg(windows)]
mod stream;

#[cfg(windows)]
pub use capture_backend::WindowsGraphicsCaptureBackend;
