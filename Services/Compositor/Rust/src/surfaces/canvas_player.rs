/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The native player of a 2D canvas, with wgpu painting: it plays the commands of the canvas into the texture of its
//! surface through the renderer, and gives each command that it cannot draw to the Skia player of the canvas, see
//! Canvas2DCommandPlayer.cpp.
//!
//! The player keeps its own save stack of the matrix and the clip. The Skia player also gets every command that changes
//! them, which touch no pixels, so that it can draw any command at any point of the stream.
//!
//! Which player draws a command: the commands of one call of `play()`, a batch, are planned first. A draw that the
//! native player cannot draw falls back to Skia, for a reason that the counters keep. The draws from the first to the
//! last of these, a stretch, all go to Skia, so that the pixels move between the texture and memory once for the stretch
//! and not for each draw. A stretch ends where at least `SPLIT_RUN` draws that the native player can draw come before
//! the next draw that falls back.
//!
//! How the pixels move, see `GpuComposition::begin_canvas_skia_draws()`: before a stretch, memory gets the pixels of the
//! bounds of its draws from the texture, unless the first draw replaces all of them. After the stretch, the texture gets
//! the pixels that Skia changed, at once or before the next GPU draw that reads them. The bounds of a draw are those of
//! its shape or image under the matrix, 2 pixels larger, within the clip. A draw with a shadow, a filter or an operator
//! that changes pixels outside the shape takes the whole clip, and a draw of the canvas onto itself reads all of it.
//!
//! A canvas whose frames make the GPU wait for read backs `READ_BACKS_PER_FRAME` times or more draws everything with
//! Skia for the next `SKIA_PRESENTS` presents, and then tries again.
//!
//! The native draws follow the Skia player:
//! - clearRect(): the pixels whose centers are inside the rect under the matrix get the color.
//! - A fill with a color: a rect, a rounded rect or an ellipse where the path is one, else the coverage of the path.
//! - A stroke with a color: a line with butt or square caps as a rect, the outline of a rect with miter or round joins
//!   and of a circle as a ring, else the coverage of the outline that LibGfx makes of the stroke.
//! - drawImage() of an image frame or of a canvas: an image rect with the strict constraint and without antialiasing,
//!   with the global alpha in 8 bits. A canvas drawn onto itself is copied first.
//! - The operators that the blending of the GPU does: source-over, destination-over, destination-out, source-atop,
//!   xor, lighter and screen.
//!
//! With `LADYBIRD_CANVAS_2D_PLAYER=skia`, every canvas draws with Skia. With `LADYBIRD_CANVAS_2D_PLAYER=differential`,
//! Skia also draws each command that the native player draws, and the pixels of both are compared, see `Differential`.

use crate::raster_host::Canvas2DPainting;
use crate::surfaces::gpu_composition::{CurrentPixels, GpuComposition, ListBudget, rect_of_size};
use crate::surfaces::gpu_painter::LeafFallback;
use crate::surfaces::gradient_draws::Fill;
use crate::surfaces::image_textures::ImageFallback;
use crate::surfaces::native_clips::{NativeClip, NativeElement, NativeShape, rounded_rect_shape};
use crate::surfaces::painting_surface::PaintingSurface;
use crate::surfaces::path_coverage::{PathFill, fill_rule_of, path_elements};
use crate::surfaces::shape_draws::{self, RING_DATA_TEXELS, ShapeContext, ShapeDraw, ShapePaint, Shapes};
use compositor_renderer::{
    BlendMode, Clip, ClipElement, ClipMode, Color as GpuColor, CornerRadii, CornerRadius, Draw, Filter,
    IntRect as GpuIntRect, Paint, Rect, RoundedRect, RoundedRectRing, SourceConstraint, Texture, Transform,
};
use libcompositing_rust::display_list::builder::read_command;
use libcompositing_rust::display_list::canvas_2d::for_each_canvas_2d_command;
use libcompositing_rust::display_list::canvas_2d_shape::{Shape, ShapeOfPath, payload_with_path_of_shape};
use libcompositing_rust::display_list::commands::*;
use libcompositing_rust::display_list::nested_records::span_bytes;
use libgfx_rust::path::{Path, PathVerb, StrokeStyle};
use libgfx_rust::{
    AffineTransform, CapStyle, Color, CompositingAndBlendingOperator, FloatMatrix4x4, FloatPoint, FloatRect, IntRect,
    IntSize, JoinStyle,
};
use std::cell::RefCell;
use std::fmt::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// See the module comment.
const SPLIT_RUN: usize = 32;
const READ_BACKS_PER_FRAME: u32 = 3;
const SKIA_PRESENTS: u32 = 60;

/// How many pixels around the bounds of a shape or an image its draw can touch, for antialiasing and filtering.
const BOUNDS_MARGIN: f32 = 2.0;

/// How the canvases draw, from `LADYBIRD_CANVAS_2D_PLAYER`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerMode {
    Native,
    Skia,
    Differential,
}

impl PlayerMode {
    pub fn from_environment() -> Self {
        match std::env::var("LADYBIRD_CANVAS_2D_PLAYER").as_deref() {
            Ok("skia") => Self::Skia,
            Ok("differential") => Self::Differential,
            _ => Self::Native,
        }
    }
}

/// The kinds of draws that the native player draws, for the counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeKind {
    ClearRect,
    ClearCanvas,
    FillRect,
    FillRoundRect,
    FillEllipse,
    FillPath,
    StrokeLine,
    StrokeRect,
    StrokeCircle,
    StrokePath,
    DrawImage,
    DrawCanvas,
    DrawCanvasItself,
}

impl NativeKind {
    const ALL: [Self; 13] = [
        Self::ClearRect,
        Self::ClearCanvas,
        Self::FillRect,
        Self::FillRoundRect,
        Self::FillEllipse,
        Self::FillPath,
        Self::StrokeLine,
        Self::StrokeRect,
        Self::StrokeCircle,
        Self::StrokePath,
        Self::DrawImage,
        Self::DrawCanvas,
        Self::DrawCanvasItself,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::ClearRect => "clear_rect",
            Self::ClearCanvas => "clear_canvas",
            Self::FillRect => "fill_rect",
            Self::FillRoundRect => "fill_round_rect",
            Self::FillEllipse => "fill_ellipse",
            Self::FillPath => "fill_path",
            Self::StrokeLine => "stroke_line",
            Self::StrokeRect => "stroke_rect",
            Self::StrokeCircle => "stroke_circle",
            Self::StrokePath => "stroke_path",
            Self::DrawImage => "draw_image",
            Self::DrawCanvas => "draw_canvas",
            Self::DrawCanvasItself => "draw_canvas_itself",
        }
    }
}

/// Why a draw went to Skia.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Text,
    Gradient,
    Pattern,
    Shadow,
    Filter,
    /// copy, source-in, source-out, destination-in and destination-atop, which change pixels outside the shape.
    OperatorLayered,
    /// The blend modes that read the destination, as multiply.
    OperatorReadsDestination,
    OperatorOther,
    Video,
    PutImageData,
    /// The renderer does not take the clip, as a mask too large.
    Clip,
    /// The image frame is in a format, a color space or a size that the renderer does not take.
    Image,
    /// The canvas drawn cannot have a texture.
    SourceCanvas,
    /// A stroke with a subpath whose segments have no length, which Skia leaves out and LibGfx caps.
    StrokeDegenerate,
    /// A stroke whose width or dashes are not numbers.
    StrokeGeometry,
    /// The rasterizer refused the path, or its coverage is larger than one render holds.
    PathRefused,
    /// Any other geometry that the native draws do not take.
    Geometry,
    /// The native player could draw it, but it lies in a stretch of draws that go to Skia.
    Stretch,
    /// The canvas draws with Skia for a while, see the module comment.
    Regime,
}

impl Reason {
    const ALL: [Self; 19] = [
        Self::Text,
        Self::Gradient,
        Self::Pattern,
        Self::Shadow,
        Self::Filter,
        Self::OperatorLayered,
        Self::OperatorReadsDestination,
        Self::OperatorOther,
        Self::Video,
        Self::PutImageData,
        Self::Clip,
        Self::Image,
        Self::SourceCanvas,
        Self::StrokeDegenerate,
        Self::StrokeGeometry,
        Self::PathRefused,
        Self::Geometry,
        Self::Stretch,
        Self::Regime,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Gradient => "gradient",
            Self::Pattern => "pattern",
            Self::Shadow => "shadow",
            Self::Filter => "filter",
            Self::OperatorLayered => "operator_layered",
            Self::OperatorReadsDestination => "operator_reads_destination",
            Self::OperatorOther => "operator_other",
            Self::Video => "video",
            Self::PutImageData => "put_image_data",
            Self::Clip => "clip",
            Self::Image => "image",
            Self::SourceCanvas => "source_canvas",
            Self::StrokeDegenerate => "stroke_degenerate",
            Self::StrokeGeometry => "stroke_geometry",
            Self::PathRefused => "path_refused",
            Self::Geometry => "geometry",
            Self::Stretch => "stretch",
            Self::Regime => "regime",
        }
    }

    fn of_leaf_fallback(fallback: LeafFallback) -> Self {
        match fallback {
            LeafFallback::PathRefused => Self::PathRefused,
            LeafFallback::ClipNotRect => Self::Clip,
            _ => Self::Geometry,
        }
    }
}

/// Why a canvas draws with Skia alone, or that it draws natively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasChoice {
    Native,
    /// `LADYBIRD_CANVAS_2D_PLAYER=skia`.
    SkiaMode,
    /// The canvas will be read frequently, so Skia draws it in memory.
    WillReadFrequently,
    /// The pixels are in another color space than sRGB.
    ColorSpace,
    /// The canvas has no alpha, so its pixels have a format that the renderer does not take.
    Opaque,
    /// The surface cannot have a texture, as one larger than a texture can be.
    NoTexture,
}

impl CanvasChoice {
    const ALL: [Self; 6] = [
        Self::Native,
        Self::SkiaMode,
        Self::WillReadFrequently,
        Self::ColorSpace,
        Self::Opaque,
        Self::NoTexture,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::SkiaMode => "skia_mode",
            Self::WillReadFrequently => "will_read_frequently",
            Self::ColorSpace => "color_space",
            Self::Opaque => "opaque",
            Self::NoTexture => "no_texture",
        }
    }
}

/// How the pixels of the native draws of one kind compare with those that Skia draws, in the differential mode.
#[derive(Clone, Copy, Debug, Default)]
struct Comparison {
    commands: u64,
    /// Commands with a pixel that differs.
    differing_commands: u64,
    differing_pixels: u64,
    /// Pixels that differ by more than 1 level in a channel.
    pixels_beyond_1: u64,
    /// Pixels that differ by more than 16 levels in a channel.
    pixels_beyond_16: u64,
    max_difference: u8,
}

impl Comparison {
    fn add(&mut self, other: &Self) {
        self.commands += other.commands;
        self.differing_commands += other.differing_commands;
        self.differing_pixels += other.differing_pixels;
        self.pixels_beyond_1 += other.pixels_beyond_1;
        self.pixels_beyond_16 += other.pixels_beyond_16;
        self.max_difference = self.max_difference.max(other.max_difference);
    }
}

