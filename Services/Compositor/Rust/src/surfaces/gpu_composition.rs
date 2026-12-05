/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Composition of surfaces through wgpu.
//!
//! With wgpu painting, a surface keeps its pixels in memory, where Skia paints them, and gets a texture the first time
//! a GPU draw uses it. A store that the presentation shows from GPU memory is the other way round: it is made with a
//! texture that the presentation shares, see shared_texture.rs, and has pixels in memory only while C++ needs them.
//! `CurrentPixels` tells which side holds the current pixels of a surface with a texture. These rules keep both sides
//! right, whatever order the GPU draws and the Skia paints come in:
//!
//! 1. A GPU draw needs the current pixels in the texture of its source and of its target. Where a texture is stale, the
//!    draw uploads the pixels from memory first, but not for a target whose every pixel it replaces. After the draw,
//!    only the texture of the target is current.
//! 2. Before C++ reads the pixels in memory, as when Skia draws the surface into another one, memory must be current.
//!    Where only the texture is current, it is read back.
//! 3. Before C++ writes the pixels in memory, as when Skia paints into the surface, memory must be current, as in rule
//!    2. After the write, only memory is current.
//! 4. A clear runs on each side that holds the current pixels, so it needs no transfer.
//! 5. A flush and the submission of a frame need the current pixels where whoever shows the surface reads them: in
//!    memory, as in rule 2, or for a surface shown from its texture, in the texture, as in rule 1. The surface of the
//!    frame of a context that its parent draws is not flushed so: the parent reads it as any other source, under rules
//!    1 and 2.
//! 6. A surface shown from its texture has no pixels in memory of its own: rules 2 and 3 read the texture back into
//!    memory that is otherwise empty, which makes a temporary copy. Once the texture alone is current again, after a
//!    GPU draw or after rule 5 uploads a copy that C++ wrote, the memory of the copy goes back to the system.
//! 7. The submission of a frame shown from its texture hands the texture to the presentation. GPU work on the texture
//!    takes it back first. A read back of a texture that is handed off takes it back and hands it off again.
//!
//! Where the memory of a surface is its texture, as an IOSurface on macOS is, rules 1, 2, 3 and 6 copy nothing. So
//! that the GPU and C++ never touch the memory at the same time, C++ waits before it touches the memory until the GPU
//! is done with the work that used the texture since C++ last waited, which rules 2 and 3 submit first.
//!
//! The GPU work of these rules and of the painters does not go to the GPU at once. The renderer records it into one
//! pending frame, in the order of the calls, see frame.rs of the renderer. These rules tell when it is submitted:
//!
//! 8. The take-back of rule 7 goes first in the next submission, and the hand-off goes last in the submission that
//!    it makes. So a frame that draws only into its store, as a frame that only scrolls does, is one submission: the
//!    take-back, all draws, and the hand-off.
//! 9. What needs the results of the GPU submits first: a read back of rules 2 and 3 and of the painters, a flush of a
//!    surface, after which C++ reads it, and the submission of a frame, after which the presentation is told that the
//!    frame is done once the GPU is done with that submission. Where the device can export sync files, the submission
//!    of a frame signals a semaphore, which C++ waits for as a file, see `FrameSignal` in shared_texture.rs. Else C++
//!    polls the device until wgpu reports that the work is done.
//! 10. A paint into a tile does not submit, nor does any other work: a frame that rasters tiles is one submission
//!     too, besides those of rule 9. A submission after each paint into a tile lets the GPU draw a tile while the CPU
//!     paints the next one, but each submission takes GPU time of its own, and on the pages that were measured that
//!     cost more than the earlier start saved.
//!
//! The pixels in memory of a surface that the Compositor makes with wgpu painting take no memory until they are written,
//! see `PaintingSurface::create_with_discardable_pixels()`. So a surface that only the GPU draws, as most tiles, has
//! no pixels in memory at all. Rule 6 gives the memory of a surface shown from its texture back at once. For other
//! surfaces with a texture:
//!
//! 11. Where the texture holds the current pixels, and neither C++ nor a read back touched the memory since the last
//!     sweep, which runs at the end of a frame at most every `MEMORY_SWEEP_INTERVAL`, the memory goes back to the
//!     system, and only the texture is current. A surface that Skia paints or reads in each frame is never swept, so
//!     its memory is not given back and taken again in each frame.
//!
//! C++ calls `compositor_painting_surface_skia_surface_for_reading()` or `..._for_writing()` before it touches the pixels
//! in memory, which apply rules 2 and 3. A use of the canvas only for its matrix, its clip and its save stack does not
//! go through them, and neither does the Skia clear of rule 4, which this module tracks itself.
//!
//! A GPU draw takes the matrix and the clip from the Skia canvas of the target, so both sides always draw with the same
//! state. A draw that the GPU cannot do as Skia does falls back to Skia, under rules 2 and 3.
//!
//! A painting goes through a painter of the GPU, see gpu_painter.rs, which holds a list of GPU draws until it renders
//! them. So that rule 1 holds for these draws too, the draws that open painters hold run before any other GPU work and
//! before any transfer of the pixels of a surface. Where the painter gives the paint up, Skia paints the whole target
//! under rules 2 and 3, see `GpuComposition::paint()`.
//!
//! A surface with a texture also keeps a rect outside which the side that is not current holds the current pixels too.
//! The transfers of rules 1, 2 and 3 copy only that rect. It is the whole surface, except where the native player of a
//! 2D canvas knows which pixels its draws changed, see canvas_player.rs. That player also moves the pixels of only the
//! draws that Skia does for it, see `begin_canvas_skia_draws()`.
//!
//! The surface of a 2D canvas can hold pixels that differ from those of other surfaces, see `CanvasPixels`. Only its
//! native player gives it a texture for them, and the transfers copy them as they are. For a canvas that scripts read
//! often, the player starts a read back of the pixels that only the texture holds after each batch of its draws, which
//! rules 2 and 3 then finish, see `start_canvas_read_back()`.

use crate::backing_stores::RendererImage;
use crate::raster_host::{
    ColorSpaceKind, FfiCanvasState, FfiColorSpace, FfiGlyphRun, FfiGlyphRunFont, FfiImageFramePixels, FfiRasterHost,
    FfiSurfacePixels, FfiVideoFramePlanes, GlyphRunDrawing, PaintingResources, SurfaceBlend, SurfaceSampling,
    paint_through_host,
};
use crate::surfaces::canvas_player::{CanvasCounters, CanvasDrawList, render_canvas_draw_list};
use crate::surfaces::glyph_masks::{GLYPH_RECORD_SIZE, GlyphCache, GlyphCounters, PlacedMask, RunFallback, RunToPlace};
use crate::surfaces::gpu_painter::{
    DrawList, GpuPainter, PainterCounters, PainterLists, WholeSkiaPaint, target_texture_is_current,
};
use crate::surfaces::gradient_draws::{GradientCache, GradientCounters};
use crate::surfaces::image_draws::scale_translate_transform;
use crate::surfaces::image_textures::{
    IMAGE_TEXTURE_BUDGET_BYTES, ImageCounters, ImageFallback, ImageTextures, renderer_color_space,
};
use crate::surfaces::native_clips::NativeClip;
use crate::surfaces::paint_check::PaintCheck;
use crate::surfaces::painter_calls;
use crate::surfaces::painting_surface::{PaintingSurface, PixelRange};
use crate::surfaces::path_coverage::{CoverageCounters, PathCoverages};
use crate::surfaces::shape_draws::{to_gpu_float_rect, to_gpu_int_rect};
use crate::surfaces::shared_texture::{FrameSignal, SharedTexture, SharedTextures, WorkDoneFile};
use crate::surfaces::tile_rasters::TileRasters;
use crate::surfaces::video_textures::{VideoCounters, VideoFallback, VideoTextures};
use compositor_renderer::device::GpuDevice;
use compositor_renderer::{
    BlendMode, Clip, ClipElement, ColorSpace, Draw, Filter, FrameCounters, ParametricCurve, PendingReadBack, Rect,
    Renderer, TargetPart, Texture, TransferFunction, Transform, wgpu,
};
use libcompositing_rust::host::FfiRasterPainter;
use libgfx_rust::font::FontFacts;
use libgfx_rust::path::Path;
use libgfx_rust::{AffineTransform, Color, IntRect, IntSize};
use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt::Write;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// Which side of a surface with a texture holds the current pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurrentPixels {
    InMemory,
    InTexture,
    InBoth,
}

/// How the pixels of the surface of a 2D canvas differ from those of other surfaces, which are BGRA with premultiplied
/// alpha in sRGB. The texture holds the bytes that memory holds, so the transfers copy them as they are, and the readers
/// of the texture follow these.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CanvasPixels {
    /// The canvas has no alpha. Skia starts it in opaque black, and then draws, presents and draws it into other
    /// canvases as any other, with the alpha that its draws left in memory, which only an operator that clears can
    /// make less than 1. Its reads and putImageData() take the bytes in memory as they are: without a change of the
    /// alpha and without premultiplication.
    pub opaque: bool,
    /// The rows of the map from linear light to XYZ D50 of a color space other than sRGB whose transfer function is
    /// that of sRGB, as display-p3, or linear. The draws into the canvas convert to it, and its readers from it.
    pub to_xyz_d50: Option<[[f32; 3]; 3]>,
    /// The transfer function of that color space is linear, as of srgb-linear: the canvas holds linear light.
    pub linear: bool,
}

impl CanvasPixels {
    pub fn is_plain(&self) -> bool {
        !self.opaque && self.to_xyz_d50.is_none()
    }

    /// The pixels as the host describes them, or None for a color space whose transfer function is neither that of sRGB
    /// nor linear.
    fn of(pixels: &FfiSurfacePixels) -> Option<Self> {
        let transfer = &pixels.color_space.transfer;
        let (to_xyz_d50, linear) = match pixels.color_space.kind {
            ColorSpaceKind::Srgb => (None, false),
            ColorSpaceKind::Parametric if has_srgb_curve(transfer) => (Some(pixels.color_space.to_xyz_d50), false),
            ColorSpaceKind::Parametric if has_linear_curve(transfer) => (Some(pixels.color_space.to_xyz_d50), true),
            _ => return None,
        };
        Some(Self {
            opaque: pixels.opaque,
            to_xyz_d50,
            linear,
        })
    }

    /// The transfer function of the color space, or None for that of sRGB.
    pub fn transfer(&self) -> Option<TransferFunction> {
        self.linear.then_some(TransferFunction::Parametric(LINEAR_CURVE))
    }

    /// Whether the pixels are in the same color space as those of the other canvas.
    pub fn same_color_space(&self, other: &Self) -> bool {
        self.to_xyz_d50 == other.to_xyz_d50 && self.linear == other.linear
    }
}

/// The color space in which the renderer reads pixels whose map to XYZ D50 is `source` and whose curve is `transfer`,
/// so that an image draw into a target whose map is `target` (None for sRGB), with the curve of sRGB, converts them to
/// the target: the renderer converts to sRGB, so the map is that of sRGB times the inverse of that of the target times
/// that of the source. None where nothing converts, as the source is in the color space of the target.
pub fn color_space_into(
    source: Option<[[f32; 3]; 3]>,
    transfer: Option<TransferFunction>,
    target: Option<[[f32; 3]; 3]>,
) -> Option<ColorSpace> {
    let srgb = compositor_renderer::srgb_to_xyz_d50();
    let widen = |matrix: [[f32; 3]; 3]| matrix.map(|row| row.map(f64::from));
    let source = source.map_or(srgb, widen);
    let transfer = transfer.unwrap_or(TransferFunction::Parametric(ParametricCurve::SRGB));
    let map = match target {
        Some(target) => multiply3(&multiply3(&srgb, &invert3(&widen(target))?), &source),
        None => source,
    };
    if transfer == TransferFunction::Parametric(ParametricCurve::SRGB)
        && map
            .iter()
            .flatten()
            .zip(srgb.iter().flatten())
            .all(|(value, srgb)| (value - srgb).abs() < 1e-6)
    {
        return None;
    }
    Some(ColorSpace::Rgb {
        to_xyz_d50: map.map(|row| row.map(|value| value as f32)),
        transfer,
    })
}

/// The color space of the host in which the renderer reads pixels of `color_space`, so that an image draw converts them
/// into a target whose map to XYZ D50 is `target`, see `color_space_into()`. None where the renderer cannot.
fn ffi_color_space_into(color_space: &FfiColorSpace, target: [[f32; 3]; 3]) -> Option<FfiColorSpace> {
    let (source, transfer) = match renderer_color_space(color_space)? {
        ColorSpace::Srgb => (None, None),
        ColorSpace::Rgb { to_xyz_d50, transfer } => (Some(to_xyz_d50), Some(transfer)),
    };
    let ColorSpace::Rgb { to_xyz_d50, transfer } = color_space_into(source, transfer, Some(target))? else {
        return None;
    };
    let (kind, values) = match transfer {
        TransferFunction::Parametric(curve) => (
            ColorSpaceKind::Parametric,
            [curve.g, curve.a, curve.b, curve.c, curve.d, curve.e, curve.f],
        ),
        // The other curves keep their parameters.
        _ => (color_space.kind, color_space.transfer),
    };
    Some(FfiColorSpace {
        kind,
        to_xyz_d50,
        transfer: values,
    })
}

fn multiply3(left: &[[f64; 3]; 3], right: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    std::array::from_fn(|row| std::array::from_fn(|column| (0..3).map(|k| left[row][k] * right[k][column]).sum()))
}

pub(super) fn invert3(m: &[[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let cofactor = |row: usize, column: usize| {
        let (r0, r1) = ((row + 1) % 3, (row + 2) % 3);
        let (c0, c1) = ((column + 1) % 3, (column + 2) % 3);
        m[r0][c0] * m[r1][c1] - m[r0][c1] * m[r1][c0]
    };
    let determinant: f64 = (0..3).map(|column| m[0][column] * cofactor(0, column)).sum();
    if determinant.abs() < 1e-12 || !determinant.is_finite() {
        return None;
    }
    Some(std::array::from_fn(|row| {
        std::array::from_fn(|column| cofactor(column, row) / determinant)
    }))
}

/// The parametric curve of linear light: y = x.
const LINEAR_CURVE: ParametricCurve = ParametricCurve {
    g: 1.0,
    a: 1.0,
    b: 0.0,
    c: 0.0,
    d: 0.0,
    e: 0.0,
    f: 0.0,
};

/// Whether the parameters of a parametric curve are those of linear light, as Skia writes them.
pub fn has_linear_curve(transfer: &[f32; 7]) -> bool {
    transfer
        .iter()
        .zip([1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0])
        .all(|(value, expected)| (value - expected).abs() <= 1e-4)
}

/// Whether the parameters of a parametric curve are those of the curve of sRGB, as Skia writes them.
pub fn has_srgb_curve(transfer: &[f32; 7]) -> bool {
    const SRGB: [f32; 7] = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045, 0.0, 0.0];
    transfer
        .iter()
        .zip(SRGB)
        .all(|(value, expected)| (value - expected).abs() <= 1e-3 * expected.abs().max(1.0))
}

/// Which pixels in memory a surface can get a texture for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TextureFor {
    /// BGRA with premultiplied alpha in sRGB, as every surface but those of 2D canvases has.
    Plain,
    /// The pixels of the native player of a 2D canvas.
    Canvas(CanvasPixels),
    /// Any pixels where the surface has a texture already, else plain ones.
    Existing,
}

/// The part of a surface on the GPU.
#[derive(Default)]
pub enum GpuSide {
    /// No GPU draw used the surface yet.
    #[default]
    None,
    /// The GPU cannot draw the surface, for this reason, so Skia always draws it.
    Unusable(Fallback),
    /// Boxed, so that a surface without a texture stays small.
    Texture(Box<SurfaceTexture>),
}

pub struct SurfaceTexture {
    composition: Rc<GpuComposition>,
    texture: Texture,
    current: CurrentPixels,
    /// Where `InTexture` or `InMemory` holds, the rect outside which the other side holds the current pixels too.
    stale: IntRect,
    /// For a surface shown from its texture, which the presentation shares, see rules 6 and 7.
    shared: Option<SharedTexture>,
    /// The sweep of rule 11 that was next when C++ or a read back last touched the memory. None where the memory was
    /// given back since.
    memory_touched_before_sweep: Option<u64>,
    /// For a surface whose memory is its texture: whether GPU work used the texture since C++ last waited for the GPU.
    gpu_used_memory: bool,
    canvas_pixels: CanvasPixels,
    /// A read back of the rect where memory is stale that runs on the GPU, see `start_canvas_read_back()`.
    pending_read_back: Option<(PendingReadBack, IntRect)>,
}

impl SurfaceTexture {
    pub fn texture(&self) -> &Texture {
        &self.texture
    }
}

/// Why a draw went to Skia instead of the GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// The pixels in memory are not 8-bit BGRA with premultiplied alpha in sRGB.
    PixelFormat,
    /// A side of the surface is longer than a texture of the device can be.
    TooLarge,
    TextureCreationFailed,
    SameSurface,
    /// The source rect is not inside the source.
    SourceRectOutsideSurface,
    /// The clip of the canvas is not one rect.
    ClipNotRect,
    /// The matrix of the canvas does more than translate and scale by positive factors.
    Transform,
}

impl Fallback {
    const ALL: [Self; 7] = [
        Self::PixelFormat,
        Self::TooLarge,
        Self::TextureCreationFailed,
        Self::SameSurface,
        Self::SourceRectOutsideSurface,
        Self::ClipNotRect,
        Self::Transform,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::PixelFormat => "fallback_pixel_format",
            Self::TooLarge => "fallback_too_large",
            Self::TextureCreationFailed => "fallback_texture_creation_failed",
            Self::SameSurface => "fallback_same_surface",
            Self::SourceRectOutsideSurface => "fallback_source_rect_outside_surface",
            Self::ClipNotRect => "fallback_clip_not_rect",
            Self::Transform => "fallback_transform",
        }
    }
}

