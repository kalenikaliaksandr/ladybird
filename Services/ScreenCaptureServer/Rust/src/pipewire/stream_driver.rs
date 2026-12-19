/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a stream makes of what PipeWire tells it, apart from the calls that it makes of PipeWire, so that tests can
//! drive it.
//!
//! The stream offers the formats of pods.rs, at a rate that the desktop keeps to the stream's own, and once the desktop
//! settles on one, it asks for buffers that it can map, with their header and crop region. The desktop fills a buffer
//! whenever the source changes, and the stream makes a frame of the newest that it is lent, if that is due at its rate,
//! and of the part that the crop region says shows the source, or the whole of it. The frame is scaled to the stream's
//! maximum size and converted to 8-bit 4:2:0 by the matrix of BT.601 in limited range. PipeWire saying that the stream
//! failed, or that its remote is gone, ends the stream, and with it the source. Whatever the stream tells the sink, it
//! tells under its lock, so that nothing reaches the sink once the stream is stopped or ended.

use crate::backend::{SourceEnd, StreamConfiguration, StreamSink};
use crate::frame_pacing::FramePacer;
use crate::frame_rate::{frame_interval, frame_rate};
use crate::frame_storage::{FrameStorage, srgb_as_bt601_limited_range};
use crate::pipewire::pods::{
    self, META_HEADER, META_HEADER_SIZE, META_REGION_SIZE, META_VIDEO_CROP, Pod, VideoFormat, parse_video_format,
};
use crate::pixels::{I420Planes, PixelRegion, convert_rgb};
use crate::scaling::scaled_frame_size;
use ak::time::MonotonicTime;
use libmedia_rust::gfx::Size;
use libmedia_rust::subsampling::Subsampling;
use libmedia_rust::video_frame::VideoFrame;
use libmedia_rust::video_frame_metadata::frame_plane_layout;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

// SPA_CHUNK_FLAG_CORRUPTED of <spa/buffer/buffer.h> and SPA_META_HEADER_FLAG_CORRUPTED of <spa/buffer/meta.h>.
const CHUNK_FLAG_CORRUPTED: i32 = 1;
const META_HEADER_FLAG_CORRUPTED: u32 = 2;

/// The state of a stream, as `enum pw_stream_state` of <pipewire/stream.h> numbers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamState {
    Error,
    Unconnected,
    Connecting,
    Paused,
    Streaming,
}

impl StreamState {
    pub fn from_raw(raw: i32) -> Option<Self> {
        Some(match raw {
            -1 => Self::Error,
            0 => Self::Unconnected,
            1 => Self::Connecting,
            2 => Self::Paused,
            3 => Self::Streaming,
            _ => return None,
        })
    }
}

/// Where the frame of a buffer lies in the buffer's data, as `struct spa_chunk` says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Chunk {
    pub offset: u32,
    pub size: u32,
    pub stride: i32,
    pub flags: i32,
}

/// The part of a frame that shows the source, as the crop region of a buffer, a `struct spa_meta_region`, says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CropRegion {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// What the header of a buffer, a `struct spa_meta_header`, says of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferHeader {
    pub flags: u32,
    /// When the desktop made the frame, in nanoseconds on the clock that MonotonicTime reads.
    pub pts: i64,
}

/// What a buffer that PipeWire lent the stream holds.
pub struct ArrivedBuffer<'a> {
    /// All the bytes of the buffer's one block of data.
    pub data: &'a [u8],
    pub chunk: Chunk,
    pub crop: Option<CropRegion>,
    pub header: Option<BufferHeader>,
}

/// The rate that the desktop is asked to keep the frames of a stream to, in whole frames a second, which is no less
/// than the stream's own rate.
pub fn desktop_frame_rate(configuration: &StreamConfiguration) -> u32 {
    frame_rate(configuration).ceil() as u32
}

/// When the frame of a buffer was captured: when its header says, unless that is no time between the start of the
/// stream and the buffer's arrival, as for a desktop that dates its frames on another clock.
pub fn captured_at(
    header: Option<BufferHeader>,
    started_at: MonotonicTime,
    arrived_at: MonotonicTime,
) -> MonotonicTime {
    header
        .map(|header| MonotonicTime::from_nanoseconds(header.pts))
        .filter(|&made_at| started_at <= made_at && made_at <= arrived_at)
        .unwrap_or(arrived_at)
}