/// What the native players did.
#[derive(Clone, Copy, Debug, Default)]
pub struct CanvasCounters {
    /// Draws that the native player drew, in the order of `NativeKind::ALL`.
    native: [u64; NativeKind::ALL.len()],
    /// Draws that Skia drew, in the order of `Reason::ALL`.
    fallbacks: [u64; Reason::ALL.len()],
    /// Commands that change the matrix or the clip, which both players play.
    state_commands: u64,
    /// Commands of canvases that Skia draws alone.
    skia_canvas_commands: u64,
    /// Canvases, by what draws them, in the order of `CanvasChoice::ALL`.
    canvases: [u64; CanvasChoice::ALL.len()],
    stretches: u64,
    /// Stretches that Skia drew into transparent pixels, which were then drawn over the texture.
    overlays: u64,
    /// Stretches that read pixels back first, and their bytes.
    read_backs: u64,
    read_back_bytes: u64,
    /// Renders of native draws.
    renders: u64,
    /// Canvases that went to draw with Skia for a while.
    skia_regimes: u64,
    /// Time in the native player, without the GPU work and the transfers.
    playing: Duration,
    /// In the order of `NativeKind::ALL`, in the differential mode.
    compared: [Comparison; NativeKind::ALL.len()],
}

impl CanvasCounters {
    pub fn add(&mut self, other: &Self) {
        for (count, other) in self.native.iter_mut().zip(other.native) {
            *count += other;
        }
        for (count, other) in self.fallbacks.iter_mut().zip(other.fallbacks) {
            *count += other;
        }
        for (count, other) in self.canvases.iter_mut().zip(other.canvases) {
            *count += other;
        }
        for (comparison, other) in self.compared.iter_mut().zip(other.compared.iter()) {
            comparison.add(other);
        }
        self.state_commands += other.state_commands;
        self.skia_canvas_commands += other.skia_canvas_commands;
        self.stretches += other.stretches;
        self.overlays += other.overlays;
        self.read_backs += other.read_backs;
        self.read_back_bytes += other.read_back_bytes;
        self.renders += other.renders;
        self.skia_regimes += other.skia_regimes;
        self.playing += other.playing;
    }

    pub fn to_json(&self) -> String {
        let mut json = String::from("{\"native\":{");
        for (index, kind) in NativeKind::ALL.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            let _ = write!(json, "{separator}\"{}\":{}", kind.name(), self.native[index]);
        }
        json.push_str("},\"fallbacks\":{");
        for (index, reason) in Reason::ALL.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            let _ = write!(json, "{separator}\"{}\":{}", reason.name(), self.fallbacks[index]);
        }
        json.push_str("},\"canvases\":{");
        for (index, choice) in CanvasChoice::ALL.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            let _ = write!(json, "{separator}\"{}\":{}", choice.name(), self.canvases[index]);
        }
        let _ = write!(
            json,
            "}},\"state_commands\":{},\"skia_canvas_commands\":{},\"stretches\":{},\"overlays\":{},\"read_backs\":{},\
             \"read_back_bytes\":{},\"renders\":{},\"skia_regimes\":{},\"playing_us\":{}",
            self.state_commands,
            self.skia_canvas_commands,
            self.stretches,
            self.overlays,
            self.read_backs,
            self.read_back_bytes,
            self.renders,
            self.skia_regimes,
            self.playing.as_micros()
        );
        if self.compared.iter().any(|comparison| comparison.commands > 0) {
            json.push_str(",\"compared\":{");
            let mut first = true;
            for (index, kind) in NativeKind::ALL.iter().enumerate() {
                let comparison = &self.compared[index];
                if comparison.commands == 0 {
                    continue;
                }
                let separator = if first { "" } else { "," };
                first = false;
                let _ = write!(
                    json,
                    "{separator}\"{}\":{{\"commands\":{},\"differing_commands\":{},\"differing_pixels\":{},\
                     \"pixels_beyond_1\":{},\"pixels_beyond_16\":{},\"max_difference\":{}}}",
                    kind.name(),
                    comparison.commands,
                    comparison.differing_commands,
                    comparison.differing_pixels,
                    comparison.pixels_beyond_1,
                    comparison.pixels_beyond_16,
                    comparison.max_difference
                );
            }
            json.push('}');
        }
        json.push('}');
        json
    }

    /// Counts a canvas, and what draws it.
    pub fn count_canvas(&mut self, choice: CanvasChoice) {
        self.canvases[choice as usize] += 1;
    }

    /// Counts the commands of a canvas that Skia draws alone.
    pub fn count_skia_canvas_commands(&mut self, count: u64) {
        self.skia_canvas_commands += count;
    }
}

/// The matrix and the clip at a level of the save stack.
#[derive(Clone)]
struct DrawState {
    matrix: AffineTransform,
    /// The pixels that draws can touch: within the clips of rects of whole pixels, and the bounds of the other clips.
    scissor: IntRect,
    /// The clips beyond the scissor rect, for the renderer. Empty while planning.
    clip: Option<Rc<NativeClip>>,
    /// Whether a clip other than a rect of whole pixels clips.
    has_shapes: bool,
    /// Why the renderer cannot take the clip.
    clip_fallback: Option<Reason>,
}

impl DrawState {
    fn new(size: IntSize) -> Self {
        Self {
            matrix: AffineTransform::identity(),
            scissor: rect_of_size(size),
            clip: None,
            has_shapes: false,
            clip_fallback: None,
        }
    }
}

/// What the player does with a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    /// A command that changes the matrix or the clip, which both players play.
    State,
    Native,
    Skia(Reason),
}

/// A command of a batch, with its plan.
struct Planned<'a> {
    command_type: DisplayListCommandType,
    payload: &'a [u8],
    plan: Plan,
    /// The pixels that a draw can read or change.
    bounds: IntRect,
    /// The pixels that a draw replaces without reading them.
    replaced: IntRect,
    /// Whether a draw reads every pixel of the canvas, as a draw of the canvas onto itself.
    reads_all: bool,
    /// Whether a draw only adds to the pixels below it with source-over.
    additive: bool,
}

/// A native draw that waits for the render of its list.
enum Leaf {
    Shape(ShapeDraw),
    Ring(RoundedRectRing<'static>),
    Image {
        texture: Texture,
        source: Rect,
        destination: Rect,
        transform: Transform,
        filter: Filter,
        opacity: f32,
        blend_mode: BlendMode,
    },
    /// Sets every pixel of the canvas, whatever the clip.
    Clear(GpuColor),
}

struct PendingDraw {
    leaf: Leaf,
    scissor: IntRect,
    clip: Option<Rc<NativeClip>>,
}

/// The native player of one canvas.
pub struct CanvasPlayer {
    surface: Rc<PaintingSurface>,
    client: u64,
    canvas_id: u64,
    size: IntSize,
    mode: PlayerMode,
    state: DrawState,
    saved: Vec<DrawState>,
    /// The native draws that wait for their render, which the composition also renders before anything reads the
    /// pixels of the canvas.
    list: Rc<RefCell<CanvasDrawList>>,
    /// A copy of the texture, for a draw of the canvas onto itself.
    copy_of_itself: Option<Texture>,
    /// See the module comment.
    read_backs_since_present: u32,
    skia_presents_left: u32,
    counters: CanvasCounters,
    /// Lines that the differential mode logged.
    logged_differences: u32,
}

/// The most lines about commands that differ that the differential mode logs for a canvas.
const MOST_LOGGED_DIFFERENCES: u32 = 40;

impl CanvasPlayer {
    pub fn new(
        composition: &GpuComposition,
        surface: Rc<PaintingSurface>,
        client: u64,
        canvas_id: u64,
        mode: PlayerMode,
    ) -> Self {
        let size = surface.size();
        let list = Rc::new(RefCell::new(CanvasDrawList {
            surface: surface.clone(),
            draws: Vec::new(),
            bounds: IntRect::default(),
            budget: ListBudget::default(),
            budget_clip: None,
            renders: 0,
            pushes: 0,
        }));
        composition.add_canvas_draw_list(&list);
        Self {
            surface,
            client,
            canvas_id,
            size,
            mode,
            state: DrawState::new(size),
            saved: Vec::new(),
            list,
            copy_of_itself: None,
            read_backs_since_present: 0,
            skia_presents_left: 0,
            counters: CanvasCounters::default(),
            logged_differences: 0,
        }
    }

    /// Plays the commands of a tape that passed validation, see the module comment.
    pub fn play(&mut self, composition: &Rc<GpuComposition>, painting: &Canvas2DPainting<'_>, tape: &[u8]) {
        let start = Instant::now();
        let work_before = composition.gpu_work_time();
        let mut commands = Vec::new();
        for_each_canvas_2d_command(tape, |command_type, payload| {
            commands.push((command_type, payload));
        });
        let mut planned = self.plan(composition, painting, &commands);
        let stretches = stretches_of(&mut planned, self.skia_presents_left > 0);
        let mut storage = Vec::new();
        let mut stretch_index = 0;
        let mut open_stretch = None;
        for (index, command) in planned.iter().enumerate() {
            if let Some(&(first, last)) = stretches.get(stretch_index)
                && index == first
            {
                open_stretch = Some(self.begin_stretch(composition, &planned[first..=last]));
            }
            let skia_payload = payload_with_path_of_shape(command.command_type, command.payload, &mut storage);
            match command.plan {
                Plan::State => {
                    self.apply_state(composition, command.command_type, command.payload);
                    painting.play_command(command.command_type, skia_payload);
                    self.counters.state_commands += 1;
                }
                Plan::Skia(reason) => {
                    painting.play_command(command.command_type, skia_payload);
                    self.counters.fallbacks[reason as usize] += 1;
                }
                Plan::Native => {
                    if let Err(reason) = self.play_native(composition, painting, command) {
                        // A draw that turned out not to be native goes to Skia alone.
                        let single = [Planned {
                            command_type: command.command_type,
                            payload: command.payload,
                            plan: Plan::Skia(reason),
                            bounds: command.bounds,
                            replaced: IntRect::default(),
                            reads_all: command.reads_all,
                            additive: command.additive,
                        }];
                        let draws = self.begin_stretch(composition, &single);
                        painting.play_command(command.command_type, skia_payload);
                        composition.end_canvas_skia_draws(&self.surface, &draws);
                        self.counters.fallbacks[reason as usize] += 1;
                    }
                }
            }
            if let Some(&(_, last)) = stretches.get(stretch_index)
                && index == last
            {
                if let Some(draws) = open_stretch.take() {
                    composition.end_canvas_skia_draws(&self.surface, &draws);
                }
                stretch_index += 1;
            }
        }
        // The draws that wait render when something needs the pixels: a present, a read, another canvas that draws this
        // one, the next paint of a page, or a full list. So the batches of a frame share their render.
        if self.mode == PlayerMode::Differential {
            self.render_pending(composition);
        }
        self.counters.renders += std::mem::take(&mut self.list.borrow_mut().renders);
        let work = composition.gpu_work_time().saturating_sub(work_before);
        self.counters.playing += start.elapsed().saturating_sub(work);
        composition.count_canvas(&std::mem::take(&mut self.counters));
        composition.submit_piled_up_work();
    }