/// What the core does while a texture is read back, which the counters tell apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activity {
    /// Anything else, as C++ that reads a frame for a snapshot.
    Other,
    PagePaint,
    OverlayPaint,
    /// A clear or a draw that Skia does in place of the GPU.
    SkiaFallback,
    /// A flush, or the submission of a frame.
    Presenting,
}

impl Activity {
    const ALL: [Self; 5] = [
        Self::Other,
        Self::PagePaint,
        Self::OverlayPaint,
        Self::SkiaFallback,
        Self::Presenting,
    ];

    fn readbacks_name(self) -> &'static str {
        match self {
            Self::Other => "readbacks_other",
            Self::PagePaint => "readbacks_in_page_paints",
            Self::OverlayPaint => "readbacks_in_overlay_paints",
            Self::SkiaFallback => "readbacks_in_skia_fallbacks",
            Self::Presenting => "readbacks_to_present",
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Counters {
    gpu_draws: u64,
    gpu_clears: u64,
    /// Recording and submitting the GPU draws and clears.
    render: Duration,
    /// Paints that Skia does whole, in place of a painter of the GPU.
    skia_paints: u64,
    /// Of the outermost paints, without the transfers and the GPU draws that the paints need.
    skia_paint: Duration,
    /// Of the outermost paints through a painter of the GPU, without the transfers and the GPU draws.
    painter_paint: Duration,
    painter: PainterCounters,
    glyphs: GlyphCounters,
    images: ImageCounters,
    videos: VideoCounters,
    coverages: CoverageCounters,
    gradients: GradientCounters,
    /// Of the renders: the clips that their lists set, those of them with a mask, and the bytes of the pages of masks.
    clips: u64,
    clip_masks: u64,
    clip_mask_bytes: u64,
    /// Of the renders: all, the render passes they recorded, and the gradients whose data they uploaded.
    renders: u64,
    render_passes_of_lists: u64,
    gradients_uploaded: u64,
    /// The shadows that they drew, the renders with shadows, the regions and the passes that they made for them, and
    /// the sum of the most bytes of blur pages in use at once in each render.
    shadows: u64,
    renders_with_shadows: u64,
    shadow_regions: u64,
    shadow_passes: u64,
    blur_page_bytes: u64,
    /// Draws that the renderer dropped, as what they needed did not fit.
    dropped_draws: u64,
    skia_clears: u64,
    /// Draws of a surface into another that Skia does in place of the GPU.
    skia_draws: u64,
    uploads: u64,
    /// Uploads of a target that Skia drew into before a GPU draw. Each is an alternation.
    uploads_of_targets: u64,
    upload_bytes: u64,
    upload: Duration,
    /// By what the core does meanwhile, in the order of `Activity::ALL`. All but those to present are alternations.
    readbacks: [u64; Activity::ALL.len()],
    readback_bytes: u64,
    /// With the wait for the GPU.
    readback: Duration,
    /// Read backs of a surface shown from its texture into a temporary copy in memory, which `readbacks` does not count.
    /// Each is an alternation.
    temporary_copies: u64,
    /// Uploads of a temporary copy that C++ wrote, which `uploads` does not count. Each is an alternation.
    temporary_copy_uploads: u64,
    /// Waits for the GPU before C++ touches the memory of a surface whose memory is its texture, with their time. Each
    /// is an alternation.
    gpu_waits: u64,
    gpu_wait: Duration,
    /// Frames handed to the presentation in a texture that it shares.
    frames_from_texture: u64,
    /// Textures that the presentation shares handed to it, and taken back from it, and the time to submit both.
    hand_offs: u64,
    take_backs: u64,
    hand_off: Duration,
    /// In the order of `Fallback::ALL`.
    fallbacks: [u64; Fallback::ALL.len()],
    /// What the renderer recorded and submitted, see frame.rs of the renderer.
    submission: FrameCounters,
    /// Frames whose submission signals a sync file, see rule 9.
    frames_signaled: u64,
    /// Surfaces whose memory went back to the system by rule 11, and the bytes of their pixels.
    memory_given_back: u64,
    memory_given_back_bytes: u64,
    /// Textures that an idle composition moved into fewer blocks of the allocator, their bytes, and the time it took,
    /// see `GpuComposition::move_textures_into_fewer_blocks()`.
    moved_textures: u64,
    moved_texture_bytes: u64,
    texture_moving: Duration,
    /// What the native players of 2D canvases did, see canvas_player.rs.
    canvas: CanvasCounters,
    /// Presents of canvases that copied the pixels on the GPU, and of those, the ones that copied texels without a
    /// render pass.
    present_copies: u64,
    texture_copies: u64,
}

impl Counters {
    fn add(&mut self, other: &Counters) {
        self.gpu_draws += other.gpu_draws;
        self.gpu_clears += other.gpu_clears;
        self.render += other.render;
        self.skia_paints += other.skia_paints;
        self.skia_paint += other.skia_paint;
        self.painter_paint += other.painter_paint;
        self.painter.add(&other.painter);
        self.glyphs.add(&other.glyphs);
        self.images.add(&other.images);
        self.videos.add(&other.videos);
        self.coverages.add(&other.coverages);
        self.gradients.add(&other.gradients);
        self.clips += other.clips;
        self.clip_masks += other.clip_masks;
        self.clip_mask_bytes += other.clip_mask_bytes;
        self.renders += other.renders;
        self.render_passes_of_lists += other.render_passes_of_lists;
        self.gradients_uploaded += other.gradients_uploaded;
        self.shadows += other.shadows;
        self.renders_with_shadows += other.renders_with_shadows;
        self.shadow_regions += other.shadow_regions;
        self.shadow_passes += other.shadow_passes;
        self.blur_page_bytes += other.blur_page_bytes;
        self.dropped_draws += other.dropped_draws;
        self.skia_clears += other.skia_clears;
        self.skia_draws += other.skia_draws;
        self.uploads += other.uploads;
        self.uploads_of_targets += other.uploads_of_targets;
        self.upload_bytes += other.upload_bytes;
        self.upload += other.upload;
        for (count, other) in self.readbacks.iter_mut().zip(other.readbacks) {
            *count += other;
        }
        self.readback_bytes += other.readback_bytes;
        self.readback += other.readback;
        self.temporary_copies += other.temporary_copies;
        self.temporary_copy_uploads += other.temporary_copy_uploads;
        self.gpu_waits += other.gpu_waits;
        self.gpu_wait += other.gpu_wait;
        self.frames_from_texture += other.frames_from_texture;
        self.hand_offs += other.hand_offs;
        self.take_backs += other.take_backs;
        self.hand_off += other.hand_off;
        for (count, other) in self.fallbacks.iter_mut().zip(other.fallbacks) {
            *count += other;
        }
        self.submission.submissions += other.submission.submissions;
        self.submission.render_passes += other.submission.render_passes;
        self.submission.copies += other.submission.copies;
        self.submission.staging_bytes += other.submission.staging_bytes;
        self.submission.buffers_made += other.submission.buffers_made;
        self.submission.data_textures_made += other.submission.data_textures_made;
        self.frames_signaled += other.frames_signaled;
        self.memory_given_back += other.memory_given_back;
        self.memory_given_back_bytes += other.memory_given_back_bytes;
        self.moved_textures += other.moved_textures;
        self.moved_texture_bytes += other.moved_texture_bytes;
        self.texture_moving += other.texture_moving;
        self.canvas.add(&other.canvas);
        self.present_copies += other.present_copies;
        self.texture_copies += other.texture_copies;
    }

    /// The time of the GPU draws and of the transfers.
    fn gpu_work(&self) -> Duration {
        self.render + self.upload + self.readback + self.hand_off + self.gpu_wait
    }

    /// Transfers that a switch between the GPU and Skia on one surface forces.
    fn alternations(&self) -> u64 {
        let readbacks_to_present = self.readbacks[Activity::Presenting as usize];
        self.readbacks.iter().sum::<u64>() - readbacks_to_present
            + self.uploads_of_targets
            + self.temporary_copies
            + self.temporary_copy_uploads
            + self.gpu_waits
    }

    fn to_json(self) -> String {
        let microseconds = |duration: Duration| duration.as_micros() as u64;
        let mut fields = vec![
            ("gpu_draws", self.gpu_draws),
            ("gpu_clears", self.gpu_clears),
            ("render_us", microseconds(self.render)),
            ("skia_paints", self.skia_paints),
            ("skia_paint_us", microseconds(self.skia_paint)),
            ("painter_paint_us", microseconds(self.painter_paint)),
            ("skia_clears", self.skia_clears),
            ("skia_draws", self.skia_draws),
            ("uploads", self.uploads),
            ("uploads_of_targets", self.uploads_of_targets),
            ("upload_bytes", self.upload_bytes),
            ("upload_us", microseconds(self.upload)),
            ("readbacks", self.readbacks.iter().sum()),
            ("readback_bytes", self.readback_bytes),
            ("readback_us", microseconds(self.readback)),
            ("temporary_copies", self.temporary_copies),
            ("temporary_copy_uploads", self.temporary_copy_uploads),
            ("gpu_waits", self.gpu_waits),
            ("gpu_wait_us", microseconds(self.gpu_wait)),
            ("frames_from_texture", self.frames_from_texture),
            ("hand_offs", self.hand_offs),
            ("take_backs", self.take_backs),
            ("hand_off_us", microseconds(self.hand_off)),
            ("alternations", self.alternations()),
            ("clips", self.clips),
            ("clip_masks", self.clip_masks),
            ("clip_mask_bytes", self.clip_mask_bytes),
            ("renders", self.renders),
            ("render_passes_of_lists", self.render_passes_of_lists),
            ("gradients_uploaded", self.gradients_uploaded),
            ("shadows", self.shadows),
            ("renders_with_shadows", self.renders_with_shadows),
            ("shadow_regions", self.shadow_regions),
            ("shadow_passes", self.shadow_passes),
            ("blur_page_bytes", self.blur_page_bytes),
            ("dropped_draws", self.dropped_draws),
            ("submissions", self.submission.submissions),
            ("render_passes", self.submission.render_passes),
            ("staging_copies", self.submission.copies),
            ("staging_bytes", self.submission.staging_bytes),
            ("buffers_made", self.submission.buffers_made),
            ("data_textures_made", self.submission.data_textures_made),
            ("frames_signaled", self.frames_signaled),
            ("memory_given_back", self.memory_given_back),
            ("memory_given_back_bytes", self.memory_given_back_bytes),
            ("moved_textures", self.moved_textures),
            ("moved_texture_bytes", self.moved_texture_bytes),
            ("texture_moving_us", microseconds(self.texture_moving)),
            ("present_copies", self.present_copies),
            ("texture_copies", self.texture_copies),
        ];
        fields.extend(Activity::ALL.map(|activity| (activity.readbacks_name(), self.readbacks[activity as usize])));
        fields.extend(Fallback::ALL.map(|reason| (reason.name(), self.fallbacks[reason as usize])));
        let mut json = String::from("{");
        for (index, (name, value)) in fields.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            let _ = write!(json, "{separator}\"{name}\":{value}");
        }
        let _ = write!(json, ",\"painter\":{}", self.painter.to_json());
        let _ = write!(json, ",\"glyphs\":{}", self.glyphs.to_json());
        let _ = write!(json, ",\"images\":{}", self.images.to_json());
        let _ = write!(json, ",\"videos\":{}", self.videos.to_json());
        let _ = write!(json, ",\"path_coverages\":{}", self.coverages.to_json());
        let _ = write!(json, ",\"gradients\":{}", self.gradients.to_json());
        let _ = write!(json, ",\"canvas\":{}", self.canvas.to_json());
        json.push('}');
        json
    }
}

/// What a render of one draw list holds besides its draws: the bytes of path coverage, the texels of the masks of clips,
/// the texels of the data of clips and of gradients, and about the texels of the regions of shadows. A painter renders
/// its lists before one would hold more than the budget, which keeps well within what the renderer takes, see
/// renderer.rs.
#[derive(Clone, Copy, Debug, Default)]
pub struct ListBudget {
    pub coverage_bytes: usize,
    pub mask_texels: u64,
    pub clip_data_texels: usize,
    pub gradient_texels: usize,
    pub shadow_texels: u64,
}

impl ListBudget {
    pub fn add_clip(&mut self, clip: &NativeClip) {
        self.coverage_bytes += clip.coverage_bytes();
        self.mask_texels += clip.mask_texels();
        self.clip_data_texels += clip.data_texels();
    }

    pub fn add(&mut self, other: &Self) {
        self.coverage_bytes += other.coverage_bytes;
        self.mask_texels += other.mask_texels;
        self.clip_data_texels += other.clip_data_texels;
        self.gradient_texels += other.gradient_texels;
        self.shadow_texels += other.shadow_texels;
    }

    pub fn fits(&self, budget: &Self) -> bool {
        self.coverage_bytes <= budget.coverage_bytes
            && self.mask_texels <= budget.mask_texels
            && self.clip_data_texels <= budget.clip_data_texels
            && self.gradient_texels <= budget.gradient_texels
            && self.shadow_texels <= budget.shadow_texels
    }
}

/// What `GpuComposition::begin_canvas_skia_draws()` found, for `GpuComposition::end_canvas_skia_draws()`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CanvasSkiaDraws {
    /// The pixels that the draws can read or change.
    touched: IntRect,
    /// Where memory can still be older than the texture, outside `touched`. Empty where memory holds every current
    /// pixel.
    memory_stale: IntRect,
    /// Where the texture was older than memory before the draws. Empty where it held every current pixel.
    texture_stale: IntRect,
    /// The pixels that were read back from the texture first.
    pub read_back: IntRect,
    /// Whether Skia draws into transparent pixels of memory, which are then drawn over the texture, see
    /// `begin_canvas_skia_draws()`.
    pub overlay: bool,
}

/// The outlines of the glyphs of a run, see `GpuComposition::glyph_outlines()`.
pub struct GlyphOutlines {
    pub path: Path,
    pub key: Vec<u8>,
    pub facts: FontFacts,
}

/// A draw of a surface that the GPU does as Skia would.
pub struct SurfaceDraw {
    pub scissor: IntRect,
    pub source: Rect,
    pub destination: Rect,
    pub transform: Transform,
    pub filter: Filter,
    /// Whether the draw replaces every pixel of the target, so that the target's pixels before it do not matter.
    pub replaces_every_pixel: bool,
}

/// The renderer that composites surfaces through wgpu, with the counters of what it did. Each surface that it drew holds
/// a reference to it.
pub struct GpuComposition {
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: RefCell<Renderer>,
    /// The lists whose renders wait while a painter may still take a layer from an earlier part of a split shape, in
    /// their order, see kept_layers.rs. None where no renders wait.
    deferred_renders: RefCell<Option<Vec<DrawList>>>,
    /// Whether the renders that waited ran early, as a flush needed them.
    deferred_renders_ran: Cell<bool>,
    /// Set where stores are shown from textures that the presentation shares, until one cannot be made.
    shared_textures: Option<SharedTextures>,
    shares_textures: Cell<bool>,
    /// Signals the submission of each frame shown from a texture, where the device can, see rule 9.
    frame_signal: Option<FrameSignal>,
    host: FfiRasterHost,
    activity: Cell<Activity>,
    /// How deep the Skia paints nest, so that only the outermost one is timed.
    paint_depth: Cell<u32>,
    /// Since the last flush or submission of a frame.
    frame: RefCell<Counters>,
    total: RefCell<Counters>,
    /// When the totals last went to the standard error, which helper processes log.
    totals_logged_at: Cell<Instant>,
    /// The counters of the renderer at the end of the last frame.
    submission_at_frame_end: Cell<FrameCounters>,
    /// The draws that the painters of the GPU that are open hold, outermost first.
    pub(super) painters: RefCell<Vec<PainterLists>>,
    /// Textures of native layers and of copies that no painter uses now, with when they were spared.
    spare_textures: RefCell<Vec<(Texture, Instant)>>,
    /// Surfaces with a texture whose memory C++ or a read back touched, see rule 11.
    memory_holders: RefCell<Vec<Weak<PaintingSurface>>>,
    /// Surfaces that got a texture of their own, see `move_textures_into_fewer_blocks()`.
    textured_surfaces: RefCell<Vec<Weak<PaintingSurface>>>,
    /// After a move of textures that gave no block back, the bytes of the blocks of the allocator and of the room in
    /// them that no resource used.
    unproductive_move: Cell<Option<(u64, u64)>>,
    /// The number of the next sweep of rule 11, and when the last one ran.
    next_memory_sweep: Cell<u64>,
    memory_swept_at: Cell<Instant>,
    /// The submissions of the renderer at the last `submitted_since_idle_check()`.
    submissions_at_idle_check: Cell<u64>,
    /// The masks of glyphs that native glyph runs draw.
    glyphs: RefCell<GlyphCache>,
    /// The textures of the image frames that native image draws read.
    images: RefCell<ImageTextures>,
    /// The textures of the frames of videos that native video draws read.
    videos: RefCell<VideoTextures>,
    /// The rasters of tiles that painters of the GPU made.
    tile_rasters: RefCell<TileRasters>,
    /// The coverage of the paths that native draws fill and clip to.
    coverages: RefCell<PathCoverages>,
    /// The gradients that native draws fill with.
    gradients: RefCell<GradientCache>,
    /// What one render of a draw list holds, see `ListBudget`.
    list_budget: ListBudget,
    /// The contents whose last paint the GPU gave up, see `paint()`.
    contents_for_skia: RefCell<ContentsForSkia>,
    /// A developer mode that paints each target that the GPU paints with Skia too, see paint_check.rs.
    paint_check: Option<PaintCheck>,
    /// The submissions, the staging bytes and the render passes of the renderer when the draws of canvases last saw a
    /// submission, see `submit_piled_up_work()`.
    work_since_submission: Cell<(u64, u64, u64)>,
    /// The native draws of 2D canvases that wait for their render, see `render_canvas_draw_lists()`.
    canvas_draw_lists: RefCell<Vec<Weak<RefCell<CanvasDrawList>>>>,
}

