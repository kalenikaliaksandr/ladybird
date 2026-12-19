/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The shared memory that a stream lends the renderer its frames of 8-bit 4:2:0 pixels in, which the stream gets back
//! once the renderer releases a frame. A stream has room for no more than FRAME_STORAGE_PER_STREAM frames at once.

use crate::backend::FRAME_STORAGE_PER_STREAM;
use libcore_rust::anonymous_buffer::{AnonymousBuffer, WritableSharedMemoryMapping, duplicate_anonymous_buffer};
use libmedia_rust::color::coding_independent_code_points::{
    CodingIndependentCodePoints, ColorPrimaries, MatrixCoefficients, TransferCharacteristics, VideoFullRangeFlag,
};
use libmedia_rust::color::color_metadata::ColorMetadata;
use libmedia_rust::gfx::Size;
use libmedia_rust::video_frame::VideoFramePixels;
use libmedia_rust::video_frame_pool::VideoFrameStorage;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

/// How frames of sRGB pixels are labelled, as Media::SRGB_AS_BT601_LIMITED_RANGE in LibMediaCodecs/I420Conversion.h,
/// which the encoder copies as they are.
pub fn srgb_as_bt601_limited_range() -> ColorMetadata {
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

/// Storage for a frame, which the stream fills before it lends it.
pub struct FrameBuffer {
    buffer: AnonymousBuffer,
    mapping: WritableSharedMemoryMapping,
    generation: u64,
}

impl FrameBuffer {
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: The mapping is writable and lives as long as the buffer. No frame of this storage is lent to the
        // renderer while the stream holds it, and the buffer is borrowed mutably for as long as the slice lives.
        unsafe { ak::slice_from_raw_parts_mut(self.mapping.as_mut_ptr(), self.mapping.len()) }
    }
}

#[derive(Default)]
pub struct FrameStorage {
    free: Vec<FrameBuffer>,
    frames_out: usize,
    size: Size<u32>,
    // Advanced whenever the size of the frames changes, so that the storage of frames of another size is let go of.
    generation: u64,
}

impl FrameStorage {
    fn lock(storage: &Mutex<Self>) -> std::sync::MutexGuard<'_, Self> {
        storage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Storage for a frame of the size, which takes the byte count, or None if every frame that the stream has room for
    /// is lent or on its way to the renderer.
    pub fn take(storage: &Mutex<Self>, size: Size<u32>, byte_count: usize) -> Option<FrameBuffer> {
        let mut storage = Self::lock(storage);
        if storage.size != size {
            storage.free.clear();
            storage.size = size;
            storage.generation = storage.generation.wrapping_add(1);
        }
        let buffer = match storage.free.pop() {
            Some(buffer) => buffer,
            None => {
                if storage.frames_out >= FRAME_STORAGE_PER_STREAM {
                    return None;
                }
                let buffer = AnonymousBuffer::create(byte_count).ok()?;
                let mapping = buffer.map_read_write().ok()?;
                FrameBuffer {
                    buffer,
                    mapping,
                    generation: storage.generation,
                }
            }
        };
        storage.frames_out = storage.frames_out.wrapping_add(1);
        Some(buffer)
    }

    /// Takes back storage that holds no frame, or whose frame the renderer released.
    pub fn give_back(storage: &Mutex<Self>, buffer: FrameBuffer) {
        let mut storage = Self::lock(storage);
        storage.frames_out = storage.frames_out.saturating_sub(1);
        if buffer.generation == storage.generation {
            storage.free.push(buffer);
        }
    }

    /// How many frames the stream took storage for and did not give back.
    pub fn frames_out(&self) -> usize {
        self.frames_out
    }

    /// The storage of a frame that the buffer holds, which is given back once the frame is dropped.
    pub fn lend(storage: &Arc<Mutex<Self>>, buffer: FrameBuffer) -> io::Result<VideoFrameStorage> {
        let pixels = match duplicate_anonymous_buffer(&buffer.buffer) {
            Ok(pixels) => pixels,
            Err(error) => {
                Self::give_back(storage, buffer);
                return Err(error);
            }
        };
        let storage = storage.clone();
        Ok(VideoFrameStorage::new(
            VideoFramePixels::SharedMemory(pixels),
            0,
            Some(Box::new(move || Self::give_back(&storage, buffer))),
        ))
    }
}