    /// Ends the frame of the canvas at a present: decides whether its next frames draw with Skia alone.
    pub fn presented(&mut self) {
        if self.read_backs_since_present >= READ_BACKS_PER_FRAME {
            if self.skia_presents_left == 0 {
                self.counters.skia_regimes += 1;
            }
            self.skia_presents_left = SKIA_PRESENTS;
        } else {
            self.skia_presents_left = self.skia_presents_left.saturating_sub(1);
        }
        self.read_backs_since_present = 0;
    }

    /// Readies the pixels for a stretch of draws that Skia does.
    fn begin_stretch(
        &mut self,
        composition: &Rc<GpuComposition>,
        stretch: &[Planned<'_>],
    ) -> crate::surfaces::gpu_composition::CanvasSkiaDraws {
        self.render_pending(composition);
        let draws = stretch.iter().filter(|command| command.plan != Plan::State);
        let touched = draws
            .clone()
            .fold(IntRect::default(), |touched, command| touched.united(command.bounds));
        let reads_all = draws.clone().any(|command| command.reads_all) || self.skia_presents_left > 0;
        let replaced = draws
            .clone()
            .next()
            .map_or(IntRect::default(), |command| command.replaced);
        let additive = draws.clone().all(|command| command.additive);
        let skia_draws = composition.begin_canvas_skia_draws(&self.surface, touched, replaced, reads_all, additive);
        self.counters.overlays += u64::from(skia_draws.overlay);
        self.counters.stretches += 1;
        if !skia_draws.read_back.is_empty() {
            self.counters.read_backs += 1;
            self.counters.read_back_bytes += skia_draws.read_back.width as u64 * skia_draws.read_back.height as u64 * 4;
            self.read_backs_since_present += 1;
        }
        skia_draws
    }

    /// Plans the commands of a batch: see the module comment.
    fn plan<'a>(
        &self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        commands: &[(DisplayListCommandType, &'a [u8])],
    ) -> Vec<Planned<'a>> {
        // The state at each command, as the commands before it leave it. No clip is made for the renderer here.
        let mut planner = PlanningState {
            state: self.state.clone(),
            saved: self.saved.clone(),
            size: self.size,
        };
        let skia_alone = self.skia_presents_left > 0;
        commands
            .iter()
            .map(|&(command_type, payload)| {
                let mut planned = Planned {
                    command_type,
                    payload,
                    plan: Plan::State,
                    bounds: IntRect::default(),
                    replaced: IntRect::default(),
                    reads_all: false,
                    additive: false,
                };
                if is_state_command(command_type) {
                    planner.apply(composition, command_type, payload);
                    return planned;
                }
                let state = &planner.state;
                planned.plan = match plan_draw(command_type, payload, state) {
                    Some(reason) => Plan::Skia(reason),
                    None if skia_alone => Plan::Skia(Reason::Regime),
                    None => Plan::Native,
                };
                (planned.bounds, planned.replaced, planned.reads_all) =
                    bounds_of_draw(command_type, payload, state, self.size, self.canvas_id, painting);
                planned.additive = is_additive(command_type, payload, self.canvas_id);
                planned
            })
            .collect()
    }

    /// Applies a command that changes the matrix or the clip to the save stack, and makes the clips for the renderer.
    fn apply_state(&mut self, composition: &Rc<GpuComposition>, command_type: DisplayListCommandType, payload: &[u8]) {
        apply_state_command(
            &mut self.state,
            &mut self.saved,
            self.size,
            composition,
            command_type,
            payload,
            true,
        );
    }

    /// Draws a draw natively, or answers why it cannot.
    fn play_native(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
    ) -> Result<(), Reason> {
        if let Some(reason) = self.state.clip_fallback {
            return Err(reason);
        }
        // Nothing is drawn where the clip leaves no pixel, but for a clear of the canvas, which the clip does not limit.
        if self.state.scissor.is_empty() && command.command_type != DisplayListCommandType::Canvas2DClearCanvas {
            return Ok(());
        }
        let differential = self.mode == PlayerMode::Differential;
        if differential {
            // Memory holds every current pixel before the native draws of the command.
            self.render_pending(composition);
            crate::surfaces::gpu_composition::before_memory_is_read(&self.surface);
        }
        let pushes_before = self.list.borrow().pushes;
        let kind = self.native_leaves(composition, painting, command)?;
        self.counters.native[kind as usize] += 1;
        if differential && self.list.borrow().pushes > pushes_before {
            self.compare_with_skia(composition, painting, command, kind);
        }
        Ok(())
    }

    /// Makes the native draws of a command.
    fn native_leaves(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
    ) -> Result<NativeKind, Reason> {
        let payload = command.payload;
        match command.command_type {
            DisplayListCommandType::Canvas2DClearRect => {
                let clear = read_command::<Canvas2DClearRect>(payload);
                let rect = clear.rect;
                let rect = sorted_rect(rect.x, rect.y, rect.right(), rect.bottom());
                let mut shapes = Shapes::default();
                self.with_shape_context(composition, self.state.matrix, |context| {
                    shape_draws::fill_rect(
                        context,
                        rect,
                        &Fill::Color(clear.color),
                        BlendMode::Source,
                        false,
                        &mut shapes,
                    )
                })
                .map_err(Reason::of_leaf_fallback)?;
                self.push_shapes(composition, shapes, command.bounds);
                Ok(NativeKind::ClearRect)
            }
            DisplayListCommandType::Canvas2DClearCanvas => {
                let clear = read_command::<Canvas2DClearCanvas>(payload);
                let whole = rect_of_size(self.size);
                self.push(
                    composition,
                    PendingDraw {
                        leaf: Leaf::Clear(GpuColor::from_argb(clear.color.0)),
                        scissor: whole,
                        clip: None,
                    },
                    whole,
                );
                Ok(NativeKind::ClearCanvas)
            }
            DisplayListCommandType::Canvas2DFillPath => self.fill_path(composition, command),
            DisplayListCommandType::Canvas2DStrokePath => self.stroke_path(composition, command),
            DisplayListCommandType::Canvas2DDrawImageFrame => {
                let draw = read_command::<Canvas2DDrawImageFrame>(payload);
                let blend_mode = native_blend_mode(draw.compositing.compositing_and_blending_operator)?;
                let texture =
                    match composition.canvas_image_texture(self.client, draw.frame_id.0, |held, receiver, receive| {
                        // SAFETY: The cache hands over the receiver that `receive` takes.
                        unsafe { painting.lend_image_frame_pixels(draw.frame_id.0, held, receiver, receive) }
                    }) {
                        Ok(texture) => texture,
                        // The Skia player draws nothing without the frame.
                        Err(ImageFallback::Missing) => return Ok(NativeKind::DrawImage),
                        Err(_) => return Err(Reason::Image),
                    };
                self.push_image(
                    composition,
                    texture,
                    draw.src_rect,
                    draw.dst_rect,
                    draw.scaling_mode,
                    draw.compositing.global_alpha,
                    blend_mode,
                    command.bounds,
                );
                Ok(NativeKind::DrawImage)
            }
            DisplayListCommandType::Canvas2DDrawCanvas => {
                let draw = read_command::<Canvas2DDrawCanvas>(payload);
                let blend_mode = native_blend_mode(draw.compositing.compositing_and_blending_operator)?;
                let (texture, kind) = if draw.source_canvas_id.0 == self.canvas_id {
                    // The renderer draws nothing from the target of a list, so the canvas is copied first, with the
                    // draws before this one.
                    self.render_pending(composition);
                    (self.copy_of_itself(composition)?, NativeKind::DrawCanvasItself)
                } else {
                    // The Skia player draws nothing without the source.
                    let Some(source) = painting.canvas_surface(draw.source_canvas_id.0) else {
                        return Ok(NativeKind::DrawCanvas);
                    };
                    if Rc::ptr_eq(&source, &self.surface) {
                        return Err(Reason::SourceCanvas);
                    }
                    let texture = composition
                        .current_texture_of(&source)
                        .map_err(|_| Reason::SourceCanvas)?;
                    (texture, NativeKind::DrawCanvas)
                };
                self.push_image(
                    composition,
                    texture,
                    draw.src_rect,
                    draw.dst_rect,
                    draw.scaling_mode,
                    draw.compositing.global_alpha,
                    blend_mode,
                    command.bounds,
                );
                // The other canvas can draw again before this list would render, so the draw renders now, with the
                // pixels that the other canvas has at this point of the stream.
                if kind == NativeKind::DrawCanvas {
                    self.render_pending(composition);
                }
                Ok(kind)
            }
            _ => Err(Reason::Geometry),
        }
    }

    fn fill_path(&mut self, composition: &Rc<GpuComposition>, command: &Planned<'_>) -> Result<NativeKind, Reason> {
        let fill = read_command::<Canvas2DFillPath>(command.payload);
        let blend_mode = native_blend_mode(fill.compositing.compositing_and_blending_operator)?;
        let color = color_with_alpha(fill.paint.color, fill.compositing.global_alpha);
        let shape = ShapeOfPath::read(fill.shape, command.payload);
        let mut shapes = Shapes::default();
        let kind = match shape {
            Some(shape) => {
                let matrix = shape
                    .transform
                    .map_or(self.state.matrix, |transform| multiply(self.state.matrix, transform));
                match shape.shape {
                    Shape::Rect { x0, y0, x1, y1 } => {
                        let rect = sorted_rect(x0, y0, x1, y1);
                        self.with_shape_context(composition, matrix, |context| {
                            shape_draws::fill_rect(context, rect, &Fill::Color(color), blend_mode, true, &mut shapes)
                        })
                        .map_err(Reason::of_leaf_fallback)?;
                        NativeKind::FillRect
                    }
                    Shape::RoundRect { x0, y0, x1, y1, radii } => {
                        let (rect, radii) = sorted_rounded_rect(x0, y0, x1, y1, radii);
                        self.with_shape_context(composition, matrix, |context| {
                            shape_draws::fill_shape(context, rect, radii, &Fill::Color(color), blend_mode, &mut shapes)
                        })
                        .map_err(Reason::of_leaf_fallback)?;
                        NativeKind::FillRoundRect
                    }
                    Shape::Ellipse {
                        center,
                        radii,
                        rotation,
                        ..
                    } => {
                        if radii.width.is_nan() || radii.height.is_nan() || radii.width <= 0.0 || radii.height <= 0.0 {
                            return Ok(NativeKind::FillEllipse);
                        }
                        let matrix = multiply(matrix, rotation_about(center, rotation));
                        let rect = Rect::new(
                            center.x - radii.width,
                            center.y - radii.height,
                            radii.width * 2.0,
                            radii.height * 2.0,
                        );
                        let corners = elliptical_corners(radii.width, radii.height);
                        self.with_shape_context(composition, matrix, |context| {
                            shape_draws::fill_shape(
                                context,
                                rect,
                                corners,
                                &Fill::Color(color),
                                blend_mode,
                                &mut shapes,
                            )
                        })
                        .map_err(Reason::of_leaf_fallback)?;
                        NativeKind::FillEllipse
                    }
                    // A line has no area.
                    Shape::Line { .. } => return Ok(NativeKind::FillPath),
                }
            }
            None => {
                let bytes = span_bytes(command.payload, fill.path_data);
                let path = Path::from_serialized_bytes(bytes);
                let Some(local) = shape_draws::path_bounds(&path) else {
                    return Ok(NativeKind::FillPath);
                };
                let mut key = vec![b'f'];
                key.extend_from_slice(bytes);
                let fill_rule = fill_rule_of(fill.winding_rule);
                let coverage = self
                    .with_shape_context(composition, self.state.matrix, |context| {
                        shape_draws::path_coverage(context, &key, fill_rule, local, 0, || {
                            Some(path_elements(
                                path.verbs().iter().copied(),
                                path.points(),
                                path.conic_weights(),
                            ))
                        })
                    })
                    .map_err(Reason::of_leaf_fallback)?;
                if let Some(coverage) = coverage {
                    shapes.draws.push((
                        ShapeDraw::FillCoverage {
                            coverage,
                            paint: ShapePaint::Color(GpuColor::from_argb(color.0)),
                            opacity: 1.0,
                            blend_mode,
                        },
                        false,
                    ));
                }
                NativeKind::FillPath
            }
        };
        self.push_shapes(composition, shapes, command.bounds);
        Ok(kind)
    }

    fn stroke_path(&mut self, composition: &Rc<GpuComposition>, command: &Planned<'_>) -> Result<NativeKind, Reason> {
        let stroke = read_command::<Canvas2DStrokePath>(command.payload);
        let blend_mode = native_blend_mode(stroke.compositing.compositing_and_blending_operator)?;
        let thickness = stroke.thickness;
        if thickness.is_nan() {
            return Err(Reason::StrokeGeometry);
        }
        // Skia would draw a stroke without width as a hairline, which the Skia player leaves out.
        if thickness <= 0.0 {
            return Ok(NativeKind::StrokePath);
        }
        let color = color_with_alpha(stroke.paint.color, stroke.compositing.global_alpha);
        let dash_array: Vec<f32> = span_bytes(command.payload, stroke.dash_array)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_ne_bytes(*bytes))
            .collect();
        // As Skia makes no dashes of an array that it does not take.
        let has_dashes = dash_array.len() >= 2
            && dash_array.len().is_multiple_of(2)
            && dash_array.iter().all(|length| length.is_finite() && *length >= 0.0)
            && dash_array.iter().sum::<f32>() > 0.0;
        if has_dashes && !stroke.dash_offset.is_finite() {
            return Err(Reason::StrokeGeometry);
        }
        // The width of a stroke is in the coordinates of the draw, so a shape that a transform maps to them is stroked
        // as its path, which is in those coordinates.
        let shape = ShapeOfPath::read(stroke.shape, command.payload).filter(|shape| shape.transform.is_none());
        if !has_dashes && let Some(shape) = shape {
            let matrix = self.state.matrix;
            if let Some(kind) = self.stroke_shape(composition, &shape, matrix, &stroke, color, blend_mode, command)? {
                return Ok(kind);
            }
        }
        let bytes = span_bytes(command.payload, stroke.path_data);
        let path = Path::from_serialized_bytes(bytes);
        if has_subpath_without_length(&path) {
            return Err(Reason::StrokeDegenerate);
        }
        let mut key = vec![b'S'];
        key.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        key.extend_from_slice(bytes);
        let mut shapes = Shapes::default();
        self.with_shape_context(composition, self.state.matrix, |context| {
            shape_draws::stroke(
                context,
                shape_draws::Stroke {
                    path,
                    style: StrokeStyle {
                        thickness,
                        cap_style: stroke.cap_style,
                        join_style: stroke.join_style,
                        miter_limit: stroke.miter_limit,
                        dash_array: if has_dashes { dash_array } else { Vec::new() },
                        dash_offset: stroke.dash_offset,
                    },
                    fill: Fill::Color(color),
                    key: &key,
                    blend_mode,
                    // Where the pieces of a stroke overlap, only the pixels where their edges cross get more coverage
                    // than the union, which does not show. Samples of each pixel cost much more on large paths.
                    samples_overlaps: false,
                },
                &mut shapes,
            )
        })
        .map_err(Reason::of_leaf_fallback)?;
        self.push_shapes(composition, shapes, command.bounds);
        Ok(NativeKind::StrokePath)
    }

