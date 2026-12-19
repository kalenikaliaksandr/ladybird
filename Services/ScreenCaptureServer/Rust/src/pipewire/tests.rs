/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::pods::{VIDEO_FORMAT_BGRX, VIDEO_FORMAT_RGBA, offered_formats, settled_format};
use super::stream_driver::{
    ArrivedBuffer, BufferHeader, Chunk, CropRegion, SourceEndRecord, StreamDriver, StreamState, captured_at,
    desktop_frame_rate, shown_region,
};
use crate::backend::{FRAME_STORAGE_PER_STREAM, SourceEnd, StreamConfiguration, StreamSink};
use crate::pixels::PixelRegion;
use ak::time::{Duration, MonotonicTime};
use libmedia_rust::gfx::Size;
use libmedia_rust::subsampling::Subsampling;
use libmedia_rust::video_frame::VideoFrame;
use libmedia_rust::video_frame_metadata::frame_plane_layout;
use std::sync::{Arc, Mutex};

const BLUE: [u8; 4] = [255, 0, 0, 0];
const BLACK: [u8; 4] = [0, 0, 0, 0];
// The luma and chroma of each by the matrix of BT.601 in limited range.
const BLUE_YUV: (u8, u8, u8) = (41, 240, 110);
const BLACK_YUV: (u8, u8, u8) = (16, 128, 128);

fn configuration(max_width: Option<u32>, max_frame_rate: Option<f64>) -> StreamConfiguration {
    StreamConfiguration {
        max_width,
        max_height: None,
        max_frame_rate,
        show_cursor: true,
    }
}

fn at(milliseconds: f64) -> MonotonicTime {
    MonotonicTime::from_nanoseconds((milliseconds * 1_000_000.0) as i64)
}

#[derive(Debug, PartialEq)]
enum SinkEvent {
    Frame {
        size: Size<u32>,
        timestamp: Duration,
        captured_at: MonotonicTime,
    },
    Muted(bool),
    Ended(SourceEnd),
}

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<SinkEvent>>,
    frames: Mutex<Vec<Arc<VideoFrame>>>,
}

impl StreamSink for RecordingSink {
    fn frame_captured(&self, frame: Arc<VideoFrame>, captured_at: MonotonicTime) {
        self.events.lock().unwrap().push(SinkEvent::Frame {
            size: frame.size(),
            timestamp: frame.timestamp(),
            captured_at,
        });
        self.frames.lock().unwrap().push(frame);
    }

    fn muted_changed(&self, muted: bool) {
        self.events.lock().unwrap().push(SinkEvent::Muted(muted));
    }

    fn ended(&self, end: SourceEnd) {
        self.events.lock().unwrap().push(SinkEvent::Ended(end));
    }
}

impl RecordingSink {
    fn take_events(&self) -> Vec<SinkEvent> {
        std::mem::take(&mut self.events.lock().unwrap())
    }

    fn frame_count(&self) -> usize {
        self.frames.lock().unwrap().len()
    }

    /// The luma, blue chroma and red chroma of the last frame, each the same over the whole frame.
    fn last_frame_colour(&self) -> (u8, u8, u8) {
        let frames = self.frames.lock().unwrap();
        let frame = frames.last().expect("a frame");
        let layout = frame_plane_layout(frame.size().to_type(), 8, Subsampling::yuv420(), false).unwrap();
        let mapping = frame
            .pixel_buffer()
            .expect("a frame in shared memory")
            .map_read_only()
            .unwrap();
        let plane = |offset: usize, size: usize| {
            let mut bytes = vec![0u8; size];
            mapping.copy_to(offset, &mut bytes).unwrap();
            assert!(bytes.iter().all(|&byte| byte == bytes[0]), "{bytes:?}");
            bytes[0]
        };
        (
            plane(0, layout.y_size),
            plane(layout.u_offset, layout.u_size),
            plane(layout.v_offset, layout.v_size),
        )
    }
}

struct Harness {
    sink: Arc<RecordingSink>,
    source_end: Arc<SourceEndRecord>,
    driver: StreamDriver,
}

