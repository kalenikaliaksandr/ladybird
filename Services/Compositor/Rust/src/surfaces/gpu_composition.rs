/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Composition of surfaces through wgpu, while Skia still paints them in memory.
//!
//! With wgpu painting, a surface keeps its pixels in memory, where Skia paints them, and gets a texture the first time
//! a GPU draw uses it. From then on, `CurrentPixels` tells which side holds the current pixels. These rules keep both
//! sides right, whatever order the GPU draws and the Skia paints come in:
//!
//! 1. A GPU draw needs the current pixels in the texture of its source and of its target. Where a texture is stale, the
//!    draw uploads the pixels from memory first, but not for a target whose every pixel it replaces. After the draw,
//!    only the texture of the target is current.
//! 2. Before C++ reads the pixels in memory, as when Skia draws the surface into another one, memory must be current.
//!    Where only the texture is current, it is read back.
//! 3. Before C++ writes the pixels in memory, as when Skia paints into the surface, memory must be current, as in rule
//!    2. After the write, only memory is current.
//! 4. A clear runs on each side that holds the current pixels, so it needs no transfer.
//! 5. A flush and the submission of a frame need memory current, as in rule 2, because whoever shows the surface reads
//!    it from memory.
//!
//! C++ calls `compositor_painting_surface_skia_surface_for_reading()` or `..._for_writing()` before it touches the pixels
//! in memory, which apply rules 2 and 3. A use of the canvas only for its matrix, its clip and its save stack does not
//! go through them, and neither does the Skia clear of rule 4, which this module tracks itself.
//!
//! A GPU draw takes the matrix and the clip from the Skia canvas of the target, so both sides always draw with the same
//! state. A draw that the GPU cannot do as Skia does falls back to Skia, under rules 2 and 3.

use crate::raster_host::{
    FfiCanvasState, FfiRasterHost, FfiSurfacePixels, PaintingResources, SurfaceBlend, SurfaceSampling,
};
use crate::surfaces::painting_surface::PaintingSurface;
use compositor_renderer::device::GpuDevice;
use compositor_renderer::{BlendMode, Draw, Filter, Rect, Renderer, Texture, Transform, wgpu};
use libgfx_rust::{Color, IntRect, IntSize};
use std::cell::{Cell, RefCell};
use std::fmt::Write;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// Which side of a surface with a texture holds the current pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurrentPixels {
    InMemory,
    InTexture,
    InBoth,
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
    /// A draw without filtering is not at whole pixels and at its own size, where Skia rounds otherwise.
    NearestNotAtWholePixels,
}

impl Fallback {
    const ALL: [Self; 8] = [
        Self::PixelFormat,
        Self::TooLarge,
        Self::TextureCreationFailed,
        Self::SameSurface,
        Self::SourceRectOutsideSurface,
        Self::ClipNotRect,
        Self::Transform,
        Self::NearestNotAtWholePixels,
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
            Self::NearestNotAtWholePixels => "fallback_nearest_not_at_whole_pixels",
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
    skia_paints: u64,
    /// Without the readbacks that the paints need.
    skia_paint: Duration,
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
    /// In the order of `Fallback::ALL`.
    fallbacks: [u64; Fallback::ALL.len()],
}

impl Counters {
    fn add(&mut self, other: &Counters) {
        self.gpu_draws += other.gpu_draws;
        self.gpu_clears += other.gpu_clears;
        self.render += other.render;
        self.skia_paints += other.skia_paints;
        self.skia_paint += other.skia_paint;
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
        for (count, other) in self.fallbacks.iter_mut().zip(other.fallbacks) {
            *count += other;
        }
    }

    /// Transfers that a switch between the GPU and Skia on one surface forces.
    fn alternations(&self) -> u64 {
        let readbacks_to_present = self.readbacks[Activity::Presenting as usize];
        self.readbacks.iter().sum::<u64>() - readbacks_to_present + self.uploads_of_targets
    }