    /// The stroke of a line, a rect or a circle without dashes, where it is a rect or a ring. None for any other.
    #[allow(clippy::too_many_arguments)]
    fn stroke_shape(
        &mut self,
        composition: &Rc<GpuComposition>,
        shape: &ShapeOfPath,
        matrix: AffineTransform,
        stroke: &Canvas2DStrokePath,
        color: Color,
        blend_mode: BlendMode,
        command: &Planned<'_>,
    ) -> Result<Option<NativeKind>, Reason> {
        let half = stroke.thickness / 2.0;
        match shape.shape {
            Shape::Line { from, to } => {
                let reach = match stroke.cap_style {
                    CapStyle::Butt => 0.0,
                    CapStyle::Square => half,
                    _ => return Ok(None),
                };
                let (dx, dy) = (to.x - from.x, to.y - from.y);
                let length = ak::math::hypot(dx, dy);
                // The Skia player leaves out a line without length.
                if length == 0.0 {
                    return Ok(Some(NativeKind::StrokeLine));
                }
                if !length.is_finite() {
                    return Ok(None);
                }
                let (cos, sin) = (dx / length, dy / length);
                let along = AffineTransform::new(cos, sin, -sin, cos, from.x, from.y);
                let rect = FloatRect::new(-reach, -half, length + 2.0 * reach, stroke.thickness);
                let mut shapes = Shapes::default();
                self.with_shape_context(composition, multiply(matrix, along), |context| {
                    shape_draws::fill_rect(context, rect, &Fill::Color(color), blend_mode, true, &mut shapes)
                })
                .map_err(Reason::of_leaf_fallback)?;
                self.push_shapes(composition, shapes, command.bounds);
                Ok(Some(NativeKind::StrokeLine))
            }
            Shape::Rect { x0, y0, x1, y1 } => {
                let corner_radius = match stroke.join_style {
                    // A miter join of a right angle is as long as the square root of 2 times the width.
                    JoinStyle::Miter if stroke.miter_limit >= std::f32::consts::SQRT_2 => 0.0,
                    JoinStyle::Round => half,
                    _ => return Ok(None),
                };
                let rect = sorted_rect(x0, y0, x1, y1);
                // A rect without width or height is stroked as a line, with caps.
                if rect.width.is_nan() || rect.height.is_nan() || rect.width <= 0.0 || rect.height <= 0.0 {
                    return Ok(None);
                }
                let outer = Rect::new(
                    rect.x - half,
                    rect.y - half,
                    rect.width + stroke.thickness,
                    rect.height + stroke.thickness,
                );
                let outer_radii = CornerRadii::uniform(corner_radius);
                let inner = Rect::new(
                    rect.x + half,
                    rect.y + half,
                    rect.width - stroke.thickness,
                    rect.height - stroke.thickness,
                );
                self.push_ring(
                    composition,
                    matrix,
                    outer,
                    outer_radii,
                    inner,
                    color,
                    blend_mode,
                    command,
                )?;
                Ok(Some(NativeKind::StrokeRect))
            }
            Shape::Ellipse {
                center,
                radii,
                rotation,
                ..
            } => {
                // An outline that is not closed has caps at its ends, which meet.
                let closed = shape.path_form == Canvas2DShapePathForm::Closed || stroke.cap_style == CapStyle::Butt;
                if radii.width != radii.height || radii.width.is_nan() || radii.width <= 0.0 || !closed {
                    return Ok(None);
                }
                let radius = radii.width;
                let matrix = multiply(matrix, rotation_about(center, rotation));
                let outer_radius = radius + half;
                let outer = Rect::new(
                    center.x - outer_radius,
                    center.y - outer_radius,
                    outer_radius * 2.0,
                    outer_radius * 2.0,
                );
                let inner_radius = radius - half;
                let inner = Rect::new(
                    center.x - inner_radius,
                    center.y - inner_radius,
                    inner_radius * 2.0,
                    inner_radius * 2.0,
                );
                self.push_ring(
                    composition,
                    matrix,
                    outer,
                    CornerRadii::uniform(outer_radius),
                    inner,
                    color,
                    blend_mode,
                    command,
                )?;
                Ok(Some(NativeKind::StrokeCircle))
            }
            Shape::RoundRect { .. } => Ok(None),
        }
    }