impl Harness {
    fn new(configuration: StreamConfiguration) -> Self {
        let sink = Arc::new(RecordingSink::default());
        let source_end = Arc::new(SourceEndRecord::default());
        let driver = StreamDriver::new(&configuration, sink.clone(), source_end.clone(), at(0.0));
        Self {
            sink,
            source_end,
            driver,
        }
    }

    fn with_format(configuration: StreamConfiguration, video_format: u32, size: Size<u32>) -> Self {
        let harness = Self::new(configuration);
        let params = harness
            .driver
            .format_changed(Some(&settled_format(video_format, size, 30).bytes()));
        assert!(params.is_some());
        harness
    }
}

/// The bytes of an image of the size whose rows are the stride apart, of one colour but for a rectangle of another.
fn image(size: Size<u32>, stride: usize, background: [u8; 4], rectangle: PixelRegion, foreground: [u8; 4]) -> Vec<u8> {
    let mut bytes = vec![0xEEu8; stride * size.height() as usize];
    for row in 0..size.height() {
        for column in 0..size.width() {
            let is_inside = (rectangle.x..rectangle.x + rectangle.size.width()).contains(&column)
                && (rectangle.y..rectangle.y + rectangle.size.height()).contains(&row);
            let start = row as usize * stride + column as usize * 4;
            bytes[start..start + 4].copy_from_slice(if is_inside { &foreground } else { &background });
        }
    }
    bytes
}

fn whole_chunk(data: &[u8], stride: i32) -> Chunk {
    Chunk {
        offset: 0,
        size: data.len() as u32,
        stride,
        flags: 0,
    }
}

fn buffer(data: &[u8], chunk: Chunk) -> ArrivedBuffer<'_> {
    ArrivedBuffer {
        data,
        chunk,
        crop: None,
        header: None,
    }
}

#[test]
fn the_desktop_keeps_the_frames_to_the_rate_of_the_stream_rounded_up() {
    assert_eq!(desktop_frame_rate(&configuration(None, None)), 30);
    assert_eq!(desktop_frame_rate(&configuration(None, Some(29.97))), 30);
    assert_eq!(desktop_frame_rate(&configuration(None, Some(5.0))), 5);
    assert_eq!(desktop_frame_rate(&configuration(None, Some(240.0))), 60);
    let harness = Harness::new(configuration(None, Some(29.97)));
    assert_eq!(harness.driver.offered_formats().bytes(), offered_formats(30).bytes());
}

#[test]
fn a_settled_format_has_the_stream_ask_for_mappable_buffers_and_their_metadata() {
    let harness = Harness::new(configuration(None, None));
    let params = harness
        .driver
        .format_changed(Some(&settled_format(VIDEO_FORMAT_BGRX, Size::new(64, 32), 30).bytes()))
        .unwrap();
    assert_eq!(params.len(), 3);
    assert_eq!(harness.driver.format_changed(None).map(|params| params.len()), None);
    assert_eq!(harness.sink.take_events(), vec![]);
}

#[test]
fn a_format_that_the_stream_cannot_capture_ends_it_and_its_source() {
    let harness = Harness::new(configuration(None, None));
    // I420, which the stream did not offer.
    assert!(
        harness
            .driver
            .format_changed(Some(&settled_format(2, Size::new(64, 32), 30).bytes()))
            .is_none()
    );
    assert_eq!(harness.sink.take_events(), vec![SinkEvent::Ended(SourceEnd::Failed)]);
    assert_eq!(harness.source_end.end(), Some(SourceEnd::Failed));
}

#[test]
fn the_newest_buffer_makes_a_frame_of_the_whole_source() {
    let size = Size::new(8, 4);
    let harness = Harness::with_format(configuration(None, None), VIDEO_FORMAT_BGRX, size);
    let data = image(size, 32, BLUE, PixelRegion::whole(size), BLUE);
    harness
        .driver
        .buffer_arrived(&buffer(&data, whole_chunk(&data, 32)), at(10.0));
    assert_eq!(
        harness.sink.take_events(),
        vec![SinkEvent::Frame {
            size,
            timestamp: Duration::from_milliseconds(10),
            captured_at: at(10.0),
        }]
    );
    assert_eq!(harness.sink.last_frame_colour(), BLUE_YUV);
}

