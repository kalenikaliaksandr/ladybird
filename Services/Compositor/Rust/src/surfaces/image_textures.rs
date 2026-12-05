/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The textures that the GPU painter draws image frames from.
//!
//! The cache keeps one texture for each image frame that the page of a context draws, by the context and the id of the
//! frame. That id names a frame of one context, but the pixels of the frame can change: an animated image shows its
//! next frame under the same id, and a frame that is registered again can take an id that the context held before. So
//! each texture also keeps the identity of the pixels that it holds, which the host gives each set of pixels and never
//! gives again. At each draw, the host answers the identity of the pixels that the frame has now. Where it differs, the
//! host lends the new pixels for the call, and they go into the texture: into the same texture where the size and the
//! alpha type stay, as for the frames of an animated image.
//!
//! A texture goes when the context no longer draws its frame, when the context ends, and when the textures take more
//! than the budget. Then the textures drawn least recently go first, but no texture drawn in the current frame. The draws
//! that wait in a painter hold the textures that they read, so a texture is freed only after them. The cache runs those
//! draws first where it drops textures for the budget, so that the memory goes at once, and before it fills a texture
//! again, so that they read the pixels they were made for.
//!
//! The decoded pixels of a frame stay in memory for as long as the context holds the frame, so the textures take GPU
//! memory on top of them: 4 bytes per pixel, and a third more where a draw reads mip levels. A texture is only a copy of
//! those pixels, which a later draw makes again without a decode. So textures also go when no draw reads them:
//! - A texture that no draw read for `UNUSED_TEXTURE_KEEP_TIME` goes, also while frames run.
//! - When the renderer is idle, only the textures that the last frame with draws of images read stay. The content that
//!   the page shows holds their pixels already, and they are those that a frame that changes the same content reads
//!   next, as a card under the pointer.

use crate::raster_host::{ColorSpaceKind, FfiColorSpace, FfiImageFramePixels, ImageFramePixelFormat};
use ak::FastHasher;
use compositor_renderer::{
    AlphaType, ColorSpace, ImageError, ParametricCurve, Renderer, Texture, TransferFunction, wgpu,
};
use libgfx_rust::IntRect;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// A texture that no draw read for this long goes, see the rules at the top.
pub const UNUSED_TEXTURE_KEEP_TIME: Duration = Duration::from_secs(5);

/// The bytes of GPU memory that the textures of image frames take, with their mip levels, above which those drawn least
/// recently go.
pub const IMAGE_TEXTURE_BUDGET_BYTES: u64 = 256 << 20;

/// A frame whose texture would take more falls back to Skia, so that one image cannot push out all others.
const LARGEST_IMAGE_BYTES: u64 = IMAGE_TEXTURE_BUDGET_BYTES / 4;

/// Why the GPU does not draw an image frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFallback {
    /// The context holds no such frame, or the painting draws with no image frames.
    Missing,
    /// The pixels are not 8 bits per channel with four channels.
    Format,
    /// The renderer cannot convert from the color space of the pixels as Skia does.
    ColorSpace,
    /// A side is longer than a texture can be, where the frame has textures of parts of it instead, see
    /// `ImageEntry::parts`, or the texture would take too much of the budget.
    TooLarge,
    TextureCreationFailed,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ImageKey {
    context_id: u64,
    frame_id: u64,
}

/// Where the cache holds a texture, see `ImageTextures::textures()`.
#[derive(Clone, Copy)]
pub struct ImageSlot(ImageKey);

struct ImageEntry {
    /// The identity of the pixels that the texture holds, or that could not go into a texture.
    pixels_id: u64,
    texture: Result<Texture, ImageFallback>,
    /// For a frame with a side longer than a texture can be, which has no texture: textures of parts of it, each with the
    /// pixels of the frame that it holds.
    parts: Vec<(Texture, IntRect)>,
    /// The color space that the texture converts from.
    color_space: ColorSpace,
    /// The value of the clock at the last draw, and the time of that draw.
    last_drawn: u64,
    drawn_at: Instant,
}

impl ImageEntry {
    /// Whether the entry holds GPU memory, which `release()` gives back.
    fn holds_textures(&self) -> bool {
        self.texture.is_ok() || !self.parts.is_empty()
    }
}