    /// Pushes the ring between `outer` and `inner` under the matrix, or `outer` alone where `inner` has no area.
    #[allow(clippy::too_many_arguments)]
    fn push_ring(
        &mut self,
        composition: &Rc<GpuComposition>,
        matrix: AffineTransform,
        outer: Rect,
        outer_radii: CornerRadii,
        inner: Rect,
        color: Color,
        blend_mode: BlendMode,
        command: &Planned<'_>,
    ) -> Result<(), Reason> {
        if inner.width.is_nan() || inner.height.is_nan() || inner.width <= 0.0 || inner.height <= 0.0 {
            let mut shapes = Shapes::default();
            self.with_shape_context(composition, matrix, |context| {
                shape_draws::fill_shape(
                    context,
                    outer,
                    outer_radii,
                    &Fill::Color(color),
                    blend_mode,
                    &mut shapes,
                )
            })
            .map_err(Reason::of_leaf_fallback)?;
            self.push_shapes(composition, shapes, command.bounds);
            return Ok(());
        }
        // The inner corners are those of the outer ones, less the width of the stroke, as for a border.
        let width = inner.x - outer.x;
        let inner_radii = CornerRadii::uniform((outer_radii.top_left.horizontal - width).max(0.0));
        let ring = RoundedRectRing {
            outer: RoundedRect {
                rect: outer,
                radii: outer_radii,
            },
            inner: RoundedRect {
                rect: inner,
                radii: inner_radii,
            },
            transform: transform_of(matrix),
            paint: Paint::Color(GpuColor::from_argb(color.0)),
            blend_mode,
        };
        let draw = PendingDraw {
            leaf: Leaf::Ring(ring),
            scissor: self.state.scissor,
            clip: self.state.clip.clone(),
        };
        self.push(composition, draw, command.bounds);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn push_image(
        &mut self,
        composition: &Rc<GpuComposition>,
        texture: Texture,
        source: FloatRect,
        destination: FloatRect,
        scaling_mode: libgfx_rust::ScalingMode,
        global_alpha: f32,
        blend_mode: BlendMode,
        bounds: IntRect,
    ) {
        // As the Skia player sets the alpha of the paint, which drops the fraction.
        let opacity = f32::from((global_alpha * 255.0) as u8) / 255.0;
        let draw = PendingDraw {
            leaf: Leaf::Image {
                texture,
                source: Rect::new(source.x, source.y, source.width, source.height),
                destination: Rect::new(destination.x, destination.y, destination.width, destination.height),
                transform: transform_of(self.state.matrix),
                filter: crate::surfaces::image_draws::filter_of(scaling_mode),
                opacity,
                blend_mode,
            },
            scissor: self.state.scissor,
            clip: self.state.clip.clone(),
        };
        self.push(composition, draw, bounds);
    }

    /// A copy of the texture of the canvas, with what was drawn so far.
    fn copy_of_itself(&mut self, composition: &Rc<GpuComposition>) -> Result<Texture, Reason> {
        let texture = composition
            .canvas_texture(&self.surface)
            .map_err(|_| Reason::SourceCanvas)?;
        let copy = match &self.copy_of_itself {
            Some(copy) => copy.clone(),
            None => {
                let copy = composition.take_layer_texture(self.size);
                self.copy_of_itself = Some(copy.clone());
                copy
            }
        };
        let whole = Rect::new(0.0, 0.0, self.size.width as f32, self.size.height as f32);
        composition.render(
            &copy,
            &[Draw::DrawTexture {
                texture: &texture,
                source: whole,
                destination: whole,
                transform: Transform::IDENTITY,
                filter: Filter::Nearest,
                opacity: 1.0,
                blend_mode: BlendMode::Source,
            }],
        );
        Ok(copy)
    }

    /// Runs `make` with a context for the shape draws of shape_draws.rs under the matrix and the clip.
    fn with_shape_context<T>(
        &self,
        composition: &GpuComposition,
        matrix: AffineTransform,
        make: impl FnOnce(&mut ShapeContext<'_>) -> T,
    ) -> T {
        let mut coverages = composition.coverages().borrow_mut();
        let mut gradients = composition.gradients().borrow_mut();
        let mut context = ShapeContext {
            matrix: matrix_4x4(matrix),
            scissor: self.state.scissor,
            target: rect_of_size(self.size),
            coverages: &mut coverages,
            gradients: &mut gradients,
            dither_origin: [0, 0],
            pattern: None,
        };
        make(&mut context)
    }

    fn push_shapes(&mut self, composition: &Rc<GpuComposition>, shapes: Shapes, bounds: IntRect) {
        for (draw, _) in shapes.draws {
            let draw = PendingDraw {
                leaf: Leaf::Shape(draw),
                scissor: self.state.scissor,
                clip: self.state.clip.clone(),
            };
            self.push(composition, draw, bounds);
        }
    }

    /// Adds a draw to the list, which renders first where the draw would take it past its budget.
    fn push(&mut self, composition: &Rc<GpuComposition>, draw: PendingDraw, bounds: IntRect) {
        self.list.borrow_mut().push(composition, draw, bounds);
    }

    /// Renders the draws that wait into the texture of the canvas.
    fn render_pending(&mut self, composition: &GpuComposition) {
        render_canvas_draw_list(&self.list, composition);
    }

    /// In the differential mode: draws the command with Skia into memory too, which held the same pixels as the texture,
    /// compares the pixels of both within the bounds of the command, and makes memory hold those of the texture again.
    fn compare_with_skia(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
        kind: NativeKind,
    ) {
        let whole = rect_of_size(self.size);
        let region = command.bounds.intersected(whole);
        self.render_pending(composition);
        let Ok(texture) = composition.canvas_texture(&self.surface) else {
            return;
        };
        GpuComposition::set_residency(&self.surface, CurrentPixels::InBoth, IntRect::default());
        let mut storage = Vec::new();
        painting.play_command(
            command.command_type,
            payload_with_path_of_shape(command.command_type, command.payload, &mut storage),
        );
        if region.is_empty() {
            GpuComposition::set_residency(&self.surface, CurrentPixels::InTexture, whole);
            return;
        }
        let row_size = region.width as usize * 4;
        let mut native = vec![0u8; row_size * region.height as usize];
        composition.read_back_pixels(&texture, region, &mut native, row_size);
        let Some((memory, stride)) = composition.memory_pixels(&self.surface, true) else {
            GpuComposition::set_residency(&self.surface, CurrentPixels::InTexture, whole);
            return;
        };
        let mut comparison = Comparison {
            commands: 1,
            ..Comparison::default()
        };
        for row in 0..region.height as usize {
            let start = (region.y as usize + row) * stride + region.x as usize * 4;
            let skia = &mut memory[start..start + row_size];
            let ours = &native[row * row_size..(row + 1) * row_size];
            for (skia_pixel, our_pixel) in skia.as_chunks::<4>().0.iter().zip(ours.as_chunks::<4>().0) {
                let difference = skia_pixel
                    .iter()
                    .zip(our_pixel)
                    .map(|(a, b)| a.abs_diff(*b))
                    .max()
                    .unwrap_or(0);
                if difference > 0 {
                    comparison.differing_pixels += 1;
                    comparison.pixels_beyond_1 += u64::from(difference > 1);
                    comparison.pixels_beyond_16 += u64::from(difference > 16);
                    comparison.max_difference = comparison.max_difference.max(difference);
                }
            }
            skia.copy_from_slice(ours);
        }
        comparison.differing_commands = u64::from(comparison.differing_pixels > 0);
        if comparison.max_difference > 16 {
            let description = describe_command(command.command_type, command.payload);
            if self.logged_differences < MOST_LOGGED_DIFFERENCES {
                self.logged_differences += 1;
                ak::warnln!(
                    "Compositor: canvas {} {} at {},{} {}x{} differs from Skia in {} pixels, {} by more than 16 levels, \
                     at most {}; matrix {:?}; {description}",
                    self.canvas_id,
                    kind.name(),
                    region.x,
                    region.y,
                    region.width,
                    region.height,
                    comparison.differing_pixels,
                    comparison.pixels_beyond_16,
                    comparison.max_difference,
                    self.state.matrix.values
                );
            }
            composition.log_stats_event(
                "canvas_difference",
                &format!(
                    "{{\"canvas\":{},\"kind\":\"{}\",\"rect\":[{},{},{},{}],\"pixels\":{},\"pixels_beyond_16\":{},\
                     \"max\":{},\"matrix\":{:?},\"command\":\"{description}\"}}",
                    self.canvas_id,
                    kind.name(),
                    region.x,
                    region.y,
                    region.width,
                    region.height,
                    comparison.differing_pixels,
                    comparison.pixels_beyond_16,
                    comparison.max_difference,
                    self.state.matrix.values
                ),
            );
        }
        self.counters.compared[kind as usize].add(&comparison);
        GpuComposition::set_residency(&self.surface, CurrentPixels::InBoth, IntRect::default());
    }
}

/// The native draws of a canvas that wait for their render, see `GpuComposition::render_canvas_draw_lists()`.
pub struct CanvasDrawList {
    surface: Rc<PaintingSurface>,
    draws: Vec<PendingDraw>,
    /// The pixels that the draws can change.
    bounds: IntRect,
    budget: ListBudget,
    /// The clip whose texels the budget counts last.
    budget_clip: Option<Rc<NativeClip>>,
    /// Renders since the player last counted them.
    renders: u64,
    /// The draws that were ever added.
    pushes: u64,
}

/// The most draws that a list of a canvas holds before it renders.
const MOST_WAITING_DRAWS: usize = 4096;

impl CanvasDrawList {
    pub fn surface(&self) -> &Rc<PaintingSurface> {
        &self.surface
    }

    pub fn is_empty(&self) -> bool {
        self.draws.is_empty()
    }

    /// Adds a draw. The draws so far render first where it would take the list past its budget.
    fn push(&mut self, composition: &GpuComposition, draw: PendingDraw, bounds: IntRect) {
        let cost_of = |counted_clip: &Option<Rc<NativeClip>>| {
            let mut cost = ListBudget::default();
            match &draw.leaf {
                Leaf::Shape(shape) => cost.coverage_bytes = shape.coverage_bytes(),
                Leaf::Ring(_) => cost.clip_data_texels = RING_DATA_TEXELS,
                Leaf::Image { .. } | Leaf::Clear(_) => {}
            }
            if let Some(clip) = &draw.clip
                && !counted_clip.as_ref().is_some_and(|counted| Rc::ptr_eq(counted, clip))
            {
                cost.add_clip(clip);
            }
            cost
        };
        let mut cost = cost_of(&self.budget_clip);
        let mut total = self.budget;
        total.add(&cost);
        let fits =
            self.draws.is_empty() || (total.fits(&composition.list_budget()) && self.draws.len() < MOST_WAITING_DRAWS);
        if !fits {
            // The draws so far render without this one, which starts the next list.
            let waiting = std::mem::take(&mut self.draws);
            let bounds_so_far = std::mem::take(&mut self.bounds);
            render_draws(composition, &self.surface, &waiting, bounds_so_far);
            self.renders += 1;
            self.budget = ListBudget::default();
            self.budget_clip = None;
            cost = cost_of(&None);
        }
        if draw.clip.is_some() {
            self.budget_clip = draw.clip.clone();
        }
        self.budget.add(&cost);
        self.bounds = self.bounds.united(bounds.intersected(draw.scissor));
        self.draws.push(draw);
        self.pushes += 1;
    }
}

/// Renders the draws that wait in the list into the texture of the canvas, as the next GPU work.
pub fn render_canvas_draw_list(list: &RefCell<CanvasDrawList>, composition: &GpuComposition) {
    // The draws leave the list first: the render can make the composition render the lists that wait.
    let Ok(mut list_now) = list.try_borrow_mut() else {
        return;
    };
    if list_now.draws.is_empty() {
        return;
    }
    let draws = std::mem::take(&mut list_now.draws);
    let bounds = std::mem::take(&mut list_now.bounds);
    list_now.budget = ListBudget::default();
    list_now.budget_clip = None;
    list_now.renders += 1;
    let surface = list_now.surface.clone();
    drop(list_now);
    render_draws(composition, &surface, &draws, bounds);
}

/// Renders native draws of a canvas into the texture of its surface, which changes the pixels within `bounds`.
fn render_draws(composition: &GpuComposition, surface: &PaintingSurface, pending: &[PendingDraw], bounds: IntRect) {
    let Some(texture) = composition.texture_for_canvas_draws(surface) else {
        return;
    };
    // The clips of the list, each once, in the order of their first draw.
    let mut clips: Vec<Rc<NativeClip>> = Vec::new();
    for draw in pending {
        if let Some(clip) = &draw.clip
            && !clips.iter().any(|known| Rc::ptr_eq(known, clip))
        {
            clips.push(clip.clone());
        }
    }
    let elements: Vec<Vec<ClipElement<'_>>> = clips
        .iter()
        .map(|clip| clip.elements.iter().map(NativeElement::as_element).collect())
        .collect();
    let renderer_clips: Vec<Clip<'_>> = elements.iter().map(|elements| Clip { elements }).collect();
    let mut draws = Vec::with_capacity(pending.len() * 2);
    let mut scissor = None;
    let mut clip_index = None;
    for draw in pending {
        let draw_scissor = GpuIntRect::new(draw.scissor.x, draw.scissor.y, draw.scissor.width, draw.scissor.height);
        if scissor != Some(draw_scissor) {
            draws.push(Draw::SetScissor(Some(draw_scissor)));
            scissor = Some(draw_scissor);
        }
        let index = draw
            .clip
            .as_ref()
            .and_then(|clip| clips.iter().position(|known| Rc::ptr_eq(known, clip)));
        if clip_index != Some(index) {
            draws.push(Draw::SetClip(index.map(|index| &renderer_clips[index])));
            clip_index = Some(index);
        }
        draws.push(match &draw.leaf {
            Leaf::Shape(shape) => shape.as_draw(None),
            Leaf::Ring(ring) => Draw::FillRoundedRectRing(ring),
            Leaf::Image {
                texture,
                source,
                destination,
                transform,
                filter,
                opacity,
                blend_mode,
            } => Draw::DrawImage {
                texture,
                source: *source,
                destination: *destination,
                transform: *transform,
                filter: *filter,
                constraint: SourceConstraint::Strict,
                antialias: false,
                clip: None,
                opacity: *opacity,
                blend_mode: *blend_mode,
            },
            Leaf::Clear(color) => Draw::Clear(*color),
        });
    }
    composition.render(&texture, &draws);
    GpuComposition::canvas_texture_written(surface, bounds);
}

/// The save stack while a batch is planned, where no clip is made for the renderer.
struct PlanningState {
    state: DrawState,
    saved: Vec<DrawState>,
    size: IntSize,
}

impl PlanningState {
    fn apply(&mut self, composition: &Rc<GpuComposition>, command_type: DisplayListCommandType, payload: &[u8]) {
        apply_state_command(
            &mut self.state,
            &mut self.saved,
            self.size,
            composition,
            command_type,
            payload,
            false,
        );
    }
}

fn is_state_command(command_type: DisplayListCommandType) -> bool {
    matches!(
        command_type,
        DisplayListCommandType::Canvas2DSetTransform
            | DisplayListCommandType::Canvas2DSave
            | DisplayListCommandType::Canvas2DRestore
            | DisplayListCommandType::Canvas2DClipPath
            | DisplayListCommandType::Canvas2DReset
    )
}

/// Applies a command that changes the matrix or the clip. See `CanvasPlayer::apply_state()`.
fn apply_state_command(
    state: &mut DrawState,
    saved: &mut Vec<DrawState>,
    size: IntSize,
    composition: &Rc<GpuComposition>,
    command_type: DisplayListCommandType,
    payload: &[u8],
    makes_clips: bool,
) {
    match command_type {
        DisplayListCommandType::Canvas2DSetTransform => {
            state.matrix = read_command::<Canvas2DSetTransform>(payload).transform;
        }
        DisplayListCommandType::Canvas2DSave => saved.push(state.clone()),
        DisplayListCommandType::Canvas2DRestore => {
            // As Skia, a restore without a save leaves the state as it is.
            if let Some(restored) = saved.pop() {
                *state = restored;
            }
        }
        DisplayListCommandType::Canvas2DReset => {
            saved.clear();
            *state = DrawState::new(size);
        }
        DisplayListCommandType::Canvas2DClipPath => {
            let clip = read_command::<Canvas2DClipPath>(payload);
            clip_to(state, &clip, payload, composition, makes_clips);
        }
        _ => {}
    }
}

/// Intersects the clip of the state with that of the command.
fn clip_to(
    state: &mut DrawState,
    clip: &Canvas2DClipPath,
    payload: &[u8],
    composition: &Rc<GpuComposition>,
    makes_clips: bool,
) {
    let shape = ShapeOfPath::read(clip.shape, payload);
    let matrix = shape
        .and_then(|shape| shape.transform)
        .map_or(state.matrix, |transform| multiply(state.matrix, transform));
    let element: NativeShape = match shape.map(|shape| shape.shape) {
        Some(Shape::Rect { x0, y0, x1, y1 }) => {
            let rect = sorted_rect(x0, y0, x1, y1);
            let local = [rect.x, rect.y, rect.right(), rect.bottom()];
            if is_scale_translate(matrix) {
                let mapped = map_rect(matrix, local);
                let whole = mapped.iter().all(|edge| edge.is_finite() && *edge == edge.floor());
                if whole {
                    let pixels = IntRect::new(
                        mapped[0] as i32,
                        mapped[1] as i32,
                        (mapped[2] - mapped[0]) as i32,
                        (mapped[3] - mapped[1]) as i32,
                    );
                    state.scissor = state.scissor.intersected(pixels);
                    return;
                }
            }
            rounded_rect_shape(
                &matrix_4x4(matrix),
                Rect::new(rect.x, rect.y, rect.width, rect.height),
                CornerRadii::default(),
            )
        }
        Some(Shape::RoundRect { x0, y0, x1, y1, radii }) => {
            let (rect, radii) = sorted_rounded_rect(x0, y0, x1, y1, radii);
            rounded_rect_shape(&matrix_4x4(matrix), rect, radii)
        }
        Some(Shape::Ellipse {
            center,
            radii,
            rotation,
            ..
        }) => {
            if radii.width.is_nan() || radii.height.is_nan() || radii.width <= 0.0 || radii.height <= 0.0 {
                state.scissor = IntRect::default();
                return;
            }
            let matrix = multiply(matrix, rotation_about(center, rotation));
            let rect = Rect::new(
                center.x - radii.width,
                center.y - radii.height,
                radii.width * 2.0,
                radii.height * 2.0,
            );
            rounded_rect_shape(&matrix_4x4(matrix), rect, elliptical_corners(radii.width, radii.height))
        }
        // A line has no area, so nothing is left of the clip.
        Some(Shape::Line { .. }) => {
            state.scissor = IntRect::default();
            return;
        }
        None => {
            let bytes = span_bytes(payload, clip.path_data);
            let path = Path::from_serialized_bytes(bytes);
            let Some(local) = shape_draws::path_bounds(&path) else {
                state.scissor = IntRect::default();
                return;
            };
            let bounds = device_rect(map_rect(matrix, local), 1.0).intersected(state.scissor);
            state.has_shapes = true;
            if bounds.is_empty() {
                state.scissor = IntRect::default();
                return;
            }
            state.scissor = bounds;
            if !makes_clips || state.clip_fallback.is_some() {
                return;
            }
            let mut key = vec![b'c', clip.winding_rule as u8];
            key.extend_from_slice(bytes);
            let fill = PathFill {
                key: &key,
                transform: compositor_renderer::AffineTransform {
                    a: matrix.a(),
                    b: matrix.b(),
                    c: matrix.c(),
                    d: matrix.d(),
                    e: matrix.e(),
                    f: matrix.f(),
                },
                fill_rule: fill_rule_of(clip.winding_rule),
                region: GpuIntRect::new(bounds.x, bounds.y, bounds.width, bounds.height),
            };
            let coverage = composition.coverages().borrow_mut().coverage(&fill, || {
                Some(path_elements(
                    path.verbs().iter().copied(),
                    path.points(),
                    path.conic_weights(),
                ))
            });
            match coverage {
                Ok(coverage) => push_clip_element(state, NativeShape::Coverage(coverage), composition),
                Err(_) => state.clip_fallback = Some(Reason::Clip),
            }
            return;
        }
    };
    // The bounds of a rounded rect: its rect under the matrix, and a pixel around it.
    let NativeShape::RoundedRect { rect, transform, .. } = &element else {
        unreachable!("the shapes above are rounded rects");
    };
    let local = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height];
    let mapped = map_rect(affine_of_transform(transform), local);
    state.scissor = state.scissor.intersected(device_rect(mapped, 1.0));
    state.has_shapes = true;
    if makes_clips && state.clip_fallback.is_none() && !state.scissor.is_empty() {
        push_clip_element(state, element, composition);
    }
}

/// Adds a shape to the clip of the state for the renderer.
fn push_clip_element(state: &mut DrawState, shape: NativeShape, composition: &GpuComposition) {
    let element = NativeElement {
        shape,
        mode: ClipMode::Intersect,
    };
    let mut clip = match &state.clip {
        Some(clip) => clip.with(element),
        None => NativeClip {
            elements: vec![element],
            bounds: state.scissor,
        },
    };
    clip.bounds = state.scissor;
    // As the clips of pages, a mask larger than one render holds is not made.
    let longest_side = i64::from(composition.max_texture_side().min(4096));
    let (width, height) = (i64::from(clip.bounds.width), i64::from(clip.bounds.height));
    if clip.needs_mask() && (width > longest_side || height > longest_side || width * height > 8 << 20) {
        state.clip_fallback = Some(Reason::Clip);
        return;
    }
    state.clip = Some(Rc::new(clip));
}

/// Why a draw cannot be drawn natively, as far as the command tells, or None where it can.
fn plan_draw(command_type: DisplayListCommandType, payload: &[u8], state: &DrawState) -> Option<Reason> {
    let compositing = match command_type {
        DisplayListCommandType::Canvas2DFillPath => {
            let fill = read_command::<Canvas2DFillPath>(payload);
            if let Some(reason) = reason_of_paint(&fill.paint) {
                return Some(reason);
            }
            fill.compositing
        }
        DisplayListCommandType::Canvas2DStrokePath => {
            let stroke = read_command::<Canvas2DStrokePath>(payload);
            if let Some(reason) = reason_of_paint(&stroke.paint) {
                return Some(reason);
            }
            stroke.compositing
        }
        DisplayListCommandType::Canvas2DDrawImageFrame => read_command::<Canvas2DDrawImageFrame>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawCanvas => read_command::<Canvas2DDrawCanvas>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawGlyphRuns => return Some(Reason::Text),
        DisplayListCommandType::Canvas2DDrawVideoFrame => return Some(Reason::Video),
        DisplayListCommandType::Canvas2DPutImageFrame => return Some(Reason::PutImageData),
        DisplayListCommandType::Canvas2DClearRect => return state.clip_fallback,
        DisplayListCommandType::Canvas2DClearCanvas => return None,
        _ => return Some(Reason::Geometry),
    };
    if compositing.has_filter {
        return Some(Reason::Filter);
    }
    if compositing.has_shadow {
        return Some(Reason::Shadow);
    }
    if let Err(reason) = native_blend_mode(compositing.compositing_and_blending_operator) {
        return Some(reason);
    }
    state.clip_fallback
}

fn reason_of_paint(paint: &Canvas2DPaint) -> Option<Reason> {
    match paint.kind {
        Canvas2DPaintKind::Color => None,
        Canvas2DPaintKind::LinearGradient | Canvas2DPaintKind::RadialGradient | Canvas2DPaintKind::ConicGradient => {
            Some(Reason::Gradient)
        }
        Canvas2DPaintKind::Pattern => Some(Reason::Pattern),
    }
}

/// The blend mode of the renderer for an operator that the blending of the GPU does, see the module comment.
fn native_blend_mode(operator: CompositingAndBlendingOperator) -> Result<BlendMode, Reason> {
    use CompositingAndBlendingOperator as Operator;
    match operator {
        Operator::Normal | Operator::SourceOver => Ok(BlendMode::SourceOver),
        Operator::DestinationOver => Ok(BlendMode::DestinationOver),
        Operator::DestinationOut => Ok(BlendMode::DestinationOut),
        Operator::SourceATop => Ok(BlendMode::SourceAtop),
        Operator::Xor => Ok(BlendMode::Xor),
        Operator::Lighter => Ok(BlendMode::Plus),
        Operator::Screen => Ok(BlendMode::Screen),
        Operator::Copy
        | Operator::SourceIn
        | Operator::SourceOut
        | Operator::DestinationIn
        | Operator::DestinationATop => Err(Reason::OperatorLayered),
        Operator::Multiply
        | Operator::Overlay
        | Operator::Darken
        | Operator::Lighten
        | Operator::ColorDodge
        | Operator::ColorBurn
        | Operator::HardLight
        | Operator::SoftLight
        | Operator::Difference
        | Operator::Exclusion
        | Operator::Hue
        | Operator::Saturation
        | Operator::Color
        | Operator::Luminosity => Err(Reason::OperatorReadsDestination),
        Operator::Clear | Operator::PlusDarker | Operator::PlusLighter => Err(Reason::OperatorOther),
    }
}

/// Whether a draw only adds to the pixels below it with source-over: a fill, a stroke, text or an image, but not a
/// draw of the canvas onto itself.
fn is_additive(command_type: DisplayListCommandType, payload: &[u8], canvas_id: u64) -> bool {
    let operator = match command_type {
        DisplayListCommandType::Canvas2DFillPath => read_command::<Canvas2DFillPath>(payload).compositing,
        DisplayListCommandType::Canvas2DStrokePath => read_command::<Canvas2DStrokePath>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawGlyphRuns => read_command::<Canvas2DDrawGlyphRuns>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawImageFrame => read_command::<Canvas2DDrawImageFrame>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawVideoFrame => read_command::<Canvas2DDrawVideoFrame>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawCanvas => {
            let draw = read_command::<Canvas2DDrawCanvas>(payload);
            if draw.source_canvas_id.0 == canvas_id {
                return false;
            }
            draw.compositing
        }
        _ => return false,
    }
    .compositing_and_blending_operator;
    matches!(
        operator,
        CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver
    )
}

/// Whether an operator changes the pixels outside the shape of a draw.
fn changes_pixels_outside_shape(operator: CompositingAndBlendingOperator) -> bool {
    use CompositingAndBlendingOperator as Operator;
    matches!(
        operator,
        Operator::Copy | Operator::SourceIn | Operator::SourceOut | Operator::DestinationIn | Operator::DestinationATop
    )
}

/// The pixels that a draw can read or change, the pixels that it replaces without reading them, and whether it reads
/// every pixel of the canvas. See the module comment.
fn bounds_of_draw(
    command_type: DisplayListCommandType,
    payload: &[u8],
    state: &DrawState,
    size: IntSize,
    canvas_id: u64,
    painting: &Canvas2DPainting<'_>,
) -> (IntRect, IntRect, bool) {
    let whole = rect_of_size(size);
    let clip = state.scissor.intersected(whole);
    let in_clip = |local: Option<[f32; 4]>, matrix: AffineTransform| match local {
        Some(local) => device_rect(map_rect(matrix, local), BOUNDS_MARGIN).intersected(clip),
        None => clip,
    };
    let compositing_takes_clip = |compositing: &Canvas2DCompositing| {
        compositing.has_filter
            || compositing.has_shadow
            || changes_pixels_outside_shape(compositing.compositing_and_blending_operator)
    };
    match command_type {
        DisplayListCommandType::Canvas2DFillPath => {
            let fill = read_command::<Canvas2DFillPath>(payload);
            if compositing_takes_clip(&fill.compositing) {
                return (clip, IntRect::default(), false);
            }
            let (local, matrix) = local_bounds_of_path(payload, fill.path_data, fill.shape, state.matrix);
            let bounds = in_clip(local, matrix);
            let replaced = replaced_by_fill(&fill, payload, state).intersected(bounds);
            (bounds, replaced, false)
        }
        DisplayListCommandType::Canvas2DStrokePath => {
            let stroke = read_command::<Canvas2DStrokePath>(payload);
            if compositing_takes_clip(&stroke.compositing) {
                return (clip, IntRect::default(), false);
            }
            let (local, matrix) = local_bounds_of_path(payload, stroke.path_data, stroke.shape, state.matrix);
            let mut reach = 1.0f32;
            if stroke.join_style == JoinStyle::Miter {
                reach = reach.max(stroke.miter_limit);
            }
            if stroke.cap_style == CapStyle::Square {
                reach = reach.max(std::f32::consts::SQRT_2);
            }
            let reach = stroke.thickness.max(0.0) / 2.0 * reach;
            if !reach.is_finite() {
                return (clip, IntRect::default(), false);
            }
            let local =
                local.map(|[left, top, right, bottom]| [left - reach, top - reach, right + reach, bottom + reach]);
            (in_clip(local, matrix), IntRect::default(), false)
        }
        DisplayListCommandType::Canvas2DDrawGlyphRuns => {
            let draw = read_command::<Canvas2DDrawGlyphRuns>(payload);
            if compositing_takes_clip(&draw.compositing) {
                return (clip, IntRect::default(), false);
            }
            let local = painting
                .bounds_of_command(command_type, payload)
                .map(|bounds| [bounds.x, bounds.y, bounds.right(), bounds.bottom()]);
            (in_clip(local, state.matrix), IntRect::default(), false)
        }
        DisplayListCommandType::Canvas2DDrawImageFrame
        | DisplayListCommandType::Canvas2DDrawCanvas
        | DisplayListCommandType::Canvas2DDrawVideoFrame => {
            let (dst_rect, compositing, reads_all) = match command_type {
                DisplayListCommandType::Canvas2DDrawImageFrame => {
                    let draw = read_command::<Canvas2DDrawImageFrame>(payload);
                    (draw.dst_rect, draw.compositing, false)
                }
                DisplayListCommandType::Canvas2DDrawCanvas => {
                    let draw = read_command::<Canvas2DDrawCanvas>(payload);
                    (draw.dst_rect, draw.compositing, draw.source_canvas_id.0 == canvas_id)
                }
                _ => {
                    let draw = read_command::<Canvas2DDrawVideoFrame>(payload);
                    (draw.dst_rect, draw.compositing, false)
                }
            };
            if compositing_takes_clip(&compositing) {
                return (clip, IntRect::default(), reads_all);
            }
            let local = [
                dst_rect.x.min(dst_rect.right()),
                dst_rect.y.min(dst_rect.bottom()),
                dst_rect.x.max(dst_rect.right()),
                dst_rect.y.max(dst_rect.bottom()),
            ];
            (in_clip(Some(local), state.matrix), IntRect::default(), reads_all)
        }
        DisplayListCommandType::Canvas2DClearRect => {
            let clear = read_command::<Canvas2DClearRect>(payload);
            let rect = clear.rect;
            let local = [
                rect.x.min(rect.right()),
                rect.y.min(rect.bottom()),
                rect.x.max(rect.right()),
                rect.y.max(rect.bottom()),
            ];
            let bounds = in_clip(Some(local), state.matrix);
            // The pixels whose centers are inside the rect get the color, where only rects of whole pixels clip.
            let replaced = if !state.has_shapes && is_scale_translate(state.matrix) {
                let mapped = map_rect(state.matrix, local).map(round_half_up);
                IntRect::new(
                    mapped[0],
                    mapped[1],
                    mapped[2].saturating_sub(mapped[0]),
                    mapped[3].saturating_sub(mapped[1]),
                )
                .intersected(clip)
            } else {
                IntRect::default()
            };
            (bounds, replaced, false)
        }
        DisplayListCommandType::Canvas2DClearCanvas => (whole, whole, false),
        DisplayListCommandType::Canvas2DPutImageFrame => {
            // The pixels go into the canvas as they are, without the matrix and the clip.
            let bounds = painting
                .bounds_of_command(command_type, payload)
                .map_or(whole, |bounds| {
                    IntRect::new(
                        bounds.x as i32,
                        bounds.y as i32,
                        bounds.width as i32,
                        bounds.height as i32,
                    )
                    .intersected(whole)
                });
            (bounds, bounds, false)
        }
        _ => (whole, IntRect::default(), true),
    }
}

/// The pixels that a fill replaces without reading them: those of a rect of whole pixels under a matrix that scales
/// and translates, filled with an opaque color or an opaque linear or conic gradient with source-over, where only rects
/// of whole pixels clip. Skia fills those pixels whole.
fn replaced_by_fill(fill: &Canvas2DFillPath, payload: &[u8], state: &DrawState) -> IntRect {
    let compositing = &fill.compositing;
    let Some(shape) = ShapeOfPath::read(fill.shape, payload) else {
        return IntRect::default();
    };
    let Shape::Rect { x0, y0, x1, y1 } = shape.shape else {
        return IntRect::default();
    };
    let matrix = shape
        .transform
        .map_or(state.matrix, |transform| multiply(state.matrix, transform));
    let source_over = matches!(
        compositing.compositing_and_blending_operator,
        CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver
    );
    if !source_over || compositing.global_alpha != 1.0 || state.has_shapes || !is_scale_translate(matrix) {
        return IntRect::default();
    }
    if !paint_is_opaque(&fill.paint, payload) {
        return IntRect::default();
    }
    let rect = sorted_rect(x0, y0, x1, y1);
    let mapped = map_rect(matrix, [rect.x, rect.y, rect.right(), rect.bottom()]);
    if !mapped
        .iter()
        .all(|edge| edge.is_finite() && *edge == edge.floor() && edge.abs() < 1e9)
    {
        return IntRect::default();
    }
    IntRect::new(
        mapped[0] as i32,
        mapped[1] as i32,
        (mapped[2] - mapped[0]) as i32,
        (mapped[3] - mapped[1]) as i32,
    )
    .intersected(state.scissor)
}

/// Whether a paint draws an opaque color at every point: an opaque color, or a gradient whose stops are all opaque,
/// which repeats its end colors past its ends. A radial gradient covers every point only where one of its circles lies
/// inside the other without touching it, as Skia was measured to draw it.
fn paint_is_opaque(paint: &Canvas2DPaint, payload: &[u8]) -> bool {
    let covers_every_point = match paint.kind {
        Canvas2DPaintKind::Color => return paint.color.alpha() == 255,
        Canvas2DPaintKind::Pattern => return false,
        Canvas2DPaintKind::LinearGradient => paint.start_point != paint.end_point,
        Canvas2DPaintKind::ConicGradient => true,
        Canvas2DPaintKind::RadialGradient => {
            let distance = ak::math::hypot(
                f64::from(paint.end_point.x - paint.start_point.x),
                f64::from(paint.end_point.y - paint.start_point.y),
            );
            let (small, large) = (
                f64::from(paint.start_radius.min(paint.end_radius)),
                f64::from(paint.start_radius.max(paint.end_radius)),
            );
            small >= 0.0 && distance + small < large * (1.0 - 1e-4)
        }
    };
    let colors = span_bytes(payload, paint.color_stops.colors);
    covers_every_point
        && !colors.is_empty()
        && colors
            .as_chunks::<4>()
            .0
            .iter()
            .all(|bytes| Color(u32::from_ne_bytes(*bytes)).alpha() == 255)
}

/// The bounds of the path of a fill or a stroke in the coordinates of the draw, which the matrix maps to the canvas, as
/// (left, top, right, bottom), and that matrix. None where the path has no point.
fn local_bounds_of_path(
    payload: &[u8],
    path_data: DisplayListDataSpan,
    shape: Canvas2DShape,
    matrix: AffineTransform,
) -> (Option<[f32; 4]>, AffineTransform) {
    if let Some(shape) = ShapeOfPath::read(shape, payload) {
        let local = match shape.shape {
            Shape::Rect { x0, y0, x1, y1 } | Shape::RoundRect { x0, y0, x1, y1, .. } => {
                [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)]
            }
            Shape::Ellipse { center, radii, .. } => {
                let radius = radii.width.abs().max(radii.height.abs());
                [
                    center.x - radius,
                    center.y - radius,
                    center.x + radius,
                    center.y + radius,
                ]
            }
            Shape::Line { from, to } => [from.x.min(to.x), from.y.min(to.y), from.x.max(to.x), from.y.max(to.y)],
        };
        // A stroke grows the path in the coordinates of the draw.
        let local = shape.transform.map_or(local, |transform| map_rect(transform, local));
        return (Some(local), matrix);
    }
    let path = Path::from_serialized_bytes(span_bytes(payload, path_data));
    (shape_draws::path_bounds(&path), matrix)
}

/// Whether a subpath of the path has segments that are all without length, which Skia leaves out of a stroke and
/// LibGfx draws as a dot. Both leave out a segment without length beside others.
fn has_subpath_without_length(path: &Path) -> bool {
    let points = path.points();
    let mut next = 0;
    let mut current = FloatPoint { x: 0.0, y: 0.0 };
    let mut start = current;
    // Whether the subpath that is followed has a segment, and whether one of its segments has a length.
    let mut subpath = (false, false);
    for verb in path.verbs() {
        let count = verb.stored_point_count();
        let Some(stored) = points.get(next..next + count) else {
            break;
        };
        next += count;
        match verb {
            PathVerb::Move => {
                if subpath.0 && !subpath.1 {
                    return true;
                }
                subpath = (false, false);
                current = stored[0];
                start = current;
            }
            PathVerb::Close => {
                subpath.0 = true;
                subpath.1 |= current != start;
                current = start;
            }
            _ => {
                subpath.0 = true;
                subpath.1 |= stored.iter().any(|point| *point != current);
                current = stored[count - 1];
            }
        }
    }
    subpath.0 && !subpath.1
}

/// Splits the draws of a batch into stretches that go to Skia, see the module comment, and plans the draws inside them
/// for Skia. Answers the first and the last command of each stretch.
fn stretches_of(planned: &mut [Planned<'_>], skia_alone: bool) -> Vec<(usize, usize)> {
    let mut stretches: Vec<(usize, usize)> = Vec::new();
    let mut native_run = 0;
    for (index, command) in planned.iter().enumerate() {
        match command.plan {
            Plan::State => {}
            Plan::Native => native_run += 1,
            Plan::Skia(_) => {
                match stretches.last_mut() {
                    Some(stretch) if native_run < SPLIT_RUN || skia_alone => stretch.1 = index,
                    _ => stretches.push((index, index)),
                }
                native_run = 0;
            }
        }
    }
    for &(first, last) in &stretches {
        for command in &mut planned[first..=last] {
            if command.plan == Plan::Native {
                command.plan = Plan::Skia(Reason::Stretch);
            }
        }
    }
    stretches
}

/// The rect of pixels that covers the rect (left, top, right, bottom), grown by the margin, or the empty rect where it
/// is not finite.
fn device_rect(rect: [f32; 4], margin: f32) -> IntRect {
    let edges = rect.map(f64::from);
    if !edges.iter().all(|edge| edge.is_finite()) {
        return IntRect::default();
    }
    let clamp = |value: f64| value.clamp(-1e9, 1e9) as i64;
    let margin = f64::from(margin);
    let left = clamp((edges[0] - margin).floor());
    let top = clamp((edges[1] - margin).floor());
    let right = clamp((edges[2] + margin).ceil());
    let bottom = clamp((edges[3] + margin).ceil());
    let fit = |value: i64| value.clamp(i64::from(i32::MIN / 4), i64::from(i32::MAX / 4)) as i32;
    IntRect::new(fit(left), fit(top), fit(right - left), fit(bottom - top))
}

fn round_half_up(value: f32) -> i32 {
    (f64::from(value) + 0.5)
        .floor()
        .clamp(f64::from(i32::MIN / 4), f64::from(i32::MAX / 4)) as i32
}

/// The bounds (left, top, right, bottom) of the rect under the matrix.
fn map_rect(matrix: AffineTransform, rect: [f32; 4]) -> [f32; 4] {
    let corners = [
        (rect[0], rect[1]),
        (rect[2], rect[1]),
        (rect[0], rect[3]),
        (rect[2], rect[3]),
    ]
    .map(|(x, y)| matrix.map_point(FloatPoint { x, y }));
    corners.iter().fold(
        [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY],
        |bounds, point| {
            [
                bounds[0].min(point.x),
                bounds[1].min(point.y),
                bounds[2].max(point.x),
                bounds[3].max(point.y),
            ]
        },
    )
}

fn is_scale_translate(matrix: AffineTransform) -> bool {
    matrix.b() == 0.0 && matrix.c() == 0.0
}

/// The matrix that maps through `second` first, then through `first`.
fn multiply(first: AffineTransform, second: AffineTransform) -> AffineTransform {
    let [a1, b1, c1, d1, e1, f1] = first.values;
    let [a2, b2, c2, d2, e2, f2] = second.values;
    AffineTransform::new(
        a1 * a2 + c1 * b2,
        b1 * a2 + d1 * b2,
        a1 * c2 + c1 * d2,
        b1 * c2 + d1 * d2,
        a1 * e2 + c1 * f2 + e1,
        b1 * e2 + d1 * f2 + f1,
    )
}

/// The rotation by the angle, in radians, about the point.
fn rotation_about(center: FloatPoint, angle: f32) -> AffineTransform {
    if angle == 0.0 {
        return AffineTransform::identity();
    }
    let (sin, cos) = ak::math::sincos(angle);
    AffineTransform::new(
        cos,
        sin,
        -sin,
        cos,
        center.x - cos * center.x + sin * center.y,
        center.y - sin * center.x - cos * center.y,
    )
}

fn matrix_4x4(matrix: AffineTransform) -> FloatMatrix4x4 {
    let [a, b, c, d, e, f] = matrix.values;
    FloatMatrix4x4 {
        elements: [
            [a, c, 0.0, e],
            [b, d, 0.0, f],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ],
    }
}

fn transform_of(matrix: AffineTransform) -> Transform {
    Transform {
        elements: matrix_4x4(matrix).elements,
    }
}

fn affine_of_transform(transform: &Transform) -> AffineTransform {
    let m = &transform.elements;
    AffineTransform::new(m[0][0], m[1][0], m[0][1], m[1][1], m[0][3], m[1][3])
}

fn sorted_rect(x0: f32, y0: f32, x1: f32, y1: f32) -> FloatRect {
    FloatRect::new(x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs())
}

/// The rect of a rounded rect with its corners in the order of the renderer, from the corners at (x0, y0), (x1, y0),
/// (x1, y1) and (x0, y1).
fn sorted_rounded_rect(x0: f32, y0: f32, x1: f32, y1: f32, radii: [libgfx_rust::FloatSize; 4]) -> (Rect, CornerRadii) {
    let corner = |index: usize| CornerRadius::new(radii[index].width, radii[index].height);
    // The corners at (x0, y0), (x1, y0), (x1, y1) and (x0, y1), by which of them is left and top.
    let left_of = |x: f32| if x0 <= x1 { x == x0 } else { x == x1 };
    let top_of = |y: f32| if y0 <= y1 { y == y0 } else { y == y1 };
    let mut sorted = CornerRadii::default();
    for (index, (x, y)) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)].into_iter().enumerate() {
        let slot = match (left_of(x), top_of(y)) {
            (true, true) => &mut sorted.top_left,
            (false, true) => &mut sorted.top_right,
            (false, false) => &mut sorted.bottom_right,
            (true, false) => &mut sorted.bottom_left,
        };
        *slot = corner(index);
    }
    let rect = sorted_rect(x0, y0, x1, y1);
    (Rect::new(rect.x, rect.y, rect.width, rect.height), sorted)
}

