/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Sources that need no screen, which a headless browser and the tests capture: a monitor and a window of different
//! sizes, each filled with a colour of its own. Tests choose what each selection yields, and mute, resize and end the
//! sources that were selected. A source that the user chose elsewhere is the synthetic one of its kind, by the label
//! that it was chosen by.

use crate::backend::{
    Backend, CaptureStream, ChosenSource, CompletedSelection, FRAME_STORAGE_PER_STREAM, OpenStreamError,
    PendingSelection, SelectedSource, SelectionCompletion, SelectionError, SelectionOptions, SourceEnd,
    StreamConfiguration, StreamSink, SurfaceKind, SyntheticSelection, TestHooks,
};
use crate::frame_rate::frame_interval;
use crate::scaling::scaled_frame_size;
use ak::time::MonotonicTime;
use libcore_rust::anonymous_buffer::{AnonymousBuffer, WritableSharedMemoryMapping, duplicate_anonymous_buffer};
use libmedia_rust::color::coding_independent_code_points::{
    CodingIndependentCodePoints, ColorPrimaries, MatrixCoefficients, TransferCharacteristics, VideoFullRangeFlag,
};
use libmedia_rust::color::color_metadata::ColorMetadata;
use libmedia_rust::gfx::Size;
use libmedia_rust::subsampling::Subsampling;
use libmedia_rust::video_frame::{VideoFrame, VideoFramePixels};
use libmedia_rust::video_frame_metadata::{FramePlaneLayout, frame_plane_layout};
use libmedia_rust::video_frame_pool::VideoFrameStorage;
use std::any::Any;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;

pub const MONITOR_SIZE: Size<u32> = Size::new(1280, 720);
pub const WINDOW_SIZE: Size<u32> = Size::new(800, 600);
pub const MONITOR_LABEL: &str = "Synthetic monitor";
pub const WINDOW_LABEL: &str = "Synthetic window";

/// A colour as 8-bit luma and chroma by the matrix of ITU-R BT.601, in limited range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Yuv {
    pub y: u8,
    pub u: u8,
    pub v: u8,
}

/// sRGB (0, 120, 215).
pub const MONITOR_COLOR: Yuv = Yuv { y: 97, u: 187, v: 69 };
/// sRGB (215, 120, 0).
pub const WINDOW_COLOR: Yuv = Yuv { y: 132, u: 61, v: 178 };

/// How the frames of sRGB pixels are labelled, as Media::SRGB_AS_BT601_LIMITED_RANGE in LibMediaCodecs/I420Conversion.h.
fn frame_color_metadata() -> ColorMetadata {
    ColorMetadata {
        cicp: CodingIndependentCodePoints::new(
            ColorPrimaries::BT709,
            TransferCharacteristics::IEC61966,
            MatrixCoefficients::BT601,
            VideoFullRangeFlag::Studio,
        ),
        ..ColorMetadata::default()
    }
}

#[derive(Clone)]
enum FrameClock {
    // Each stream makes its frames on a thread of its own, at its frame rate.
    RealTime,
    // A SyntheticFrameTicker makes the frames.
    Manual(Arc<ManualFrames>),
}

#[derive(Default)]
struct ManualFrames {
    streams: Mutex<Vec<Weak<StreamShared>>>,
    pools: Mutex<Vec<Weak<Mutex<FramePool>>>>,
}

/// Makes the frames of the streams of a backend that with_manual_frames() made, in place of a clock.
pub struct SyntheticFrameTicker(Arc<ManualFrames>);

impl SyntheticFrameTicker {
    /// Makes a frame of each stream that is open, unless its source is muted or ended, and returns when the frames were
    /// captured.
    pub fn tick(&self) -> MonotonicTime {
        let captured_at = MonotonicTime::now();
        let streams: Vec<_> = {
            let mut streams = self.0.streams.lock().unwrap();
            streams.retain(|stream| stream.strong_count() > 0);
            streams.iter().filter_map(Weak::upgrade).collect()
        };
        for stream in streams {
            stream.produce_frame(captured_at);
        }
        captured_at
    }

    /// How many frames the streams made whose storage they have not got back, including streams that are stopped.
    pub fn frames_out(&self) -> usize {
        let mut pools = self.0.pools.lock().unwrap();
        pools.retain(|pool| pool.strong_count() > 0);
        pools
            .iter()
            .filter_map(Weak::upgrade)
            .map(|pool| pool.lock().unwrap().frames_out)
            .sum()
    }
}

pub struct SyntheticBackend {
    // Taken by the next selection, which otherwise yields the monitor if it is offered and the window if not.
    next_selection: Option<SyntheticSelection>,
    clock: FrameClock,
}