    fn to_json(self) -> String {
        let microseconds = |duration: Duration| duration.as_micros() as u64;
        let mut fields = vec![
            ("gpu_draws", self.gpu_draws),
            ("gpu_clears", self.gpu_clears),
            ("render_us", microseconds(self.render)),
            ("skia_paints", self.skia_paints),
            ("skia_paint_us", microseconds(self.skia_paint)),
            ("skia_clears", self.skia_clears),
            ("skia_draws", self.skia_draws),
            ("uploads", self.uploads),
            ("uploads_of_targets", self.uploads_of_targets),
            ("upload_bytes", self.upload_bytes),
            ("upload_us", microseconds(self.upload)),
            ("readbacks", self.readbacks.iter().sum()),
            ("readback_bytes", self.readback_bytes),
            ("readback_us", microseconds(self.readback)),
            ("alternations", self.alternations()),
        ];
        fields.extend(Activity::ALL.map(|activity| (activity.readbacks_name(), self.readbacks[activity as usize])));
        fields.extend(Fallback::ALL.map(|reason| (reason.name(), self.fallbacks[reason as usize])));
        let mut json = String::from("{");
        for (index, (name, value)) in fields.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            let _ = write!(json, "{separator}\"{name}\":{value}");
        }
        json.push('}');
        json
    }
}

/// A surface-level draw that the GPU does as Skia would.
struct SurfaceDraw {
    scissor: IntRect,
    source: Rect,
    destination: Rect,
    transform: Transform,
    filter: Filter,
    /// Whether the draw replaces every pixel of the target, so that the target's pixels before it do not matter.
    replaces_every_pixel: bool,
}

/// The renderer that composites surfaces through wgpu, with the counters of what it did. Each surface that it drew holds
/// a reference to it.
pub struct GpuComposition {
    device: wgpu::Device,
    renderer: RefCell<Renderer>,
    host: FfiRasterHost,
    activity: Cell<Activity>,
    /// How deep the Skia paints nest, so that only the outermost one is timed.
    paint_depth: Cell<u32>,
    /// Since the last flush or submission of a frame.
    frame: RefCell<Counters>,
    total: RefCell<Counters>,
    /// When the totals last went to the standard error, which helper processes log.
    totals_logged_at: Cell<Instant>,
}

/// How often the totals go to the standard error.
const TOTALS_LOG_INTERVAL: Duration = Duration::from_secs(10);

impl GpuComposition {
    pub fn new(device: &GpuDevice, host: FfiRasterHost) -> Self {
        Self {
            device: device.device.clone(),
            renderer: RefCell::new(Renderer::new(&device.device, &device.queue)),
            host,
            activity: Cell::new(Activity::Other),
            paint_depth: Cell::new(0),
            frame: RefCell::default(),
            total: RefCell::default(),
            totals_logged_at: Cell::new(Instant::now()),
        }
    }