/// The contents whose last paint through a painter of the GPU was given up, by the context and the name that the
/// caller of `GpuComposition::paint()` gave, with the number of the paint that last asked for each. A name changes with
/// the content, as the content hash of a tile does, so the name of a content that changed is not asked for again, and
/// goes once the cache is full, as the name that was not asked for the longest.
#[derive(Default)]
struct ContentsForSkia {
    last_asked: HashMap<(u64, u128), u64>,
    asks: u64,
}

const MOST_CONTENTS_FOR_SKIA: usize = 256;

impl ContentsForSkia {
    fn contains(&mut self, key: (u64, u128)) -> bool {
        self.asks += 1;
        let asks = self.asks;
        self.last_asked
            .get_mut(&key)
            .map(|last_asked| *last_asked = asks)
            .is_some()
    }

    fn insert(&mut self, key: (u64, u128)) {
        if self.last_asked.len() >= MOST_CONTENTS_FOR_SKIA
            && let Some(oldest) = self
                .last_asked
                .iter()
                .min_by_key(|(_, asked)| **asked)
                .map(|(key, _)| *key)
        {
            self.last_asked.remove(&oldest);
        }
        self.last_asked.insert(key, self.asks);
    }
}

/// How many spare textures are kept, and the most bytes that they take. Spares that no paint took for
/// `SPARE_KEEP_TIME` are dropped, and all of them once the renderer is idle, see `GpuComposition::release_idle()`.
const SPARE_TEXTURE_COUNT: usize = 32;
const SPARE_TEXTURE_BYTES: u64 = 64 << 20;
const SPARE_KEEP_TIME: Duration = Duration::from_secs(5);

/// The sides and the origins of the textures of native layers are multiples of this, see `take_layer_part()`.
const LAYER_TEXTURE_STEP: u32 = 64;

/// The bytes of the textures of the surfaces of 2D canvases that native players keep at most, see
/// `GpuComposition::keep_canvas_textures_within_budget()`.
const CANVAS_TEXTURE_BUDGET_BYTES: u64 = 512 << 20;

/// How often the sweep of rule 11 runs at most.
const MEMORY_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// The room in the blocks of the allocator that no resource uses at which an idle composition moves its textures into
/// fewer blocks: the largest block, see `device::memory_hints()`. And how much that room must grow after a move that
/// gave no block back before the next one.
const MOVE_TEXTURES_AT_SLACK: u64 = 16 << 20;
const MOVE_TEXTURES_AGAIN_AT_GROWTH: u64 = 4 << 20;

/// The bit of the key in the cache of image textures for the frames that 2D canvases draw, which no context id has.
const CANVAS_IMAGES_KEY: u64 = 1 << 63;
/// With `CANVAS_IMAGES_KEY`, the bit for the frames that canvases in another color space draw, converted to it.
const CANVAS_IMAGES_CONVERTED_KEY: u64 = 1 << 62;
/// How long the texture of the frame of a video that 2D canvases drew stays after their last draw of it.
const CANVAS_VIDEO_KEEP_TIME: Duration = Duration::from_secs(2);

/// How much GPU work the draws of canvases pile up before it is submitted where no frame submits it.
const PILED_UP_STAGING_BYTES: u64 = 64 << 20;
const PILED_UP_RENDER_PASSES: u64 = 256;

thread_local! {
    /// The composition of the main thread, for surfaces that C++ hands over without one.
    static MAIN_COMPOSITION: RefCell<Weak<GpuComposition>> = const { RefCell::new(Weak::new()) };
}

/// Makes the composition the one of the main thread, see `main_composition()`.
pub fn set_main_composition(composition: &Rc<GpuComposition>) {
    MAIN_COMPOSITION.with(|main| *main.borrow_mut() = Rc::downgrade(composition));
}

/// The composition of the main thread, where the Compositor has one.
pub fn main_composition() -> Option<Rc<GpuComposition>> {
    MAIN_COMPOSITION.with(|main| main.borrow().upgrade())
}

/// How often the totals go to the standard error, and in the developer mode of paint_check.rs.
const TOTALS_LOG_INTERVAL: Duration = Duration::from_secs(10);
const CHECKED_TOTALS_LOG_INTERVAL: Duration = Duration::from_secs(1);

impl GpuComposition {
    pub fn new(device: &GpuDevice, shared_textures: Option<SharedTextures>, host: FfiRasterHost) -> Self {
        let renderer = Renderer::new(&device.device, &device.queue);
        // The renderer holds 4 textures of 2048 coverage bytes per row, with at most 4096 rows, 16 Mi texels of masks
        // of clips, 512 Ki texels of the data of clips and gradients, and 16 Mi texels of regions of shadows. A list
        // takes at most half of each.
        let max_side = device.device.limits().max_texture_dimension_2d.min(4096);
        let list_budget = ListBudget {
            coverage_bytes: 4 * 2048 * max_side as usize / 2,
            mask_texels: 8 << 20,
            clip_data_texels: 1 << 16,
            gradient_texels: 3 << 16,
            shadow_texels: 8 << 20,
        };
        let frame_signal = shared_textures
            .as_ref()
            .and_then(|shared_textures| shared_textures.frame_signal(&device.device));
        Self {
            device: device.device.clone(),
            queue: device.queue.clone(),
            glyphs: RefCell::new(GlyphCache::new(&renderer)),
            images: RefCell::default(),
            videos: RefCell::default(),
            tile_rasters: RefCell::default(),
            coverages: RefCell::default(),
            gradients: RefCell::default(),
            list_budget,
            renderer: RefCell::new(renderer),
            shares_textures: Cell::new(shared_textures.is_some()),
            shared_textures,
            frame_signal,
            host,
            activity: Cell::new(Activity::Other),
            paint_depth: Cell::new(0),
            deferred_renders: RefCell::new(None),
            deferred_renders_ran: Cell::new(false),
            frame: RefCell::default(),
            total: RefCell::default(),
            totals_logged_at: Cell::new(Instant::now()),
            submission_at_frame_end: Cell::default(),
            painters: RefCell::default(),
            spare_textures: RefCell::default(),
            memory_holders: RefCell::default(),
            textured_surfaces: RefCell::default(),
            unproductive_move: Cell::new(None),
            next_memory_sweep: Cell::new(0),
            memory_swept_at: Cell::new(Instant::now()),
            submissions_at_idle_check: Cell::new(0),
            contents_for_skia: RefCell::default(),
            paint_check: PaintCheck::from_environment(),
            work_since_submission: Cell::new((0, 0, 0)),
            canvas_draw_lists: RefCell::default(),
        }
    }

    /// Whether the renderer submitted work since the last call, which then starts the timer of `release_idle()` again.
    pub fn submitted_since_idle_check(&self) -> bool {
        let Ok(renderer) = self.renderer.try_borrow() else {
            return false;
        };
        let submissions = renderer.frame_counters().submissions;
        self.submissions_at_idle_check.replace(submissions) != submissions
    }

    /// Gives back the memory of the renderer that frames make again cheaply, see `Renderer::release_idle()`, the spare
    /// textures, and the image textures that the last frame did not read, see image_textures.rs, once the renderer
    /// submitted no work for a while. Where work is pending, the renderer gives back nothing and submits nothing.
    pub fn release_idle(&self) {
        if let Ok(mut renderer) = self.renderer.try_borrow_mut() {
            renderer.release_idle();
        }
        // The end of a frame drops the spares that no paint took for SPARE_KEEP_TIME, so without frames they stay.
        if let Ok(mut spares) = self.spare_textures.try_borrow_mut() {
            spares.clear();
        }
        if let Ok(mut images) = self.images.try_borrow_mut() {
            images.release_idle();
        }
        self.move_textures_into_fewer_blocks();
    }