/// What the cache did, since the counters were last taken.
#[derive(Clone, Copy, Default)]
pub struct ImageCounters {
    /// Draws that got a texture.
    pub draws: u64,
    /// Textures made, and textures filled again in place, with the bytes of both.
    pub uploads: u64,
    pub updates: u64,
    pub upload_bytes: u64,
    pub uploading: Duration,
    /// Textures dropped for the budget, and their bytes.
    pub evictions: u64,
    pub evicted_bytes: u64,
    /// Textures dropped as their context no longer draws their frame.
    pub forgotten: u64,
    /// Mip levels that renders made, which only image draws read.
    pub mip_levels_made: u64,
    /// Textures dropped as no draw read them for a while or at idle, see the rules at the top, and their bytes.
    pub released: u64,
    pub released_bytes: u64,
}

impl ImageCounters {
    pub fn add(&mut self, other: &Self) {
        self.draws += other.draws;
        self.uploads += other.uploads;
        self.updates += other.updates;
        self.upload_bytes += other.upload_bytes;
        self.uploading += other.uploading;
        self.evictions += other.evictions;
        self.evicted_bytes += other.evicted_bytes;
        self.forgotten += other.forgotten;
        self.mip_levels_made += other.mip_levels_made;
        self.released += other.released;
        self.released_bytes += other.released_bytes;
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"draws\":{},\"uploads\":{},\"updates\":{},\"upload_bytes\":{},\"uploading_us\":{},\"evictions\":{},\
             \"evicted_bytes\":{},\"forgotten\":{},\"mip_levels_made\":{},\"released\":{},\"released_bytes\":{}}}",
            self.draws,
            self.uploads,
            self.updates,
            self.upload_bytes,
            self.uploading.as_micros(),
            self.evictions,
            self.evicted_bytes,
            self.forgotten,
            self.mip_levels_made,
            self.released,
            self.released_bytes,
        )
    }
}

#[derive(Default)]
pub struct ImageTextures {
    entries: HashMap<ImageKey, ImageEntry, BuildHasherDefault<FastHasher>>,
    /// Advances at each draw.
    clock: u64,
    /// The value of the clock when the current frame began, and when the last frame that drew images began.
    frame_start: u64,
    drawing_frame_start: u64,
    counters: ImageCounters,
    /// Kept to save allocations.
    eviction_order: Vec<(u64, ImageKey)>,
}

impl ImageTextures {
    /// The identity of the pixels that the cache holds for the frame, or 0.
    pub fn held_pixels_id(&self, context_id: u64, frame_id: u64) -> u64 {
        self.entries
            .get(&ImageKey { context_id, frame_id })
            .map_or(0, |entry| entry.pixels_id)
    }

    /// The texture of the frame, whose pixels the host answered are those that the cache holds.
    pub fn draw_held(&mut self, context_id: u64, frame_id: u64) -> Result<Texture, ImageFallback> {
        let Some(entry) = self.entries.get_mut(&ImageKey { context_id, frame_id }) else {
            return Err(ImageFallback::Missing);
        };
        self.clock += 1;
        entry.last_drawn = self.clock;
        entry.drawn_at = Instant::now();
        let texture = entry.texture.clone();
        self.counters.draws += u64::from(texture.is_ok());
        texture
    }

    /// Puts pixels that the host lent into the texture of the frame, and answers the texture. `run_waiting_draws` runs
    /// the draws that wait in painters, which borrows the renderer.
    pub fn draw_lent(
        &mut self,
        renderer: &RefCell<Renderer>,
        device: &wgpu::Device,
        context_id: u64,
        frame_id: u64,
        pixels: &FfiImageFramePixels,
        run_waiting_draws: &dyn Fn(),
    ) -> Result<Texture, ImageFallback> {
        let key = ImageKey { context_id, frame_id };
        let mut parts = Vec::new();
        let texture = self.fill(renderer, device, key, pixels, run_waiting_draws, &mut parts);
        self.clock += 1;
        self.counters.draws += u64::from(texture.is_ok() || !parts.is_empty());
        self.entries.insert(
            key,
            ImageEntry {
                pixels_id: pixels.id,
                texture: texture.clone(),
                parts,
                color_space: renderer_color_space(&pixels.color_space).unwrap_or_default(),
                last_drawn: self.clock,
                drawn_at: Instant::now(),
            },
        );
        texture
    }

