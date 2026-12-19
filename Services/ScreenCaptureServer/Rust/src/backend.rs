/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The seam between the service and a platform's way of capturing the screen.
//!
//! A backend has the user select a source, or takes one that the user chose outside the server, in the browser's own
//! picker or through the desktop's portal, and captures that source as streams of frames. A selected source belongs to
//! this process: it may hold an object of the platform that cannot be sent anywhere, so the service and its peers only
//! ever name a source by the session that it was selected for.

use crate::ipc_types::{
    ScreenCapture_ChosenSource, ScreenCapture_SelectionOptions, ScreenCapture_SourceEnd,
    ScreenCapture_StreamConfiguration, ScreenCapture_SurfaceKind, ScreenCapture_SyntheticSelection,
};
use ak::time::MonotonicTime;
use libipc_rust::wire::File;
use libmedia_rust::video_frame::VideoFrame;
use std::any::Any;
use std::sync::Arc;

pub type ChosenSource = ScreenCapture_ChosenSource;
pub type SelectionOptions = ScreenCapture_SelectionOptions;
pub type SourceEnd = ScreenCapture_SourceEnd;
pub type StreamConfiguration = ScreenCapture_StreamConfiguration;
pub type SurfaceKind = ScreenCapture_SurfaceKind;
pub type SyntheticSelection = ScreenCapture_SyntheticSelection;

/// The most frames that a stream lends the renderer at once. The renderer holds at most two frames of a source (see
/// Web::MediaCapture::VideoPictureSource), and one more is on its way to the renderer while it releases an older one.
pub const MAX_LENT_FRAMES_PER_STREAM: usize = 3;

/// The frames that a stream needs storage for, so that it never waits for the renderer: those it can have lent, and the
/// one it is making. The service drops what a stream makes beyond what it may lend, rather than queue it.
pub const FRAME_STORAGE_PER_STREAM: usize = MAX_LENT_FRAMES_PER_STREAM + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionError {
    CancelledByUser,
    NotAvailable,
    Failed,
}

pub type SelectionResult = Result<Box<dyn SelectedSource>, SelectionError>;

/// Takes what the user selected. A backend calls it once, on any thread.
pub type SelectionCompletion = Box<dyn FnOnce(SelectionResult) + Send>;

pub trait Backend {
    /// Has the user select a source of a kind that the options offer, and calls the completion with it, unless the
    /// selection is cancelled first. A selection that completes as it is cancelled is ignored.
    fn select_source(
        &mut self,
        options: &SelectionOptions,
        completion: SelectionCompletion,
    ) -> Box<dyn PendingSelection>;

    /// Takes a source that the user chose outside this process, as select_source() takes the one that the user selects,
    /// and with the same completion, along with the file that the platform needs to capture it, if it needs one. A
    /// backend whose platform captures only what its own picker selected refuses it.
    fn use_chosen_source(
        &mut self,
        _: &ChosenSource,
        _platform_file: Option<File>,
        completion: SelectionCompletion,
    ) -> Box<dyn PendingSelection> {
        completion(Err(SelectionError::NotAvailable));
        Box::new(CompletedSelection)
    }

    /// What tests script the backend with, which only the synthetic backend has.
    fn test_hooks(&mut self) -> Option<&mut dyn TestHooks> {
        None
    }
}

/// A selection that the user may still be making. It is dropped once the selection completes, which must not cancel it.
pub trait PendingSelection {
    /// Stops asking the user. The completion is not called after this, or is ignored if it is.
    fn cancel(&mut self);
}

/// A selection that completed before the backend returned it.
pub struct CompletedSelection;

impl PendingSelection for CompletedSelection {
    fn cancel(&mut self) {}
}

#[derive(Debug)]
pub enum OpenStreamError {
    /// The source ended before the stream could open, which ends the session.
    SourceEnded(SourceEnd),
    Failed(String),
}

/// What the user selected, which streams capture. Dropping it once its streams are stopped lets go of the source.
pub trait SelectedSource: Any + Send {
    fn kind(&self) -> SurfaceKind;

    /// Names the source for the user, such as by the title of a window.
    fn label(&self) -> String;

    /// Starts making frames of the source, which the sink is told of, along with the source's muting and end, until the
    /// stream is stopped. A source that is muted as the stream opens says so through the sink.
    fn open_stream(
        &mut self,
        configuration: &StreamConfiguration,
        sink: Arc<dyn StreamSink>,
    ) -> Result<Box<dyn CaptureStream>, OpenStreamError>;
}

pub trait CaptureStream {
    /// The frames that the stream makes from here on have the new configuration.
    fn reconfigure(&mut self, configuration: &StreamConfiguration);

    /// The stream makes no frame after this, and leaves the storage of the frames that it made as it is. What it told
    /// the sink before may still be on its way, which the service ignores.
    fn stop(&mut self);
}

/// What a stream tells the service. Any thread may call these, and none of them waits for the service.
pub trait StreamSink: Send + Sync {
    /// A frame, captured at the given time. The storage of the frame is the stream's again once the frame is dropped.
    fn frame_captured(&self, frame: Arc<VideoFrame>, captured_at: MonotonicTime);

    /// The source shows nothing for now, such as a window that is minimized, or shows something again.
    fn muted_changed(&self, muted: bool);

    /// The source ended, and the stream makes no more frames.
    fn ended(&self, end: SourceEnd);
}

/// What tests script the synthetic backend with. The sources are those that the backend selected.
pub trait TestHooks {
    fn set_next_selection(&mut self, selection: SyntheticSelection);
    fn end_source(&mut self, source: &mut dyn SelectedSource, end: SourceEnd);
    fn set_source_muted(&mut self, source: &mut dyn SelectedSource, muted: bool);
    fn resize_source(&mut self, source: &mut dyn SelectedSource, width: u32, height: u32);
}

/// The backend of a platform that has no way to capture the screen, which every platform but macOS, Windows and Linux
/// is for now, and those too where their way to capture cannot be loaded.
pub struct UnavailableBackend;

impl Backend for UnavailableBackend {
    fn select_source(&mut self, _: &SelectionOptions, completion: SelectionCompletion) -> Box<dyn PendingSelection> {
        completion(Err(SelectionError::NotAvailable));
        Box::new(CompletedSelection)
    }
}

/// The backend that captures the platform's sources: what the user selects in the system's picker on macOS, what the
/// user chose in the browser's picker on Windows, and what the user chose through the desktop's portal on Linux. Called
/// on the main thread, before the sandbox applies.
pub fn create_platform_backend() -> Box<dyn Backend> {
    #[cfg(target_os = "macos")]
    match crate::screen_capture_kit::ScreenCaptureKitBackend::create() {
        Ok(backend) => return Box::new(backend),
        Err(error) => ak::warnln!("ScreenCaptureServer: Cannot capture with ScreenCaptureKit: {error}"),
    }
    #[cfg(windows)]
    match crate::windows_graphics_capture::WindowsGraphicsCaptureBackend::create() {
        Ok(backend) => return Box::new(backend),
        Err(error) => ak::warnln!("ScreenCaptureServer: Cannot capture with Windows.Graphics.Capture: {error}"),
    }
    #[cfg(target_os = "linux")]
    match crate::pipewire::PipeWireBackend::create() {
        Ok(backend) => return Box::new(backend),
        Err(error) => ak::warnln!("ScreenCaptureServer: Cannot capture with PipeWire: {error}"),
    }
    Box::new(UnavailableBackend)
}