    /// Clears what the clip of the surface's canvas holds. `skia_clear` clears memory through the Skia canvas, which
    /// does not track the pixels.
    pub fn clear(self: &Rc<Self>, surface: &Rc<PaintingSurface>, color: Color, skia_clear: impl FnOnce()) {
        let current = current_pixels(surface);
        let mut cleared_texture = false;
        if matches!(current, Some(CurrentPixels::InTexture | CurrentPixels::InBoth)) {
            match self.clear_texture(surface, color) {
                Ok(()) => cleared_texture = true,
                Err(reason) => self.count_fallback(reason),
            }
        }
        if cleared_texture && current == Some(CurrentPixels::InTexture) {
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

    /// Runs a Skia paint, and counts and times it.
    pub fn paint(&self, resources: PaintingResources, paint: impl FnOnce()) {
        let activity = match resources {
            PaintingResources::Page => Activity::PagePaint,
            PaintingResources::Overlays => Activity::OverlayPaint,
        };
        let previous_activity = self.activity.replace(activity);
        let depth = self.paint_depth.get();
        self.paint_depth.set(depth + 1);
        let readback_before = self.frame.borrow().readback;
        let start = Instant::now();
        paint();
        let elapsed = start.elapsed();
        self.paint_depth.set(depth);
        self.activity.set(previous_activity);
        let mut frame = self.frame.borrow_mut();
        frame.skia_paints += 1;
        if depth == 0 {
            let readback_during_paint = frame.readback.saturating_sub(readback_before);
            frame.skia_paint += elapsed.saturating_sub(readback_during_paint);
        }
    }

    /// Rule 5: whoever shows the surface reads it from memory.
    pub fn make_memory_current_to_present(&self, surface: &PaintingSurface) {
        let previous_activity = self.activity.replace(Activity::Presenting);
        before_memory_is_read(surface);
        self.activity.set(previous_activity);
    }

    /// Ends the counting for a frame, and logs what it did to the stats log, with the totals so far. Every few seconds,
    /// the totals also go to the standard error. A flush inside a paint, as of the frame of a context that its parent
    /// draws, belongs to the frame of the parent.
    pub fn end_frame(&self, ended_by: &str) {
        if self.paint_depth.get() > 0 {
            return;
        }
        let frame = std::mem::take(&mut *self.frame.borrow_mut());
        let mut total = self.total.borrow_mut();
        total.add(&frame);
        let json = format!(
            "{{\"ended_by\":\"{ended_by}\",\"frame\":{},\"total\":{}}}",
            frame.to_json(),
            total.to_json()
        );
        // SAFETY: The host outlives this, and reads the name and the data during the call.
        unsafe {
            (self.host.log_stats_event)(
                self.host.host,
                ak::Span::new(b"gpu_composition".as_slice()),
                ak::Span::new(json.as_bytes()),
            );
        }
        if self.totals_logged_at.get().elapsed() >= TOTALS_LOG_INTERVAL {
            self.totals_logged_at.set(Instant::now());
            ak::warnln!("Compositor: wgpu composition so far: {}", total.to_json());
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
        if !rect_of_size(source.size()).contains_rect(source_rect) {
            return Err(Fallback::SourceRectOutsideSurface);
        }
        let state = self.canvas_state(target);
        let Some(clip) = clip_of(&state)? else {
            return Ok(());
        };
        if !state.is_scale_translate || state.scale_x <= 0.0 || state.scale_y <= 0.0 {
            return Err(Fallback::Transform);
        }
        let draw = match sampling {
            SurfaceSampling::Nearest => draw_at_whole_pixels(&state, clip, source_rect, target_rect, target.size())?,
            SurfaceSampling::Linear => draw_filtered(&state, clip, source_rect, target_rect, source.size()),
        };
        let Some(draw) = draw else {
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

        let source_side = source.gpu_side().borrow();
        let mut target_side = target.gpu_side().borrow_mut();
        let (GpuSide::Texture(source_side), GpuSide::Texture(target_side)) = (&*source_side, &mut *target_side) else {
            unreachable!("both surfaces have a texture");
        };
        self.render(
            &target_side.texture,
            &[
                Draw::SetScissor(Some(to_renderer_rect(draw.scissor))),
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
        target_side.current = CurrentPixels::InTexture;
        self.frame.borrow_mut().gpu_draws += 1;
        Ok(())
    }

    fn clear_texture(&self, surface: &PaintingSurface, color: Color) -> Result<(), Fallback> {
        let state = self.canvas_state(surface);
        let Some(clip) = clip_of(&state)? else {
            return Ok(());
        };
        let gpu_side = surface.gpu_side().borrow();
        let GpuSide::Texture(side) = &*gpu_side else {
            unreachable!("only a surface with a texture is cleared on the GPU");
        };
        self.render(
            &side.texture,
            &[
                Draw::SetScissor(Some(to_renderer_rect(clip))),
                Draw::Clear(compositor_renderer::Color::from_argb(color.0)),
            ],
        );
        self.frame.borrow_mut().gpu_clears += 1;
        Ok(())
    }

    /// Gives the surface a texture where it has none yet. Fails for a surface that cannot have one, and remembers why.
    fn ensure_texture(self: &Rc<Self>, surface: &PaintingSurface) -> Result<(), Fallback> {
        match &*surface.gpu_side().borrow() {
            GpuSide::Texture(_) => return Ok(()),
            GpuSide::Unusable(reason) => return Err(*reason),
            GpuSide::None => {}
        }
        let (side, result) = match self.create_texture(surface) {
            Ok(texture) => (
                GpuSide::Texture(Box::new(SurfaceTexture {
                    composition: self.clone(),
                    texture,
                    current: CurrentPixels::InMemory,
                })),
                Ok(()),
            ),
            Err(reason) => (GpuSide::Unusable(reason), Err(reason)),
        };
        *surface.gpu_side().borrow_mut() = side;
        result
    }

    fn create_texture(&self, surface: &PaintingSurface) -> Result<Texture, Fallback> {
        let IntSize { width, height } = surface.size();
        let max = self.device.limits().max_texture_dimension_2d;
        let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
            return Err(Fallback::TooLarge);
        };
        if width == 0 || height == 0 || width > max || height > max {
            return Err(Fallback::TooLarge);
        }
        if self.memory_pixels(surface, false).is_none() {
            return Err(Fallback::PixelFormat);
        }
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let texture = self.renderer.borrow().create_texture(width, height);
        // A native backend answers at once.
        match std::pin::pin!(scope.pop()).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(None) => Ok(texture),
            _ => Err(Fallback::TextureCreationFailed),
        }
    }

    /// Rule 1: uploads the pixels where the texture is stale, unless the draw replaces every one.
    fn make_texture_current(&self, surface: &PaintingSurface, is_target: bool, replaces_every_pixel: bool) {
        let mut gpu_side = surface.gpu_side().borrow_mut();
        let GpuSide::Texture(side) = &mut *gpu_side else {
            unreachable!("the surface has a texture");
        };
        if side.current != CurrentPixels::InMemory {
            return;
        }
        if !replaces_every_pixel {
            self.upload(surface, &side.texture, is_target);
        }
        side.current = CurrentPixels::InBoth;
    }

    fn upload(&self, surface: &PaintingSurface, texture: &Texture, is_target: bool) {
        let start = Instant::now();
        let Some((pixels, stride)) = self.memory_pixels(surface, false) else {
            unreachable!("a surface with a texture has pixels in memory");
        };
        let size = surface.size();
        self.renderer
            .borrow()
            .upload(texture, to_renderer_rect(rect_of_size(size)), pixels, stride);
        let mut frame = self.frame.borrow_mut();
        frame.uploads += 1;
        frame.uploads_of_targets += u64::from(is_target);
        frame.upload_bytes += byte_count(size);
        frame.upload += start.elapsed();
    }

    fn read_back(&self, surface: &PaintingSurface, texture: &Texture) {
        let start = Instant::now();
        let Some((pixels, stride)) = self.memory_pixels(surface, true) else {
            unreachable!("a surface with a texture has pixels in memory");
        };
        let size = surface.size();
        let read = self
            .renderer
            .borrow()
            .read_back(texture, to_renderer_rect(rect_of_size(size)), pixels, stride);
        if read.is_err() {
            ak::warnln!("Compositor: Reading the pixels of a surface back from its texture failed");
        }
        let mut frame = self.frame.borrow_mut();
        frame.readbacks[self.activity.get() as usize] += 1;
        frame.readback_bytes += byte_count(size);
        frame.readback += start.elapsed();
    }

    /// The pixels of the surface in memory and the bytes per row, or None where they are not 8-bit BGRA with
    /// premultiplied alpha in sRGB. With `will_write`, Skia is told first that they change.
    #[allow(clippy::mut_from_ref)]
    fn memory_pixels<'a>(&self, surface: &'a PaintingSurface, will_write: bool) -> Option<(&'a mut [u8], usize)> {
        let mut pixels = FfiSurfacePixels {
            data: std::ptr::null_mut(),
            stride: 0,
        };
        // SAFETY: The surface is live, and the host writes where its pixels are where it answers true.
        if !unsafe { (self.host.surface_pixels)(surface, will_write, &raw mut pixels) } {
            return None;
        }
        let IntSize { width, height } = surface.size();
        let length = pixels.stride * (height as usize - 1) + width as usize * 4;
        // SAFETY: The pixels stay where they are for as long as the surface lives, and only the copy that the caller
        //         makes uses them until it returns.
        Some((
            unsafe { ak::slice_from_raw_parts_mut(pixels.data, length) },
            pixels.stride,
        ))
    }

    fn canvas_state(&self, surface: &PaintingSurface) -> FfiCanvasState {
        let mut state = FfiCanvasState::default();
        // SAFETY: The surface is live, and the host writes the state.
        unsafe { (self.host.surface_canvas_state)(surface, &raw mut state) };
        state
    }

    fn render(&self, target: &Texture, draws: &[Draw<'_>]) {
        let start = Instant::now();
        self.renderer.borrow_mut().render(target, draws);
        self.frame.borrow_mut().render += start.elapsed();
    }

    fn count_fallback(&self, reason: Fallback) {
        self.frame.borrow_mut().fallbacks[reason as usize] += 1;
    }
}

/// Rule 2, before C++ reads the pixels of the surface in memory.
pub fn before_memory_is_read(surface: &PaintingSurface) {
    if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
        make_memory_current(surface, side);
    }
}

/// Rule 3, before C++ writes the pixels of the surface in memory.
pub fn before_memory_is_written(surface: &PaintingSurface) {
    if let GpuSide::Texture(side) = &mut *surface.gpu_side().borrow_mut() {
        make_memory_current(surface, side);
        side.current = CurrentPixels::InMemory;
    }
}

fn make_memory_current(surface: &PaintingSurface, side: &mut SurfaceTexture) {
    if side.current == CurrentPixels::InTexture {
        side.composition.read_back(surface, &side.texture);
        side.current = CurrentPixels::InBoth;
    }
}

fn current_pixels(surface: &PaintingSurface) -> Option<CurrentPixels> {
    match &*surface.gpu_side().borrow() {
        GpuSide::Texture(side) => Some(side.current),
        _ => None,
    }
}

/// The rect of pixels that the clip of the canvas leaves, None where it leaves none.
fn clip_of(state: &FfiCanvasState) -> Result<Option<IntRect>, Fallback> {
    if !state.clip_is_rect {
        return Err(Fallback::ClipNotRect);
    }
    Ok((!state.device_clip.is_empty()).then_some(state.device_clip))
}

/// Skia draws a surface without filtering, at whole pixels and at its own size, by copying its pixels. Other such draws
/// round in ways that the GPU does not.
fn draw_at_whole_pixels(
    state: &FfiCanvasState,
    clip: IntRect,
    source_rect: IntRect,
    target_rect: IntRect,
    target_size: IntSize,
) -> Result<Option<SurfaceDraw>, Fallback> {
    let at_whole_pixels = state.scale_x == 1.0
        && state.scale_y == 1.0
        && state.translate_x.fract() == 0.0
        && state.translate_y.fract() == 0.0;
    if !at_whole_pixels || source_rect.width != target_rect.width || source_rect.height != target_rect.height {
        return Err(Fallback::NearestNotAtWholePixels);
    }
    let drawn = target_rect
        .translated(state.translate_x as i32, state.translate_y as i32)
        .intersected(clip);
    if drawn.is_empty() {
        return Ok(None);
    }
    Ok(Some(SurfaceDraw {
        scissor: clip,
        source: to_renderer_float_rect(source_rect),
        destination: to_renderer_float_rect(target_rect),
        transform: Transform::translation(state.translate_x, state.translate_y),
        filter: Filter::Nearest,
        replaces_every_pixel: drawn == rect_of_size(target_size),
    }))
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
    let mut transform = Transform::translation(state.translate_x, state.translate_y);
    transform.elements[0][0] = state.scale_x;
    transform.elements[1][1] = state.scale_y;
    Some(SurfaceDraw {
        scissor: filled,
        source: Rect::new(0.0, 0.0, source_size.width as f32, source_size.height as f32),
        destination: Rect::new(
            target_rect.x as f32 - source_rect.x as f32 * scale_x,
            target_rect.y as f32 - source_rect.y as f32 * scale_y,
            source_size.width as f32 * scale_x,
            source_size.height as f32 * scale_y,
        ),
        transform,
        filter: Filter::Bilinear,
        replaces_every_pixel: false,
    })
}

fn rect_of_size(size: IntSize) -> IntRect {
    IntRect::new(0, 0, size.width, size.height)
}

fn byte_count(size: IntSize) -> u64 {
    size.width as u64 * size.height as u64 * 4
}

fn to_renderer_rect(rect: IntRect) -> compositor_renderer::IntRect {
    compositor_renderer::IntRect::new(rect.x, rect.y, rect.width, rect.height)
}

fn to_renderer_float_rect(rect: IntRect) -> Rect {
    Rect::new(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32)
}