    /// Moves the textures that live on into new memory, where the blocks of device memory of the allocator hold much
    /// room that no resource uses, as after a resize. The allocator puts new resources into its newest block with room
    /// first, and gives a block back to the device only when nothing is left in it. So after the textures of a burst of
    /// frames went, a few small textures that the last frames made can hold whole blocks. The new textures go into the
    /// blocks with room, and the blocks that held only moved textures go back. Where the new textures take a new block,
    /// nothing moves, as the old ones would keep their blocks. Runs at idle only: with no painter open and no GPU work
    /// pending, which a submission here would hand to the presentation out of order, see rule 8.
    fn move_textures_into_fewer_blocks(&self) {
        let Some((reserved, slack)) = self.allocator_blocks() else {
            return;
        };
        // After a move that gave no block back, the next one waits for other blocks or for more room.
        let waits_for_room = self
            .unproductive_move
            .get()
            .is_some_and(|(reserved_after, slack_after)| {
                reserved == reserved_after && slack < slack_after + MOVE_TEXTURES_AGAIN_AT_GROWTH
            });
        if waits_for_room
            || slack < MOVE_TEXTURES_AT_SLACK
            || !self.painters.borrow().is_empty()
            || self.renderer.borrow().has_pending_work()
        {
            return;
        }
        let start = Instant::now();
        let canvas_surfaces: Vec<*const PaintingSurface> = self
            .canvas_draw_lists
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|list| list.try_borrow().ok().map(|list| Rc::as_ptr(list.surface())))
            .collect();
        // A store is a texture that C++ made, and the texture of a canvas belongs to its native player.
        let surfaces: Vec<(Rc<PaintingSurface>, Texture)> = self
            .textured_surfaces
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|surface| !canvas_surfaces.contains(&Rc::as_ptr(surface)))
            .filter_map(|surface| {
                let texture = match &*surface.gpu_side().borrow() {
                    GpuSide::Texture(side)
                        if side.shared.is_none()
                            && side.canvas_pixels.is_plain()
                            && side.pending_read_back.is_none() =>
                    {
                        side.texture.clone()
                    }
                    _ => return None,
                };
                Some((surface, texture))
            })
            .collect();
        let images = self.images.borrow().textures();
        // The largest are made first, so that the smaller ones fill what room is left between them.
        let mut order: Vec<(u64, usize)> = surfaces
            .iter()
            .map(|(_, texture)| texture)
            .chain(images.iter().map(|(_, texture)| texture))
            .map(Texture::memory_bytes)
            .enumerate()
            .map(|(index, bytes)| (bytes, index))
            .collect();
        if order.is_empty() {
            return;
        }
        order.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
        let mut renderer = self.renderer.borrow_mut();
        let mut new_textures: Vec<Option<Texture>> = vec![None; order.len()];
        for (_, index) in &order {
            let texture = match surfaces.get(*index) {
                Some((_, texture)) => texture,
                None => &images[*index - surfaces.len()].1,
            };
            new_textures[*index] = renderer.create_texture_like(texture);
        }
        if self
            .allocator_blocks()
            .is_none_or(|(reserved_now, _)| reserved_now > reserved)
        {
            drop(new_textures);
            drop(renderer);
            self.unproductive_move.set(self.allocator_blocks());
            return;
        }
        let (mut moved, mut moved_bytes) = (0, 0);
        let mut new_textures = new_textures.into_iter();
        for ((surface, texture), new_texture) in surfaces.iter().zip(new_textures.by_ref()) {
            let Some(new_texture) = new_texture else {
                continue;
            };
            if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut()
                && Texture::ptr_eq(&side.texture, texture)
                && renderer.copy_texels(texture, &new_texture)
            {
                moved += 1;
                moved_bytes += new_texture.memory_bytes();
                side.texture = new_texture;
            }
        }
        for ((slot, texture), new_texture) in images.iter().zip(new_textures) {
            if let Some(new_texture) = new_texture
                && renderer.copy_texels(texture, &new_texture)
            {
                moved += 1;
                moved_bytes += new_texture.memory_bytes();
                self.images.borrow_mut().replace_texture(*slot, new_texture);
            }
        }
        self.glyphs.borrow_mut().move_atlas_pages(&mut renderer);
        renderer.move_shadow_page();
        drop(renderer);
        drop(surfaces);
        drop(images);
        // The old textures go once the GPU is done with the copies, which the wait lets wgpu see.
        self.wait_for_gpu_work();
        self.renderer.borrow_mut().release_idle();
        let (reserved_after, slack_after) = self.allocator_blocks().unwrap_or((reserved, slack));
        self.unproductive_move
            .set((reserved_after >= reserved).then_some((reserved_after, slack_after)));
        let mut frame = self.frame.borrow_mut();
        frame.moved_textures += moved;
        frame.moved_texture_bytes += moved_bytes;
        frame.texture_moving += start.elapsed();
    }

    /// The bytes of the blocks of device memory of the allocator, and of the room in them that no resource uses. None
    /// where the device has no such blocks, as on Metal, where each resource has memory of its own.
    fn allocator_blocks(&self) -> Option<(u64, u64)> {
        let report = self.device.generate_allocator_report()?;
        Some((
            report.total_reserved_bytes,
            report.total_reserved_bytes.saturating_sub(report.total_allocated_bytes),
        ))
    }

    /// Clears what the clip of the surface's canvas holds. `skia_clear` clears memory through the Skia canvas, which
    /// does not track the pixels.
    pub fn clear(self: &Rc<Self>, surface: &Rc<PaintingSurface>, color: Color, skia_clear: impl FnOnce()) {
        self.flush_painters();
        // A clear of every pixel leaves the texture current without an upload, so it goes to the texture alone where
        // the surface has or can have one. A painting of the GPU that comes next then uploads nothing.
        let state = self.canvas_state(surface);
        let clears_every_pixel = state.clip_is_rect && state.device_clip == rect_of_size(surface.size());
        if clears_every_pixel
            && current_pixels(surface) != Some(CurrentPixels::InTexture)
            && self.ensure_texture(surface).is_ok()
        {
            match self.clear_texture(surface, color) {
                Ok(()) => {
                    texture_alone_is_current(surface);
                    return;
                }
                Err(reason) => self.count_fallback(reason),
            }
        }
        let current = current_pixels(surface);
        let mut cleared_texture = false;
        if matches!(current, Some(CurrentPixels::InTexture | CurrentPixels::InBoth)) {
            match self.clear_texture(surface, color) {
                Ok(()) => cleared_texture = true,
                Err(reason) => self.count_fallback(reason),
            }
        }
        if cleared_texture && current == Some(CurrentPixels::InTexture) {
            if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
                side.stale = rect_of_size(surface.size());
            }
            return;
        }
        let previous_activity = self.activity.replace(Activity::SkiaFallback);
        if !cleared_texture {
            before_memory_is_written(surface);
        }
        skia_clear();
        self.activity.set(previous_activity);
        self.frame.borrow_mut().skia_clears += 1;
    }

    /// Draws `source_rect` of the source into `target_rect` of the target, through the matrix and the clip of the
    /// target's canvas. Where the GPU cannot draw it as Skia does, `skia_draw` draws it, and its answer is given.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_surface(
        self: &Rc<Self>,
        target: &Rc<PaintingSurface>,
        source: &Rc<PaintingSurface>,
        source_rect: IntRect,
        target_rect: IntRect,
        blend: SurfaceBlend,
        sampling: SurfaceSampling,
        skia_draw: impl FnOnce() -> bool,
    ) -> bool {
        self.flush_painters();
        let Err(reason) = self.draw_surface_on_gpu(target, source, source_rect, target_rect, blend, sampling) else {
            return true;
        };
        self.count_fallback(reason);
        self.frame.borrow_mut().skia_draws += 1;
        let previous_activity = self.activity.replace(Activity::SkiaFallback);
        let drawn = skia_draw();
        self.activity.set(previous_activity);
        drawn
    }

    /// Paints into the surface through a painter of the GPU, or through Skia where the GPU cannot paint into it, and
    /// counts and times it. Where the painter gives the paint up, `paint` runs again for Skia, which paints the whole
    /// surface. `content` names what the paint draws, as the content hash of a tile: a paint of a content whose last
    /// paint the GPU gave up goes to Skia at once.
    pub fn paint(
        self: &Rc<Self>,
        context_id: u64,
        surface: &Rc<PaintingSurface>,
        resources: PaintingResources,
        allows_lcd_text: bool,
        gain_map_headroom: Option<f32>,
        content: Option<u128>,
        mut paint: impl FnMut(&mut FfiRasterPainter),
    ) {
        let activity = match resources {
            PaintingResources::Page => Activity::PagePaint,
            PaintingResources::Overlays => Activity::OverlayPaint,
        };
        let previous_activity = self.activity.replace(activity);
        let depth = self.paint_depth.get();
        self.paint_depth.set(depth + 1);
        let work_before = self.frame.borrow().gpu_work();
        let start = Instant::now();
        let mut skia_start = start;
        let target_state = match content {
            Some(content) if self.contents_for_skia.borrow_mut().contains((context_id, content)) => {
                Err(WholeSkiaPaint::Remembered)
            }
            _ => self.state_to_paint_on_gpu(surface),
        };
        let on_gpu = match target_state {
            Ok(state) => {
                let on_gpu = self.paint_on_gpu(context_id, surface, state, resources, allows_lcd_text, &mut paint);
                if !on_gpu {
                    if let Some(content) = content {
                        self.contents_for_skia.borrow_mut().insert((context_id, content));
                    }
                    skia_start = Instant::now();
                    paint_through_host(
                        &self.host,
                        context_id,
                        surface,
                        resources,
                        allows_lcd_text,
                        gain_map_headroom,
                        &mut paint,
                    );
                }
                on_gpu
            }
            Err(reason) => {
                self.frame.borrow_mut().painter.whole_skia_paints[reason as usize] += 1;
                paint_through_host(
                    &self.host,
                    context_id,
                    surface,
                    resources,
                    allows_lcd_text,
                    gain_map_headroom,
                    &mut paint,
                );
                false
            }
        };
        let elapsed = skia_start.elapsed();
        self.paint_depth.set(depth);
        self.activity.set(previous_activity);
        let mut frame = self.frame.borrow_mut();
        if !on_gpu {
            frame.skia_paints += 1;
        }
        if depth == 0 {
            let time = elapsed.saturating_sub(frame.gpu_work().saturating_sub(work_before));
            if on_gpu {
                frame.painter_paint += time;
            } else {
                frame.skia_paint += time;
            }
        }
    }

    /// The matrix and the clip of the canvas of the surface, where a painter of the GPU can paint into it.
    fn state_to_paint_on_gpu(self: &Rc<Self>, surface: &Rc<PaintingSurface>) -> Result<FfiCanvasState, WholeSkiaPaint> {
        let state = self.canvas_state(surface);
        if !state.is_scale_translate || !state.clip_is_rect {
            return Err(WholeSkiaPaint::TargetState);
        }
        self.ensure_texture(surface).map_err(|_| WholeSkiaPaint::NoTexture)?;
        Ok(state)
    }

    /// Paints through a painter of the GPU. Answers false where the painter gave the paint up, which left the pixels
    /// of the target as they were.
    fn paint_on_gpu(
        self: &Rc<Self>,
        context_id: u64,
        target: &Rc<PaintingSurface>,
        target_state: FfiCanvasState,
        resources: PaintingResources,
        allows_lcd_text: bool,
        paint: &mut impl FnMut(&mut FfiRasterPainter),
    ) -> bool {
        // The draws that open painters hold run first, as this painting can change what they read.
        self.flush_painters();
        self.make_texture_current(target, true, false);
        target_texture_is_current(target);
        let start = Instant::now();
        let before = self
            .paint_check
            .as_ref()
            .and_then(|check| check.copy_target(self, target));
        let mut painter = GpuPainter::begin(self, target, target_state, context_id, resources, allows_lcd_text, true);
        let canvas = painter.canvas_at_start();
        paint(&mut painter_calls::painter_for(&mut painter, canvas));
        let (mut counters, given_up) = painter.finish();
        if let Some((give_up, row)) = given_up {
            counters.count_give_up(give_up, row, start.elapsed());
            if let Some(check) = &self.paint_check {
                check.note_give_up(target, &format!("{give_up:?} at {}", painter_calls::row_name(row)));
            }
        }
        self.frame.borrow_mut().painter.add(&counters);
        if let (Some(check), Some(before), None) = (&self.paint_check, before, given_up) {
            check.compare(self, before, target, &target_state, |surface| {
                paint_through_host(&self.host, context_id, surface, resources, allows_lcd_text, None, &mut *paint);
            });
        }
        given_up.is_none()
    }

    /// A new transparent surface of the size, made like `like`, whose texture holds the current pixels, for a painter
    /// of the GPU that rasters a tile. None where it cannot be made, or cannot have a texture.
    pub(super) fn create_tile_surface(
        self: &Rc<Self>,
        size: IntSize,
        like: &Rc<PaintingSurface>,
    ) -> Option<Rc<PaintingSurface>> {
        // SAFETY: The host outlives this, `like` is live, and the host hands over a new surface or null.
        let surface = unsafe {
            PaintingSurface::adopted_from_ffi((self.host.create_surface)(
                self.host.host,
                size,
                Rc::as_ptr(like),
                false,
                PixelRange::Standard,
            ))
        }?;
        self.ensure_texture(&surface).ok()?;
        // The painter clears the whole texture first.
        self.make_texture_current(&surface, true, true);
        target_texture_is_current(&surface);
        Some(surface)
    }

    pub(super) fn tile_rasters(&self) -> &RefCell<TileRasters> {
        &self.tile_rasters
    }

    /// The texture of a surface whose texture alone holds its current pixels, as that of the raster of a tile.
    pub(super) fn texture_of(surface: &PaintingSurface) -> Option<Texture> {
        match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side) => Some(side.texture.clone()),
            _ => None,
        }
    }

    /// A texture of the size, whose pixels can be anything.
    pub(super) fn take_layer_texture(&self, size: IntSize) -> Texture {
        self.take_texture(size.width.max(1) as u32, size.height.max(1) as u32)
    }

    /// A texture that holds the pixels of `bounds` of a target of `size`, whose pixels can be anything, and where it
    /// lies in that target, see `Renderer::render_part()`. It starts at a multiple of `LAYER_TEXTURE_STEP` where it fits,
    /// so that the parts of a frame have few origins. A spare texture that is a little larger is taken where there is
    /// one, as layers whose bounds change in each frame, as in an animation, would make a texture in each frame. Else the
    /// sides of a new texture are multiples of the step where the target is large enough. Bounds that reach past the
    /// target, as those of the layer of a filter, get a part that holds them whole, past the edges of the target. None
    /// where a texture cannot hold them.
    pub(super) fn take_layer_part(&self, bounds: IntRect, size: IntSize) -> Option<(Texture, TargetPart)> {
        let (whole_width, whole_height) = (size.width.max(1) as u32, size.height.max(1) as u32);
        if !bounds.is_empty() && !rect_of_size(size).contains_rect(bounds) {
            return self.take_part_past_target(bounds, whole_width, whole_height);
        }
        // The first pixel and the pixel past the end of the bounds on an axis, and where a texture starts at the step.
        let axis = |start: i32, length: i32, whole: u32| {
            let start = start.clamp(0, whole as i32 - 1) as u32;
            let end = (i64::from(start) + i64::from(length)).clamp(i64::from(start) + 1, i64::from(whole)) as u32;
            (start - start % LAYER_TEXTURE_STEP, end)
        };
        let (aligned_x, end_x) = axis(bounds.x, bounds.width, whole_width);
        let (aligned_y, end_y) = axis(bounds.y, bounds.height, whole_height);
        let side = |aligned: u32, end: u32, whole: u32| (end - aligned).next_multiple_of(LAYER_TEXTURE_STEP).min(whole);
        let (width, height) = (
            side(aligned_x, end_x, whole_width),
            side(aligned_y, end_y, whole_height),
        );
        let texture = self.take_spare_layer_texture(width, height, whole_width, whole_height);
        // A texture that does not fit past the start lies against the far edge of the target, and still holds the
        // bounds.
        let part = TargetPart {
            x: aligned_x.min(whole_width - texture.width()) as i32,
            y: aligned_y.min(whole_height - texture.height()) as i32,
            width: whole_width,
            height: whole_height,
        };
        Some((texture, part))
    }

    /// A part for bounds that reach past the target, which starts at a multiple of `LAYER_TEXTURE_STEP` before them.
    fn take_part_past_target(
        &self,
        bounds: IntRect,
        whole_width: u32,
        whole_height: u32,
    ) -> Option<(Texture, TargetPart)> {
        let max_side = self.max_texture_side();
        let step = i64::from(LAYER_TEXTURE_STEP);
        let axis = |start: i32, length: i32| {
            let aligned = i64::from(start).div_euclid(step) * step;
            let side = ((i64::from(start) + i64::from(length) - aligned).max(1) as u64).next_multiple_of(step as u64);
            (side <= u64::from(max_side)).then_some((aligned as i32, side as u32))
        };
        let (x, width) = axis(bounds.x, bounds.width)?;
        let (y, height) = axis(bounds.y, bounds.height)?;
        let texture = self.take_spare_layer_texture(width, height, max_side, max_side);
        Some((
            texture,
            TargetPart {
                x,
                y,
                width: whole_width,
                height: whole_height,
            },
        ))
    }

    /// A spare texture of at least the size and at most twice its texels, within the largest sides given, or a new one.
    fn take_spare_layer_texture(&self, width: u32, height: u32, max_width: u32, max_height: u32) -> Texture {
        let texels = |width: u32, height: u32| u64::from(width) * u64::from(height);
        let mut spares = self.spare_textures.borrow_mut();
        let fitting = spares
            .iter()
            .enumerate()
            .filter(|(_, (texture, _))| {
                let (spare_width, spare_height) = (texture.width(), texture.height());
                spare_width >= width
                    && spare_height >= height
                    && spare_width <= max_width
                    && spare_height <= max_height
                    && texels(spare_width, spare_height) <= 2 * texels(width, height)
            })
            .min_by_key(|(_, (texture, _))| texels(texture.width(), texture.height()))
            .map(|(index, _)| index);
        match fitting {
            Some(index) => spares.swap_remove(index).0,
            None => {
                drop(spares);
                self.renderer.borrow().create_texture(width, height)
            }
        }
    }

    /// A spare texture of the size, or a new one.
    fn take_texture(&self, width: u32, height: u32) -> Texture {
        let mut spares = self.spare_textures.borrow_mut();
        if let Some(index) = spares
            .iter()
            .position(|(texture, _)| texture.width() == width && texture.height() == height)
        {
            return spares.swap_remove(index).0;
        }
        drop(spares);
        self.renderer.borrow().create_texture(width, height)
    }

    /// Keeps a texture that no draw reads now for a later take. The newest spares are kept, within the count and the
    /// bytes of spares.
    pub(super) fn spare_texture(&self, texture: Texture) {
        let mut spares = self.spare_textures.borrow_mut();
        spares.push((texture, Instant::now()));
        if spares.len() > SPARE_TEXTURE_COUNT || spare_texture_bytes(&spares) > SPARE_TEXTURE_BYTES {
            spares.sort_by_key(|(_, spared_at)| std::cmp::Reverse(*spared_at));
            let mut bytes = 0;
            let mut count = 0;
            spares.retain(|(texture, _)| {
                bytes += texture.memory_bytes();
                count += 1;
                count <= SPARE_TEXTURE_COUNT && bytes <= SPARE_TEXTURE_BYTES
            });
        }
    }

    pub(super) fn host(&self) -> &FfiRasterHost {
        &self.host
    }

    /// Makes the renders of lists wait from now on, until `end_deferral()`, see kept_layers.rs.
    pub(super) fn begin_deferral(&self) {
        *self.deferred_renders.borrow_mut() = Some(Vec::new());
        self.deferred_renders_ran.set(false);
    }

    /// Whether renders wait, see `begin_deferral()`.
    pub(super) fn defers_renders(&self) -> bool {
        self.deferred_renders.borrow().is_some()
    }

    /// Ends the wait of `begin_deferral()`: runs the renders that wait, in their order, or drops them and gives back
    /// their textures. Answers false where the renders ran early, as a flush needed them.
    pub(super) fn end_deferral(&self, runs: bool) -> bool {
        let lists = self.deferred_renders.borrow_mut().take();
        for mut list in lists.into_iter().flatten() {
            if runs {
                self.render_list(&mut list);
            } else {
                for texture in list.did_render() {
                    self.spare_texture(texture);
                }
            }
        }
        !self.deferred_renders_ran.replace(false)
    }

    /// Runs the renders that wait, as the work that comes next needs them.
    fn run_deferred_renders(&self) {
        let lists = self.deferred_renders.borrow_mut().take();
        if let Some(lists) = lists {
            self.deferred_renders_ran.set(true);
            for mut list in lists {
                self.render_list(&mut list);
            }
        }
    }

    /// Runs the draws that the painters of the GPU that are open hold, and those that wait for canvases.
    pub fn flush_painters(&self) {
        self.run_deferred_renders();
        self.render_canvas_draw_lists(None);
        let depth = self.painters.borrow().len();
        for index in 0..depth {
            self.flush_painter(index);
        }
    }

    /// Runs the draws that the painter of the GPU at `depth` holds, one render for each target. Where the target keeps
    /// its pixels until the paint ends, a copy of them is made before the first render into it.
    pub(super) fn flush_painter(&self, depth: usize) {
        self.run_deferred_renders();
        let mut painters = self.painters.borrow_mut();
        let painter = &mut painters[depth];
        let mut lists = std::mem::take(&mut painter.lists);
        let backs_up = painter.keeps_target_pixels
            && painter.backup.is_none()
            && lists.first().is_some_and(|list| !list.is_empty());
        drop(painters);
        if backs_up {
            let target = &lists[0].target;
            let backup = self.take_texture(target.width(), target.height());
            self.copy_texture(&backup, target);
            self.painters.borrow_mut()[depth].backup = Some(backup);
            self.frame.borrow_mut().painter.target_backups += 1;
        }
        for list in &mut lists {
            self.render_list(list);
        }
        self.painters.borrow_mut()[depth].lists = lists;
    }

    /// Puts the pixels that a target had before a paint that was given up back, from the copy of `flush_painter()`.
    pub(super) fn restore_target(&self, target: &Texture, backup: &Texture) {
        self.copy_texture(target, backup);
    }

    /// Replaces the pixels of the target with those of the source of the same size.
    fn copy_texture(&self, target: &Texture, source: &Texture) {
        let whole = Rect::new(0.0, 0.0, source.width() as f32, source.height() as f32);
        self.render(
            target,
            &[Draw::DrawTexture {
                texture: source,
                source: whole,
                destination: whole,
                transform: Transform::IDENTITY,
                filter: Filter::Nearest,
                opacity: 1.0,
                blend_mode: BlendMode::Source,
            }],
        );
    }

    pub(super) fn render_list(&self, list: &mut DrawList) {
        if list.is_empty() {
            return;
        }
        if let Some(waiting) = self.deferred_renders.borrow_mut().as_mut() {
            waiting.push(std::mem::replace(list, list.emptied()));
            return;
        }
        let glyphs = self.glyphs.borrow();
        let elements: Vec<Vec<ClipElement<'_>>> = list
            .clips
            .iter()
            .map(|clip| clip.elements.iter().map(|element| element.as_element()).collect())
            .collect();
        let clips: Vec<Clip<'_>> = elements.iter().map(|elements| Clip { elements }).collect();
        let shadows = list.renderer_shadows(glyphs.atlas());
        let graphs = list.renderer_filter_graphs();
        let filters = list.renderer_filters(&graphs);
        let patterns = list.renderer_patterns();
        self.render_part(
            &list.target,
            list.part,
            &list.draws(&glyphs, &clips, &shadows, &filters, &patterns),
        );
        drop(patterns);
        drop(filters);
        drop(graphs);
        drop(shadows);
        drop(clips);
        drop(elements);
        drop(glyphs);
        for texture in list.did_render() {
            self.spare_texture(texture);
        }
    }

    /// Places the masks of a glyph run, see `GlyphCache::place()`. Drops all masks first where the atlas is over its
    /// budget, after the draws that read them ran.
    pub(super) fn place_glyph_run(
        &self,
        request: &FfiGlyphRun,
        run: &RunToPlace<'_>,
        placed: &mut Vec<PlacedMask>,
    ) -> Result<bool, RunFallback> {
        if self.glyphs.borrow().needs_eviction() {
            self.flush_painters();
            self.glyphs.borrow_mut().evict(&self.renderer.borrow());
        }
        self.glyphs
            .borrow_mut()
            .place(&mut self.renderer.borrow_mut(), &self.host, request, run, placed)
    }

    /// The coverage of paths, and its cache.
    pub(super) fn coverages(&self) -> &RefCell<PathCoverages> {
        &self.coverages
    }

    /// The cache of gradients.
    pub(super) fn gradients(&self) -> &RefCell<GradientCache> {
        &self.gradients
    }

    /// Whether the renderer draws LCD masks, see `Renderer::supports_lcd_masks()`.
    pub(super) fn supports_lcd_masks(&self) -> bool {
        self.renderer.borrow().supports_lcd_masks()
    }

    pub(super) fn list_budget(&self) -> ListBudget {
        self.list_budget
    }

    /// The longest side of a texture of the device.
    pub(super) fn max_texture_side(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d
    }

    pub(super) fn glyphs(&self) -> Ref<'_, GlyphCache> {
        self.glyphs.borrow()
    }

    /// Drops the masks of the fonts that the context no longer draws: the fonts of its page other than these, or all of
    /// its fonts.
    pub fn keep_only_glyphs_of_fonts(&self, context_id: u64, page_font_ids: Option<&[u64]>) {
        // The masks that are freed can be given out again, so the draws that read them run first.
        self.flush_painters();
        self.glyphs.borrow_mut().keep_only_fonts(context_id, page_font_ids);
    }

    /// The texture of an image frame that the page of the context draws, with the pixels that the frame has now, see
    /// image_textures.rs.
    pub(super) fn image_frame_texture(&self, context_id: u64, frame_id: u64) -> Result<Texture, ImageFallback> {
        struct Receiver<'a> {
            composition: &'a GpuComposition,
            context_id: u64,
            frame_id: u64,
            texture: Option<Result<Texture, ImageFallback>>,
        }
        unsafe extern "C" fn receive(receiver: *mut c_void, pixels: *const FfiImageFramePixels) {
            // SAFETY: The receiver is the one below, and the host lends the pixels for the call.
            let (receiver, pixels) = unsafe { (&mut *receiver.cast::<Receiver<'_>>(), &*pixels) };
            let composition = receiver.composition;
            receiver.texture = Some(composition.images.borrow_mut().draw_lent(
                &composition.renderer,
                &composition.device,
                receiver.context_id,
                receiver.frame_id,
                pixels,
                &|| composition.flush_painters(),
            ));
        }
        let held = self.images.borrow().held_pixels_id(context_id, frame_id);
        let mut receiver = Receiver {
            composition: self,
            context_id,
            frame_id,
            texture: None,
        };
        // SAFETY: The host outlives this, and calls the receiver only before it returns.
        let pixels_id = unsafe {
            (self.host.lend_image_frame_pixels)(
                self.host.host,
                context_id,
                frame_id,
                held,
                (&raw mut receiver).cast(),
                receive,
            )
        };
        if pixels_id == 0 {
            return Err(ImageFallback::Missing);
        }
        match receiver.texture {
            Some(texture) => texture,
            None => self.images.borrow_mut().draw_held(context_id, frame_id),
        }
    }

    /// The textures of the parts of an image frame with a side longer than a texture can be, with the pixels of the frame
    /// that each holds, after `image_frame_texture()` answered `TooLarge` for it. Empty where it has none.
    pub(super) fn image_frame_parts(&self, context_id: u64, frame_id: u64) -> Vec<(Texture, IntRect)> {
        self.images.borrow().parts(context_id, frame_id)
    }

    /// Drops the textures of the image frames that the context no longer draws: those of its page other than these, or
    /// all of them.
    pub fn keep_only_image_frames(&self, context_id: u64, page_image_frame_ids: Option<&[u64]>) {
        self.images.borrow_mut().keep_only(context_id, page_image_frame_ids);
    }

    /// The texture of the frame that a video sink that the page of the context draws shows now, see video_textures.rs,
    /// or None where it shows none.
    pub(super) fn video_frame_texture(&self, context_id: u64, sink: u64) -> Result<Option<Texture>, VideoFallback> {
        struct Receiver<'a> {
            composition: &'a GpuComposition,
            context_id: u64,
            sink: u64,
            texture: Option<Result<Texture, VideoFallback>>,
        }
        unsafe extern "C" fn receive(receiver: *mut c_void, frame: *const FfiVideoFramePlanes) {
            // SAFETY: The receiver is the one below, and the host lends the frame for the call.
            let (receiver, frame) = unsafe { (&mut *receiver.cast::<Receiver<'_>>(), &*frame) };
            let composition = receiver.composition;
            receiver.texture = Some(composition.videos.borrow_mut().draw_lent(
                &composition.renderer,
                &composition.device,
                receiver.context_id,
                receiver.sink,
                frame,
                &|| composition.flush_painters(),
            ));
        }
        let held = self.videos.borrow().held_frame_id(context_id, sink);
        let mut receiver = Receiver {
            composition: self,
            context_id,
            sink,
            texture: None,
        };
        // SAFETY: The host outlives this, and calls the receiver only before it returns.
        let frame_id = unsafe {
            (self.host.lend_video_frame_planes)(
                self.host.host,
                context_id,
                sink,
                held,
                (&raw mut receiver).cast(),
                receive,
            )
        };
        if frame_id == 0 {
            return Ok(None);
        }
        match receiver.texture {
            Some(texture) => texture.map(Some),
            None => self
                .videos
                .borrow_mut()
                .draw_held(context_id, sink)
                .map_or(Ok(None), |texture| texture.map(Some)),
        }
    }

    /// The texture of the frame of a video sink that the 2D canvases of the client hold under the generation, see
    /// video_textures.rs, with the color space of its texels, or None where they hold no such frame. The textures share
    /// the cache with those of pages, under a key that no context has, and go once no canvas drew them for
    /// `CANVAS_VIDEO_KEEP_TIME`.
    pub(super) fn canvas_video_texture(
        &self,
        client: u64,
        sink: u64,
        generation: u64,
    ) -> Result<Option<(Texture, ColorSpace)>, VideoFallback> {
        struct Receiver<'a> {
            composition: &'a GpuComposition,
            key: u64,
            sink: u64,
            texture: Option<Result<Texture, VideoFallback>>,
        }
        unsafe extern "C" fn receive(receiver: *mut c_void, frame: *const FfiVideoFramePlanes) {
            // SAFETY: The receiver is the one below, and the host lends the frame for the call.
            let (receiver, frame) = unsafe { (&mut *receiver.cast::<Receiver<'_>>(), &*frame) };
            let composition = receiver.composition;
            receiver.texture = Some(composition.videos.borrow_mut().draw_lent(
                &composition.renderer,
                &composition.device,
                receiver.key,
                receiver.sink,
                frame,
                &|| composition.flush_painters(),
            ));
        }
        let key = CANVAS_IMAGES_KEY | client;
        let held = self.videos.borrow().held_frame_id(key, sink);
        let mut receiver = Receiver {
            composition: self,
            key,
            sink,
            texture: None,
        };
        // SAFETY: The host outlives this, and calls the receiver only before it returns.
        let frame_id = unsafe {
            (self.host.lend_held_video_frame_planes)(
                self.host.host,
                client,
                sink,
                generation,
                held,
                (&raw mut receiver).cast(),
                receive,
            )
        };
        if frame_id == 0 {
            return Ok(None);
        }
        let texture = match receiver.texture {
            Some(texture) => texture.map(Some),
            None => self
                .videos
                .borrow_mut()
                .draw_held(key, sink)
                .map_or(Ok(None), |texture| texture.map(Some)),
        }?;
        Ok(texture.map(|texture| {
            let color_space = self.videos.borrow().color_space_of(&texture).unwrap_or_default();
            (texture, color_space)
        }))
    }

    /// Drops the textures of the video sinks that the context no longer draws: those of its page other than these, or
    /// all of them.
    pub fn keep_only_video_sinks(&self, context_id: u64, page_sinks: Option<&[u64]>) {
        self.videos.borrow_mut().keep_only(context_id, page_sinks);
    }

    /// Drops the rasters of tiles of the context, which is gone, and the contents of it whose paints went to Skia.
    pub fn forget_context(&self, context_id: u64) {
        self.tile_rasters.borrow_mut().forget_context(context_id);
        self.contents_for_skia
            .borrow_mut()
            .last_asked
            .retain(|(context, _), _| *context != context_id);
    }

    /// The surface of a canvas that the page of the context draws.
    pub(super) fn canvas_surface(&self, context_id: u64, canvas_id: u64) -> Option<Rc<PaintingSurface>> {
        // SAFETY: The host outlives this.
        let surface = unsafe { (self.host.canvas_surface)(self.host.host, context_id, canvas_id) };
        // SAFETY: The host lends a live surface, or null.
        (!surface.is_null()).then(|| unsafe { PaintingSurface::retained_from_ffi(surface) })
    }

    /// The font that a glyph run draws with, or None where the host holds none.
    pub(super) fn glyph_run_font(&self, run: &FfiGlyphRun) -> Option<libgfx_rust::font::FontHandle> {
        // SAFETY: The host outlives this, and reads the run during the call.
        let font = unsafe { (self.host.glyph_run_gfx_font)(self.host.host, run) };
        // SAFETY: The host lends a live font, of which the handle takes a reference of its own.
        (!font.is_null()).then(|| unsafe { libgfx_rust::font::FontHandle::intern(font) })
    }

    /// How the host draws the glyphs of the run.
    pub(super) fn glyph_run_drawing(&self, run: &FfiGlyphRun) -> GlyphRunDrawing {
        let mut answer = FfiGlyphRunFont::default();
        // SAFETY: The host outlives this, reads the run during the call, and writes the answer.
        unsafe { (self.host.glyph_run_font)(self.host.host, run, &raw mut answer) };
        answer.drawing
    }

    /// Whether the font of the run has glyphs in color, which a request under a skew tells apart.
    pub(super) fn has_color_glyphs(&self, run: &FfiGlyphRun) -> bool {
        self.glyph_run_drawing(&run.with_matrix(1.0, 1.0, 0.5, 0.0)) == GlyphRunDrawing::ColorGlyphs
    }

    /// The outlines of the glyphs of a run, which LibGfx gives as for SVG text on a path, each under the transform that
    /// `place` makes of its position and of the ascent of the font, and the key of their coverage, which starts with
    /// `kind`. None where the host does not hold the font.
    pub(super) fn glyph_outlines(
        &self,
        run: &FfiGlyphRun,
        glyphs: &[u8],
        kind: u8,
        place: impl Fn(f32, f32, f32) -> AffineTransform,
    ) -> Option<GlyphOutlines> {
        let font = self.glyph_run_font(run)?;
        let facts = *font.facts();
        let mapped: Vec<(u16, AffineTransform)> = glyphs
            .as_chunks::<GLYPH_RECORD_SIZE>()
            .0
            .iter()
            .map(|record| {
                let (words, _) = record.as_chunks::<4>();
                // NB: Skia takes 16 bits of a glyph id.
                let glyph_id = u32::from_ne_bytes(words[2]) as u16;
                let (x, y) = (f32::from_ne_bytes(words[0]), f32::from_ne_bytes(words[1]));
                (glyph_id, place(x, y, facts.ascent))
            })
            .collect();
        let path = Path::from_mapped_glyphs(&font, &mapped);
        let mut key = vec![kind];
        key.extend_from_slice(&run.font_id.to_le_bytes());
        for value in mapped.iter().flat_map(|(_, transform)| transform.values) {
            key.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        for (glyph_id, _) in &mapped {
            key.extend_from_slice(&glyph_id.to_le_bytes());
        }
        Some(GlyphOutlines { path, key, facts })
    }

    /// Whether the surface is the target of a painter of the GPU that is open.
    pub(super) fn is_target_of_open_painter(&self, surface: &Rc<PaintingSurface>) -> bool {
        self.painters
            .borrow()
            .iter()
            .any(|painter| Rc::ptr_eq(&painter.target, surface))
    }

    /// The texture of a surface that a GPU draw reads, with the current pixels.
    pub(super) fn current_texture_of(self: &Rc<Self>, surface: &Rc<PaintingSurface>) -> Result<Texture, Fallback> {
        self.render_canvas_draw_lists(Some(surface));
        self.ensure_texture(surface)?;
        self.make_texture_current(surface, false, false);
        match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side) => Ok(side.texture.clone()),
            _ => unreachable!("the surface has a texture"),
        }
    }

    /// Copies the pixels of the source into the target of the same size on the GPU, as a 2D canvas presents what it drew.
    /// Answers false, and copies nothing, where either surface cannot have a texture.
    pub fn copy_surface(self: &Rc<Self>, target: &Rc<PaintingSurface>, source: &Rc<PaintingSurface>) -> bool {
        if Rc::ptr_eq(target, source) || target.size() != source.size() || target.size().is_empty() {
            return false;
        }
        self.render_canvas_draw_lists(Some(source));
        self.flush_painters();
        let Ok(pixels) = self.ensure_texture_for(source, TextureFor::Existing) else {
            return false;
        };
        if self.ensure_texture(target).is_err() {
            return false;
        }
        // The pixels of a canvas in another color space go into the target converted, see `canvas_pixels_as_srgb()`.
        let converted = match pixels.to_xyz_d50 {
            Some(_) => match self.canvas_pixels_as_srgb(source, pixels) {
                Some(view) => Some(view),
                None => return false,
            },
            None => None,
        };
        self.make_texture_current(source, false, false);
        self.make_texture_current(target, true, true);
        {
            let source_side = source.gpu_side().borrow();
            let target_side = target.gpu_side().borrow();
            let (GpuSide::Texture(source_side), GpuSide::Texture(target_side)) = (&*source_side, &*target_side) else {
                unreachable!("both surfaces have a texture");
            };
            let whole = to_gpu_float_rect(rect_of_size(source.size()));
            if let Some(view) = &converted {
                self.render(
                    &target_side.texture,
                    &[Draw::DrawImage {
                        texture: view,
                        source: whole,
                        destination: whole,
                        transform: Transform::IDENTITY,
                        filter: Filter::Nearest,
                        constraint: compositor_renderer::SourceConstraint::Strict,
                        antialias: false,
                        clip: None,
                        opacity: 1.0,
                        blend_mode: BlendMode::Source,
                    }],
                );
            } else if self
                .renderer
                .borrow_mut()
                .copy_texels(&source_side.texture, &target_side.texture)
            {
                // A copy of the texels, where the textures allow it, costs less than a render pass.
                self.frame.borrow_mut().texture_copies += 1;
            } else {
                self.render(
                    &target_side.texture,
                    &[Draw::DrawTexture {
                        texture: &source_side.texture,
                        source: whole,
                        destination: whole,
                        transform: Transform::IDENTITY,
                        filter: Filter::Nearest,
                        opacity: 1.0,
                        blend_mode: BlendMode::Source,
                    }],
                );
            }
        }
        texture_alone_is_current(target);
        self.frame.borrow_mut().present_copies += 1;
        true
    }

    /// Keeps the native draws of a canvas that wait for their render, which this renders before anything reads the
    /// pixels of the canvas: before C++ touches them, a GPU draw reads the canvas, the canvas presents, and any paint of
    /// the GPU.
    pub(super) fn add_canvas_draw_list(&self, list: &Rc<RefCell<CanvasDrawList>>) {
        let mut lists = self.canvas_draw_lists.borrow_mut();
        lists.retain(|list| list.strong_count() > 0);
        lists.push(Rc::downgrade(list));
    }

    /// Renders the native draws of canvases that wait: those of the canvas of the surface, or of all canvases.
    pub(super) fn render_canvas_draw_lists(&self, surface: Option<&PaintingSurface>) {
        let lists: Vec<Rc<RefCell<CanvasDrawList>>> = self
            .canvas_draw_lists
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for list in lists {
            let waits = list.try_borrow().is_ok_and(|list_now| {
                !list_now.is_empty() && surface.is_none_or(|surface| Rc::as_ptr(list_now.surface()) == surface)
            });
            if waits {
                render_canvas_draw_list(&list, self);
            }
        }
    }

    /// Gives the surface of a 2D canvas a texture for its pixels, where it has none as it went back to memory. Its
    /// pixels go into the texture before the next draw into it.
    pub(super) fn ensure_canvas_texture(self: &Rc<Self>, surface: &PaintingSurface, pixels: CanvasPixels) {
        let _ = self.ensure_texture_for(surface, TextureFor::Canvas(pixels));
    }

    /// How the pixels in memory of the surface of a 2D canvas differ from those of other surfaces, or None where no
    /// texture can take them.
    pub fn canvas_pixels_of(&self, surface: &PaintingSurface) -> Option<CanvasPixels> {
        self.memory_pixels_of_any_kind(surface, false)
            .map(|(_, _, pixels)| pixels)
    }

    /// The texture of a 2D canvas whose native player takes its pixels, with the current pixels, see `canvas_texture()`.
    /// Fails where the surface cannot have a texture for them.
    pub fn canvas_texture_for(
        self: &Rc<Self>,
        surface: &PaintingSurface,
        pixels: CanvasPixels,
    ) -> Result<Texture, Fallback> {
        self.ensure_texture_for(surface, TextureFor::Canvas(pixels))?;
        self.canvas_texture(surface)
    }

    /// Another handle to the texture of the surface of a 2D canvas in another color space, through which image draws
    /// convert its pixels to sRGB. None where the renderer takes no such color space.
    pub(super) fn canvas_pixels_as_srgb(&self, surface: &PaintingSurface, pixels: CanvasPixels) -> Option<Texture> {
        let color_space = color_space_into(pixels.to_xyz_d50, pixels.transfer(), None)?;
        match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side) => side.texture.with_color_space(&color_space).ok(),
            _ => None,
        }
    }

    /// The texture of the surface of a 2D canvas that a native draw of another canvas reads, with the current pixels,
    /// and how its pixels differ from those of other surfaces.
    pub(super) fn current_canvas_texture_of(
        self: &Rc<Self>,
        surface: &Rc<PaintingSurface>,
    ) -> Result<(Texture, CanvasPixels), Fallback> {
        self.render_canvas_draw_lists(Some(surface));
        let pixels = self.ensure_texture_for(surface, TextureFor::Existing)?;
        self.make_texture_current(surface, false, false);
        match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side) => Ok((side.texture.clone(), pixels)),
            _ => unreachable!("the surface has a texture"),
        }
    }

    /// Keeps the textures of the surfaces of 2D canvases within `CANVAS_TEXTURE_BUDGET_BYTES`: past it, the canvases
    /// that played least recently, other than the one of `playing`, go back to memory. Their waiting draws render, their
    /// memory gets the pixels that only the texture holds, and their textures go. A canvas that plays again gets a
    /// texture again. Answers how many canvases went back to memory.
    pub(super) fn keep_canvas_textures_within_budget(&self, playing: &PaintingSurface) -> u64 {
        let lists: Vec<Rc<RefCell<CanvasDrawList>>> = self
            .canvas_draw_lists
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        let texture_bytes = |surface: &PaintingSurface| match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side) => side.texture.memory_bytes(),
            _ => 0,
        };
        let mut total: u64 = lists.iter().map(|list| texture_bytes(list.borrow().surface())).sum();
        if total <= CANVAS_TEXTURE_BUDGET_BYTES {
            return 0;
        }
        let mut by_play: Vec<(u64, Rc<RefCell<CanvasDrawList>>)> = lists
            .into_iter()
            .map(|list| {
                let last_play = list.borrow().last_play();
                (last_play, list)
            })
            .collect();
        by_play.sort_by_key(|(last_play, _)| *last_play);
        let mut evicted = 0;
        for (_, list) in by_play {
            if total <= CANVAS_TEXTURE_BUDGET_BYTES {
                break;
            }
            let surface = list.borrow().surface().clone();
            let bytes = texture_bytes(&surface);
            if bytes == 0 || std::ptr::eq(Rc::as_ptr(&surface), playing) {
                continue;
            }
            render_canvas_draw_list(&list, self);
            let mut gpu_side = surface.gpu_side().borrow_mut();
            if let GpuSide::Texture(side) = &mut *gpu_side {
                make_memory_current(&surface, side);
            }
            *gpu_side = GpuSide::None;
            total -= bytes;
            evicted += 1;
        }
        evicted
    }

    /// The texture of the surface of a 2D canvas that has one, with the current pixels, for native draws into it.
    pub(super) fn texture_for_canvas_draws(&self, surface: &PaintingSurface) -> Option<Texture> {
        self.make_texture_current(surface, true, false);
        match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side) => Some(side.texture.clone()),
            _ => None,
        }
    }

    /// The texture of the surface of a 2D canvas, with the current pixels, for native draws into it. Uploads only the
    /// pixels that Skia changed.
    pub fn canvas_texture(self: &Rc<Self>, surface: &PaintingSurface) -> Result<Texture, Fallback> {
        self.ensure_texture_for(surface, TextureFor::Existing)?;
        self.make_texture_current(surface, true, false);
        match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side) => Ok(side.texture.clone()),
            _ => unreachable!("the surface has a texture"),
        }
    }

    /// Whether memory holds every current pixel of the surface of a 2D canvas, so that C++ or a draw into memory can read
    /// it without a read back: no native draw of the canvas waits, and its texture holds no pixel that memory lacks.
    pub(super) fn canvas_memory_is_current(&self, surface: &PaintingSurface) -> bool {
        let draws_wait = self
            .canvas_draw_lists
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|list| {
                list.try_borrow().map_or(true, |list| {
                    !list.is_empty() && std::ptr::eq(Rc::as_ptr(list.surface()), surface)
                })
            });
        if draws_wait {
            return false;
        }
        match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side) => side.current != CurrentPixels::InTexture || side.stale.is_empty(),
            _ => true,
        }
    }

    /// Whether the texture of the surface holds the current pixels, and memory does not hold all of them.
    pub(super) fn only_texture_is_current(surface: &PaintingSurface) -> bool {
        matches!(&*surface.gpu_side().borrow(), GpuSide::Texture(side) if side.current == CurrentPixels::InTexture)
    }

    /// After native draws of a 2D canvas changed `written` of the texture of its surface, which held the current
    /// pixels: memory is stale there too.
    pub(super) fn canvas_texture_written(surface: &PaintingSurface, written: IntRect) {
        let whole = rect_of_size(surface.size());
        let written = written.intersected(whole);
        let mut gpu_side = surface.gpu_side().borrow_mut();
        let GpuSide::Texture(side) = &mut *gpu_side else {
            return;
        };
        if !written.is_empty() {
            side.pending_read_back = None;
        }
        match side.current {
            CurrentPixels::InBoth if written.is_empty() => {}
            CurrentPixels::InBoth => {
                side.current = CurrentPixels::InTexture;
                side.stale = written;
            }
            CurrentPixels::InTexture => side.stale = side.stale.united(written),
            CurrentPixels::InMemory => unreachable!("native draws go into a texture that holds the current pixels"),
        }
    }

    /// Before Skia draws into the surface of a 2D canvas, in place of the native player: makes memory current in
    /// `touched`, the pixels that the draws can read or change, or everywhere with `reads_all`. A read back is left out
    /// where the first draw replaces all the pixels that it would read, `replaced`. While Skia draws, the surface counts
    /// as current on both sides. `end_canvas_skia_draws()` brings the texture back.
    ///
    /// Draws that only add to what is below them with source-over, `additive`, need no read back: memory in `touched`
    /// becomes transparent, Skia draws into it, and those pixels are then drawn over the texture with source-over. Both
    /// give the same pixels within a level, as source-over of the draws over the pixels below is the same as source-over
    /// of the draws over each other first.
    pub(super) fn begin_canvas_skia_draws(
        self: &Rc<Self>,
        surface: &PaintingSurface,
        touched: IntRect,
        replaced: IntRect,
        reads_all: bool,
        additive: bool,
    ) -> CanvasSkiaDraws {
        let whole = rect_of_size(surface.size());
        let touched = touched.intersected(whole);
        let mut gpu_side = surface.gpu_side().borrow_mut();
        let GpuSide::Texture(side) = &mut *gpu_side else {
            return CanvasSkiaDraws {
                touched,
                ..CanvasSkiaDraws::default()
            };
        };
        self.finish_canvas_read_back(surface, side);
        let (mut memory_stale, texture_stale) = match side.current {
            CurrentPixels::InBoth => (IntRect::default(), IntRect::default()),
            CurrentPixels::InMemory => (IntRect::default(), side.stale),
            CurrentPixels::InTexture => (side.stale, IntRect::default()),
        };
        let mut read_back = IntRect::default();
        let needed = if reads_all {
            memory_stale
        } else {
            memory_stale.intersected(touched)
        };
        if additive && !reads_all && !needed.is_empty() && !replaced.contains_rect(needed) {
            drop(gpu_side);
            // The pixels that memory holds and the texture lacks go into the texture first, as memory is cleared.
            self.make_texture_current(surface, true, false);
            if let Some((pixels, stride, _)) = self.memory_pixels_of_any_kind(surface, true) {
                for row in touched.y..touched.y + touched.height {
                    let start = row as usize * stride + touched.x as usize * 4;
                    pixels[start..start + touched.width as usize * 4].fill(0);
                }
            }
            if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
                side.current = CurrentPixels::InBoth;
                note_memory_touch(surface, side);
            }
            return CanvasSkiaDraws {
                touched,
                memory_stale,
                texture_stale: IntRect::default(),
                read_back,
                overlay: true,
            };
        }
        if !memory_stale.is_empty() {
            if !needed.is_empty() && !replaced.contains_rect(needed) {
                self.flush_painters();
                self.take_back(side);
                let previous_activity = self.activity.replace(Activity::SkiaFallback);
                self.read_back(surface, &side.texture, false, needed);
                self.activity.set(previous_activity);
                read_back = needed;
            }
            // Memory holds the current pixels of `needed` now, or the first draw replaces them before any is read.
            if needed.contains_rect(memory_stale) {
                memory_stale = IntRect::default();
            }
        }
        side.current = CurrentPixels::InBoth;
        note_memory_touch(surface, side);
        CanvasSkiaDraws {
            touched,
            memory_stale,
            texture_stale,
            read_back,
            overlay: false,
        }
    }

    /// After Skia drew into the surface of a 2D canvas within the pixels that `begin_canvas_skia_draws()` was given.
    /// Where memory now holds every current pixel, the texture catches up when a GPU draw needs it, by rule 1, with
    /// the pixels that Skia changed. Else those pixels are uploaded now, and the texture holds every current pixel.
    /// Answers the texture of an overlay and the rect that it covers, which the waiting draws of the canvas draw over
    /// the texture with source-over, see `canvas_overlay()`.
    pub(super) fn end_canvas_skia_draws(
        &self,
        surface: &PaintingSurface,
        draws: &CanvasSkiaDraws,
    ) -> Option<(Texture, IntRect)> {
        if draws.overlay {
            return self.canvas_overlay(surface, draws);
        }
        let mut gpu_side = surface.gpu_side().borrow_mut();
        let GpuSide::Texture(side) = &mut *gpu_side else {
            return None;
        };
        if draws.memory_stale.is_empty() {
            let stale = draws.texture_stale.united(draws.touched);
            side.current = if stale.is_empty() {
                CurrentPixels::InBoth
            } else {
                CurrentPixels::InMemory
            };
            side.stale = stale;
            return None;
        }
        let texture = side.texture.clone();
        drop(gpu_side);
        self.upload(surface, &texture, true, draws.touched);
        if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
            side.current = CurrentPixels::InTexture;
            side.stale = draws.memory_stale;
        }
        None
    }

    /// Uploads what Skia drew into the cleared pixels of memory into an overlay texture, see `begin_canvas_skia_draws()`,
    /// and answers it with the rect that it covers, which the waiting draws of the canvas draw over the texture, so
    /// that it costs no render pass of its own. Memory then holds those pixels alone where they are, so the texture,
    /// with its waiting draws, alone holds the current pixels there.
    fn canvas_overlay(&self, surface: &PaintingSurface, draws: &CanvasSkiaDraws) -> Option<(Texture, IntRect)> {
        let rect = draws.touched.intersected(rect_of_size(surface.size()));
        let size = match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side) => (side.texture.width(), side.texture.height()),
            _ => return None,
        };
        let mut overlay = None;
        if !rect.is_empty()
            && let Some((pixels, stride, _)) = self.memory_pixels_of_any_kind(surface, false)
        {
            let texture = self.take_texture(size.0, size.1);
            let first = rect.y as usize * stride + rect.x as usize * 4;
            self.upload_pixels(&texture, rect, &pixels[first..], stride);
            overlay = Some((texture, rect));
        }
        if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
            side.current = CurrentPixels::InTexture;
            side.stale = draws.memory_stale.united(rect);
        }
        overlay
    }

    /// Sets where the pixels of a surface with a texture are current, as the check of the native player of a 2D canvas
    /// makes both sides hold the same pixels.
    pub(super) fn set_residency(surface: &PaintingSurface, current: CurrentPixels, stale: IntRect) {
        if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
            side.current = current;
            side.stale = stale;
            side.pending_read_back = None;
        }
    }

    /// Starts to read back the pixels of the surface of a 2D canvas that only its texture holds, so that memory holds
    /// every current pixel when it is next read, without a wait for the GPU where the GPU is done by then, see
    /// `finish_canvas_read_back()`. A canvas that scripts read often does this after each batch of its draws.
    pub(super) fn start_canvas_read_back(&self, surface: &PaintingSurface) {
        let rect = match &*surface.gpu_side().borrow() {
            GpuSide::Texture(side)
                if side.current == CurrentPixels::InTexture
                    && side.shared.is_none()
                    && !side.stale.is_empty()
                    && side
                        .pending_read_back
                        .as_ref()
                        .is_none_or(|(_, rect)| *rect != side.stale) =>
            {
                side.stale.intersected(rect_of_size(surface.size()))
            }
            _ => return,
        };
        self.flush_painters();
        let mut gpu_side = surface.gpu_side().borrow_mut();
        let GpuSide::Texture(side) = &mut *gpu_side else {
            return;
        };
        let pending = self
            .renderer
            .borrow_mut()
            .start_read_back(&side.texture, to_gpu_int_rect(rect));
        side.pending_read_back = pending.map(|pending| (pending, rect));
        let mut frame = self.frame.borrow_mut();
        frame.canvas.count_read_back_started(byte_count(IntSize {
            width: rect.width,
            height: rect.height,
        }));
    }

    /// Writes the pixels of the read back that `start_canvas_read_back()` started into memory, where it holds every
    /// pixel that memory lacks: memory then holds every current pixel. Drops it otherwise. Answers whether it wrote.
    fn finish_canvas_read_back(&self, surface: &PaintingSurface, side: &mut SurfaceTexture) -> bool {
        let Some((pending, rect)) = side.pending_read_back.take() else {
            return false;
        };
        if side.current != CurrentPixels::InTexture || side.stale != rect {
            return false;
        }
        let Some((pixels, stride, _)) = self.memory_pixels_of_any_kind(surface, true) else {
            return false;
        };
        let start = Instant::now();
        let first = rect.y as usize * stride + rect.x as usize * 4;
        let finished = self
            .renderer
            .borrow()
            .finish_read_back(pending, &mut pixels[first..], stride);
        let mut frame = self.frame.borrow_mut();
        frame.readback += start.elapsed();
        let Ok(waited) = finished else {
            return false;
        };
        frame.canvas.count_read_back_finished(waited);
        drop(frame);
        side.current = CurrentPixels::InBoth;
        note_memory_touch(surface, side);
        true
    }

    /// The texture of an image frame that a 2D canvas of the client draws, with the pixels that `lend` lends, see
    /// `image_frame_texture()`. `lend` takes the identity of the pixels that the cache holds, or 0, and a receiver,
    /// and answers the identity of the pixels that the frame has, or 0 where there is no such frame.
    ///
    /// For a canvas in another color space, whose map to XYZ D50 is `target_to_xyz_d50`, the texture converts the
    /// pixels to that color space, see `color_space_into()`.
    pub(super) fn canvas_image_texture(
        &self,
        client: u64,
        frame_id: u64,
        target_to_xyz_d50: Option<[[f32; 3]; 3]>,
        lend: impl FnOnce(u64, *mut c_void, unsafe extern "C" fn(*mut c_void, *const FfiImageFramePixels)) -> u64,
    ) -> Result<Texture, ImageFallback> {
        struct Receiver<'a> {
            composition: &'a GpuComposition,
            key: u64,
            frame_id: u64,
            target_to_xyz_d50: Option<[[f32; 3]; 3]>,
            texture: Option<Result<Texture, ImageFallback>>,
        }
        unsafe extern "C" fn receive(receiver: *mut c_void, pixels: *const FfiImageFramePixels) {
            // SAFETY: The receiver is the one below, and the host lends the pixels for the call.
            let (receiver, pixels) = unsafe { (&mut *receiver.cast::<Receiver<'_>>(), &*pixels) };
            let composition = receiver.composition;
            let converted;
            let pixels = match receiver.target_to_xyz_d50 {
                Some(target) => {
                    let Some(color_space) = ffi_color_space_into(&pixels.color_space, target) else {
                        receiver.texture = Some(Err(ImageFallback::ColorSpace));
                        return;
                    };
                    converted = FfiImageFramePixels { color_space, ..*pixels };
                    &converted
                }
                None => pixels,
            };
            receiver.texture = Some(composition.images.borrow_mut().draw_lent(
                &composition.renderer,
                &composition.device,
                receiver.key,
                receiver.frame_id,
                pixels,
                &|| composition.flush_painters(),
            ));
        }
        // The frames of the canvases of a client share the cache with those of pages, under a key that no context has,
        // and those of canvases in another color space under another.
        let key = CANVAS_IMAGES_KEY
            | client
            | if target_to_xyz_d50.is_some() {
                CANVAS_IMAGES_CONVERTED_KEY
            } else {
                0
            };
        let held = self.images.borrow().held_pixels_id(key, frame_id);
        let mut receiver = Receiver {
            composition: self,
            key,
            frame_id,
            target_to_xyz_d50,
            texture: None,
        };
        let pixels_id = lend(held, (&raw mut receiver).cast(), receive);
        if pixels_id == 0 {
            return Err(ImageFallback::Missing);
        }
        match receiver.texture {
            Some(texture) => texture,
            None => self.images.borrow_mut().draw_held(key, frame_id),
        }
    }

    /// Drops the textures of the image frames that the 2D canvases of the client drew.
    pub fn forget_canvas_images(&self, client: u64) {
        let mut images = self.images.borrow_mut();
        images.keep_only(CANVAS_IMAGES_KEY | client, None);
        images.keep_only(CANVAS_IMAGES_KEY | CANVAS_IMAGES_CONVERTED_KEY | client, None);
        self.videos.borrow_mut().keep_only(CANVAS_IMAGES_KEY | client, None);
    }

    /// Writes an event to the stats log of the process, where it has one. `json` is the data of the event, an object.
    pub(super) fn log_stats_event(&self, name: &str, json: &str) {
        // SAFETY: The host outlives this.
        if unsafe { (self.host.has_stats_log)(self.host.host) } {
            // SAFETY: The host outlives this, and reads the name and the data during the call.
            unsafe {
                (self.host.log_stats_event)(
                    self.host.host,
                    ak::Span::new(name.as_bytes()),
                    ak::Span::new(json.as_bytes()),
                );
            }
        }
    }

    /// The time of the GPU draws and of the transfers of the frame so far.
    pub(super) fn gpu_work_time(&self) -> Duration {
        self.frame.borrow().gpu_work()
    }

    /// Adds what the native player of a 2D canvas did to the counters of the frame.
    pub fn count_canvas(&self, counters: &CanvasCounters) {
        self.frame.borrow_mut().canvas.add(counters);
    }

    /// Submits the GPU work that waits where the draws of canvases piled up much of it since the last submission, as
    /// when no frame of a page follows them.
    pub(super) fn submit_piled_up_work(&self) {
        let counters = self.renderer.borrow().frame_counters();
        let (submissions, staging_bytes, render_passes) = self.work_since_submission.get();
        if counters.submissions != submissions {
            self.work_since_submission
                .set((counters.submissions, counters.staging_bytes, counters.render_passes));
            return;
        }
        if counters.staging_bytes - staging_bytes > PILED_UP_STAGING_BYTES
            || counters.render_passes - render_passes > PILED_UP_RENDER_PASSES
        {
            self.renderer.borrow_mut().flush();
            let counters = self.renderer.borrow().frame_counters();
            self.work_since_submission
                .set((counters.submissions, counters.staging_bytes, counters.render_passes));
        }
    }

    /// Writes pixels in memory into a rect of the texture. Row y of the rect starts at `pixels[y * stride]`.
    pub(super) fn upload_pixels(&self, texture: &Texture, rect: IntRect, pixels: &[u8], stride: usize) {
        if rect.is_empty() {
            return;
        }
        let start = Instant::now();
        self.renderer
            .borrow_mut()
            .upload(texture, to_gpu_int_rect(rect), pixels, stride);
        let mut frame = self.frame.borrow_mut();
        frame.upload_bytes += byte_count(IntSize {
            width: rect.width,
            height: rect.height,
        });
        frame.upload += start.elapsed();
    }

    /// Reads a rect of the texture into memory, after the GPU work so far. Row y of the rect goes to
    /// `pixels[y * stride]`.
    pub(super) fn read_back_pixels(&self, texture: &Texture, rect: IntRect, pixels: &mut [u8], stride: usize) {
        if rect.is_empty() {
            return;
        }
        let start = Instant::now();
        let read = self
            .renderer
            .borrow_mut()
            .read_back(texture, to_gpu_int_rect(rect), pixels, stride);
        if read.is_err() {
            ak::warnln!("Compositor: Reading pixels back from a texture failed");
        }
        let mut frame = self.frame.borrow_mut();
        frame.readback_bytes += byte_count(IntSize {
            width: rect.width,
            height: rect.height,
        });
        frame.readback += start.elapsed();
    }

    /// Rule 5 for a flush, and with `hands_off`, rules 5 and 7 for the submission of a frame. Submits the GPU work that
    /// waits, see rule 9. Answers whether whoever shows the surface reads it from its texture, and where the device can
    /// make one, a file that becomes readable once the GPU is done with the frame.
    pub fn make_pixels_current_to_present(
        self: &Rc<Self>,
        surface: &PaintingSurface,
        hands_off: bool,
    ) -> (bool, Option<WorkDoneFile>) {
        if !is_shown_from_texture(surface) {
            let previous_activity = self.activity.replace(Activity::Presenting);
            before_memory_is_read(surface);
            self.activity.set(previous_activity);
            self.renderer.borrow_mut().flush();
            return (false, None);
        }
        self.flush_painters();
        if current_pixels(surface) == Some(CurrentPixels::InMemory) {
            if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
                self.take_back(side);
            }
            self.make_texture_current(surface, true, false);
        }
        texture_alone_is_current(surface);
        let mut work_done = None;
        if hands_off && let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
            work_done = self.hand_off(side, true);
            self.frame.borrow_mut().frames_from_texture += 1;
        }
        self.renderer.borrow_mut().flush();
        (true, work_done)
    }

    /// Rule 9: submits the GPU work that waits, as for a frame without a store.
    pub fn submit_waiting_work(&self) {
        self.flush_painters();
        self.renderer.borrow_mut().flush();
    }

    /// Wraps the image that C++ made for the store as the texture that the surface is shown from, see rule 6. Fails,
    /// and stops the sharing of textures, where the image cannot be wrapped.
    pub fn show_from_texture(self: &Rc<Self>, surface: &PaintingSurface, image: RendererImage) -> bool {
        let Some(shared_textures) = self.shared_textures.as_ref().filter(|_| self.shares_textures.get()) else {
            return false;
        };
        let wrapped = shared_textures.wrap(&self.device, &self.renderer.borrow(), image, surface.size());
        match wrapped {
            Ok((texture, shared)) => {
                *surface.gpu_side().borrow_mut() = GpuSide::Texture(Box::new(SurfaceTexture {
                    composition: self.clone(),
                    texture,
                    current: CurrentPixels::InTexture,
                    stale: rect_of_size(surface.size()),
                    shared: Some(shared),
                    memory_touched_before_sweep: None,
                    gpu_used_memory: false,
                    canvas_pixels: CanvasPixels::default(),
                    pending_read_back: None,
                }));
                true
            }
            Err(error) => {
                ak::warnln!(
                    "Compositor: Unable to wrap a store as a texture, so stores are shared bitmaps from now on: {error}"
                );
                self.stop_sharing_textures();
                false
            }
        }
    }

    /// Whether stores are to be shown from textures that the presentation shares.
    pub fn shares_textures(&self) -> bool {
        self.shares_textures.get()
    }

    /// Whether stores of the kind `SharedGpuImage` are to be made, as textures that the presentation shares.
    pub fn makes_shared_gpu_images(&self) -> bool {
        self.shares_textures()
            && self
                .shared_textures
                .as_ref()
                .is_some_and(SharedTextures::makes_gpu_images)
    }

    /// After a store that the presentation shares could not be made, stores are shared bitmaps.
    pub fn stop_sharing_textures(&self) {
        self.shares_textures.set(false);
    }

    /// Rules 7 and 8: takes a texture that the presentation shares back before GPU work on it, first in the next
    /// submission.
    fn take_back(&self, side: &mut SurfaceTexture) {
        let (Some(shared_textures), Some(shared)) = (&self.shared_textures, &mut side.shared) else {
            return;
        };
        side.gpu_used_memory |= shared.memory_is_texture();
        if shared.is_handed_off() {
            let start = Instant::now();
            if let Some(acquire) = shared_textures.take_back(&self.device, shared) {
                self.renderer.borrow_mut().put_first(acquire);
            }
            let mut frame = self.frame.borrow_mut();
            frame.take_backs += 1;
            frame.hand_off += start.elapsed();
        }
    }

    /// Rules 7 and 8: hands a texture that the presentation shares to it, at the end of a submission of the GPU work
    /// that waits. With `signals`, that submission signals the frame where it can, see rule 9, and the file of the
    /// signal is answered.
    fn hand_off(&self, side: &mut SurfaceTexture, signals: bool) -> Option<WorkDoneFile> {
        let (Some(shared_textures), Some(shared)) = (&self.shared_textures, &mut side.shared) else {
            return None;
        };
        if shared.is_handed_off() {
            return None;
        }
        let start = Instant::now();
        let release = shared_textures.hand_off(&self.device, &mut self.renderer.borrow_mut(), &side.texture, shared);
        let submit = || {
            self.renderer.borrow_mut().flush_with(release);
        };
        let work_done = match self.frame_signal.as_ref().filter(|_| signals) {
            Some(frame_signal) => frame_signal.submit_with_signal(&self.queue, submit),
            None => {
                submit();
                None
            }
        };
        let mut frame = self.frame.borrow_mut();
        frame.hand_offs += 1;
        frame.hand_off += start.elapsed();
        frame.frames_signaled += u64::from(work_done.is_some());
        work_done
    }

    /// Ends the counting for a frame, and logs what it did to the stats log, with the totals so far. With a stats log or
    /// in the developer mode of paint_check.rs, the totals also go to the standard error every few seconds. A flush
    /// inside a paint, as of the frame of a context that its parent draws, belongs to the frame of the parent.
    pub fn end_frame(&self, ended_by: &str) {
        if self.paint_depth.get() > 0 {
            return;
        }
        // The masks that the glyph cache drops at the end of the frame can be given out again, so the draws that read
        // them run first.
        if self.glyphs.borrow().drops_masks_at_frame_end() {
            self.flush_painters();
        }
        self.glyphs.borrow_mut().end_frame();
        let mut frame = std::mem::take(&mut *self.frame.borrow_mut());
        let glyphs = self.glyphs.borrow_mut().take_counters();
        frame.glyphs.add(&glyphs);
        let images = self.images.borrow_mut().end_frame();
        frame.images.add(&images);
        let videos = self.videos.borrow_mut().end_frame();
        frame.videos.add(&videos);
        let coverages = self.coverages.borrow_mut().take_counters();
        frame.coverages.add(&coverages);
        let gradients = self.gradients.borrow_mut().take_counters();
        frame.gradients.add(&gradients);
        let submission = self.renderer.borrow().frame_counters();
        frame.submission = counters_between(&self.submission_at_frame_end.replace(submission), &submission);
        let mut total = self.total.borrow_mut();
        total.add(&frame);
        // The event of a frame costs more than the counting, so it is only made where a stats log takes it.
        // SAFETY: The host outlives this.
        let has_stats_log = unsafe { (self.host.has_stats_log)(self.host.host) };
        if has_stats_log {
            let json = format!(
                "{{\"ended_by\":\"{ended_by}\",\"frame\":{},\"total\":{},\"glyph_atlas\":{},\"image_textures\":{},\
                 \"path_coverage_cache\":{},\"gradient_cache\":{},\"contents_for_skia\":{}}}",
                frame.to_json(),
                total.to_json(),
                self.glyph_atlas_json(),
                self.image_textures_json(),
                self.coverage_cache_json(),
                self.gradient_cache_json(),
                self.contents_for_skia.borrow().last_asked.len()
            );
            self.log_stats_event("gpu_composition", &json);
        }
        drop(total);
        // The check of paint_check.rs logs its totals more often, as the processes of tests live only for a short time.
        let interval = if self.paint_check.is_some() {
            CHECKED_TOTALS_LOG_INTERVAL
        } else {
            TOTALS_LOG_INTERVAL
        };
        if (has_stats_log || self.paint_check.is_some()) && self.totals_logged_at.get().elapsed() >= interval {
            self.totals_logged_at.set(Instant::now());
            self.log_totals();
        }
        self.sweep();
    }

    /// Rule 11, and the end of spares that no paint took for `SPARE_KEEP_TIME`. Runs at most every
    /// `MEMORY_SWEEP_INTERVAL`.
    fn sweep(&self) {
        let now = Instant::now();
        if now.duration_since(self.memory_swept_at.get()) < MEMORY_SWEEP_INTERVAL {
            return;
        }
        self.memory_swept_at.set(now);
        let sweep = self.next_memory_sweep.get();
        self.next_memory_sweep.set(sweep + 1);
        let (mut given_back, mut given_back_bytes) = (0, 0);
        let mut holders = std::mem::take(&mut *self.memory_holders.borrow_mut());
        holders.retain(|holder| {
            let Some(surface) = holder.upgrade() else {
                return false;
            };
            let mut gpu_side = surface.gpu_side().borrow_mut();
            let GpuSide::Texture(side) = &mut *gpu_side else {
                return false;
            };
            let Some(touched_before_sweep) = side.memory_touched_before_sweep else {
                return false;
            };
            if touched_before_sweep >= sweep || side.current == CurrentPixels::InMemory {
                return true;
            }
            side.memory_touched_before_sweep = None;
            drop(gpu_side);
            // SAFETY: The host outlives the composition, and the surface is live.
            if unsafe { (self.host.discard_surface_pixels)(Rc::as_ptr(&surface)) } {
                if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
                    side.current = CurrentPixels::InTexture;
                    side.stale = rect_of_size(surface.size());
                }
                given_back += 1;
                given_back_bytes += byte_count(surface.size());
            }
            false
        });
        self.memory_holders.borrow_mut().extend(holders);
        self.textured_surfaces
            .borrow_mut()
            .retain(|surface| surface.strong_count() > 0);
        self.spare_textures
            .borrow_mut()
            .retain(|(_, spared_at)| now.duration_since(*spared_at) < SPARE_KEEP_TIME);
        self.videos
            .borrow_mut()
            .drop_unused(|key| key & CANVAS_IMAGES_KEY != 0, CANVAS_VIDEO_KEEP_TIME);
        self.images.borrow_mut().drop_unused(now);
        let mut frame = self.frame.borrow_mut();
        frame.memory_given_back += given_back;
        frame.memory_given_back_bytes += given_back_bytes;
    }

    fn glyph_atlas_json(&self) -> String {
        let (pages, page_bytes, mask_bytes, masks) = self.glyphs.borrow().usage();
        format!("{{\"pages\":{pages},\"page_bytes\":{page_bytes},\"mask_bytes\":{mask_bytes},\"masks\":{masks}}}")
    }

    fn coverage_cache_json(&self) -> String {
        let (entries, bytes) = self.coverages.borrow().usage();
        format!("{{\"entries\":{entries},\"bytes\":{bytes}}}")
    }

    fn gradient_cache_json(&self) -> String {
        let (entries, bytes) = self.gradients.borrow().usage();
        format!("{{\"entries\":{entries},\"bytes\":{bytes}}}")
    }

    fn image_textures_json(&self) -> String {
        let (textures, bytes) = self.images.borrow().usage();
        let (videos, video_bytes) = self.videos.borrow().usage();
        let (tiles, tile_bytes) = self.tile_rasters.borrow().usage();
        format!(
            "{{\"textures\":{textures},\"bytes\":{bytes},\"budget\":{IMAGE_TEXTURE_BUDGET_BYTES},\"videos\":{videos},\
             \"video_bytes\":{video_bytes},\"tile_rasters\":{tiles},\"tile_raster_bytes\":{tile_bytes}}}"
        )
    }

    /// Writes the totals so far to the standard error, which helper processes log.
    fn log_totals(&self) {
        ak::warnln!("Compositor: wgpu composition so far: {}", self.total.borrow().to_json());
        ak::warnln!("Compositor: wgpu glyph atlas: {}", self.glyph_atlas_json());
        ak::warnln!("Compositor: wgpu image textures: {}", self.image_textures_json());
        ak::warnln!("Compositor: wgpu path coverage cache: {}", self.coverage_cache_json());
        ak::warnln!("Compositor: wgpu gradient cache: {}", self.gradient_cache_json());
        if let Some(check) = &self.paint_check {
            ak::warnln!("Compositor: wgpu paints compared with Skia so far: {}", check.to_json());
        }
    }

    fn draw_surface_on_gpu(
        self: &Rc<Self>,
        target: &Rc<PaintingSurface>,
        source: &Rc<PaintingSurface>,
        source_rect: IntRect,
        target_rect: IntRect,
        blend: SurfaceBlend,
        sampling: SurfaceSampling,
    ) -> Result<(), Fallback> {
        if Rc::ptr_eq(target, source) {
            return Err(Fallback::SameSurface);
        }
        let state = self.canvas_state(target);
        let Some(draw) = plan_surface_draw(&state, source.size(), source_rect, target_rect, target.size(), sampling)?
        else {
            return Ok(());
        };
        let blend_mode = match blend {
            SurfaceBlend::Source => BlendMode::Source,
            SurfaceBlend::SourceOver => BlendMode::SourceOver,
        };
        self.ensure_texture(source)?;
        self.ensure_texture(target)?;
        self.make_texture_current(source, false, false);
        let replaces_every_pixel = draw.replaces_every_pixel && blend_mode == BlendMode::Source;
        self.make_texture_current(target, true, replaces_every_pixel);

        {
            let source_side = source.gpu_side().borrow();
            let target_side = target.gpu_side().borrow();
            let (GpuSide::Texture(source_side), GpuSide::Texture(target_side)) = (&*source_side, &*target_side) else {
                unreachable!("both surfaces have a texture");
            };
            self.render(
                &target_side.texture,
                &[
                    Draw::SetScissor(Some(to_gpu_int_rect(draw.scissor))),
                    Draw::DrawTexture {
                        texture: &source_side.texture,
                        source: draw.source,
                        destination: draw.destination,
                        transform: draw.transform,
                        filter: draw.filter,
                        opacity: 1.0,
                        blend_mode,
                    },
                ],
            );
        }
        texture_alone_is_current(target);
        self.frame.borrow_mut().gpu_draws += 1;
        Ok(())
    }

    fn clear_texture(&self, surface: &PaintingSurface, color: Color) -> Result<(), Fallback> {
        let state = self.canvas_state(surface);
        let Some(clip) = clip_of(&state)? else {
            return Ok(());
        };
        let mut gpu_side = surface.gpu_side().borrow_mut();
        let GpuSide::Texture(side) = &mut *gpu_side else {
            unreachable!("only a surface with a texture is cleared on the GPU");
        };
        self.take_back(side);
        self.render(
            &side.texture,
            &[
                Draw::SetScissor(Some(to_gpu_int_rect(clip))),
                Draw::Clear(compositor_renderer::Color::from_argb(color.0)),
            ],
        );
        self.frame.borrow_mut().gpu_clears += 1;
        Ok(())
    }

    /// Gives the surface a texture where it has none yet, and readies it for GPU work, as in rule 7. Fails for a surface
    /// that cannot have one, and remembers why. The texture of a 2D canvas whose pixels differ from those of other
    /// surfaces is left to the native player of the canvas, see `CanvasPixels`.
    fn ensure_texture(self: &Rc<Self>, surface: &PaintingSurface) -> Result<(), Fallback> {
        self.ensure_texture_for(surface, TextureFor::Plain).map(|_| ())
    }

    /// As `ensure_texture()`, for the pixels that `wanted` takes. Answers the pixels of the texture.
    fn ensure_texture_for(
        self: &Rc<Self>,
        surface: &PaintingSurface,
        wanted: TextureFor,
    ) -> Result<CanvasPixels, Fallback> {
        match &mut *surface.gpu_side().borrow_mut() {
            GpuSide::Texture(side) => {
                let usable = match wanted {
                    TextureFor::Plain => side.canvas_pixels.is_plain(),
                    TextureFor::Canvas(pixels) => side.canvas_pixels == pixels,
                    TextureFor::Existing => true,
                };
                if !usable {
                    return Err(Fallback::PixelFormat);
                }
                self.take_back(side);
                return Ok(side.canvas_pixels);
            }
            GpuSide::Unusable(reason) => return Err(*reason),
            GpuSide::None => {}
        }
        let (side, result) = match self.create_texture(surface, wanted) {
            Ok((texture, canvas_pixels)) => (
                GpuSide::Texture(Box::new(SurfaceTexture {
                    composition: self.clone(),
                    texture,
                    current: CurrentPixels::InMemory,
                    stale: rect_of_size(surface.size()),
                    shared: None,
                    memory_touched_before_sweep: None,
                    gpu_used_memory: false,
                    canvas_pixels,
                    pending_read_back: None,
                })),
                Ok(canvas_pixels),
            ),
            // A 2D canvas whose pixels only its native player takes can still get a texture for that player.
            Err(Fallback::PixelFormat)
                if matches!(wanted, TextureFor::Plain | TextureFor::Existing)
                    && self.memory_pixels_of_any_kind(surface, false).is_some() =>
            {
                return Err(Fallback::PixelFormat);
            }
            Err(reason) => (GpuSide::Unusable(reason), Err(reason)),
        };
        *surface.gpu_side().borrow_mut() = side;
        // Skia may have written the memory before the surface had a texture.
        if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
            note_memory_touch(surface, side);
            // SAFETY: Every surface is the value of an Rc, see painting_surface.rs, and this one is live.
            let surface = unsafe { PaintingSurface::retained_from_ffi(surface) };
            self.textured_surfaces.borrow_mut().push(Rc::downgrade(&surface));
        }
        result
    }

    fn create_texture(
        &self,
        surface: &PaintingSurface,
        wanted: TextureFor,
    ) -> Result<(Texture, CanvasPixels), Fallback> {
        let IntSize { width, height } = surface.size();
        let max = self.device.limits().max_texture_dimension_2d;
        let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
            return Err(Fallback::TooLarge);
        };
        if width == 0 || height == 0 || width > max || height > max {
            return Err(Fallback::TooLarge);
        }
        let canvas_pixels = match (self.memory_pixels_of_any_kind(surface, false), wanted) {
            (Some((_, _, pixels)), TextureFor::Plain | TextureFor::Existing) if pixels.is_plain() => pixels,
            (Some((_, _, pixels)), TextureFor::Canvas(wanted)) if pixels == wanted => pixels,
            _ => return Err(Fallback::PixelFormat),
        };
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let texture = self.renderer.borrow().create_texture(width, height);
        // A native backend answers at once.
        match std::pin::pin!(scope.pop()).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(None) => Ok((texture, canvas_pixels)),
            _ => Err(Fallback::TextureCreationFailed),
        }
    }

    /// Rule 1: uploads the pixels where the texture is stale, unless the draw replaces every one.
    fn make_texture_current(&self, surface: &PaintingSurface, is_target: bool, replaces_every_pixel: bool) {
        if current_pixels(surface) != Some(CurrentPixels::InMemory) {
            return;
        }
        if !replaces_every_pixel && !memory_is_texture(surface) {
            // The upload lands before the next render, so the draws that wait, which can read the texture, run first.
            self.flush_painters();
            let (texture, stale) = match &*surface.gpu_side().borrow() {
                GpuSide::Texture(side) => (side.texture.clone(), side.stale),
                _ => unreachable!("the surface has a texture"),
            };
            self.upload(surface, &texture, is_target, stale);
        }
        if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
            side.current = CurrentPixels::InBoth;
        }
    }

    /// Uploads the pixels of `rect` of the surface from memory.
    fn upload(&self, surface: &PaintingSurface, texture: &Texture, is_target: bool, rect: IntRect) {
        let rect = rect.intersected(rect_of_size(surface.size()));
        if rect.is_empty() {
            return;
        }
        let start = Instant::now();
        let Some((pixels, stride, _)) = self.memory_pixels_of_any_kind(surface, false) else {
            unreachable!("a surface with a texture has pixels in memory");
        };
        let first = rect.y as usize * stride + rect.x as usize * 4;
        self.renderer
            .borrow_mut()
            .upload(texture, to_gpu_int_rect(rect), &pixels[first..], stride);
        let mut frame = self.frame.borrow_mut();
        if is_shown_from_texture(surface) {
            frame.temporary_copy_uploads += 1;
        } else {
            frame.uploads += 1;
            frame.uploads_of_targets += u64::from(is_target);
        }
        frame.upload_bytes += byte_count(IntSize {
            width: rect.width,
            height: rect.height,
        });
        frame.upload += start.elapsed();
    }

    /// Reads `rect` of the texture of the surface back into its pixels in memory, which for a surface shown from its
    /// texture makes a temporary copy.
    fn read_back(&self, surface: &PaintingSurface, texture: &Texture, into_temporary_copy: bool, rect: IntRect) {
        let rect = rect.intersected(rect_of_size(surface.size()));
        if rect.is_empty() {
            return;
        }
        let start = Instant::now();
        let Some((pixels, stride, _)) = self.memory_pixels_of_any_kind(surface, true) else {
            unreachable!("a surface with a texture has pixels in memory");
        };
        let first = rect.y as usize * stride + rect.x as usize * 4;
        let read = self
            .renderer
            .borrow_mut()
            .read_back(texture, to_gpu_int_rect(rect), &mut pixels[first..], stride);
        if read.is_err() {
            ak::warnln!("Compositor: Reading the pixels of a surface back from its texture failed");
        }
        let mut frame = self.frame.borrow_mut();
        if into_temporary_copy {
            frame.temporary_copies += 1;
        } else {
            frame.readbacks[self.activity.get() as usize] += 1;
        }
        frame.readback_bytes += byte_count(IntSize {
            width: rect.width,
            height: rect.height,
        });
        frame.readback += start.elapsed();
    }

    /// The pixels of the surface in memory and the bytes per row, or None where they are not 8-bit BGRA with
    /// premultiplied alpha in sRGB. With `will_write`, Skia is told first that they change.
    #[allow(clippy::mut_from_ref)]
    pub(super) fn memory_pixels<'a>(
        &self,
        surface: &'a PaintingSurface,
        will_write: bool,
    ) -> Option<(&'a mut [u8], usize)> {
        self.memory_pixels_of_any_kind(surface, will_write)
            .filter(|(_, _, kind)| kind.is_plain())
            .map(|(pixels, stride, _)| (pixels, stride))
    }

    /// As `memory_pixels()`, for the pixels of any surface that can have a texture, with how they differ from those
    /// of other surfaces. The transfers between memory and a texture copy them as they are.
    #[allow(clippy::mut_from_ref)]
    pub(super) fn memory_pixels_of_any_kind<'a>(
        &self,
        surface: &'a PaintingSurface,
        will_write: bool,
    ) -> Option<(&'a mut [u8], usize, CanvasPixels)> {
        let mut pixels = FfiSurfacePixels {
            data: std::ptr::null_mut(),
            stride: 0,
            opaque: false,
            color_space: FfiColorSpace::default(),
        };
        // SAFETY: The surface is live, and the host writes where its pixels are where it answers true.
        if !unsafe { (self.host.surface_pixels)(surface, will_write, &raw mut pixels) } {
            return None;
        }
        let kind = CanvasPixels::of(&pixels)?;
        let IntSize { width, height } = surface.size();
        let length = pixels.stride * (height as usize - 1) + width as usize * 4;
        // SAFETY: The pixels stay where they are for as long as the surface lives, and only the copy that the caller
        //         makes uses them until it returns.
        Some((
            unsafe { ak::slice_from_raw_parts_mut(pixels.data, length) },
            pixels.stride,
            kind,
        ))
    }

    pub(super) fn canvas_state(&self, surface: &PaintingSurface) -> FfiCanvasState {
        let mut state = FfiCanvasState::default();
        // SAFETY: The surface is live, and the host writes the state.
        unsafe { (self.host.surface_canvas_state)(surface, &raw mut state) };
        state
    }

    pub(super) fn render(&self, target: &Texture, draws: &[Draw<'_>]) {
        let whole = TargetPart {
            x: 0,
            y: 0,
            width: target.width(),
            height: target.height(),
        };
        self.render_part(target, whole, draws);
    }

    /// Renders draws into a texture that holds `part` of a larger target, see `Renderer::render_part()`.
    pub(super) fn render_part(&self, target: &Texture, part: TargetPart, draws: &[Draw<'_>]) {
        let start = Instant::now();
        let mut renderer = self.renderer.borrow_mut();
        renderer.render_part(target, part, draws);
        let stats = renderer.last_render_stats();
        drop(renderer);
        let mut frame = self.frame.borrow_mut();
        frame.render += start.elapsed();
        frame.images.mip_levels_made += u64::from(stats.mip_levels_made);
        frame.clips += u64::from(stats.clips);
        frame.clip_masks += u64::from(stats.clip_masks);
        frame.clip_mask_bytes += stats.clip_mask_bytes;
        frame.renders += 1;
        frame.render_passes_of_lists += u64::from(stats.passes) + 1;
        frame.gradients_uploaded += u64::from(stats.gradients);
        frame.shadows += u64::from(stats.shadows);
        frame.renders_with_shadows += u64::from(stats.shadows > 0);
        frame.shadow_regions += u64::from(stats.shadow_regions);
        frame.shadow_passes += u64::from(stats.shadow_passes);
        frame.blur_page_bytes += stats.blur_texture_bytes;
        frame.dropped_draws += u64::from(stats.dropped_draws);
    }

    /// Submits the GPU work that waits, and waits until the GPU is done with all work, before C++ touches memory that
    /// is the texture of a surface.
    fn wait_for_gpu_work(&self) {
        let start = Instant::now();
        self.renderer.borrow_mut().flush();
        if let Err(error) = self.device.poll(wgpu::PollType::wait_indefinitely()) {
            ak::warnln!("Compositor: Waiting for the GPU failed: {error}");
        }
        let mut frame = self.frame.borrow_mut();
        frame.gpu_waits += 1;
        frame.gpu_wait += start.elapsed();
    }

    fn count_fallback(&self, reason: Fallback) {
        self.frame.borrow_mut().fallbacks[reason as usize] += 1;
    }
}

/// Rule 2, before C++ reads the pixels of the surface in memory.
pub fn before_memory_is_read(surface: &PaintingSurface) {
    render_canvas_draws_before_access(surface);
    flush_painters_before_read_back(surface);
    if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
        make_memory_current(surface, side);
        note_memory_touch(surface, side);
    }
}