impl Default for SyntheticBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl SyntheticBackend {
    pub fn new() -> Self {
        Self {
            next_selection: None,
            clock: FrameClock::RealTime,
        }
    }

    pub fn with_manual_frames() -> (Self, SyntheticFrameTicker) {
        let frames = Arc::new(ManualFrames::default());
        let backend = Self {
            next_selection: None,
            clock: FrameClock::Manual(frames.clone()),
        };
        (backend, SyntheticFrameTicker(frames))
    }
}

struct SyntheticPendingSelection(Option<SelectionCompletion>);

impl PendingSelection for SyntheticPendingSelection {
    fn cancel(&mut self) {
        drop(self.0.take());
    }
}

impl Backend for SyntheticBackend {
    fn select_source(
        &mut self,
        options: &SelectionOptions,
        completion: SelectionCompletion,
    ) -> Box<dyn PendingSelection> {
        let default_selection = if options.offer_monitors {
            SyntheticSelection::Monitor
        } else {
            SyntheticSelection::Window
        };
        let (kind, is_offered) = match self.next_selection.take().unwrap_or(default_selection) {
            SyntheticSelection::Monitor => (SurfaceKind::Monitor, options.offer_monitors),
            SyntheticSelection::Window => (SurfaceKind::Window, options.offer_windows),
            SyntheticSelection::CancelledByUser => {
                completion(Err(SelectionError::CancelledByUser));
                return Box::new(CompletedSelection);
            }
            SyntheticSelection::Failure => {
                completion(Err(SelectionError::Failed));
                return Box::new(CompletedSelection);
            }
            SyntheticSelection::WindowWhoseStreamsFailToOpen => {
                completion(if options.offer_windows {
                    Ok(Box::new(WindowWhoseStreamsFailToOpen))
                } else {
                    Err(SelectionError::Failed)
                });
                return Box::new(CompletedSelection);
            }
            SyntheticSelection::StaysPending => return Box::new(SyntheticPendingSelection(Some(completion))),
        };
        if !is_offered {
            completion(Err(SelectionError::Failed));
            return Box::new(CompletedSelection);
        }
        let label = match kind {
            SurfaceKind::Monitor => MONITOR_LABEL,
            SurfaceKind::Window => WINDOW_LABEL,
        };
        completion(Ok(Box::new(SyntheticSource::new(
            kind,
            label.to_string(),
            self.clock.clone(),
        ))));
        Box::new(CompletedSelection)
    }

    // NB: The payload names a source of the platform, of which there is none here.
    fn use_chosen_source(
        &mut self,
        source: &ChosenSource,
        completion: SelectionCompletion,
    ) -> Box<dyn PendingSelection> {
        let label = String::from_utf8_lossy(source.label.as_bytes()).into_owned();
        completion(Ok(Box::new(SyntheticSource::new(
            source.kind,
            label,
            self.clock.clone(),
        ))));
        Box::new(CompletedSelection)
    }

    fn test_hooks(&mut self) -> Option<&mut dyn TestHooks> {
        Some(self)
    }
}

// A window whose streams fail to open has no streams for a hook to act on.
fn synthetic_source(source: &mut dyn SelectedSource) -> Option<&SyntheticSource> {
    let source: &dyn Any = source;
    source.downcast_ref::<SyntheticSource>()
}

impl TestHooks for SyntheticBackend {
    fn set_next_selection(&mut self, selection: SyntheticSelection) {
        self.next_selection = Some(selection);
    }

    fn end_source(&mut self, source: &mut dyn SelectedSource, end: SourceEnd) {
        if let Some(source) = synthetic_source(source) {
            source.shared.end(end);
        }
    }

    fn set_source_muted(&mut self, source: &mut dyn SelectedSource, muted: bool) {
        if let Some(source) = synthetic_source(source) {
            source.shared.set_muted(muted);
        }
    }

    fn resize_source(&mut self, source: &mut dyn SelectedSource, width: u32, height: u32) {
        if let Some(source) = synthetic_source(source) {
            source.shared.state.lock().unwrap().size = Size::new(width, height);
        }
    }
}

struct WindowWhoseStreamsFailToOpen;

impl SelectedSource for WindowWhoseStreamsFailToOpen {
    fn kind(&self) -> SurfaceKind {
        SurfaceKind::Window
    }

    fn label(&self) -> String {
        WINDOW_LABEL.to_string()
    }

    fn open_stream(
        &mut self,
        _: &StreamConfiguration,
        _: Arc<dyn StreamSink>,
    ) -> Result<Box<dyn CaptureStream>, OpenStreamError> {
        Err(OpenStreamError::Failed(
            "The synthetic window cannot be captured".to_string(),
        ))
    }
}