/// The radii of the corners of the rect around an ellipse that make the rounded rect the ellipse.
fn elliptical_corners(horizontal: f32, vertical: f32) -> CornerRadii {
    let corner = CornerRadius::new(horizontal, vertical);
    CornerRadii {
        top_left: corner,
        top_right: corner,
        bottom_right: corner,
        bottom_left: corner,
    }
}

/// The color with the global alpha, as the Skia player multiplies the alpha of the paint by it.
fn color_with_alpha(color: Color, global_alpha: f32) -> Color {
    if global_alpha >= 1.0 {
        return color;
    }
    let alpha = (f32::from(color.alpha()) * global_alpha).round().clamp(0.0, 255.0) as u32;
    Color((color.0 & 0x00ff_ffff) | (alpha << 24))
}

/// What the differential mode logs of a command: its paint, its compositing, and its stroke or its image.
fn describe_command(command_type: DisplayListCommandType, payload: &[u8]) -> String {
    let compositing = |compositing: &Canvas2DCompositing| {
        format!(
            "alpha {} operator {:?}",
            compositing.global_alpha, compositing.compositing_and_blending_operator
        )
    };
    let shape = |shape: Canvas2DShape| match ShapeOfPath::read(shape, payload) {
        Some(shape) => format!(
            "{:?} form {:?} transform {:?}",
            shape.shape, shape.path_form, shape.transform
        ),
        None => "path".to_string(),
    };
    match command_type {
        DisplayListCommandType::Canvas2DFillPath => {
            let fill = read_command::<Canvas2DFillPath>(payload);
            format!(
                "fill color {:08x} {:?} {} {}",
                fill.paint.color.0,
                fill.winding_rule,
                compositing(&fill.compositing),
                shape(fill.shape)
            )
        }
        DisplayListCommandType::Canvas2DStrokePath => {
            let stroke = read_command::<Canvas2DStrokePath>(payload);
            format!(
                "stroke color {:08x} width {} cap {:?} join {:?} miter {} dashes {} {} {}",
                stroke.paint.color.0,
                stroke.thickness,
                stroke.cap_style,
                stroke.join_style,
                stroke.miter_limit,
                stroke.dash_array.size / 4,
                compositing(&stroke.compositing),
                shape(stroke.shape)
            )
        }
        DisplayListCommandType::Canvas2DDrawImageFrame => {
            let draw = read_command::<Canvas2DDrawImageFrame>(payload);
            format!(
                "image {:?} to {:?} {:?} {}",
                draw.src_rect,
                draw.dst_rect,
                draw.scaling_mode,
                compositing(&draw.compositing)
            )
        }
        DisplayListCommandType::Canvas2DDrawCanvas => {
            let draw = read_command::<Canvas2DDrawCanvas>(payload);
            format!(
                "canvas {} {:?} to {:?} {:?} {}",
                draw.source_canvas_id.0,
                draw.src_rect,
                draw.dst_rect,
                draw.scaling_mode,
                compositing(&draw.compositing)
            )
        }
        DisplayListCommandType::Canvas2DClearRect => {
            let clear = read_command::<Canvas2DClearRect>(payload);
            format!("clear {:?} color {:08x}", clear.rect, clear.color.0)
        }
        _ => format!("{command_type:?}"),
    }
}