#[test]
fn red_first_pixels_make_the_same_colours() {
    let size = Size::new(4, 2);
    let harness = Harness::with_format(configuration(None, None), VIDEO_FORMAT_RGBA, size);
    let red_first_blue = [0, 0, 255, 255];
    let data = image(size, 16, red_first_blue, PixelRegion::whole(size), red_first_blue);
    harness
        .driver
        .buffer_arrived(&buffer(&data, whole_chunk(&data, 16)), at(0.0));
    assert_eq!(harness.sink.last_frame_colour(), BLUE_YUV);
}

#[test]
fn a_frame_shows_the_crop_region_scaled_to_the_configuration() {
    // A window of 8x4 pixels at (4, 2) of a buffer of 16x8, whose rows are padded.
    let size = Size::new(16, 8);
    let window = PixelRegion {
        x: 4,
        y: 2,
        size: Size::new(8, 4),
    };
    let harness = Harness::with_format(configuration(Some(4), None), VIDEO_FORMAT_BGRX, size);
    let data = image(size, 72, BLACK, window, BLUE);
    let mut arrived = buffer(&data, whole_chunk(&data, 72));
    arrived.crop = Some(CropRegion {
        x: 4,
        y: 2,
        width: 8,
        height: 4,
    });
    harness.driver.buffer_arrived(&arrived, at(0.0));
    assert!(matches!(
        harness.sink.take_events()[..],
        [SinkEvent::Frame { size, .. }] if size == Size::new(4, 2)
    ));
    assert_eq!(harness.sink.last_frame_colour(), BLUE_YUV);
}

#[test]
fn a_crop_region_is_cut_to_the_frame_and_one_of_nothing_is_the_whole_frame() {
    let frame = Size::new(100, 50);
    let crop = |x, y, width, height| Some(CropRegion { x, y, width, height });
    let region = |x, y, width, height| PixelRegion {
        x,
        y,
        size: Size::new(width, height),
    };
    assert_eq!(shown_region(None, frame), PixelRegion::whole(frame));
    assert_eq!(shown_region(crop(10, 5, 20, 10), frame), region(10, 5, 20, 10));
    assert_eq!(shown_region(crop(-10, -5, 50, 20), frame), region(0, 0, 40, 15));
    assert_eq!(shown_region(crop(90, 40, 50, 20), frame), region(90, 40, 10, 10));
    assert_eq!(shown_region(crop(0, 0, 0, 0), frame), PixelRegion::whole(frame));
    assert_eq!(shown_region(crop(200, 0, 10, 10), frame), PixelRegion::whole(frame));
    assert_eq!(
        shown_region(crop(i32::MAX, i32::MIN, u32::MAX, u32::MAX), frame),
        PixelRegion::whole(frame)
    );
}

#[test]
fn the_chunk_says_where_the_frame_is_in_the_data() {
    let size = Size::new(4, 2);
    let harness = Harness::with_format(configuration(None, None), VIDEO_FORMAT_BGRX, size);
    // The frame follows 24 bytes of something else, and its offset counts the size of the data once more.
    let mut data = vec![0xEEu8; 24];
    data.extend(image(size, 16, BLUE, PixelRegion::whole(size), BLUE));
    let chunk = Chunk {
        offset: data.len() as u32 + 24,
        size: 32,
        stride: 0,
        flags: 0,
    };
    harness.driver.buffer_arrived(&buffer(&data, chunk), at(0.0));
    assert_eq!(harness.sink.last_frame_colour(), BLUE_YUV);
}