struct SourceState {
    size: Size<u32>,
    muted: bool,
    end: Option<SourceEnd>,
    streams: Vec<Weak<StreamShared>>,
}

struct SourceShared {
    color: Yuv,
    state: Mutex<SourceState>,
}

impl SourceShared {
    fn live_streams(state: &mut SourceState) -> Vec<Arc<StreamShared>> {
        state.streams.retain(|stream| stream.strong_count() > 0);
        state.streams.iter().filter_map(Weak::upgrade).collect()
    }

    fn end(&self, end: SourceEnd) {
        let streams = {
            let mut state = self.state.lock().unwrap();
            if state.end.is_some() {
                return;
            }
            state.end = Some(end);
            Self::live_streams(&mut state)
        };
        for stream in streams {
            stream.sink.ended(end);
        }
    }

    fn set_muted(&self, muted: bool) {
        let streams = {
            let mut state = self.state.lock().unwrap();
            if state.muted == muted {
                return;
            }
            state.muted = muted;
            Self::live_streams(&mut state)
        };
        for stream in streams {
            stream.sink.muted_changed(muted);
        }
    }
}

struct SyntheticSource {
    kind: SurfaceKind,
    label: String,
    shared: Arc<SourceShared>,
    clock: FrameClock,
}

impl SyntheticSource {
    fn new(kind: SurfaceKind, label: String, clock: FrameClock) -> Self {
        let (size, color) = match kind {
            SurfaceKind::Monitor => (MONITOR_SIZE, MONITOR_COLOR),
            SurfaceKind::Window => (WINDOW_SIZE, WINDOW_COLOR),
        };
        Self {
            kind,
            label,
            shared: Arc::new(SourceShared {
                color,
                state: Mutex::new(SourceState {
                    size,
                    muted: false,
                    end: None,
                    streams: Vec::new(),
                }),
            }),
            clock,
        }
    }
}

impl SelectedSource for SyntheticSource {
    fn kind(&self) -> SurfaceKind {
        self.kind
    }

    fn label(&self) -> String {
        self.label.clone()
    }

    fn open_stream(
        &mut self,
        configuration: &StreamConfiguration,
        sink: Arc<dyn StreamSink>,
    ) -> Result<Box<dyn CaptureStream>, OpenStreamError> {
        let stream = Arc::new(StreamShared {
            source: self.shared.clone(),
            sink,
            configuration: Mutex::new(configuration.clone()),
            pool: Arc::new(Mutex::new(FramePool::default())),
            started_at: MonotonicTime::now(),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
        });
        let is_muted = {
            let mut state = self.shared.state.lock().unwrap();
            if let Some(end) = state.end {
                return Err(OpenStreamError::SourceEnded(end));
            }
            state.streams.push(Arc::downgrade(&stream));
            state.muted
        };
        if is_muted {
            stream.sink.muted_changed(true);
        }

        let thread = match &self.clock {
            FrameClock::RealTime => {
                let clocked_stream = stream.clone();
                let thread = std::thread::Builder::new()
                    .name("Screen Capture".to_string())
                    .spawn(move || clocked_stream.make_frames_on_clock())
                    .map_err(|error| OpenStreamError::Failed(format!("Could not start a stream's thread: {error}")))?;
                Some(thread)
            }
            FrameClock::Manual(frames) => {
                frames.streams.lock().unwrap().push(Arc::downgrade(&stream));
                frames.pools.lock().unwrap().push(Arc::downgrade(&stream.pool));
                None
            }
        };
        Ok(Box::new(SyntheticStream { shared: stream, thread }))
    }
}

// Storage for a frame, which the pool fills and gets back once the frame is dropped.
struct PooledBuffer {
    buffer: AnonymousBuffer,
    mapping: WritableSharedMemoryMapping,
    generation: u64,
}

impl PooledBuffer {
    fn fill(&self, layout: &FramePlaneLayout, color: Yuv) {
        let planes = [
            (0, layout.y_size, color.y),
            (layout.u_offset, layout.u_size, color.u),
            (layout.v_offset, layout.v_size, color.v),
        ];
        for (offset, size, value) in planes {
            assert!(offset.checked_add(size).is_some_and(|end| end <= self.mapping.len()));
            // SAFETY: The plane is within the mapping, as checked above, which is writable. The renderer was given no
            // frame of this storage that it has not released yet.
            unsafe { std::ptr::write_bytes(self.mapping.as_mut_ptr().add(offset), value, size) };
        }
    }
}

// The storage of the frames of a stream, which has room for no more than FRAME_STORAGE_PER_STREAM frames at once.
#[derive(Default)]
struct FramePool {
    free: Vec<PooledBuffer>,
    frames_out: usize,
    size: Size<u32>,
    // Advanced whenever the size of the frames changes, so that the storage of frames of another size is let go of.
    generation: u64,
}