/// Rule 3, before C++ writes the pixels of the surface in memory.
pub fn before_memory_is_written(surface: &PaintingSurface) {
    render_canvas_draws_before_access(surface);
    flush_painters_before_read_back(surface);
    if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
        make_memory_current(surface, side);
        side.current = CurrentPixels::InMemory;
        side.stale = rect_of_size(surface.size());
        note_memory_touch(surface, side);
    }
}

/// Rule 11: notes that C++ or a read back touched the memory of the surface, which keeps the memory until a sweep after
/// the next one.
fn note_memory_touch(surface: &PaintingSurface, side: &mut SurfaceTexture) {
    if side.shared.is_some() {
        return;
    }
    let next_sweep = side.composition.next_memory_sweep.get();
    if side.memory_touched_before_sweep.replace(next_sweep).is_none() {
        // SAFETY: Every surface is the value of an Rc, see painting_surface.rs, and this one is live.
        let surface = unsafe { PaintingSurface::retained_from_ffi(surface) };
        side.composition
            .memory_holders
            .borrow_mut()
            .push(Rc::downgrade(&surface));
    }
}

/// The native draws that wait for the canvas of the surface render before C++ touches its pixels.
fn render_canvas_draws_before_access(surface: &PaintingSurface) {
    let composition = match &*surface.gpu_side().borrow() {
        GpuSide::Texture(side) => side.composition.clone(),
        _ => return,
    };
    composition.render_canvas_draw_lists(Some(surface));
}