    /// The textures of the parts of a frame with a side longer than a texture can be, see `ImageEntry::parts`, after a
    /// draw of the frame took its texture.
    pub fn parts(&self, context_id: u64, frame_id: u64) -> Vec<(Texture, IntRect)> {
        self.entries
            .get(&ImageKey { context_id, frame_id })
            .map_or_else(Vec::new, |entry| entry.parts.clone())
    }

    fn fill(
        &mut self,
        renderer: &RefCell<Renderer>,
        device: &wgpu::Device,
        key: ImageKey,
        pixels: &FfiImageFramePixels,
        run_waiting_draws: &dyn Fn(),
        parts: &mut Vec<(Texture, IntRect)>,
    ) -> Result<Texture, ImageFallback> {
        use ImageFramePixelFormat as F;
        let (alpha, red_first) = match pixels.format {
            F::Bgra8888Premultiplied => (AlphaType::Premultiplied, false),
            F::Bgra8888Unpremultiplied => (AlphaType::Unpremultiplied, false),
            // NB: The decoders of the page write 255 into the fourth byte, which Skia then copies as alpha.
            F::Bgrx8888 => (AlphaType::Opaque, false),
            F::Rgba8888Premultiplied => (AlphaType::Premultiplied, true),
            F::Rgba8888Unpremultiplied => (AlphaType::Unpremultiplied, true),
            F::Rgbx8888 => (AlphaType::Opaque, true),
            F::Other => return Err(ImageFallback::Format),
        };
        let color_space = renderer_color_space(&pixels.color_space).ok_or(ImageFallback::ColorSpace)?;
        let (Ok(width), Ok(height)) = (u32::try_from(pixels.size.width), u32::try_from(pixels.size.height)) else {
            return Err(ImageFallback::Missing);
        };
        if width == 0 || height == 0 || pixels.data.is_null() || pixels.stride < width as usize * 4 {
            return Err(ImageFallback::Missing);
        }
        let bytes = u64::from(width) * u64::from(height) * 4;
        let max_side = renderer.borrow().max_texture_size();
        if bytes > LARGEST_IMAGE_BYTES {
            return Err(ImageFallback::TooLarge);
        }
        let in_parts = width > max_side || height > max_side;
        let length = pixels.stride * (height as usize - 1) + width as usize * 4;
        // SAFETY: The host lends the pixels of the frame, every row of them, until this call returns, and the copy for
        //         the GPU below is made before that.
        let lent = unsafe { ak::slice_from_raw_parts(pixels.data, length) };
        // The renderer takes blue first, so pixels with red first are copied with the two swapped.
        let swapped;
        let (data, stride) = if red_first {
            swapped = blue_first_copy(lent, pixels.stride, width as usize, height as usize);
            (&swapped[..], width as usize * 4)
        } else {
            (lent, pixels.stride)
        };

        let start = Instant::now();
        if in_parts {
            self.entries.remove(&key);
            self.make_room(bytes, run_waiting_draws);
            *parts = make_parts(
                renderer,
                device,
                (width, height),
                max_side,
                alpha,
                &color_space,
                data,
                stride,
            )?;
            self.counters.uploads += parts.len() as u64;
            self.counters.upload_bytes += bytes;
            self.counters.uploading += start.elapsed();
            return Err(ImageFallback::TooLarge);
        }
        let same_texture = self.entries.get(&key).and_then(|entry| {
            entry
                .texture
                .as_ref()
                .ok()
                .filter(|texture| {
                    texture.width() == width
                        && texture.height() == height
                        && texture.alpha_type() == alpha
                        && entry.color_space == color_space
                })
                .cloned()
        });
        let texture = match same_texture {
            Some(texture) => {
                // The new pixels land before the next render, so the draws that read the old ones run first.
                run_waiting_draws();
                renderer
                    .borrow_mut()
                    .update_image(&texture, data, stride)
                    .map_err(|_| ImageFallback::Missing)?;
                self.counters.updates += 1;
                texture
            }
            None => {
                self.entries.remove(&key);
                self.make_room(bytes, run_waiting_draws);
                let scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
                let texture = renderer
                    .borrow_mut()
                    .create_image(width, height, alpha, &color_space, data, stride);
                // A native backend answers at once.
                let created = matches!(
                    std::pin::pin!(scope.pop()).poll(&mut Context::from_waker(Waker::noop())),
                    Poll::Ready(None)
                );
                let texture = match texture {
                    Ok(texture) if created => texture,
                    Err(ImageError::TooLarge) => return Err(ImageFallback::TooLarge),
                    Err(ImageError::Invalid) => return Err(ImageFallback::Missing),
                    Ok(_) => return Err(ImageFallback::TextureCreationFailed),
                };
                self.counters.uploads += 1;
                texture
            }
        };
        self.counters.upload_bytes += bytes;
        self.counters.uploading += start.elapsed();
        Ok(texture)
    }

