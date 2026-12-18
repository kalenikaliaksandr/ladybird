/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a stream makes of what ScreenCaptureKit tells it, apart from the calls that it makes of ScreenCaptureKit, so
//! that tests can drive it.
//!
//! Every frame comes with a status: a complete frame has pixels, an idle one says nothing changed, a blank or suspended
//! one says the source shows nothing for now, which mutes the stream until the next complete frame, and a stopped one
//! ends it. The size of the source follows from a frame's attachments, and once it changes, the stream asks for frames
//! of the size that scales the whole source to its configured maximum. Whatever the stream tells the sink, it tells
//! under its lock, so that nothing reaches the sink once the stream is stopped or ended.

use crate::backend::{SourceEnd, StreamConfiguration, StreamSink};
use crate::frame_rate::{frame_interval, frame_rate};
use crate::scaling::scaled_frame_size;
use ak::time::{Duration, MonotonicTime};
use libmedia_rust::gfx::Size;
use libmedia_rust::video_frame::VideoFrame;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The largest size that a source may have in either dimension, which no display or window reaches.
const MAX_SOURCE_DIMENSION: f64 = 65536.0;

// The codes of SCStreamErrorCode in <ScreenCaptureKit/SCError.h>.
pub const USER_DECLINED: isize = -3801;
pub const MISSING_ENTITLEMENTS: isize = -3803;
pub const NO_WINDOW_LIST: isize = -3813;
pub const NO_DISPLAY_LIST: isize = -3814;
pub const NO_CAPTURE_SOURCE: isize = -3815;
pub const USER_STOPPED: isize = -3817;
pub const SYSTEM_STOPPED_STREAM: isize = -3821;
pub const NOT_SUPPORTED: isize = -3823;

/// The status that ScreenCaptureKit attaches to a frame, as SCFrameStatus of <ScreenCaptureKit/SCStream.h> numbers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameStatus {
    Complete,
    Idle,
    Blank,
    Suspended,
    /// The first frame of a stream, which has pixels.
    Started,
    Stopped,
}

impl FrameStatus {
    pub fn from_raw(raw: isize) -> Option<Self> {
        Some(match raw {
            0 => Self::Complete,
            1 => Self::Idle,
            2 => Self::Blank,
            3 => Self::Suspended,
            4 => Self::Started,
            5 => Self::Stopped,
            _ => return None,
        })
    }
}

/// How a stream ends that ScreenCaptureKit stopped with an error, or failed to start.
pub fn source_end_for_error(is_screen_capture_kit_error: bool, code: isize) -> SourceEnd {
    if !is_screen_capture_kit_error {
        return SourceEnd::Failed;
    }
    match code {
        USER_STOPPED | SYSTEM_STOPPED_STREAM => SourceEnd::StoppedBySystem,
        NO_CAPTURE_SOURCE | NO_WINDOW_LIST | NO_DISPLAY_LIST => SourceEnd::Gone,
        _ => SourceEnd::Failed,
    }
}

/// The pixels of a size in points, at least one each way. None where the size or the scale make no sense.
pub fn size_in_pixels(width: f64, height: f64, pixels_per_point: f64) -> Option<Size<u32>> {
    let to_pixels = |points: f64| {
        let pixels = (points * pixels_per_point).round();
        (0.0..=MAX_SOURCE_DIMENSION)
            .contains(&pixels)
            .then(|| (pixels as u32).max(1))
    };
    Some(Size::new(to_pixels(width)?, to_pixels(height)?))
}

/// The size of the source of a frame in pixels, from the rectangle of the surface that the source takes, in points,
/// how much the source was scaled to fit it, and the pixels of a point.
pub fn source_size_of_frame(
    content_width: f64,
    content_height: f64,
    content_scale: f64,
    scale_factor: f64,
) -> Option<Size<u32>> {
    if !(content_scale.is_finite() && content_scale > 0.0) {
        return None;
    }
    size_in_pixels(content_width, content_height, scale_factor / content_scale)
}

/// What ScreenCaptureKit is asked to make the frames of a stream as.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputConfiguration {
    pub size: Size<u32>,
    pub frame_rate: f64,
    pub shows_cursor: bool,
}

impl OutputConfiguration {
    pub fn new(source_size: Size<u32>, configuration: &StreamConfiguration) -> Self {
        Self {
            size: scaled_frame_size(source_size, configuration),
            frame_rate: frame_rate(configuration),
            shows_cursor: configuration.show_cursor,
        }
    }
}