/// A read back of the texture of the surface, and a wait for the GPU work on memory that is the texture, must come
/// after the draws that open painters hold.
fn flush_painters_before_read_back(surface: &PaintingSurface) {
    let composition = match &*surface.gpu_side().borrow() {
        GpuSide::Texture(side) if side.current == CurrentPixels::InTexture || side.gpu_used_memory => {
            side.composition.clone()
        }
        _ => return,
    };
    composition.flush_painters();
}

fn make_memory_current(surface: &PaintingSurface, side: &mut SurfaceTexture) {
    if side.shared.as_ref().is_some_and(SharedTexture::memory_is_texture) {
        if std::mem::take(&mut side.gpu_used_memory) {
            side.composition.wait_for_gpu_work();
        }
        if side.current == CurrentPixels::InTexture {
            side.current = CurrentPixels::InBoth;
        }
        return;
    }
    if side.current != CurrentPixels::InTexture {
        return;
    }
    let composition = side.composition.clone();
    if composition.finish_canvas_read_back(surface, side) {
        return;
    }
    // Rule 7: a texture that the presentation shows stays with it.
    let was_handed_off = side.shared.as_ref().is_some_and(SharedTexture::is_handed_off);
    composition.take_back(side);
    // Rule 6: the memory of a temporary copy holds nothing before the read back.
    let rect = if side.shared.is_some() {
        rect_of_size(surface.size())
    } else {
        side.stale
    };
    composition.read_back(surface, &side.texture, side.shared.is_some(), rect);
    if was_handed_off {
        composition.hand_off(side, false);
    }
    side.current = CurrentPixels::InBoth;
    note_memory_touch(surface, side);
}

