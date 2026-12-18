/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The C ABI of the client, for the C++ of LibWeb, which makes a Media::VideoFrame of each frame that a stream lends.
//!
//! A frame crosses without its pixels being copied: C++ takes over the handle of the shared memory that holds them, or
//! retains the surface, and takes over the frame's loan, which it gives back once the last of its own frames that hold
//! the pixels lets go of them, on whichever thread that is.

#![allow(unsafe_code)]
#![allow(clippy::missing_safety_doc)]

use crate::frame::{FrameLoan, LentFrame};
use crate::stream::{CaptureStream, OpenFailure, StreamConfiguration, StreamEvents, SurfaceKind};
use ak::shared_memory_value::{DurationRepresentation, SharedMemoryCodec};
use core::ffi::c_void;
use libmedia_rust::color::color_metadata::FfiColorMetadata;
use libmedia_rust::video_frame::VideoFramePixels;
use libmedia_rust::video_surface::VideoSurface;
use std::rc::Rc;
use std::sync::Arc;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FfiSurfaceKind {
    Monitor,
    Window,
}

impl From<SurfaceKind> for FfiSurfaceKind {
    fn from(kind: SurfaceKind) -> Self {
        match kind {
            SurfaceKind::Monitor => Self::Monitor,
            SurfaceKind::Window => Self::Window,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FfiOpenFailure {
    SessionEnded,
    TooManyStreams,
    Failed,
    ServerGone,
}

impl From<OpenFailure> for FfiOpenFailure {
    fn from(failure: OpenFailure) -> Self {
        match failure {
            OpenFailure::SessionEnded => Self::SessionEnded,
            OpenFailure::TooManyStreams => Self::TooManyStreams,
            OpenFailure::Failed => Self::Failed,
            OpenFailure::ServerGone => Self::ServerGone,
        }
    }
}

// What the frames of a stream may be at most, as ScreenCapture::StreamConfiguration says.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfiStreamConfiguration {
    pub has_max_width: bool,
    pub max_width: u32,
    pub has_max_height: bool,
    pub max_height: u32,
    pub has_max_frame_rate: bool,
    pub max_frame_rate: f64,
    pub show_cursor: bool,
}

impl From<FfiStreamConfiguration> for StreamConfiguration {
    fn from(configuration: FfiStreamConfiguration) -> Self {
        Self {
            max_width: configuration.has_max_width.then_some(configuration.max_width),
            max_height: configuration.has_max_height.then_some(configuration.max_height),
            max_frame_rate: configuration.has_max_frame_rate.then_some(configuration.max_frame_rate),
            show_cursor: configuration.show_cursor,
        }
    }
}

// A frame that a stream lent, handed to C++ for one call.
#[repr(C)]
pub struct FfiLentFrame {
    pub timestamp: DurationRepresentation,
    pub duration: DurationRepresentation,
    pub width: i32,
    pub height: i32,
    pub bit_depth: u8,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub has_alpha_type: bool,
    // A Gfx::AlphaType.
    pub alpha_type: u8,
    pub color_metadata: FfiColorMetadata,
    pub captured_at_in_nanoseconds: i64,
    pub sender_id: u64,
    // The file descriptor of the shared memory that holds the pixels, or its HANDLE on Windows, which C++ takes over.
    // It is -1 when a surface holds the pixels.
    pub shared_memory: isize,
    pub shared_memory_size: u64,
    // The surface that holds the pixels, lent for the call, which C++ retains to keep: an IOSurfaceRef on macOS. Null
    // when shared memory holds them.
    pub surface: *mut c_void,
    // C++ takes the loan over, and gives it to screen_capture_frame_loan_release() once it holds the pixels no more.
    pub loan: *mut FrameLoan,
}

// What C++ hands a stream to tell it what happens, on the event loop of the thread that opened it. The stream lets go
// of the context with destroy() once it tells nothing more.
#[repr(C)]
pub struct FfiStreamEvents {
    pub context: *mut c_void,
    pub opened: unsafe extern "C" fn(context: *mut c_void, kind: FfiSurfaceKind),
    pub open_failed: unsafe extern "C" fn(context: *mut c_void, failure: FfiOpenFailure),
    // C++ takes over the shared memory and the loan of the frame, whatever it makes of the frame.
    pub frame_captured: unsafe extern "C" fn(context: *mut c_void, frame: *const FfiLentFrame),
    pub muted_changed: unsafe extern "C" fn(context: *mut c_void, muted: bool),
    pub ended: unsafe extern "C" fn(context: *mut c_void),
    pub destroy: unsafe extern "C" fn(context: *mut c_void),
}

struct CppStreamEvents(FfiStreamEvents);

impl Drop for CppStreamEvents {
    fn drop(&mut self) {
        // SAFETY: C++ handed over the context, which only this destroys.
        unsafe { (self.0.destroy)(self.0.context) };
    }
}

#[cfg(unix)]
fn into_raw_shared_memory(handle: libcore_rust::anonymous_buffer::SharedMemoryHandle) -> isize {
    use std::os::fd::IntoRawFd;
    handle.into_raw_fd() as isize
}

#[cfg(windows)]
fn into_raw_shared_memory(handle: libcore_rust::anonymous_buffer::SharedMemoryHandle) -> isize {
    use std::os::windows::io::IntoRawHandle;
    handle.into_raw_handle() as isize
}

impl StreamEvents for CppStreamEvents {
    fn opened(&self, kind: SurfaceKind) {
        // SAFETY: The context lives until the events are dropped.
        unsafe { (self.0.opened)(self.0.context, kind.into()) };
    }

    fn open_failed(&self, failure: OpenFailure) {
        // SAFETY: The context lives until the events are dropped.
        unsafe { (self.0.open_failed)(self.0.context, failure.into()) };
    }

    fn frame_captured(&self, frame: LentFrame) {
        let LentFrame {
            metadata,
            pixels,
            captured_at,
            sender_id,
            loan,
        } = frame;
        // NB: The surface is lent for the call, which C++ retains before it returns.
        let (shared_memory, shared_memory_size, surface, _surface_lent_for_the_call) = match pixels {
            VideoFramePixels::SharedMemory(buffer) => {
                let Some((size, handle)) = buffer.shared_memory else {
                    return;
                };
                (
                    into_raw_shared_memory(handle),
                    size,
                    std::ptr::null_mut(),
                    None::<Arc<VideoSurface>>,
                )
            }
            #[cfg(target_os = "macos")]
            VideoFramePixels::Surface(surface) => {
                let io_surface = surface.io_surface().core_foundation_pointer();
                (-1, 0, io_surface, Some(surface))
            }
            #[cfg(not(target_os = "macos"))]
            VideoFramePixels::Surface(_) => {
                ak::dbgln!("ScreenCapture: Giving back a frame in a surface, which C++ cannot hold here yet");
                return;
            }
        };
        let ffi_frame = FfiLentFrame {
            timestamp: metadata.timestamp.to_shared_memory_representation(),
            duration: metadata.duration.to_shared_memory_representation(),
            width: metadata.size.width(),
            height: metadata.size.height(),
            bit_depth: metadata.bit_depth,
            subsampling_x: metadata.subsampling.x(),
            subsampling_y: metadata.subsampling.y(),
            has_alpha_type: metadata.alpha_type.is_some(),
            alpha_type: metadata.alpha_type.map_or(0, |alpha_type| alpha_type as u8),
            color_metadata: FfiColorMetadata::from_color_metadata(&metadata.color_metadata),
            captured_at_in_nanoseconds: captured_at.nanoseconds(),
            sender_id,
            shared_memory,
            shared_memory_size,
            surface,
            loan: Box::into_raw(Box::new(loan)),
        };
        // SAFETY: The context lives until the events are dropped, and the frame outlives the call.
        unsafe { (self.0.frame_captured)(self.0.context, &raw const ffi_frame) };
    }

    fn muted_changed(&self, muted: bool) {
        // SAFETY: The context lives until the events are dropped.
        unsafe { (self.0.muted_changed)(self.0.context, muted) };
    }

    fn ended(&self) {
        // SAFETY: The context lives until the events are dropped.
        unsafe { (self.0.ended)(self.0.context) };
    }
}

// One reference to a stream of the session, or null for a configuration that the server would not take, in which case
// the events are destroyed at once.
#[unsafe(no_mangle)]
pub extern "C" fn screen_capture_stream_open(
    session_id: u64,
    configuration: FfiStreamConfiguration,
    events: FfiStreamEvents,
) -> *const CaptureStream {
    let events = Rc::new(CppStreamEvents(events));
    match CaptureStream::open(session_id, &configuration.into(), events) {
        Ok(stream) => Rc::into_raw(stream),
        Err(_) => std::ptr::null(),
    }
}

// Whether the server would take the configuration, which the stream then asks it for.
#[unsafe(no_mangle)]
pub extern "C" fn screen_capture_stream_reconfigure(
    stream: &CaptureStream,
    configuration: FfiStreamConfiguration,
) -> bool {
    stream.reconfigure(&configuration.into()).is_ok()
}

#[unsafe(no_mangle)]
pub extern "C" fn screen_capture_stream_close(stream: &CaptureStream) {
    stream.close();
}

// The facade gives up its reference, which closes the stream unless another holds it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn screen_capture_stream_release(stream: *const CaptureStream) {
    // SAFETY: The facade hands over one strong reference that Rc::into_raw() made.
    drop(unsafe { Rc::from_raw(stream) });
}

// Gives the frame back, once, from any thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn screen_capture_frame_loan_release(loan: *mut FrameLoan) {
    // SAFETY: C++ hands back the loan that Box::into_raw() made, which it took over with its frame.
    drop(unsafe { Box::from_raw(loan) });
}

#[cfg(test)]
mod tests;