#[test]
fn a_buffer_without_a_whole_frame_makes_none() {
    let size = Size::new(4, 2);
    let harness = Harness::with_format(configuration(None, Some(60.0)), VIDEO_FORMAT_BGRX, size);
    let data = image(size, 16, BLUE, PixelRegion::whole(size), BLUE);
    let corrupted_header = BufferHeader { flags: 2, pts: 0 };
    let mut buffers = vec![
        // Empty, corrupted, too short, with rows that go upwards, and with rows narrower than the frame.
        buffer(
            &data,
            Chunk {
                size: 0,
                ..whole_chunk(&data, 16)
            },
        ),
        buffer(
            &data,
            Chunk {
                flags: 1,
                ..whole_chunk(&data, 16)
            },
        ),
        buffer(
            &data,
            Chunk {
                size: 31,
                ..whole_chunk(&data, 16)
            },
        ),
        buffer(
            &data,
            Chunk {
                stride: -16,
                ..whole_chunk(&data, 16)
            },
        ),
        buffer(
            &data,
            Chunk {
                stride: 12,
                ..whole_chunk(&data, 16)
            },
        ),
        buffer(&data[..31], whole_chunk(&data, 16)),
    ];
    buffers.push(ArrivedBuffer {
        header: Some(corrupted_header),
        ..buffer(&data, whole_chunk(&data, 16))
    });
    for (index, arrived) in buffers.iter().enumerate() {
        harness.driver.buffer_arrived(arrived, at(index as f64 * 100.0));
    }
    assert_eq!(harness.sink.take_events(), vec![]);
}

#[test]
fn no_frame_is_made_without_a_format() {
    let harness = Harness::new(configuration(None, None));
    let data = image(Size::new(4, 2), 16, BLUE, PixelRegion::whole(Size::new(4, 2)), BLUE);
    harness
        .driver
        .buffer_arrived(&buffer(&data, whole_chunk(&data, 16)), at(0.0));
    assert_eq!(harness.sink.take_events(), vec![]);
}

#[test]
fn frames_are_kept_at_the_rate_of_the_stream() {
    let size = Size::new(4, 2);
    let harness = Harness::with_format(configuration(None, Some(30.0)), VIDEO_FORMAT_BGRX, size);
    let data = image(size, 16, BLUE, PixelRegion::whole(size), BLUE);
    for index in 0..12 {
        harness
            .driver
            .buffer_arrived(&buffer(&data, whole_chunk(&data, 16)), at(index as f64 * 1000.0 / 60.0));
        harness.sink.frames.lock().unwrap().clear();
    }
    assert_eq!(harness.sink.take_events().len(), 6);
}

#[test]
fn a_frame_is_captured_when_its_header_says_unless_that_is_after_it_arrived() {
    let header = |pts| Some(BufferHeader { flags: 0, pts });
    assert_eq!(captured_at(header(995_000_000), at(0.0), at(1000.0)), at(995.0));
    assert_eq!(captured_at(header(1_005_000_000), at(0.0), at(1000.0)), at(1000.0));
    assert_eq!(captured_at(None, at(0.0), at(1000.0)), at(1000.0));
    // A desktop that dates its frames on another clock, such as from when it started making them.
    assert_eq!(captured_at(header(5_000_000), at(900.0), at(1000.0)), at(1000.0));

    let size = Size::new(4, 2);
    let harness = Harness::with_format(configuration(None, None), VIDEO_FORMAT_BGRX, size);
    let data = image(size, 16, BLUE, PixelRegion::whole(size), BLUE);
    harness.driver.buffer_arrived(
        &ArrivedBuffer {
            header: header(95_000_000),
            ..buffer(&data, whole_chunk(&data, 16))
        },
        at(100.0),
    );
    assert_eq!(
        harness.sink.take_events(),
        vec![SinkEvent::Frame {
            size,
            timestamp: Duration::from_milliseconds(95),
            captured_at: at(95.0),
        }]
    );
}