/// Only the texture of the surface holds the current pixels now, as after a GPU draw into it. Rule 6: the memory of a
/// temporary copy goes back to the system.
pub fn texture_alone_is_current(surface: &PaintingSurface) {
    let mut gpu_side = surface.gpu_side().borrow_mut();
    let GpuSide::Texture(side) = &mut *gpu_side else {
        return;
    };
    let had_temporary_copy = side.shared.as_ref().is_some_and(|shared| !shared.memory_is_texture())
        && side.current != CurrentPixels::InTexture;
    side.current = CurrentPixels::InTexture;
    side.stale = rect_of_size(surface.size());
    side.pending_read_back = None;
    let composition = side.composition.clone();
    drop(gpu_side);
    if had_temporary_copy {
        // SAFETY: The host outlives the composition, and the surface is live.
        unsafe { (composition.host.discard_surface_pixels)(surface) };
    }
}

/// Whether the pixels in memory of the surface are its texture.
fn memory_is_texture(surface: &PaintingSurface) -> bool {
    let gpu_side = surface.gpu_side().borrow();
    let GpuSide::Texture(side) = &*gpu_side else {
        return false;
    };
    side.shared.as_ref().is_some_and(SharedTexture::memory_is_texture)
}

/// Whether the surface is shown from a texture that the presentation shares.
fn is_shown_from_texture(surface: &PaintingSurface) -> bool {
    matches!(&*surface.gpu_side().borrow(), GpuSide::Texture(side) if side.shared.is_some())
}