/// What the driver asks of ScreenCaptureKit, which tests fake.
pub trait StreamPlatform: Send + Sync + 'static {
    /// The stream is to make its frames as the output says from now on. Called in the order of the requests.
    fn request_output(&self, output: OutputConfiguration);
}

/// When a frame was captured, relative to the start of its stream, and for how long it stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameTiming {
    pub timestamp: Duration,
    pub duration: Duration,
}

struct StreamState {
    configuration: StreamConfiguration,
    source_size: Size<u32>,
    requested_output: OutputConfiguration,
    muted: bool,
    // Stopped by the service, or ended by the system.
    is_over: bool,
}

pub struct StreamDriver<Platform> {
    sink: Arc<dyn StreamSink>,
    platform: Platform,
    started_at: MonotonicTime,
    state: Mutex<StreamState>,
}

impl<Platform: StreamPlatform> StreamDriver<Platform> {
    /// A stream of a source of the size, which ScreenCaptureKit is to start making frames of as `requested_output()`
    /// says.
    pub fn new(
        configuration: &StreamConfiguration,
        source_size: Size<u32>,
        sink: Arc<dyn StreamSink>,
        platform: Platform,
        started_at: MonotonicTime,
    ) -> Self {
        Self {
            sink,
            platform,
            started_at,
            state: Mutex::new(StreamState {
                configuration: configuration.clone(),
                source_size,
                requested_output: OutputConfiguration::new(source_size, configuration),
                muted: false,
                is_over: false,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, StreamState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn platform(&self) -> &Platform {
        &self.platform
    }

    pub fn requested_output(&self) -> OutputConfiguration {
        self.lock().requested_output
    }

    fn request_output_if_changed(&self, state: &mut StreamState) {
        let output = OutputConfiguration::new(state.source_size, &state.configuration);
        if output != state.requested_output {
            state.requested_output = output;
            self.platform.request_output(output);
        }
    }

    fn set_muted(&self, state: &mut StreamState, muted: bool) {
        if state.muted != muted {
            state.muted = muted;
            self.sink.muted_changed(muted);
        }
    }

    /// A frame arrived with the status, along with the size of its source where its attachments say it. The frame
    /// that `make_frame` makes of its pixels goes to the sink, and nothing is made of a frame without pixels.
    pub fn frame_arrived(
        &self,
        status: FrameStatus,
        source_size: Option<Size<u32>>,
        captured_at: MonotonicTime,
        make_frame: impl FnOnce(FrameTiming) -> Option<Arc<VideoFrame>>,
    ) {
        let mut state = self.lock();
        if state.is_over {
            return;
        }
        if let Some(source_size) = source_size
            && source_size != state.source_size
        {
            state.source_size = source_size;
            self.request_output_if_changed(&mut state);
        }
        match status {
            FrameStatus::Complete | FrameStatus::Started => {
                let timing = FrameTiming {
                    timestamp: captured_at - self.started_at,
                    duration: frame_interval(&state.configuration),
                };
                let Some(frame) = make_frame(timing) else {
                    return;
                };
                self.set_muted(&mut state, false);
                self.sink.frame_captured(frame, captured_at);
            }
            FrameStatus::Idle => {}
            FrameStatus::Blank | FrameStatus::Suspended => self.set_muted(&mut state, true),
            FrameStatus::Stopped => {
                state.is_over = true;
                self.sink.ended(SourceEnd::StoppedBySystem);
            }
        }
    }

    /// Every window of the source was closed or hidden, or one is shown again, as only macOS 15.2 and later say.
    pub fn activity_changed(&self, is_active: bool) {
        let mut state = self.lock();
        if !state.is_over {
            self.set_muted(&mut state, !is_active);
        }
    }

    pub fn source_ended(&self, end: SourceEnd) {
        let mut state = self.lock();
        if !state.is_over {
            state.is_over = true;
            self.sink.ended(end);
        }
    }

    pub fn reconfigure(&self, configuration: &StreamConfiguration) {
        let mut state = self.lock();
        if !state.is_over {
            state.configuration = configuration.clone();
            self.request_output_if_changed(&mut state);
        }
    }

    /// Nothing reaches the sink after this returns.
    pub fn stop(&self) {
        self.lock().is_over = true;
    }
}
