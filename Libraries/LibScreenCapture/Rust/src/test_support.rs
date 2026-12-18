/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// What the unit tests of the client share: a holder of streams that records what they say, and the frames that the
// scripted server lends.

use crate::frame::LentFrame;
use crate::ipc_types::screen_capture_client;
use crate::stream::{CaptureStream, OpenFailure, StreamConfiguration, StreamEvents, SurfaceKind};
use ak::time::{Duration, MonotonicTime};
use libcore_rust::anonymous_buffer::AnonymousBuffer;
use libmedia_rust::color::color_metadata::ColorMetadata;
use libmedia_rust::gfx::IntSize;
use libmedia_rust::subsampling::Subsampling;
use libmedia_rust::video_frame::VideoFramePixels;
use libmedia_rust::video_frame_metadata::{VideoFrameMetadata, frame_plane_layout};
use std::cell::RefCell;
use std::rc::Rc;

pub(crate) const FRAME_SIZE: IntSize = IntSize::new(64, 36);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Opened(SurfaceKind),
    OpenFailed(OpenFailure),
    // A frame, by its size, which the recorder keeps until the test takes it.
    Frame(i32, i32),
    MutedChanged(bool),
    Ended,
}

#[derive(Default)]
pub(crate) struct Recorder {
    events: RefCell<Vec<Event>>,
    frames: RefCell<Vec<LentFrame>>,
}

impl Recorder {
    pub(crate) fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut *self.events.borrow_mut())
    }

    pub(crate) fn take_frames(&self) -> Vec<LentFrame> {
        std::mem::take(&mut *self.frames.borrow_mut())
    }

    pub(crate) fn event_count(&self) -> usize {
        self.events.borrow().len()
    }
}

impl StreamEvents for Recorder {
    fn opened(&self, kind: SurfaceKind) {
        self.events.borrow_mut().push(Event::Opened(kind));
    }

    fn open_failed(&self, failure: OpenFailure) {
        self.events.borrow_mut().push(Event::OpenFailed(failure));
    }

    fn frame_captured(&self, frame: LentFrame) {
        let size = frame.metadata.size;
        self.events.borrow_mut().push(Event::Frame(size.width(), size.height()));
        self.frames.borrow_mut().push(frame);
    }

    fn muted_changed(&self, muted: bool) {
        self.events.borrow_mut().push(Event::MutedChanged(muted));
    }

    fn ended(&self) {
        self.events.borrow_mut().push(Event::Ended);
    }
}

pub(crate) fn configuration() -> StreamConfiguration {
    StreamConfiguration {
        max_width: Some(1280),
        max_height: None,
        max_frame_rate: Some(30.0),
        show_cursor: true,
    }
}

pub(crate) fn open_stream(session_id: u64) -> (Rc<CaptureStream>, Rc<Recorder>) {
    let recorder = Rc::new(Recorder::default());
    let stream = CaptureStream::open(session_id, &configuration(), recorder.clone()).unwrap();
    (stream, recorder)
}

pub(crate) fn frame_metadata(size: IntSize) -> VideoFrameMetadata {
    VideoFrameMetadata {
        timestamp: Duration::zero(),
        duration: Duration::from_milliseconds(250),
        size,
        bit_depth: 8,
        subsampling: Subsampling::yuv420(),
        color_metadata: ColorMetadata::default(),
        alpha_type: None,
        attached_alpha_bit_depth: None,
    }
}

pub(crate) fn frame_in_shared_memory_of_size(
    stream_id: u64,
    frame_id: u64,
    byte_count: usize,
) -> screen_capture_client::messages::FrameCaptured {
    screen_capture_client::messages::FrameCaptured {
        stream_id,
        frame_id,
        metadata: frame_metadata(FRAME_SIZE),
        pixels: VideoFramePixels::SharedMemory(AnonymousBuffer::create(byte_count).unwrap()),
        captured_at: MonotonicTime::from_nanoseconds(1_000_000_000),
    }
}

pub(crate) fn frame(stream_id: u64, frame_id: u64) -> screen_capture_client::messages::FrameCaptured {
    let layout = frame_plane_layout(FRAME_SIZE, 8, Subsampling::yuv420(), false).unwrap();
    frame_in_shared_memory_of_size(stream_id, frame_id, layout.total_byte_count)
}
