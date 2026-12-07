/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The textures that the GPU painter draws the frames of videos from.
//!
//! The cache keeps one texture for each video sink that the page of a context draws, by the context and the handle of
//! the sink, with the identity of the frame that the texture holds. At each draw, the host answers the identity of the
//! frame that the sink shows now. Where it differs, the host lends the planes of the new frame for the call. The
//! renderer uploads them and converts them into the texture on the GPU, see video.rs of the renderer. A frame of the
//! same size and color space goes into the same texture, so a video that plays makes no new textures.
//!
//! The conversion follows the Skia player, which converts the samples to R'G'B' and draws the result as an image: the
//! matrix of the code point, BT.709 for a matrix that the player does not know, and the color space that Skia gives the
//! code points of the primaries and of the transfer characteristics, which draws convert to sRGB after the filter. A
//! subsampled chroma plane is interpolated between its samples, which lie where `ChromaSiting::VIDEO` puts them, see
//! video.rs of the renderer. A frame of PQ or HLG maps its light into SDR first, see `ToneMap` of the renderer.
//!
//! A frame in a surface of a hardware decoder has no planes in memory here. The host makes textures over the planes of
//! the surface on the device of the renderer, which the renderer converts from with no copy: on macOS over the planes
//! of the IOSurface, and with Vulkan an image over each plane of the dma-buf, which a command buffer first in the
//! submission acquires from the decoder, see shared_texture.rs. Each texture holds the frame, so that the decoder does
//! not decode into the surface again, until wgpu destroys the texture, which it does once the GPU is done with the
//! conversion. Where the host makes no such textures, Skia draws the frame.
//!
//! A frame that another key holds already, as the page and a 2D canvas that both draw a video, is drawn from the texture
//! of that key, and is converted once.
//!
//! A texture goes when the context no longer draws its sink, and when the context ends.