    /// Drops the textures drawn least recently, but none drawn in the current frame, until `bytes` more fit the budget.
    fn make_room(&mut self, bytes: u64, run_waiting_draws: &dyn Fn()) {
        let mut used = self.usage().1;
        if used + bytes <= IMAGE_TEXTURE_BUDGET_BYTES {
            return;
        }
        // The memory of a texture goes once no draw that waits holds it.
        run_waiting_draws();
        self.eviction_order.clear();
        self.eviction_order.extend(
            self.entries
                .iter()
                .filter(|(_, entry)| entry.texture.is_ok() && entry.last_drawn <= self.frame_start)
                .map(|(key, entry)| (entry.last_drawn, *key)),
        );
        self.eviction_order.sort_unstable_by_key(|(last_drawn, _)| *last_drawn);
        for (_, key) in &self.eviction_order {
            if used + bytes <= IMAGE_TEXTURE_BUDGET_BYTES {
                break;
            }
            let Some(entry) = self.entries.remove(key) else {
                continue;
            };
            let freed = entry.texture.map_or(0, |texture| texture.memory_bytes());
            used -= freed;
            self.counters.evictions += 1;
            self.counters.evicted_bytes += freed;
        }
    }

    /// Drops the textures of the frames that the context no longer draws: those of its page other than these, or all.
    pub fn keep_only(&mut self, context_id: u64, frame_ids: Option<&[u64]>) {
        let mut forgotten = 0;
        self.entries.retain(|key, entry| {
            let keeps = key.context_id != context_id || frame_ids.is_some_and(|ids| ids.contains(&key.frame_id));
            forgotten += u64::from(!keeps && entry.texture.is_ok());
            keeps
        });
        self.counters.forgotten += forgotten;
    }

    /// Starts a frame: the textures drawn so far can go for the budget.
    pub fn end_frame(&mut self) -> ImageCounters {
        if self.clock > self.frame_start {
            self.drawing_frame_start = self.frame_start;
        }
        self.frame_start = self.clock;
        std::mem::take(&mut self.counters)
    }

    /// Drops the textures that no draw read for `UNUSED_TEXTURE_KEEP_TIME`.
    pub fn drop_unused(&mut self, now: Instant) {
        self.release(|entry| now.duration_since(entry.drawn_at) >= UNUSED_TEXTURE_KEEP_TIME);
    }

    /// Drops the textures that the last frame with draws of images did not read, for a renderer that is idle.
    pub fn release_idle(&mut self) {
        let kept_from = self.drawing_frame_start;
        self.release(|entry| entry.last_drawn <= kept_from);
    }

    /// Drops the textures of the entries that `drops` answers true for. The draws that wait in painters keep those that
    /// they read until they run.
    fn release(&mut self, drops: impl Fn(&ImageEntry) -> bool) {
        let (mut released, mut released_bytes) = (0, 0);
        self.entries.retain(|_, entry| {
            if !entry.holds_textures() || !drops(entry) {
                return true;
            }
            released += 1;
            released_bytes += entry.texture.as_ref().map_or(0, Texture::memory_bytes);
            released_bytes += entry
                .parts
                .iter()
                .map(|(texture, _)| texture.memory_bytes())
                .sum::<u64>();
            false
        });
        self.counters.released += released;
        self.counters.released_bytes += released_bytes;
    }