/// The part of a frame of the size that shows the source: the crop region, as far as it lies within the frame, or the
/// whole frame, where there is no region or none of it lies within.
pub fn shown_region(crop: Option<CropRegion>, frame: Size<u32>) -> PixelRegion {
    let within_frame = |start: i32, length: u32, frame_length: u32| -> Option<(u32, u32)> {
        let end = i64::from(start)
            .saturating_add(i64::from(length))
            .min(i64::from(frame_length));
        let start = i64::from(start).max(0);
        let length = end.checked_sub(start).filter(|&length| length > 0)?;
        Some((u32::try_from(start).ok()?, u32::try_from(length).ok()?))
    };
    let region = crop.and_then(|crop| {
        let (x, width) = within_frame(crop.x, crop.width, frame.width())?;
        let (y, height) = within_frame(crop.y, crop.height, frame.height())?;
        Some(PixelRegion {
            x,
            y,
            size: Size::new(width, height),
        })
    });
    region.unwrap_or(PixelRegion::whole(frame))
}

/// The bytes of a buffer that hold its frame, how far apart the frame's rows are, and the part of the frame that shows
/// the source. None where the desktop filled the buffer with no frame, or with one that it says is corrupted.
pub fn frame_of_buffer<'a>(buffer: &ArrivedBuffer<'a>, format: VideoFormat) -> Option<(&'a [u8], usize, PixelRegion)> {
    let chunk = buffer.chunk;
    let is_corrupted = chunk.flags & CHUNK_FLAG_CORRUPTED != 0
        || buffer
            .header
            .is_some_and(|header| header.flags & META_HEADER_FLAG_CORRUPTED != 0);
    if chunk.size == 0 || is_corrupted {
        return None;
    }
    // The offset of a chunk is to be taken modulo the size of the data, and its frame fits in what follows.
    let offset = usize::try_from(chunk.offset).ok()?.checked_rem(buffer.data.len())?;
    let size = usize::try_from(chunk.size)
        .ok()?
        .min(buffer.data.len().checked_sub(offset)?);
    let frame = buffer.data.get(offset..offset.checked_add(size)?)?;
    // A frame without a stride has rows as wide as its pixels, and one whose rows go upwards is not taken.
    let pitch = match chunk.stride {
        0 => usize::try_from(format.size.width()).ok()?.checked_mul(4)?,
        stride => usize::try_from(stride).ok()?,
    };
    Some((frame, pitch, shown_region(buffer.crop, format.size)))
}

/// How the source of a stream ended, which each stream of the source records as it ends, so that no stream of the
/// source opens after.
#[derive(Default)]
pub struct SourceEndRecord(Mutex<Option<SourceEnd>>);

impl SourceEndRecord {
    pub fn end(&self) -> Option<SourceEnd> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, end: SourceEnd) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(end);
    }
}

struct DriverState {
    configuration: StreamConfiguration,
    pacer: FramePacer,
    format: Option<VideoFormat>,
    // Stopped by the service, or ended by PipeWire.
    is_over: bool,
}

pub struct StreamDriver {
    sink: Arc<dyn StreamSink>,
    source_end: Arc<SourceEndRecord>,
    started_at: MonotonicTime,
    state: Mutex<DriverState>,
    storage: Arc<Mutex<FrameStorage>>,
}

impl StreamDriver {
    pub fn new(
        configuration: &StreamConfiguration,
        sink: Arc<dyn StreamSink>,
        source_end: Arc<SourceEndRecord>,
        started_at: MonotonicTime,
    ) -> Self {
        Self {
            sink,
            source_end,
            started_at,
            state: Mutex::new(DriverState {
                configuration: configuration.clone(),
                pacer: FramePacer::default(),
                format: None,
                is_over: false,
            }),
            storage: Arc::new(Mutex::new(FrameStorage::default())),
        }
    }