use crate::backing_stores::{FfiRendererImage, RendererImage};
use crate::raster_host::{ColorSpaceKind, FfiVideoFramePlanes, FfiVideoPlane};
use crate::surfaces::gpu_composition::counters;
use crate::surfaces::image_textures::renderer_color_space;
use ak::FastHasher;
use compositor_renderer::{
    ChromaSiting, ColorSpace, ImageError, ParametricCurve, Plane, Renderer, Texture, ToneMap, TransferFunction,
    VideoFrame, VideoPlanes, YuvMatrix, wgpu,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// Why the GPU does not draw the frame of a video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoFallback {
    /// The frame is in a surface of a hardware decoder, not in memory.
    Surface,
    /// The planes do not hold the frame, or the renderer does not take its layout.
    Format,
    /// The renderer cannot convert from the color space of the frame as Skia does.
    ColorSpace,
    /// A side is longer than a texture can be.
    TooLarge,
    TextureCreationFailed,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct VideoKey {
    context_id: u64,
    sink: u64,
}

struct VideoEntry {
    /// The identity of the frame that the texture holds, or that could not go into a texture.
    frame_id: u64,
    texture: Result<Texture, VideoFallback>,
    /// The color space of the texels, which draws convert to sRGB: that of the frame, or sRGB after a tone map.
    color_space: ColorSpace,
    /// When the texture was last drawn.
    used: Instant,
}

counters! {
/// What the cache did, since the counters were last taken.
#[derive(Clone, Copy)]
pub struct VideoCounters {
    /// Draws that got a texture.
    pub draws: u64,
    /// Frames converted into textures, of which into new textures and from the planes of surfaces, with the bytes of
    /// the planes that went up and the time that the uploads and the conversions took to record.
    pub frames: u64,
    pub new_textures: u64,
    pub surface_frames: u64,
    pub plane_bytes: u64,
    pub converting: Duration,
    /// Draws of a frame that another key held already, which converted nothing.
    pub shared_frames: u64,
}
}

#[derive(Default)]
pub struct VideoTextures {
    entries: HashMap<VideoKey, VideoEntry, BuildHasherDefault<FastHasher>>,
    counters: VideoCounters,
}

impl VideoTextures {
    /// The identity of the frame that the cache holds for the sink, or 0.
    pub fn held_frame_id(&self, context_id: u64, sink: u64) -> u64 {
        self.entries
            .get(&VideoKey { context_id, sink })
            .map_or(0, |entry| entry.frame_id)
    }

    /// The texture of the sink, whose frame the host answered is the one that the cache holds.
    pub fn draw_held(&mut self, context_id: u64, sink: u64) -> Option<Result<Texture, VideoFallback>> {
        let entry = self.entries.get_mut(&VideoKey { context_id, sink })?;
        entry.used = Instant::now();
        let texture = entry.texture.clone();
        self.counters.draws += u64::from(texture.is_ok());
        Some(texture)
    }

    /// The color space of the texels of a texture of the cache, which draws convert to sRGB.
    pub fn color_space_of(&self, texture: &Texture) -> Option<ColorSpace> {
        self.entries.values().find_map(|entry| match &entry.texture {
            Ok(held) if held.wgpu_texture() == texture.wgpu_texture() => Some(entry.color_space.clone()),
            _ => None,
        })
    }

    /// Drops the textures of the keys that `drops` names that no draw used for the time.
    pub fn drop_unused(&mut self, drops: impl Fn(u64) -> bool, unused_for: Duration) {
        let now = Instant::now();
        self.entries
            .retain(|key, entry| !drops(key.context_id) || now.duration_since(entry.used) < unused_for);
    }

    /// Converts a frame that the host lent into the texture of the sink, and answers the texture. `run_waiting_draws`
    /// runs the draws that wait in painters, which borrows the renderer.
    pub fn draw_lent(
        &mut self,
        renderer: &RefCell<Renderer>,
        device: &wgpu::Device,
        context_id: u64,
        sink: u64,
        frame: &FfiVideoFramePlanes,
        run_waiting_draws: &dyn Fn(),
    ) -> Result<Texture, VideoFallback> {
        // SAFETY: The host hands the textures over the planes of a surface over with the frame.
        let surface_planes = unsafe { adopt_surface_planes(frame) };
        let key = VideoKey { context_id, sink };
        // Another key that holds the frame lends its texture. This key keeps its own, which the next frame goes into,
        // as that one would change the frame of the other key.
        let shared = self.entries.iter_mut().find_map(|(other, entry)| {
            (other.sink == sink && *other != key && entry.frame_id == frame.frame_id)
                .then_some(entry)
                .and_then(|entry| {
                    entry.used = Instant::now();
                    entry.texture.clone().ok()
                })
        });
        if let Some(texture) = shared {
            self.counters.draws += 1;
            self.counters.shared_frames += 1;
            return Ok(texture);
        }
        let texture = self.fill(renderer, device, key, frame, surface_planes, run_waiting_draws);
        self.counters.draws += u64::from(texture.is_ok());
        self.entries.insert(
            key,
            VideoEntry {
                frame_id: frame.frame_id,
                texture: texture.clone(),
                color_space: color_of(frame).map_or(ColorSpace::Srgb, |(color_space, tone_map)| match tone_map {
                    Some(_) => ColorSpace::Srgb,
                    None => color_space,
                }),
                used: Instant::now(),
            },
        );
        texture
    }

    fn fill(
        &mut self,
        renderer: &RefCell<Renderer>,
        device: &wgpu::Device,
        key: VideoKey,
        frame: &FfiVideoFramePlanes,
        surface_planes: Option<[RendererImage; 2]>,
        run_waiting_draws: &dyn Fn(),
    ) -> Result<Texture, VideoFallback> {
        let surface_planes = surface_planes.filter(|_| !frame.in_memory);
        if !frame.in_memory && surface_planes.is_none() {
            return Err(VideoFallback::Surface);
        }
        let (Ok(width), Ok(height)) = (u32::try_from(frame.size.width), u32::try_from(frame.size.height)) else {
            return Err(VideoFallback::Format);
        };
        if frame.in_memory && frame.planes.iter().any(|plane| plane.data.is_null()) {
            return Err(VideoFallback::Format);
        }
        let (color_space, tone_map) = color_of(frame).ok_or(VideoFallback::ColorSpace)?;
        let start = Instant::now();
        // SAFETY: The host lends the planes, with their sizes, until this call returns, and the copies for the GPU
        //         below are made before that.
        let plane = |plane: &FfiVideoPlane| Plane {
            data: unsafe { ak::slice_from_raw_parts(plane.data, plane.size) },
            stride: plane.stride,
        };
        let (surface_textures, mut acquire) = match surface_planes {
            Some(images) => {
                let textures = wrap_surface_planes(device, images, frame, width, height)?;
                let acquire = acquire_surface_planes(device, &textures)?;
                (Some(textures), acquire)
            }
            None => (None, None),
        };
        // A conversion from the planes of a surface goes into the next submission, after the command buffer that
        // acquires them.
        let mut acquire_before_conversion = |renderer: &mut Renderer| {
            if let Some(acquire) = acquire.take() {
                renderer.put_first(acquire);
            }
        };
        let planes = match &surface_textures {
            Some([y, uv]) => VideoPlanes::BiplanarTextures { y, uv },
            None => VideoPlanes::Planar {
                y: plane(&frame.planes[0]),
                u: plane(&frame.planes[1]),
                v: plane(&frame.planes[2]),
            },
        };
        let video_frame = VideoFrame {
            width,
            height,
            bit_depth: u32::from(frame.bit_depth),
            subsampling_x: frame.subsampling_x,
            subsampling_y: frame.subsampling_y,
            // The host does not tell where the chroma samples lie, so they lie where H.264 and H.265 put them when a
            // stream does not say: co-sited along x and centered along y.
            chroma_siting: ChromaSiting::VIDEO,
            planes,
            matrix: matrix_of(frame.matrix_coefficients),
            full_range: frame.full_range,
            color_space: &color_space,
            tone_map,
        };
        let held = self
            .entries
            .get(&key)
            .and_then(|entry| entry.texture.as_ref().ok())
            .filter(|texture| texture.width() == width && texture.height() == height)
            .cloned();
        // The new frame lands before the next render, so the draws that read the frame before run first.
        run_waiting_draws();
        let updated = held.filter(|texture| {
            let mut renderer = renderer.borrow_mut();
            let updated = renderer.update_video_frame(texture, &video_frame).is_ok();
            if updated {
                acquire_before_conversion(&mut renderer);
            }
            updated
        });
        let texture = match updated {
            Some(texture) => texture,
            None => {
                self.entries.remove(&key);
                let scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
                let texture = {
                    let mut renderer = renderer.borrow_mut();
                    let texture = renderer.create_video_frame(&video_frame);
                    if texture.is_ok() {
                        acquire_before_conversion(&mut renderer);
                    }
                    texture
                };
                // A native backend answers at once.
                let created = matches!(
                    std::pin::pin!(scope.pop()).poll(&mut Context::from_waker(Waker::noop())),
                    Poll::Ready(None)
                );
                let texture = match texture {
                    Ok(texture) if created => texture,
                    Err(ImageError::TooLarge) => return Err(VideoFallback::TooLarge),
                    Err(ImageError::Invalid) => return Err(VideoFallback::Format),
                    Ok(_) | Err(ImageError::TooManyTextures) => return Err(VideoFallback::TextureCreationFailed),
                };
                self.counters.new_textures += 1;
                texture
            }
        };
        // The textures over the planes of a surface go now, and wgpu lets go of them once the GPU is done with them.
        drop(surface_textures);
        self.counters.frames += 1;
        if !frame.in_memory {
            self.counters.surface_frames += 1;
            self.counters.converting += start.elapsed();
            return Ok(texture);
        }
        let sample = if frame.bit_depth > 8 { 2 } else { 1 };
        let chroma = |size: i32, subsampled: bool| (size as u64 + u64::from(subsampled)) >> u64::from(subsampled);
        let chroma_samples =
            chroma(frame.size.width, frame.subsampling_x) * chroma(frame.size.height, frame.subsampling_y);
        self.counters.plane_bytes += (u64::from(width) * u64::from(height) + 2 * chroma_samples) * sample;
        self.counters.converting += start.elapsed();
        Ok(texture)
    }

    /// Drops the textures of the sinks that the context no longer draws: those of its page other than these, or all.
    pub fn keep_only(&mut self, context_id: u64, sinks: Option<&[u64]>) {
        self.entries
            .retain(|key, _| key.context_id != context_id || sinks.is_some_and(|sinks| sinks.contains(&key.sink)));
    }

    pub fn end_frame(&mut self) -> VideoCounters {
        std::mem::take(&mut self.counters)
    }

    /// The textures and the bytes of GPU memory that they take.
    pub fn usage(&self) -> (usize, u64) {
        self.entries
            .values()
            .filter_map(|entry| entry.texture.as_ref().ok())
            .fold((0, 0), |(count, bytes), texture| {
                (count + 1, bytes + texture.memory_bytes())
            })
    }
}

/// Takes over the textures that the host made over the planes of a surface, both or none.
///
/// # Safety
///
/// The images of the frame must be handed over with their release functions, or null.
unsafe fn adopt_surface_planes(frame: &FfiVideoFramePlanes) -> Option<[RendererImage; 2]> {
    let [y, uv] = frame.surface_planes.each_ref().map(|image| {
        let image = FfiRendererImage {
            image: image.image,
            owner: image.owner,
            release: image.release,
        };
        // SAFETY: As the caller says.
        unsafe { RendererImage::adopt(image) }
    });
    Some([y?, uv?])
}

/// Wraps the textures that the host made over the plane of Y and the plane of U and V of a surface, as the renderer
/// takes them: a byte of a sample in each channel.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android"
))]
fn wrap_surface_planes(
    device: &wgpu::Device,
    [y, uv]: [RendererImage; 2],
    frame: &FfiVideoFramePlanes,
    width: u32,
    height: u32,
) -> Result<[wgpu::Texture; 2], VideoFallback> {
    use crate::surfaces::shared_texture::wrap_video_plane;
    let (luma_format, chroma_format) = if frame.bit_depth > 8 {
        (wgpu::TextureFormat::Rg8Unorm, wgpu::TextureFormat::Rgba8Unorm)
    } else {
        (wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm)
    };
    let chroma = |size: u32, subsampled: bool| (size + u32::from(subsampled)) >> u32::from(subsampled);
    let failed = |_| VideoFallback::TextureCreationFailed;
    Ok([
        wrap_video_plane(device, y, luma_format, width, height).map_err(failed)?,
        wrap_video_plane(
            device,
            uv,
            chroma_format,
            chroma(width, frame.subsampling_x),
            chroma(height, frame.subsampling_y),
        )
        .map_err(failed)?,
    ])
}