impl FramePool {
    fn take(pool: &Mutex<FramePool>, size: Size<u32>, byte_count: usize) -> Option<PooledBuffer> {
        let mut pool = pool.lock().unwrap();
        if pool.size != size {
            pool.free.clear();
            pool.size = size;
            pool.generation = pool.generation.wrapping_add(1);
        }
        let buffer = match pool.free.pop() {
            Some(buffer) => buffer,
            None => {
                if pool.frames_out >= FRAME_STORAGE_PER_STREAM {
                    return None;
                }
                let buffer = AnonymousBuffer::create(byte_count).ok()?;
                let mapping = buffer.map_read_write().ok()?;
                PooledBuffer {
                    buffer,
                    mapping,
                    generation: pool.generation,
                }
            }
        };
        pool.frames_out = pool.frames_out.wrapping_add(1);
        Some(buffer)
    }

    fn give_back(pool: &Mutex<FramePool>, buffer: PooledBuffer) {
        let mut pool = pool.lock().unwrap();
        pool.frames_out = pool.frames_out.saturating_sub(1);
        if buffer.generation == pool.generation {
            pool.free.push(buffer);
        }
    }
}

struct StreamShared {
    source: Arc<SourceShared>,
    sink: Arc<dyn StreamSink>,
    configuration: Mutex<StreamConfiguration>,
    pool: Arc<Mutex<FramePool>>,
    started_at: MonotonicTime,
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl StreamShared {
    fn produce_frame(&self, captured_at: MonotonicTime) {
        // Held until the frame is made, so that a stream that stops fills no storage after that, not even storage that
        // the service takes back from the renderer as the stream stops.
        let stopped = self.stopped.lock().unwrap();
        if *stopped {
            return;
        }
        let source_size = {
            let state = self.source.state.lock().unwrap();
            if state.muted || state.end.is_some() {
                return;
            }
            state.size
        };
        let configuration = self.configuration.lock().unwrap().clone();
        let size = scaled_frame_size(source_size, &configuration);
        let Ok(layout) = frame_plane_layout(size.to_type(), 8, Subsampling::yuv420(), false) else {
            return;
        };
        // With every frame lent or on its way to the renderer, this one is dropped.
        let Some(buffer) = FramePool::take(&self.pool, size, layout.total_byte_count) else {
            return;
        };
        buffer.fill(&layout, self.source.color);
        let pixels = match duplicate_anonymous_buffer(&buffer.buffer) {
            Ok(pixels) => pixels,
            Err(error) => {
                ak::warnln!("ScreenCaptureServer: Could not lend a synthetic frame: {error}");
                FramePool::give_back(&self.pool, buffer);
                return;
            }
        };
        let pool = self.pool.clone();
        let storage = VideoFrameStorage::new(
            VideoFramePixels::SharedMemory(pixels),
            0,
            Some(Box::new(move || FramePool::give_back(&pool, buffer))),
        );
        let frame = VideoFrame::new(
            captured_at - self.started_at,
            frame_interval(&configuration),
            size,
            8,
            Subsampling::yuv420(),
            frame_color_metadata(),
            Arc::new(storage),
            None,
        );
        self.sink.frame_captured(Arc::new(frame), captured_at);
        drop(stopped);
    }

    fn make_frames_on_clock(&self) {
        let mut next_frame_at = MonotonicTime::now();
        loop {
            {
                let mut stopped = self.stopped.lock().unwrap();
                loop {
                    if *stopped {
                        return;
                    }
                    let now = MonotonicTime::now();
                    if now >= next_frame_at {
                        break;
                    }
                    stopped = self
                        .wake
                        .wait_timeout(stopped, (next_frame_at - now).to_std_duration())
                        .unwrap()
                        .0;
                }
            }
            let captured_at = MonotonicTime::now();
            self.produce_frame(captured_at);
            let interval = frame_interval(&self.configuration.lock().unwrap());
            next_frame_at += interval;
            // A stream that fell behind does not make up for the frames it missed.
            if next_frame_at < captured_at {
                next_frame_at = captured_at + interval;
            }
        }
    }
}

struct SyntheticStream {
    shared: Arc<StreamShared>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureStream for SyntheticStream {
    fn reconfigure(&mut self, configuration: &StreamConfiguration) {
        *self.shared.configuration.lock().unwrap() = configuration.clone();
        self.shared.wake.notify_all();
    }

    fn stop(&mut self) {
        *self.shared.stopped.lock().unwrap() = true;
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for SyntheticStream {
    fn drop(&mut self) {
        self.stop();
    }
}