#[test]
fn a_buffer_is_dropped_while_every_frame_is_lent() {
    let size = Size::new(4, 2);
    let harness = Harness::with_format(configuration(None, Some(60.0)), VIDEO_FORMAT_BGRX, size);
    let data = image(size, 16, BLACK, PixelRegion::whole(size), BLACK);
    for index in 0..FRAME_STORAGE_PER_STREAM + 2 {
        harness
            .driver
            .buffer_arrived(&buffer(&data, whole_chunk(&data, 16)), at(index as f64 * 100.0));
    }
    assert_eq!(harness.sink.frame_count(), FRAME_STORAGE_PER_STREAM);
    assert_eq!(harness.sink.last_frame_colour(), BLACK_YUV);

    // A frame that the renderer released makes room for the next.
    harness.sink.frames.lock().unwrap().remove(0);
    harness
        .driver
        .buffer_arrived(&buffer(&data, whole_chunk(&data, 16)), at(10_000.0));
    assert_eq!(harness.sink.frame_count(), FRAME_STORAGE_PER_STREAM);
}

#[test]
fn a_stream_ends_once_when_it_fails_or_its_remote_goes() {
    for (state, end) in [
        (StreamState::Error, SourceEnd::Failed),
        (StreamState::Unconnected, SourceEnd::StoppedBySystem),
    ] {
        let harness = Harness::new(configuration(None, None));
        for state in [StreamState::Connecting, StreamState::Paused, StreamState::Streaming] {
            harness.driver.state_changed(state, None);
        }
        assert_eq!(harness.sink.take_events(), vec![]);
        harness.driver.state_changed(state, Some("no target node"));
        harness.driver.state_changed(StreamState::Error, None);
        assert_eq!(harness.sink.take_events(), vec![SinkEvent::Ended(end)]);
        assert_eq!(harness.source_end.end(), Some(end));
    }
}

#[test]
fn a_stopped_stream_tells_the_sink_nothing() {
    let size = Size::new(4, 2);
    let harness = Harness::with_format(configuration(None, None), VIDEO_FORMAT_BGRX, size);
    harness.driver.stop();
    let data = image(size, 16, BLUE, PixelRegion::whole(size), BLUE);
    harness
        .driver
        .buffer_arrived(&buffer(&data, whole_chunk(&data, 16)), at(0.0));
    harness.driver.state_changed(StreamState::Unconnected, None);
    assert_eq!(harness.sink.take_events(), vec![]);
    assert_eq!(harness.source_end.end(), None);
    assert!(harness.driver.reconfigure(&configuration(None, Some(60.0))).is_none());
}

#[test]
fn a_new_rate_offers_the_formats_again_only_if_the_desktop_is_to_keep_another_rate() {
    let harness = Harness::new(configuration(None, Some(30.0)));
    assert!(
        harness
            .driver
            .reconfigure(&configuration(Some(640), Some(30.0)))
            .is_none()
    );
    assert!(harness.driver.reconfigure(&configuration(None, Some(29.97))).is_none());
    assert_eq!(
        harness
            .driver
            .reconfigure(&configuration(None, Some(60.0)))
            .map(|formats| formats.bytes()),
        Some(offered_formats(60).bytes())
    );
    assert_eq!(harness.driver.offered_formats().bytes(), offered_formats(60).bytes());
}

#[test]
fn a_new_size_scales_the_frames_from_then_on() {
    let size = Size::new(8, 4);
    let harness = Harness::with_format(configuration(None, Some(60.0)), VIDEO_FORMAT_BGRX, size);
    let data = image(size, 32, BLUE, PixelRegion::whole(size), BLUE);
    harness
        .driver
        .buffer_arrived(&buffer(&data, whole_chunk(&data, 32)), at(0.0));
    assert!(
        harness
            .driver
            .reconfigure(&configuration(Some(2), Some(60.0)))
            .is_none()
    );
    harness
        .driver
        .buffer_arrived(&buffer(&data, whole_chunk(&data, 32)), at(100.0));
    let sizes: Vec<_> = harness
        .sink
        .take_events()
        .into_iter()
        .filter_map(|event| match event {
            SinkEvent::Frame { size, .. } => Some(size),
            _ => None,
        })
        .collect();
    assert_eq!(sizes, [Size::new(8, 4), Size::new(2, 1)]);
}