    fn lock(&self) -> MutexGuard<'_, DriverState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self, state: &mut DriverState, end: SourceEnd) {
        if !state.is_over {
            state.is_over = true;
            self.source_end.record(end);
            self.sink.ended(end);
        }
    }

    /// The formats that the stream offers, at the rate of its configuration.
    pub fn offered_formats(&self) -> Pod {
        pods::offered_formats(desktop_frame_rate(&self.lock().configuration))
    }

    /// The desktop settled on the format of the pod, or on none for now. Returns what the stream asks of the buffers of
    /// the format, unless it has no use for the format, which ends it.
    pub fn format_changed(&self, format: Option<&[u8]>) -> Option<[Pod; 3]> {
        let mut state = self.lock();
        if state.is_over {
            return None;
        }
        let Some(format) = format else {
            state.format = None;
            return None;
        };
        let Some(format) = parse_video_format(format) else {
            ak::warnln!("ScreenCaptureServer: The desktop settled on a format that cannot be captured");
            self.end(&mut state, SourceEnd::Failed);
            return None;
        };
        state.format = Some(format);
        Some([
            pods::buffers(),
            pods::metadata(META_HEADER, META_HEADER_SIZE),
            pods::metadata(META_VIDEO_CROP, META_REGION_SIZE),
        ])
    }

    pub fn state_changed(&self, stream_state: StreamState, error: Option<&str>) {
        let end = match stream_state {
            StreamState::Error => SourceEnd::Failed,
            // NB: The remote of a source is closed once the desktop stops sharing the source.
            StreamState::Unconnected => SourceEnd::StoppedBySystem,
            StreamState::Connecting | StreamState::Paused | StreamState::Streaming => return,
        };
        let mut state = self.lock();
        if end == SourceEnd::Failed && !state.is_over {
            ak::warnln!(
                "ScreenCaptureServer: The capture failed: {}",
                error.unwrap_or("unknown error")
            );
        }
        self.end(&mut state, end);
    }

    /// The newest buffer that PipeWire lent the stream arrived at the time.
    pub fn buffer_arrived(&self, buffer: &ArrivedBuffer<'_>, arrived_at: MonotonicTime) {
        let mut state = self.lock();
        if state.is_over {
            return;
        }
        let Some(format) = state.format else {
            return;
        };
        let Some((frame, pitch, region)) = frame_of_buffer(buffer, format) else {
            return;
        };
        let duration = frame_interval(&state.configuration);
        if !state.pacer.keeps_frame_arriving_at(arrived_at, duration) {
            return;
        }
        let frame_size = scaled_frame_size(region.size, &state.configuration);
        drop(state);

        let Ok(layout) = frame_plane_layout(frame_size.to_type(), 8, Subsampling::yuv420(), false) else {
            return;
        };
        // With every frame lent or on its way to the renderer, this one is dropped.
        let Some(mut storage) = FrameStorage::take(&self.storage, frame_size, layout.total_byte_count) else {
            return;
        };
        let is_converted = I420Planes::new(storage.bytes_mut(), frame_size, layout.u_offset, layout.v_offset)
            .is_some_and(|mut planes| convert_rgb(frame, pitch, format.channel_order, region, &mut planes));
        if !is_converted {
            FrameStorage::give_back(&self.storage, storage);
            return;
        }
        let storage = match FrameStorage::lend(&self.storage, storage) {
            Ok(storage) => storage,
            Err(error) => {
                ak::warnln!("ScreenCaptureServer: Could not lend a frame: {error}");
                return;
            }
        };
        let captured_at = captured_at(buffer.header, self.started_at, arrived_at);
        let frame = VideoFrame::new(
            captured_at - self.started_at,
            duration,
            frame_size,
            8,
            Subsampling::yuv420(),
            srgb_as_bt601_limited_range(),
            Arc::new(storage),
            None,
        );
        let state = self.lock();
        if !state.is_over {
            self.sink.frame_captured(Arc::new(frame), captured_at);
        }
    }

    /// The frames from here on follow the configuration. Returns the formats that the stream offers from here on, if
    /// the rate that the desktop is to keep to changed.
    pub fn reconfigure(&self, configuration: &StreamConfiguration) -> Option<Pod> {
        let mut state = self.lock();
        if state.is_over {
            return None;
        }
        if frame_interval(&state.configuration) != frame_interval(configuration) {
            state.pacer.restart();
        }
        let desktop_frame_rate_changed = desktop_frame_rate(&state.configuration) != desktop_frame_rate(configuration);
        state.configuration = configuration.clone();
        desktop_frame_rate_changed.then(|| pods::offered_formats(desktop_frame_rate(configuration)))
    }

    pub fn stop(&self) {
        self.lock().is_over = true;
    }
}