    /// The textures, each with the slot that `replace_texture()` takes.
    pub fn textures(&self) -> Vec<(ImageSlot, Texture)> {
        self.entries
            .iter()
            .filter_map(|(key, entry)| Some((ImageSlot(*key), entry.texture.as_ref().ok()?.clone())))
            .collect()
    }

    /// Puts a texture with the same texels in place of that of the slot, as one in new memory.
    pub fn replace_texture(&mut self, slot: ImageSlot, texture: Texture) {
        if let Some(Ok(held)) = self.entries.get_mut(&slot.0).map(|entry| &mut entry.texture) {
            *held = texture;
        }
    }

    /// The textures and the bytes of GPU memory that they take, with their mip levels.
    pub fn usage(&self) -> (usize, u64) {
        self.entries
            .values()
            .flat_map(|entry| {
                entry
                    .texture
                    .as_ref()
                    .ok()
                    .into_iter()
                    .chain(entry.parts.iter().map(|part| &part.0))
            })
            .fold((0, 0), |(count, bytes), texture| {
                (count + 1, bytes + texture.memory_bytes())
            })
    }
}

/// The textures of the parts of a frame of `width` by `height` pixels, each at most `max_side` on a side, with the pixels
/// of the frame that each holds.
#[allow(clippy::too_many_arguments)]
fn make_parts(
    renderer: &RefCell<Renderer>,
    device: &wgpu::Device,
    (width, height): (u32, u32),
    max_side: u32,
    alpha: AlphaType,
    color_space: &ColorSpace,
    data: &[u8],
    stride: usize,
) -> Result<Vec<(Texture, IntRect)>, ImageFallback> {
    let mut parts = Vec::new();
    for y in (0..height).step_by(max_side as usize) {
        for x in (0..width).step_by(max_side as usize) {
            let (part_width, part_height) = ((width - x).min(max_side), (height - y).min(max_side));
            let first = y as usize * stride + x as usize * 4;
            let scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
            let texture =
                renderer
                    .borrow_mut()
                    .create_image(part_width, part_height, alpha, color_space, &data[first..], stride);
            // A native backend answers at once.
            let created = matches!(
                std::pin::pin!(scope.pop()).poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(None)
            );
            let texture = match texture {
                Ok(texture) if created => texture,
                Err(ImageError::Invalid) => return Err(ImageFallback::Missing),
                _ => return Err(ImageFallback::TextureCreationFailed),
            };
            let rect = IntRect::new(x as i32, y as i32, part_width as i32, part_height as i32);
            parts.push((texture, rect));
        }
    }
    Ok(parts)
}

/// The color space of the renderer that converts to sRGB as Skia converts from the color space that the host describes,
/// or None where the renderer has no such color space.
pub fn renderer_color_space(color_space: &FfiColorSpace) -> Option<ColorSpace> {
    let [g, a, b, c, d, e, f] = color_space.transfer;
    let transfer = match color_space.kind {
        ColorSpaceKind::Srgb => return Some(ColorSpace::Srgb),
        ColorSpaceKind::Parametric => TransferFunction::Parametric(ParametricCurve { g, a, b, c, d, e, f }),
        ColorSpaceKind::Pq => TransferFunction::Pq { white: a },
        ColorSpaceKind::Hlg => TransferFunction::Hlg {
            white: a,
            peak: b,
            system_gamma: c,
        },
        ColorSpaceKind::Other => return None,
    };
    Some(ColorSpace::Rgb {
        to_xyz_d50: color_space.to_xyz_d50,
        transfer,
    })
}

/// A copy of the rows of pixels with the first and the third byte of each pixel swapped, without padding.
fn blue_first_copy(pixels: &[u8], stride: usize, width: usize, height: usize) -> Vec<u8> {
    let mut copy = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        let start = row * stride;
        for pixel in pixels[start..start + width * 4].as_chunks::<4>().0 {
            copy.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    copy
}