fn current_pixels(surface: &PaintingSurface) -> Option<CurrentPixels> {
    match &*surface.gpu_side().borrow() {
        GpuSide::Texture(side) => Some(side.current),
        _ => None,
    }
}

/// How the GPU draws `source_rect` of a source into `target_rect` under the canvas state, as `draw_tile_image_rect()`
/// draws it with Skia. None where nothing would be drawn.
pub fn plan_surface_draw(
    state: &FfiCanvasState,
    source_size: IntSize,
    source_rect: IntRect,
    target_rect: IntRect,
    target_size: IntSize,
    sampling: SurfaceSampling,
) -> Result<Option<SurfaceDraw>, Fallback> {
    if !rect_of_size(source_size).contains_rect(source_rect) {
        return Err(Fallback::SourceRectOutsideSurface);
    }
    let Some(clip) = clip_of(state)? else {
        return Ok(None);
    };
    if !state.is_scale_translate || state.scale_x <= 0.0 || state.scale_y <= 0.0 {
        return Err(Fallback::Transform);
    }
    Ok(match sampling {
        SurfaceSampling::Nearest => draw_nearest(state, clip, source_rect, target_rect, target_size),
        SurfaceSampling::Linear => draw_filtered(state, clip, source_rect, target_rect, source_size),
    })
}

/// The rect of pixels that the clip of the canvas leaves, None where it leaves none.
fn clip_of(state: &FfiCanvasState) -> Result<Option<IntRect>, Fallback> {
    if !state.clip_is_rect {
        return Err(Fallback::ClipNotRect);
    }
    Ok((!state.device_clip.is_empty()).then_some(state.device_clip))
}

/// A draw without filtering takes the nearest texel of the source rect for each pixel whose center is inside the target
/// rect, as Skia samples with the strict constraint. At whole pixels and at its own size, it copies the pixels.
fn draw_nearest(
    state: &FfiCanvasState,
    clip: IntRect,
    source_rect: IntRect,
    target_rect: IntRect,
    target_size: IntSize,
) -> Option<SurfaceDraw> {
    if source_rect.is_empty() || target_rect.is_empty() {
        return None;
    }
    let copies = state.scale_x == 1.0
        && state.scale_y == 1.0
        && state.translate_x.fract() == 0.0
        && state.translate_y.fract() == 0.0
        && source_rect.width == target_rect.width
        && source_rect.height == target_rect.height;
    let drawn = target_rect
        .translated(state.translate_x as i32, state.translate_y as i32)
        .intersected(clip);
    if copies && drawn.is_empty() {
        return None;
    }
    Some(SurfaceDraw {
        scissor: clip,
        source: to_gpu_float_rect(source_rect),
        destination: to_gpu_float_rect(target_rect),
        transform: scale_translate_transform(state),
        filter: Filter::Nearest,
        replaces_every_pixel: copies && drawn == rect_of_size(target_size),
    })
}

/// Skia draws a surface with filtering by sampling all of the surface, not only the source rect, and fills the pixels
/// whose centers are inside the target rect on the surface, rounding each edge half up. So the GPU draws the whole
/// texture, placed where the source rect lands on the target rect, cut to those pixels.
fn draw_filtered(
    state: &FfiCanvasState,
    clip: IntRect,
    source_rect: IntRect,
    target_rect: IntRect,
    source_size: IntSize,
) -> Option<SurfaceDraw> {
    if source_rect.is_empty() || target_rect.is_empty() {
        return None;
    }
    let round = |value: f32| (f64::from(value) + 0.5).floor() as i32;
    let left = round(target_rect.x as f32 * state.scale_x + state.translate_x);
    let top = round(target_rect.y as f32 * state.scale_y + state.translate_y);
    let right = round(target_rect.right() as f32 * state.scale_x + state.translate_x);
    let bottom = round(target_rect.bottom() as f32 * state.scale_y + state.translate_y);
    let filled = IntRect::new(left, top, right - left, bottom - top).intersected(clip);
    if filled.is_empty() {
        return None;
    }
    let scale_x = target_rect.width as f32 / source_rect.width as f32;
    let scale_y = target_rect.height as f32 / source_rect.height as f32;
    Some(SurfaceDraw {
        scissor: filled,
        source: Rect::new(0.0, 0.0, source_size.width as f32, source_size.height as f32),
        destination: Rect::new(
            target_rect.x as f32 - source_rect.x as f32 * scale_x,
            target_rect.y as f32 - source_rect.y as f32 * scale_y,
            source_size.width as f32 * scale_x,
            source_size.height as f32 * scale_y,
        ),
        transform: scale_translate_transform(state),
        filter: Filter::Bilinear,
        replaces_every_pixel: false,
    })
}

/// What the renderer did between two readings of its counters.
fn counters_between(earlier: &FrameCounters, later: &FrameCounters) -> FrameCounters {
    FrameCounters {
        submissions: later.submissions - earlier.submissions,
        render_passes: later.render_passes - earlier.render_passes,
        copies: later.copies - earlier.copies,
        staging_bytes: later.staging_bytes - earlier.staging_bytes,
        buffers_made: later.buffers_made - earlier.buffers_made,
        data_textures_made: later.data_textures_made - earlier.data_textures_made,
        shadow_region_passes: later.shadow_region_passes - earlier.shadow_region_passes,
    }
}

pub fn rect_of_size(size: IntSize) -> IntRect {
    IntRect::new(0, 0, size.width, size.height)
}

fn spare_texture_bytes(spares: &[(Texture, Instant)]) -> u64 {
    spares.iter().map(|(texture, _)| texture.memory_bytes()).sum()
}

fn byte_count(size: IntSize) -> u64 {
    size.width as u64 * size.height as u64 * 4
}