/// The host makes no textures over the surfaces of hardware decoders on other platforms.
#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android"
)))]
fn wrap_surface_planes(
    _: &wgpu::Device,
    _: [RendererImage; 2],
    _: &FfiVideoFramePlanes,
    _: u32,
    _: u32,
) -> Result<[wgpu::Texture; 2], VideoFallback> {
    Err(VideoFallback::Surface)
}

/// With Vulkan, the command buffer that acquires the textures over the planes of a surface from the decoder, which must
/// go before the conversion in submission order.
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
fn acquire_surface_planes(
    device: &wgpu::Device,
    textures: &[wgpu::Texture; 2],
) -> Result<Option<wgpu::CommandBuffer>, VideoFallback> {
    crate::surfaces::shared_texture::acquire_video_planes(device, textures)
        .map(Some)
        .ok_or(VideoFallback::TextureCreationFailed)
}

/// Other backends read the textures with no command first.
#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "android")))]
fn acquire_surface_planes(
    _: &wgpu::Device,
    _: &[wgpu::Texture; 2],
) -> Result<Option<wgpu::CommandBuffer>, VideoFallback> {
    Ok(None)
}

/// The matrix of the MatrixCoefficients of ITU-T H.273, as the player takes it: BT.709 for one that it does not know.
fn matrix_of(code: u8) -> YuvMatrix {
    let (kr, kb) = match code {
        0 => return YuvMatrix::Identity,
        4 => (0.30, 0.11),
        5 | 6 => (0.299, 0.114),
        7 => (0.212, 0.087),
        9 | 10 => (0.2627, 0.0593),
        _ => (0.2126, 0.0722),
    };
    YuvMatrix::Coefficients { kr, kb }
}

/// The color space of the R'G'B' values of the frame, and the tone map of a frame of PQ or HLG, as the player converts
/// them. None where the renderer has no such color space.
fn color_of(frame: &FfiVideoFramePlanes) -> Option<(ColorSpace, Option<ToneMap>)> {
    let space = &frame.color_space;
    // The light of the brightest pixel of the content, which the player takes as 1000 cd/m² where the frame does not
    // tell it.
    let peak = if frame.peak_luminance > 0.0 {
        frame.peak_luminance
    } else {
        1000.0
    };
    match space.kind {
        ColorSpaceKind::Pq => {
            // The player puts SDR white at 100 cd/m², and encodes the mapped light as SDR video is encoded.
            const WHITE: f32 = 100.0;
            let color_space = ColorSpace::Rgb {
                to_xyz_d50: space.to_xyz_d50,
                transfer: TransferFunction::Pq { white: WHITE },
            };
            let tone_map = ToneMap {
                headroom: ak::math::log2(peak / WHITE),
                encoding: ParametricCurve::gamma(2.4),
            };
            Some((color_space, Some(tone_map)))
        }
        ColorSpaceKind::Hlg => {
            let color_space = renderer_color_space(space)?;
            let white = space.transfer[1];
            let tone_map = ToneMap {
                headroom: ak::math::log2(peak / white),
                encoding: ParametricCurve::SRGB,
            };
            Some((color_space, Some(tone_map)))
        }
        _ => Some((renderer_color_space(space)?, None)),
    }
}
