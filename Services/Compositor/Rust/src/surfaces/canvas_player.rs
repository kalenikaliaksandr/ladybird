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
//! Skia for the next `SKIA_PRESENTS` presents, and then tries again, twice as late each time that the first frame of
//! the try makes it go back to Skia. A canvas that scripts read often draws in memory instead, see
//! `CanvasPlayer::draws_in_memory`.
//!
//! The native draws follow the Skia player:
//! - clearRect(): the pixels whose centers are inside the rect under the matrix get the color.
//! - A fill: a rect, a rounded rect or an ellipse where the path is one, else the coverage of the path. A paint other
//!   than a color with a global alpha below 1 takes the coverage of the path, which has an opacity.
//! - A stroke: a line with butt or square caps as a rect, the outline of a rect with miter or round joins and of a
//!   circle as a ring, where it has a color, else the coverage of the outline that LibGfx makes of the stroke. Lines
//!   that each go from one point to another are turned rects in a layer, see `CanvasPlayer::stroke_lines_in_layer()`.
//! - The coverage of a path takes 4 by 4 samples of each pixel only where edges of the path lie on each other, see
//!   `shape_draws::has_coinciding_edges()`.
//! - A stroke leaves out the subpaths without length, as the Skia player prunes them, see `pruned_for_stroking()`.
//! - Gradients and patterns, as the Skia player makes its shaders, see `gradient_draws::canvas_fill()`. The image of a
//!   pattern in another color space than that of the canvas is converted into a copy first.
//! - Text in a color under a matrix that scales by positive factors and translates: the glyph masks of the glyph
//!   cache, which places the glyphs of canvas text at quarters of a pixel along y as along x, see glyph_masks.rs.
//!   Condensed text takes the masks of a strike scaled along x. Other text fills the outlines of its glyphs, see
//!   `CanvasPlayer::glyph_outlines()`. Text under a filter that only changes colors draws in the filtered color, see
//!   `CanvasPlayer::text_in_filtered_color()`.
//! - Shadows of fills and strokes whose paint has one alpha, and of text, with source-over, see
//!   `CanvasPlayer::shadow_of_path()`. Other shadows, and filters, go through a layer that holds the draw, past the clip
//!   and the edges of the canvas too, see `CanvasPlayer::draw_through_layer()`.
//! - drawImage() of an image frame, of a canvas or of a frame of a video: an image rect with the strict constraint and
//!   without antialiasing, with the global alpha in 8 bits. A canvas drawn onto itself is copied first. With the
//!   operators that change the pixels outside the shape other than copy, the image is the pattern of its rect. A frame
//!   of a video goes into a canvas in another color space converted to it.
//! - putImageData(): the pixels go into the texture as Skia premultiplies them. getImageData() reads the asked rect
//!   straight from the texture where only the texture holds the current pixels.
//! - Every operator of the canvas: those that change the pixels outside the shape as a layer, see `Draw::Layered`, and
//!   those that read the destination as the renderer draws them.
//!
//! The textures of canvases take at most a budget, past which the canvases that played least recently go back to
//! memory, see `GpuComposition::keep_canvas_textures_within_budget()`.
//!
//! A canvas without alpha, or in a color space whose transfer function is that of sRGB, as display-p3, or linear, as
//! srgb-linear, plays natively too: its texture holds the bytes that Skia keeps in memory, and its readers follow
//! `CanvasPixels`. The colors of the
//! commands are in the color space of the canvas already. A canvas that scripts read often keeps a copy of its pixels
//! in memory, see `CanvasPlayer::mirrors`, and can draw simple draws there, see canvas_memory_draws.rs.
//!
//! With `LADYBIRD_CANVAS_2D_PLAYER=skia`, every canvas draws with Skia. With `LADYBIRD_CANVAS_2D_PLAYER=differential`,
//! Skia also draws each command that the native player draws, and the pixels of both are compared, see `Differential`.

use crate::raster_host::{
    Canvas2DPainting, ColorSpaceKind, FfiCanvasState, FfiGlyphRun, FfiImageFramePixels, GlyphMaskFormat,
    GlyphRunDrawing, ImageFramePixelFormat, PaintingResources,
};
use crate::surfaces::canvas_memory_draws::{
    MemoryBlend, MemoryDraw, MemorySource, color_of_clear, premultiplied_color,
};
use crate::surfaces::filter_graphs::{self, FilterSpace, OwnedGraph};
use crate::surfaces::glyph_masks::{GLYPH_RECORD_SIZE, MOST_GLYPHS_OF_A_RUN, PlacedMask, RunToPlace};
use crate::surfaces::gpu_composition::{
    CanvasPixels, CurrentPixels, GpuComposition, ListBudget, color_space_into, has_linear_curve, has_srgb_curve,
    rect_of_size,
};
use crate::surfaces::gpu_painter::LeafFallback;
use crate::surfaces::gradient_draws::{self, Fill};
use crate::surfaces::image_textures::ImageFallback;
use crate::surfaces::native_clips::{NativeClip, NativeElement, NativeShape, rounded_rect_shape};
use crate::surfaces::painting_surface::PaintingSurface;
use crate::surfaces::path_coverage::{PathFill, fill_rule_of, path_elements};
use crate::surfaces::shadow_draws::{self, ShadowDraw, ShadowDrawClip, ShadowDrawShape};
use crate::surfaces::shape_draws::{self, OverlapSampling, RING_DATA_TEXELS, ShapeContext, ShapeDraw, Shapes};
use compositor_renderer::{
    BlendMode, Clip, ClipElement, ClipMode, Color as GpuColor, CornerRadii, CornerRadius, Draw, Filter, FilterGraph,
    FilterInput, FilterNode, FilteredTexture, IntRect as GpuIntRect, MaskPlacement, Paint, Rect, RoundedRect,
    RoundedRectRing, SourceConstraint, Texture, Transform, premultiply_rgba_to_bgra, unpremultiply_bgra_to_rgba,
};
use libcompositing_rust::display_list::builder::read_command;
use libcompositing_rust::display_list::canvas_2d::for_each_canvas_2d_command;
use libcompositing_rust::display_list::canvas_2d_recorder::MAX_PENDING_COMMANDS;
use libcompositing_rust::display_list::canvas_2d_shape::{Shape, ShapeOfPath, payload_with_path_of_shape};
use libcompositing_rust::display_list::commands::*;
use libcompositing_rust::display_list::nested_records::span_bytes;
use libgfx_rust::filter::Filter as GfxFilter;
use libgfx_rust::path::{Path, PathVerb, StrokeStyle};
use libgfx_rust::{
    AffineTransform, CapStyle, Color, CompositingAndBlendingOperator, FloatMatrix4x4, FloatPoint, FloatRect, IntRect,
    IntSize, JoinStyle,
};
use std::cell::RefCell;
use std::ffi::c_void;
use std::fmt::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// See the module comment.
const SPLIT_RUN: usize = 32;
const READ_BACKS_PER_FRAME: u32 = 3;
const SKIA_PRESENTS: u32 = 60;
const MOST_REGIME_DOUBLINGS: u32 = 5;

thread_local! {
    /// The plays of all canvases so far, see `CanvasDrawList::last_play`.
    static PLAYS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many pixels around the bounds of a shape or an image its draw can touch, for antialiasing and filtering.
const BOUNDS_MARGIN: f32 = 2.0;

/// The font smoothing of the text of a 2D canvas, `FontSmoothing::Antialiased`: its font has no hinting, which leaves
/// the outlines of its glyphs as they are.
const CANVAS_FONT_SMOOTHING: u8 = 2;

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
    /// Fills and strokes of any shape with a gradient or a pattern.
    FillGradient,
    StrokeGradient,
    FillPattern,
    StrokePattern,
    /// Text that is filled with a color.
    Text,
    PutImageData,
    /// Fills, strokes and text that cast a shadow.
    WithShadow,
    /// Strokes of separate lines, through a layer.
    StrokeLines,
    DrawVideo,
    /// Draws into the copy of the pixels in memory, see `CanvasPlayer::draws_in_memory`.
    MemoryClearRect,
    MemoryClearCanvas,
    MemoryFillRect,
    MemoryDrawImage,
    MemoryDrawCanvas,
    MemoryFillPath,
    MemoryStrokePath,
}

impl NativeKind {
    const ALL: [Self; 29] = [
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
        Self::FillGradient,
        Self::StrokeGradient,
        Self::FillPattern,
        Self::StrokePattern,
        Self::Text,
        Self::PutImageData,
        Self::WithShadow,
        Self::StrokeLines,
        Self::DrawVideo,
        Self::MemoryClearRect,
        Self::MemoryClearCanvas,
        Self::MemoryFillRect,
        Self::MemoryDrawImage,
        Self::MemoryDrawCanvas,
        Self::MemoryFillPath,
        Self::MemoryStrokePath,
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
            Self::FillGradient => "fill_gradient",
            Self::StrokeGradient => "stroke_gradient",
            Self::FillPattern => "fill_pattern",
            Self::StrokePattern => "stroke_pattern",
            Self::Text => "text",
            Self::PutImageData => "put_image_data",
            Self::WithShadow => "with_shadow",
            Self::StrokeLines => "stroke_lines",
            Self::DrawVideo => "draw_video",
            Self::MemoryClearRect => "memory_clear_rect",
            Self::MemoryClearCanvas => "memory_clear_canvas",
            Self::MemoryFillRect => "memory_fill_rect",
            Self::MemoryDrawImage => "memory_draw_image",
            Self::MemoryDrawCanvas => "memory_draw_canvas",
            Self::MemoryFillPath => "memory_fill_path",
            Self::MemoryStrokePath => "memory_stroke_path",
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
    const ALL: [Self; 18] = [
        Self::Text,
        Self::Gradient,
        Self::Pattern,
        Self::Shadow,
        Self::Filter,
        Self::OperatorLayered,
        Self::OperatorReadsDestination,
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

/// Why a canvas draws with Skia alone, or how it draws natively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasChoice {
    Native,
    /// Natively, with a copy of the pixels in memory, as scripts read the canvas often, see `CanvasPlayer::mirrors`.
    NativeReadFrequently,
    /// Natively, without alpha, see `CanvasPixels::opaque`.
    NativeOpaque,
    /// Natively, in another color space whose transfer function is that of sRGB, as display-p3.
    NativeColorSpace,
    /// `LADYBIRD_CANVAS_2D_PLAYER=skia`.
    SkiaMode,
    /// The pixels are in a color space that the native player does not take: its transfer function is neither that of
    /// sRGB nor linear.
    ColorSpace,
    /// The surface cannot have a texture, as one larger than a texture can be.
    NoTexture,
}

impl CanvasChoice {
    const ALL: [Self; 7] = [
        Self::Native,
        Self::NativeReadFrequently,
        Self::NativeOpaque,
        Self::NativeColorSpace,
        Self::SkiaMode,
        Self::ColorSpace,
        Self::NoTexture,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::NativeReadFrequently => "native_read_frequently",
            Self::NativeOpaque => "native_opaque",
            Self::NativeColorSpace => "native_color_space",
            Self::SkiaMode => "skia_mode",
            Self::ColorSpace => "color_space",
            Self::NoTexture => "no_texture",
        }
    }

    pub fn is_native(self) -> bool {
        matches!(
            self,
            Self::Native | Self::NativeReadFrequently | Self::NativeOpaque | Self::NativeColorSpace
        )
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
    /// Canvases that went back to memory, as the textures of canvases took more than their budget.
    texture_evictions: u64,
    /// Draws with a filter or a shadow that went through a layer, see `CanvasPlayer::draw_through_layer()`.
    through_layers: u64,
    /// Rects that script read straight from the texture, and their bytes.
    rect_reads: u64,
    rect_read_bytes: u64,
    /// Canvases that went to draw with Skia for a while.
    skia_regimes: u64,
    /// Read backs that canvases that scripts read often started after their draws, and their bytes; of those, the
    /// ones whose pixels went into memory, and of those, the ones that waited for the GPU.
    read_backs_started: u64,
    read_back_started_bytes: u64,
    read_backs_finished: u64,
    read_back_waits: u64,
    /// Times that canvases that scripts read often started to draw in memory.
    memory_regimes: u64,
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
        self.texture_evictions += other.texture_evictions;
        self.rect_reads += other.rect_reads;
        self.through_layers += other.through_layers;
        self.rect_read_bytes += other.rect_read_bytes;
        self.skia_regimes += other.skia_regimes;
        self.read_backs_started += other.read_backs_started;
        self.read_back_started_bytes += other.read_back_started_bytes;
        self.read_backs_finished += other.read_backs_finished;
        self.read_back_waits += other.read_back_waits;
        self.memory_regimes += other.memory_regimes;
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
             \"read_back_bytes\":{},\"renders\":{},\"rect_reads\":{},\"rect_read_bytes\":{},\"texture_evictions\":{},\"skia_regimes\":{},\
             \"read_backs_started\":{},\"read_back_started_bytes\":{},\"read_backs_finished\":{},\"read_back_waits\":{},\
             \"through_layers\":{},\"memory_regimes\":{},\"playing_us\":{}",
            self.state_commands,
            self.skia_canvas_commands,
            self.stretches,
            self.overlays,
            self.read_backs,
            self.read_back_bytes,
            self.renders,
            self.rect_reads,
            self.rect_read_bytes,
            self.texture_evictions,
            self.skia_regimes,
            self.read_backs_started,
            self.read_back_started_bytes,
            self.read_backs_finished,
            self.read_back_waits,
            self.through_layers,
            self.memory_regimes,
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

    /// Counts a read back that a canvas that scripts read often started, see `GpuComposition::start_canvas_read_back()`.
    pub fn count_read_back_started(&mut self, bytes: u64) {
        self.read_backs_started += 1;
        self.read_back_started_bytes += bytes;
    }

    /// Counts a read back whose pixels went into memory, and whether it waited for the GPU.
    pub fn count_read_back_finished(&mut self, waited: bool) {
        self.read_backs_finished += 1;
        self.read_back_waits += u64::from(waited);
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
        /// Whether the texture is a layer of the player, which goes back to the spares of the composition after the
        /// render.
        is_layer: bool,
    },
    /// Sets every pixel of the canvas, whatever the clip.
    Clear(GpuColor),
    /// The shadow of a draw, see `CanvasPlayer::shadow_of_path()`.
    Shadow(ShadowDraw),
    /// The masks of the glyphs of a text, each blended with the color alone, from the atlases of the glyph cache.
    Masks {
        masks: Vec<PlacedMask>,
        color: GpuColor,
        blend_mode: BlendMode,
    },
    /// A layer that holds a draw, through a filter graph, see `CanvasPlayer::draw_through_layer()`. The layer goes back
    /// to the spares of the composition after the render, with `spares_layer`.
    Filtered {
        layer: Texture,
        /// The texels of the layer that hold the pixels of the canvas in `region`, which can reach past its edges.
        texels: IntRect,
        region: IntRect,
        graph: LayerGraph,
        blend_mode: BlendMode,
        spares_layer: bool,
    },
}

/// The graph of a `Leaf::Filtered`.
enum LayerGraph {
    /// The filter of the context.
    Filter(OwnedGraph),
    /// The shadow of the draw alone.
    Shadow(FilterNode<'static>),
    /// The layer as it is, which composites with an operator that changes the pixels outside the shape.
    Layer,
}

impl LayerGraph {
    fn graph(&self) -> FilterGraph<'_> {
        match self {
            Self::Filter(graph) => graph.graph(),
            Self::Shadow(node) => FilterGraph { nodes: vec![*node] },
            Self::Layer => FilterGraph { nodes: Vec::new() },
        }
    }
}

struct PendingDraw {
    leaf: Leaf,
    scissor: IntRect,
    clip: Option<Rc<NativeClip>>,
    /// Whether the draw composites as a layer that holds it alone, over all pixels of the clip, see `Draw::Layered`.
    layered: bool,
}

impl PendingDraw {
    fn is_layer(&self) -> bool {
        matches!(self.leaf, Leaf::Image { is_layer: true, .. })
    }
}

/// The native player of one canvas.
pub struct CanvasPlayer {
    surface: Rc<PaintingSurface>,
    client: u64,
    canvas_id: u64,
    size: IntSize,
    mode: PlayerMode,
    /// How the pixels of the canvas differ from those of other surfaces.
    pixels: CanvasPixels,
    /// Whether memory keeps a copy of the pixels, as scripts read the canvas often: after each batch, the pixels that
    /// the native draws changed are read back without a wait, reads come from memory, and putImageData() writes into
    /// memory, which the texture gets once before the canvas presents.
    mirrors: bool,
    /// Whether the simple draws of a canvas that scripts read often go into memory, see canvas_memory_draws.rs, where
    /// memory holds every current pixel and no native draw waits. The other draws go to the GPU.
    ///
    /// A canvas whose memory copy is current reads without a wait, but a read after GPU draws waits until the GPU is
    /// done. So a canvas starts to draw in memory once `READ_BACKS_PER_FRAME` reads followed draws since it last
    /// presented, and goes back to the GPU after a frame with fewer such reads.
    draws_in_memory: bool,
    /// Reads since the last present that followed draws, and whether the canvas drew since its last read.
    reads_after_draws: u32,
    drew_since_read: bool,
    state: DrawState,
    saved: Vec<DrawState>,
    /// The native draws that wait for their render, which the composition also renders before anything reads the
    /// pixels of the canvas.
    list: Rc<RefCell<CanvasDrawList>>,
    /// A copy of the texture, for a draw of the canvas onto itself.
    copy_of_itself: Option<Texture>,
    /// Image textures in another color space than that of the canvas, with their copies converted to it, which patterns
    /// draw, the most recently used last, see `pattern_copy_of()`.
    pattern_copies: RefCell<Vec<(Texture, Texture)>>,
    /// See the module comment.
    read_backs_since_present: u32,
    skia_presents_left: u32,
    /// The draws with Skia for a while that followed each other, each after one frame of native draws.
    regimes_in_a_row: u32,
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
        pixels: CanvasPixels,
        mirrors: bool,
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
            last_play: 0,
            layer_target: None,
        }));
        composition.add_canvas_draw_list(&list);
        Self {
            surface,
            client,
            canvas_id,
            size,
            mode,
            pixels,
            mirrors,
            draws_in_memory: false,
            reads_after_draws: 0,
            drew_since_read: false,
            state: DrawState::new(size),
            saved: Vec::new(),
            list,
            copy_of_itself: None,
            pattern_copies: RefCell::new(Vec::new()),
            read_backs_since_present: 0,
            skia_presents_left: 0,
            regimes_in_a_row: 0,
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
        self.list.borrow_mut().last_play = PLAYS.with(|plays| {
            plays.set(plays.get() + 1);
            plays.get()
        });
        self.counters.texture_evictions += composition.keep_canvas_textures_within_budget(&self.surface);
        composition.ensure_canvas_texture(&self.surface, self.pixels);
        if self.mirrors {
            self.drew_since_read |= commands
                .iter()
                .any(|&(command_type, _)| !is_state_command(command_type));
        }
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
                        self.end_stretch(composition, &draws);
                        self.counters.fallbacks[reason as usize] += 1;
                    }
                }
            }
            if let Some(&(_, last)) = stretches.get(stretch_index)
                && index == last
            {
                if let Some(draws) = open_stretch.take() {
                    self.end_stretch(composition, &draws);
                }
                stretch_index += 1;
            }
        }
        // The draws that wait render when something needs the pixels: a present, a read, another canvas that draws this
        // one, the next paint of a page, or a full list. So the batches of a frame share their render.
        if self.mode == PlayerMode::Differential || self.mirrors {
            self.render_pending(composition);
        }
        // A batch of the most commands that WebContent sends at once is followed by more draws, which would make the
        // read back stale before anything reads it.
        if self.mirrors && commands.len() < MAX_PENDING_COMMANDS {
            composition.start_canvas_read_back(&self.surface);
        }
        self.counters.renders += std::mem::take(&mut self.list.borrow_mut().renders);
        let work = composition.gpu_work_time().saturating_sub(work_before);
        self.counters.playing += start.elapsed().saturating_sub(work);
        composition.count_canvas(&std::mem::take(&mut self.counters));
        composition.submit_piled_up_work();
    }

    /// Ends the frame of the canvas at a present: decides whether its next frames draw with Skia alone. A read of a
    /// canvas that scripts read often counts where it waited for the GPU.
    pub fn presented(&mut self) {
        self.read_backs_since_present += GpuComposition::take_canvas_read_back_waits(&self.surface);
        if self.mirrors {
            if self.draws_in_memory && self.reads_after_draws < READ_BACKS_PER_FRAME {
                self.draws_in_memory = false;
            }
            self.reads_after_draws = 0;
            self.read_backs_since_present = 0;
            return;
        }
        if self.read_backs_since_present >= READ_BACKS_PER_FRAME {
            if self.skia_presents_left == 0 {
                self.counters.skia_regimes += 1;
                // A canvas that goes back to Skia at once after it tried again stays with Skia twice as long.
                self.regimes_in_a_row = (self.regimes_in_a_row + 1).min(MOST_REGIME_DOUBLINGS);
            }
            self.skia_presents_left = SKIA_PRESENTS << self.regimes_in_a_row.saturating_sub(1);
        } else {
            if self.skia_presents_left == 0 {
                self.regimes_in_a_row = 0;
            }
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

    /// Brings the texture back after a stretch of draws that Skia did: an overlay of what Skia drew waits with the
    /// native draws that follow.
    fn end_stretch(
        &mut self,
        composition: &Rc<GpuComposition>,
        draws: &crate::surfaces::gpu_composition::CanvasSkiaDraws,
    ) {
        let Some((overlay, rect)) = composition.end_canvas_skia_draws(&self.surface, draws) else {
            return;
        };
        let pixels = Rect::new(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32);
        let draw = PendingDraw {
            leaf: Leaf::Image {
                texture: overlay,
                source: pixels,
                destination: pixels,
                transform: Transform::IDENTITY,
                filter: Filter::Nearest,
                opacity: 1.0,
                blend_mode: BlendMode::SourceOver,
                is_layer: true,
            },
            scissor: rect,
            clip: None,
            layered: false,
        };
        self.push(composition, draw, rect);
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
                planned.plan = match plan_draw(command_type, state) {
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
        if let Some(kind) = self.draw_in_memory(composition, painting, command) {
            self.counters.native[kind as usize] += 1;
            return Ok(());
        }
        let differential = self.mode == PlayerMode::Differential;
        if differential {
            // Memory holds every current pixel before the native draws of the command.
            self.render_pending(composition);
            crate::surfaces::gpu_composition::before_memory_is_read(&self.surface);
        }
        let pushes_before = self.list.borrow().pushes;
        let kind = match compositing_of(command.command_type, command.payload) {
            Some(compositing) if compositing.has_filter => {
                match self.text_in_filtered_color(composition, painting, command, &compositing)? {
                    Some(kind) => kind,
                    None => self.draw_through_layer(composition, painting, command, &compositing)?,
                }
            }
            Some(compositing)
                if compositing.has_shadow && shadow_fallback(command.command_type, command.payload).is_some() =>
            {
                self.draw_through_layer(composition, painting, command, &compositing)?
            }
            // Where the direct draws do not take an operator that changes the pixels outside the shape, as for text or
            // a shape of several draws, the draw goes through a layer, as the Skia player draws it.
            Some(compositing) if changes_pixels_outside_shape(compositing.compositing_and_blending_operator) => {
                match self.native_leaves(composition, painting, command) {
                    Err(Reason::OperatorLayered) => {
                        self.draw_through_layer(composition, painting, command, &compositing)?
                    }
                    other => other?,
                }
            }
            // A shadow that the direct draws do not make, as that of glyphs in color, goes through a layer.
            Some(compositing) if compositing.has_shadow => match self.native_leaves(composition, painting, command) {
                Err(Reason::Shadow) => self.draw_through_layer(composition, painting, command, &compositing)?,
                other => other?,
            },
            _ => self.native_leaves(composition, painting, command)?,
        };
        self.counters.native[kind as usize] += 1;
        if differential && self.list.borrow().pushes > pushes_before {
            self.compare_with_skia(composition, painting, command, kind);
        }
        Ok(())
    }

    /// Draws text of one run in a color under a filter that only changes colors, and leaves transparent pixels so, in the
    /// color that the filter makes of its color, without a layer. Skia was measured to draw such text so, with the glyph
    /// masks that it picks for the filtered color, which differ at the edges of the glyphs from those of the color
    /// itself. None for any other draw.
    fn text_in_filtered_color(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
        compositing: &Canvas2DCompositing,
    ) -> Result<Option<NativeKind>, Reason> {
        if command.command_type != DisplayListCommandType::Canvas2DDrawGlyphRuns
            || compositing.has_shadow
            || changes_pixels_outside_shape(compositing.compositing_and_blending_operator)
        {
            return Ok(None);
        }
        let mut draw = read_command::<Canvas2DDrawGlyphRuns>(command.payload);
        // The Skia player draws the runs of a text of several fonts into a layer, which the filter then composites.
        let runs = span_bytes(command.payload, draw.runs)
            .as_chunks::<{ size_of::<Canvas2DGlyphRun>() }>()
            .0
            .iter()
            .filter(|run| read_command::<Canvas2DGlyphRun>(&run[..]).glyph_count > 0)
            .count();
        if draw.paint.kind != Canvas2DPaintKind::Color || runs > 1 {
            return Ok(None);
        }
        let graph = self.filter_graph(composition, painting, command.payload, compositing)?;
        let color = color_with_alpha(draw.paint.color, compositing.global_alpha);
        let Some(filtered) = filtered_color(&graph.graph(), color) else {
            return Ok(None);
        };
        draw.paint.color = filtered;
        draw.compositing.global_alpha = 1.0;
        draw.compositing.has_filter = false;
        let mut payload = command.payload.to_vec();
        // SAFETY: The copy holds at least one command, as `read_command()` checked, and the command is `Copy`.
        unsafe { std::ptr::write_unaligned(payload.as_mut_ptr().cast::<Canvas2DDrawGlyphRuns>(), draw) };
        let inner = Planned {
            payload: &payload,
            ..*command
        };
        self.native_leaves(composition, painting, &inner).map(Some)
    }

    /// Draws a draw with a filter, with a shadow that `shadow_of_path()` and `shadow_of_glyphs()` do not make, or with
    /// an operator that changes the pixels outside the shape that the direct draws do not take, as the Skia player
    /// draws it: the draw alone, with its global alpha, goes into a layer, which composites with the operator of the
    /// draw. For the operators that change the pixels outside the shape, that changes every pixel of the clip, as
    /// Skia's layer does.
    ///
    /// A draw with a filter or a shadow goes into a layer of its own, see `draw_into_layer()`, which holds the pixels
    /// that the composites read, as Skia's layer of a filter holds them: past the clip and past the edges of the canvas
    /// too. The clip limits the composites alone.
    /// - A filter composites the layer through the graph of the filter, in pixels of the canvas where the filter takes
    ///   them so, else under the matrix, which must scale by positive factors and translate.
    /// - A shadow composites the shadow of the layer alone, see `FilterNode::DropShadowOnly`, and then the draw goes
    ///   into the canvas as without a shadow.
    /// - A filter and a shadow together: the layer goes through the filter into a second layer, whose shadow and then
    ///   itself composite, as Skia draws the shadow of the filtered draw.
    fn draw_through_layer(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
        compositing: &Canvas2DCompositing,
    ) -> Result<NativeKind, Reason> {
        let blend_mode = native_blend_mode(compositing.compositing_and_blending_operator);
        let filter = if compositing.has_filter {
            Some(self.filter_graph(composition, painting, command.payload, compositing)?)
        } else {
            None
        };
        // A shadow without a filter draws the draw moved by the fraction of the offset into its layer, so that the shadow
        // moves by whole pixels from there, as the renderer moves it.
        let (shadow, fraction) = if compositing.has_shadow {
            let (node, fraction) = shadow_node(compositing, filter.is_none())?;
            (Some(node), fraction)
        } else {
            (None, [0.0, 0.0])
        };
        let moves_by_fraction = fraction != [0.0, 0.0];
        if filter.is_none() && shadow.is_none() {
            return self.draw_through_clip_layer(composition, painting, command, blend_mode);
        }
        let reason = if filter.is_some() {
            Reason::Filter
        } else {
            Reason::Shadow
        };
        // The pixels where the composites land: those of the clip.
        let output = self.state.scissor.intersected(rect_of_size(self.size));
        if output.is_empty() {
            return Ok(if shadow.is_some() {
                NativeKind::WithShadow
            } else {
                draw_kind_of(command.command_type)
            });
        }
        let edges = |rect: IntRect| {
            [
                i64::from(rect.x),
                i64::from(rect.y),
                i64::from(rect.x) + i64::from(rect.width),
                i64::from(rect.y) + i64::from(rect.height),
            ]
        };
        // The pixels of the filtered draw that the composites read: where it lands, and where its shadow comes from.
        let shadow_source = shadow.map(|node| match node {
            FilterNode::DropShadowOnly { dx, dy, sigma_x, .. } => {
                let reach = shadow_reach(sigma_x);
                let [left, top, right, bottom] = edges(output);
                let (dx, dy) = (f64::from(dx), f64::from(dy));
                [
                    (left as f64 - dx).floor() as i64 - reach,
                    (top as f64 - dy).floor() as i64 - reach,
                    (right as f64 - dx).ceil() as i64 + reach,
                    (bottom as f64 - dy).ceil() as i64 + reach,
                ]
            }
            _ => unreachable!("a shadow is a drop shadow alone"),
        });
        let filtered_region = match (filter.is_some(), shadow_source) {
            (true, Some(source)) => union_of_edges(edges(output), source),
            (true, None) => edges(output),
            (false, Some(source)) => source,
            (false, None) => unreachable!("a draw through a layer of its own has a filter or a shadow"),
        };
        // The pixels of the draw that the filter reads for those, within the bounds of the draw.
        let draw_region = match &filter {
            Some(graph) => graph.skia_source_rect(filtered_region),
            None => Some(filtered_region),
        };
        let content = self.unclipped_bounds(command, painting);
        let content = if moves_by_fraction {
            IntRect::new(
                content.x,
                content.y,
                content.width.saturating_add(1),
                content.height.saturating_add(1),
            )
        } else {
            content
        };
        let region = draw_region
            .and_then(|draw_region| intersection_of_edges(draw_region, edges(content)))
            .map_or(IntRect::default(), rect_of_edges);
        let filtered_region = rect_of_edges(filtered_region);
        let max_side = composition.max_texture_side() as i32;
        if region.width > max_side
            || region.height > max_side
            || filtered_region.width > max_side
            || filtered_region.height > max_side
        {
            return Err(reason);
        }
        let (layer, region, kind) = self.draw_into_layer(composition, painting, command, region, output, fraction)?;
        let whole_layer = IntRect::new(0, 0, region.width, region.height);
        let (scissor, clip) = (self.state.scissor, self.state.clip.clone());
        let composite =
            |layer: Texture, texels: IntRect, region: IntRect, graph: LayerGraph, spares_layer: bool| PendingDraw {
                leaf: Leaf::Filtered {
                    layer,
                    texels,
                    region,
                    graph,
                    blend_mode,
                    spares_layer,
                },
                scissor,
                clip: clip.clone(),
                layered: false,
            };
        self.counters.through_layers += 1;
        match (filter, shadow) {
            (Some(graph), None) => {
                let draw = composite(layer, whole_layer, region, LayerGraph::Filter(graph), true);
                self.push(composition, draw, output);
                Ok(kind)
            }
            (None, Some(node)) => {
                let draw = composite(layer, whole_layer, region, LayerGraph::Shadow(node), true);
                self.push(composition, draw, output);
                self.native_leaves_without_shadow(composition, painting, command, false)?;
                Ok(NativeKind::WithShadow)
            }
            (Some(graph), Some(node)) => {
                // The filtered draw, in pixels of the canvas past its edges too, see `Renderer::render_part()`.
                let filtered = composition.take_layer_texture(IntSize {
                    width: filtered_region.width,
                    height: filtered_region.height,
                });
                let part = compositor_renderer::TargetPart {
                    x: filtered_region.x,
                    y: filtered_region.y,
                    width: self.size.width as u32,
                    height: self.size.height as u32,
                };
                let renderer_graph = graph.graph();
                let filtered_layer = FilteredTexture {
                    texture: &layer,
                    source: GpuIntRect::new(0, 0, region.width, region.height),
                    x: region.x,
                    y: region.y,
                    graph: &renderer_graph,
                    opacity: 1.0,
                    blend_mode: BlendMode::SourceOver,
                };
                composition.render_part(
                    &filtered,
                    part,
                    &[
                        Draw::SetScissor(Some(GpuIntRect::new(
                            filtered_region.x,
                            filtered_region.y,
                            filtered_region.width,
                            filtered_region.height,
                        ))),
                        Draw::Clear(GpuColor::default()),
                        Draw::DrawFiltered(&filtered_layer),
                    ],
                );
                drop(renderer_graph);
                composition.spare_texture(layer);
                let texels = IntRect::new(0, 0, filtered_region.width, filtered_region.height);
                let draw = composite(
                    filtered.clone(),
                    texels,
                    filtered_region,
                    LayerGraph::Shadow(node),
                    false,
                );
                self.push(composition, draw, output);
                let draw = composite(filtered, texels, filtered_region, LayerGraph::Layer, true);
                self.push(composition, draw, output);
                Ok(NativeKind::WithShadow)
            }
            (None, None) => unreachable!("a draw through a layer of its own has a filter or a shadow"),
        }
    }

    /// Draws the draw alone, without its shadow, its filter and its operator, into a new layer that holds the pixels
    /// `region` of the canvas, which can lie past its edges: under the matrix moved by the corner of the region and by
    /// `shift`, within the whole layer, without the clip. Answers the layer, the region that it holds, and the kind of
    /// the draw. An empty region gives a layer of one transparent pixel at the corner of `output`.
    fn draw_into_layer(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
        region: IntRect,
        output: IntRect,
        shift: [f32; 2],
    ) -> Result<(Texture, IntRect, NativeKind), Reason> {
        let alone = payload_with_compositing(command.command_type, command.payload, |alone| {
            alone.has_filter = false;
            alone.has_shadow = false;
            alone.compositing_and_blending_operator = CompositingAndBlendingOperator::SourceOver;
        })
        .ok_or(Reason::Geometry)?;
        self.render_pending(composition);
        let empty = region.is_empty();
        let region = if empty {
            IntRect::new(output.x, output.y, 1, 1)
        } else {
            region
        };
        let size = IntSize {
            width: region.width,
            height: region.height,
        };
        let layer = composition.take_layer_texture(size);
        composition.render(&layer, &[Draw::SetScissor(None), Draw::Clear(GpuColor::default())]);
        if empty {
            return Ok((layer, region, draw_kind_of(command.command_type)));
        }
        let layer_state = DrawState {
            matrix: multiply(
                AffineTransform::new(
                    1.0,
                    0.0,
                    0.0,
                    1.0,
                    shift[0] - region.x as f32,
                    shift[1] - region.y as f32,
                ),
                self.state.matrix,
            ),
            scissor: rect_of_size(size),
            clip: None,
            has_shapes: false,
            clip_fallback: None,
        };
        let saved_state = std::mem::replace(&mut self.state, layer_state);
        let saved_size = std::mem::replace(&mut self.size, size);
        self.list.borrow_mut().layer_target = Some(layer.clone());
        let bounds = bounds_of_draw(
            command.command_type,
            &alone,
            &self.state,
            self.size,
            self.canvas_id,
            painting,
        )
        .0;
        let inner = Planned {
            payload: &alone,
            bounds,
            ..*command
        };
        let drawn = self.native_leaves(composition, painting, &inner);
        match drawn {
            Ok(_) => self.render_pending(composition),
            Err(_) => self.drop_pending(composition),
        }
        self.list.borrow_mut().layer_target = None;
        self.state = saved_state;
        self.size = saved_size;
        match drawn {
            Ok(kind) => Ok((layer, region, kind)),
            Err(reason) => {
                composition.spare_texture(layer);
                Err(reason)
            }
        }
    }

    /// Drops the draws that wait, as for a draw into a layer that failed: nothing of the draw goes anywhere.
    fn drop_pending(&mut self, composition: &Rc<GpuComposition>) {
        let dropped = std::mem::take(&mut self.list.borrow_mut().draws);
        for draw in dropped {
            if let Leaf::Image {
                texture,
                is_layer: true,
                ..
            } = draw.leaf
            {
                composition.spare_texture(texture);
            }
        }
        let mut list = self.list.borrow_mut();
        list.bounds = IntRect::default();
        list.budget = ListBudget::default();
        list.budget_clip = None;
    }

    /// Draws a draw with an operator that changes the pixels outside the shape, which the direct draws do not take,
    /// through a layer of the size of the canvas that holds it in the pixels that it can touch within the clip, which
    /// then composites as it is, see `draw_through_layer()`.
    fn draw_through_clip_layer(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
        blend_mode: BlendMode,
    ) -> Result<NativeKind, Reason> {
        let region = command
            .bounds
            .intersected(self.state.scissor)
            .intersected(rect_of_size(self.size));
        // The draw alone, which the layer holds.
        let alone = payload_with_compositing(command.command_type, command.payload, |alone| {
            alone.has_filter = false;
            alone.has_shadow = false;
            alone.compositing_and_blending_operator = CompositingAndBlendingOperator::SourceOver;
        })
        .ok_or(Reason::Geometry)?;
        // The bounds of the draw without its operator.
        let inner_bounds = bounds_of_draw(
            command.command_type,
            &alone,
            &self.state,
            self.size,
            self.canvas_id,
            painting,
        )
        .0;
        let inner = Planned {
            payload: &alone,
            bounds: inner_bounds,
            ..*command
        };
        if region.is_empty() {
            return self.native_leaves_without_shadow(composition, painting, command, true);
        }
        self.render_pending(composition);
        let layer = composition.take_layer_texture(self.size);
        composition.render(
            &layer,
            &[
                Draw::SetScissor(Some(GpuIntRect::new(region.x, region.y, region.width, region.height))),
                Draw::Clear(GpuColor::default()),
            ],
        );
        self.list.borrow_mut().layer_target = Some(layer.clone());
        let drawn = self.native_leaves(composition, painting, &inner);
        match drawn {
            Ok(_) => self.render_pending(composition),
            Err(_) => self.drop_pending(composition),
        }
        self.list.borrow_mut().layer_target = None;
        let kind = match drawn {
            Ok(kind) => kind,
            Err(reason) => {
                composition.spare_texture(layer);
                return Err(reason);
            }
        };
        let draw = PendingDraw {
            leaf: Leaf::Filtered {
                layer,
                texels: region,
                region,
                graph: LayerGraph::Layer,
                blend_mode,
                spares_layer: true,
            },
            scissor: self.state.scissor,
            clip: self.state.clip.clone(),
            layered: false,
        };
        self.push(composition, draw, region);
        self.counters.through_layers += 1;
        Ok(kind)
    }

    /// The pixels that a draw can change, whatever the clip and the size of the canvas, see `bounds_of_draw()`.
    fn unclipped_bounds(&self, command: &Planned<'_>, painting: &Canvas2DPainting<'_>) -> IntRect {
        // The bounds of the draw moved by a margin into a large canvas without clip, and moved back.
        const MARGIN: i32 = 1 << 20;
        let alone = payload_with_compositing(command.command_type, command.payload, |alone| {
            alone.has_filter = false;
            alone.has_shadow = false;
            alone.compositing_and_blending_operator = CompositingAndBlendingOperator::SourceOver;
        });
        let payload = alone.as_deref().unwrap_or(command.payload);
        let size = IntSize {
            width: self.size.width.saturating_add(2 * MARGIN),
            height: self.size.height.saturating_add(2 * MARGIN),
        };
        let moved = DrawState {
            matrix: multiply(
                AffineTransform::new(1.0, 0.0, 0.0, 1.0, MARGIN as f32, MARGIN as f32),
                self.state.matrix,
            ),
            scissor: rect_of_size(size),
            clip: None,
            has_shapes: false,
            clip_fallback: None,
        };
        let (bounds, _, reads_all) =
            bounds_of_draw(command.command_type, payload, &moved, size, self.canvas_id, painting);
        if reads_all || bounds.x <= 0 || bounds.y <= 0 || bounds.right() >= size.width || bounds.bottom() >= size.height
        {
            // The draw reaches too far to say.
            return IntRect::new(i32::MIN / 4, i32::MIN / 4, i32::MAX / 2, i32::MAX / 2);
        }
        IntRect::new(bounds.x - MARGIN, bounds.y - MARGIN, bounds.width, bounds.height)
    }

    /// Draws a draw without its shadow, as `native_leaves()` does. With `skips_draw`, draws nothing: a draw through a
    /// layer, see `draw_through_layer()`, whose clip leaves no pixel.
    fn native_leaves_without_shadow(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
        skips_draw: bool,
    ) -> Result<NativeKind, Reason> {
        if skips_draw {
            return Ok(NativeKind::WithShadow);
        }
        let without_shadow = payload_with_compositing(command.command_type, command.payload, |without| {
            without.has_shadow = false;
        })
        .ok_or(Reason::Geometry)?;
        let inner = Planned {
            payload: &without_shadow,
            ..*command
        };
        self.native_leaves(composition, painting, &inner)
    }

    /// The graph of the filter of a draw, see `draw_through_layer()`.
    fn filter_graph(
        &self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        payload: &[u8],
        compositing: &Canvas2DCompositing,
    ) -> Result<OwnedGraph, Reason> {
        let filter = GfxFilter::deserialize(span_bytes(payload, compositing.filter)).ok_or(Reason::Filter)?;
        let space = if compositing.filter_in_bitmap_space {
            FilterSpace::PIXELS
        } else {
            let matrix = self.state.matrix;
            if !is_scale_translate(matrix) || !(matrix.a() > 0.0 && matrix.d() > 0.0) {
                return Err(Reason::Filter);
            }
            FilterSpace {
                scale_x: matrix.a(),
                scale_y: matrix.d(),
                axes: [1.0, 0.0, 0.0, 1.0],
                translate_x: matrix.e(),
                translate_y: matrix.f(),
            }
        };
        let image = |frame_id: u64| self.image_texture(composition, painting, frame_id).ok();
        let graph = filter_graphs::graph_of(&filter, space, None, &image).ok_or(Reason::Filter)?;
        let sigma = graph.largest_sigma();
        if sigma.is_nan() || sigma > filter_graphs::LARGEST_MEASURED_SIGMA {
            return Err(Reason::Filter);
        }
        Ok(graph)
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
                        layered: false,
                    },
                    whole,
                );
                Ok(NativeKind::ClearCanvas)
            }
            DisplayListCommandType::Canvas2DDrawGlyphRuns => self.glyph_runs(composition, painting, command),
            DisplayListCommandType::Canvas2DPutImageFrame => self.put_image_data(composition, painting, command),
            DisplayListCommandType::Canvas2DFillPath => self.fill_path(composition, painting, command),
            DisplayListCommandType::Canvas2DStrokePath => self.stroke_path(composition, painting, command),
            DisplayListCommandType::Canvas2DDrawImageFrame => {
                let draw = read_command::<Canvas2DDrawImageFrame>(payload);
                let blend_mode = native_blend_mode(draw.compositing.compositing_and_blending_operator);
                let texture = match self.image_texture(composition, painting, draw.frame_id.0) {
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
                )?;
                Ok(NativeKind::DrawImage)
            }
            DisplayListCommandType::Canvas2DDrawVideoFrame => {
                let draw = read_command::<Canvas2DDrawVideoFrame>(payload);
                let blend_mode = native_blend_mode(draw.compositing.compositing_and_blending_operator);
                let (texture, color_space) =
                    match composition.canvas_video_texture(self.client, draw.video_sink_handle, draw.generation) {
                        Ok(Some(texture)) => texture,
                        // The Skia player draws nothing without the frame.
                        Ok(None) => return Ok(NativeKind::DrawVideo),
                        Err(_) => return Err(Reason::Video),
                    };
                // A canvas in another color space draws the frame converted to it, through another handle to the
                // texels of the frame.
                let texture = match self.pixels.to_xyz_d50 {
                    None => texture,
                    Some(target) if self.pixels.linear => {
                        texture.in_linear_light(&target).map_err(|_| Reason::Video)?
                    }
                    Some(target) => {
                        let (source, transfer) = match color_space {
                            compositor_renderer::ColorSpace::Srgb => (None, None),
                            compositor_renderer::ColorSpace::Rgb { to_xyz_d50, transfer } => {
                                (Some(to_xyz_d50), Some(transfer))
                            }
                        };
                        let into_canvas = color_space_into(source, transfer, Some(target)).unwrap_or_default();
                        texture.with_color_space(&into_canvas).map_err(|_| Reason::Video)?
                    }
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
                )?;
                // The texture of the sink takes the next frame that a canvas draws, so the draw renders now.
                self.render_pending(composition);
                Ok(NativeKind::DrawVideo)
            }
            DisplayListCommandType::Canvas2DDrawCanvas => {
                let draw = read_command::<Canvas2DDrawCanvas>(payload);
                let blend_mode = native_blend_mode(draw.compositing.compositing_and_blending_operator);
                let mut source_is_opaque = self.pixels.opaque;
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
                    let (texture, pixels) = composition
                        .current_canvas_texture_of(&source)
                        .map_err(|_| Reason::SourceCanvas)?;
                    source_is_opaque = pixels.opaque;
                    (self.texture_in_own_pixels(texture, pixels)?, NativeKind::DrawCanvas)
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
                )?;
                // Skia draws a canvas without alpha with source-over and no global alpha as a copy of its bytes, whatever
                // alpha they hold, see `CanvasPixels::opaque`.
                if source_is_opaque
                    && blend_mode == BlendMode::SourceOver
                    && draw.compositing.global_alpha >= 1.0
                    && let Some(PendingDraw {
                        leaf: Leaf::Image { blend_mode, .. },
                        ..
                    }) = self.list.borrow_mut().draws.last_mut()
                {
                    *blend_mode = BlendMode::Source;
                }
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

    /// putImageData(): the pixels of the frame go into the texture at the position, premultiplied as Skia writes them,
    /// see pixels.rs, without the matrix, the clip and the compositing. Pixels in another layout or color space are left
    /// to Skia.
    fn put_image_data(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
    ) -> Result<NativeKind, Reason> {
        let put = read_command::<Canvas2DPutImageFrame>(command.payload);
        struct Receiver {
            to_xyz_d50: Option<[[f32; 3]; 3]>,
            linear: bool,
            opaque: bool,
            pixels: Vec<u8>,
            size: IntSize,
            usable: bool,
        }
        unsafe extern "C" fn receive(receiver: *mut c_void, pixels: *const FfiImageFramePixels) {
            // SAFETY: The receiver is the one below, and the host lends the pixels for the call.
            let (receiver, pixels) = unsafe { (&mut *receiver.cast::<Receiver>(), &*pixels) };
            // The pixels go in as they are where they are in the color space of the canvas.
            let same_color_space = match receiver.to_xyz_d50 {
                None => pixels.color_space.kind == ColorSpaceKind::Srgb,
                Some(to_xyz_d50) => {
                    pixels.color_space.kind == ColorSpaceKind::Parametric
                        && if receiver.linear {
                            has_linear_curve(&pixels.color_space.transfer)
                        } else {
                            has_srgb_curve(&pixels.color_space.transfer)
                        }
                        && pixels
                            .color_space
                            .to_xyz_d50
                            .iter()
                            .flatten()
                            .zip(to_xyz_d50.iter().flatten())
                            .all(|(a, b)| (a - b).abs() < 1e-4)
                }
            };
            if pixels.format != ImageFramePixelFormat::Rgba8888Unpremultiplied
                || !same_color_space
                || pixels.size.width <= 0
                || pixels.size.height <= 0
            {
                return;
            }
            let row_size = pixels.size.width as usize * 4;
            if pixels.stride < row_size {
                return;
            }
            receiver.pixels.resize(row_size * pixels.size.height as usize, 0);
            for (y, row) in receiver.pixels.chunks_exact_mut(row_size).enumerate() {
                // SAFETY: The frame holds `stride` bytes for each of its rows.
                let source = unsafe { ak::slice_from_raw_parts(pixels.data.add(y * pixels.stride), row_size) };
                if receiver.opaque {
                    // Skia writes the pixels into a canvas without alpha as they are, see `CanvasPixels::opaque`.
                    for (into, from) in row.as_chunks_mut::<4>().0.iter_mut().zip(source.as_chunks::<4>().0) {
                        *into = [from[2], from[1], from[0], from[3]];
                    }
                } else {
                    premultiply_rgba_to_bgra(source, row);
                }
            }
            receiver.size = pixels.size;
            receiver.usable = true;
        }
        let mut receiver = Receiver {
            to_xyz_d50: self.pixels.to_xyz_d50,
            linear: self.pixels.linear,
            opaque: self.pixels.opaque,
            pixels: Vec::new(),
            size: IntSize::default(),
            usable: false,
        };
        // SAFETY: `receive` takes the receiver during the call.
        let identity =
            unsafe { painting.lend_image_frame_pixels(put.frame_id.0, 0, (&raw mut receiver).cast(), receive) };
        // The Skia player writes nothing without the frame.
        if identity == 0 {
            return Ok(NativeKind::PutImageData);
        }
        if !receiver.usable {
            return Err(Reason::PutImageData);
        }
        let size = receiver.size;
        let rect =
            IntRect::new(put.position.x, put.position.y, size.width, size.height).intersected(rect_of_size(self.size));
        if rect.is_empty() {
            return Ok(NativeKind::PutImageData);
        }
        // The draws before it land first.
        self.render_pending(composition);
        let row_size = size.width as usize * 4;
        let first = (rect.y - put.position.y) as usize * row_size + (rect.x - put.position.x) as usize * 4;
        if self.mirrors {
            // Memory takes the pixels, which replace those of the rect, and the texture gets them before a GPU draw
            // reads it.
            let draws = composition.begin_canvas_skia_draws(&self.surface, rect, rect, false, false);
            if let Some((memory, stride, _)) = composition.memory_pixels_of_any_kind(&self.surface, true) {
                for (row, source) in receiver.pixels[first..]
                    .chunks(row_size)
                    .take(rect.height as usize)
                    .enumerate()
                {
                    let start = (rect.y as usize + row) * stride + rect.x as usize * 4;
                    memory[start..start + rect.width as usize * 4].copy_from_slice(&source[..rect.width as usize * 4]);
                }
            }
            if composition.end_canvas_skia_draws(&self.surface, &draws).is_some() {
                unreachable!("a stretch that is not an overlay has no overlay");
            }
            return Ok(NativeKind::PutImageData);
        }
        let texture = composition
            .canvas_texture(&self.surface)
            .map_err(|_| Reason::PutImageData)?;
        composition.upload_pixels(&texture, rect, &receiver.pixels[first..], row_size);
        GpuComposition::canvas_texture_written(&self.surface, rect);
        Ok(NativeKind::PutImageData)
    }

    /// Reads a rect of the canvas straight from its texture, where only the texture holds the current pixels: as
    /// premultiplied BGRA, or as RGBA without premultiplication, as getImageData() takes them, see pixels.rs. Memory
    /// stays as it is. None where the host reads the pixels, from memory, which holds the current pixels.
    ///
    /// The pixels of a canvas without alpha are read as Skia reads them: as they are, see `CanvasPixels::opaque`. A
    /// canvas whose memory keeps a copy of its pixels is read from memory.
    pub fn read_back(
        &mut self,
        composition: &Rc<GpuComposition>,
        rect: IntRect,
        unpremultiplied: bool,
        pixels: &mut [u8],
    ) -> Option<IntSize> {
        // A canvas that scripts read often starts to draw in memory once reads followed draws often enough since it last
        // presented, see `draws_in_memory`.
        if self.mirrors && std::mem::take(&mut self.drew_since_read) {
            self.reads_after_draws += 1;
            if !self.draws_in_memory && self.reads_after_draws >= READ_BACKS_PER_FRAME {
                self.draws_in_memory = true;
                self.counters.memory_regimes += 1;
                composition.count_canvas(&std::mem::take(&mut self.counters));
            }
        }
        if self.mode != PlayerMode::Native || self.mirrors || !GpuComposition::only_texture_is_current(&self.surface) {
            return None;
        }
        let rect = rect.intersected(rect_of_size(self.size));
        let row_size = rect.width as usize * 4;
        if rect.is_empty() || pixels.len() < row_size * rect.height as usize {
            return None;
        }
        self.render_pending(composition);
        let texture = composition.canvas_texture(&self.surface).ok()?;
        let pixels = &mut pixels[..row_size * rect.height as usize];
        if self.pixels.opaque {
            composition.read_back_pixels(&texture, rect, pixels, row_size);
            if unpremultiplied {
                for pixel in pixels.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
        } else if unpremultiplied {
            let mut premultiplied = vec![0u8; pixels.len()];
            composition.read_back_pixels(&texture, rect, &mut premultiplied, row_size);
            unpremultiply_bgra_to_rgba(&premultiplied, pixels);
        } else {
            composition.read_back_pixels(&texture, rect, pixels, row_size);
        }
        self.counters.rect_reads += 1;
        self.counters.rect_read_bytes += pixels.len() as u64;
        self.counters.renders += std::mem::take(&mut self.list.borrow_mut().renders);
        composition.count_canvas(&std::mem::take(&mut self.counters));
        Some(IntSize {
            width: rect.width,
            height: rect.height,
        })
    }

    /// Draws a draw of a canvas that draws in memory into memory, see `draws_in_memory`, where it is one that memory
    /// takes, memory holds every current pixel and no native draw waits. The texture gets the pixels that changed when
    /// a GPU draw or the present needs them. None where the draw goes to the GPU.
    fn draw_in_memory(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
    ) -> Option<NativeKind> {
        if !self.draws_in_memory
            || !self.list.borrow().draws.is_empty()
            || !composition.canvas_memory_is_current(&self.surface)
        {
            return None;
        }
        let (draw, kind) = self.memory_draw_of(composition, painting, command)?;
        let touched = draw.touched();
        if touched.is_empty() {
            return Some(kind);
        }
        let skia_draws = composition.begin_canvas_skia_draws(&self.surface, touched, touched, false, false);
        if self.mode == PlayerMode::Differential {
            self.compare_memory_draw_with_skia(composition, painting, command, &draw, kind);
        } else if let Some((pixels, stride, _)) = composition.memory_pixels_of_any_kind(&self.surface, true) {
            draw.draw(pixels, stride);
        }
        if composition.end_canvas_skia_draws(&self.surface, &skia_draws).is_some() {
            unreachable!("a stretch that is not an overlay has no overlay");
        }
        Some(kind)
    }

    /// The draw in memory of a draw that memory takes: a clear, a fill of a rect of whole pixels with a color, and a
    /// draw of an image frame or of a canvas that maps texel for pixel onto whole pixels, each with source-over or copy,
    /// without a shadow or a filter, under a matrix that scales by positive factors and translates, within a clip of
    /// rects of whole pixels. A clear of the canvas, which no clip limits, always. None for any other draw.
    fn memory_draw_of(
        &self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
    ) -> Option<(MemoryDraw, NativeKind)> {
        let whole = rect_of_size(self.size);
        let payload = command.payload;
        if command.command_type == DisplayListCommandType::Canvas2DClearCanvas {
            let clear = read_command::<Canvas2DClearCanvas>(payload);
            let draw = MemoryDraw {
                rect: whole,
                source: MemorySource::Color(color_of_clear(clear.color)),
                blend: MemoryBlend::Copy,
                cleared: IntRect::default(),
            };
            return Some((draw, NativeKind::MemoryClearCanvas));
        }
        if self.state.has_shapes || self.state.clip_fallback.is_some() {
            return None;
        }
        let clip = self.state.scissor.intersected(whole);
        let matrix = self.state.matrix;
        let cleared_by = |blend: MemoryBlend| {
            if blend == MemoryBlend::Copy {
                clip
            } else {
                IntRect::default()
            }
        };
        match command.command_type {
            DisplayListCommandType::Canvas2DClearRect => {
                // The pixels whose centers are inside the rect get the color.
                if !is_scale_translate(matrix) {
                    return None;
                }
                let clear = read_command::<Canvas2DClearRect>(payload);
                let rect = sorted_rect(clear.rect.x, clear.rect.y, clear.rect.right(), clear.rect.bottom());
                let mapped = map_rect(matrix, [rect.x, rect.y, rect.right(), rect.bottom()]).map(round_half_up);
                let pixels = IntRect::new(
                    mapped[0],
                    mapped[1],
                    mapped[2].saturating_sub(mapped[0]),
                    mapped[3].saturating_sub(mapped[1]),
                );
                let draw = MemoryDraw {
                    rect: pixels.intersected(clip),
                    source: MemorySource::Color(premultiplied_color(clear.color, 1.0)),
                    blend: MemoryBlend::Copy,
                    cleared: IntRect::default(),
                };
                Some((draw, NativeKind::MemoryClearRect))
            }
            DisplayListCommandType::Canvas2DFillPath => {
                let fill = read_command::<Canvas2DFillPath>(payload);
                if fill.paint.kind != Canvas2DPaintKind::Color {
                    return None;
                }
                let blend = memory_blend(&fill.compositing)?;
                let color = premultiplied_color(fill.paint.color, fill.compositing.global_alpha);
                let rect = ShapeOfPath::read(fill.shape, payload).and_then(|shape| match shape.shape {
                    Shape::Rect { x0, y0, x1, y1 } => whole_pixels_of(
                        shape.transform.map_or(matrix, |transform| multiply(matrix, transform)),
                        sorted_rect(x0, y0, x1, y1),
                    ),
                    _ => None,
                });
                let Some(rect) = rect else {
                    // Any other path fills its coverage, which the GPU draw takes too.
                    if blend != MemoryBlend::SourceOver {
                        return None;
                    }
                    let mut storage = Vec::new();
                    let payload = payload_with_path_of_shape(command.command_type, payload, &mut storage);
                    let bytes = span_bytes(payload, read_command::<Canvas2DFillPath>(payload).path_data);
                    let path = Path::from_serialized_bytes(bytes);
                    let mut key = vec![b'f'];
                    key.extend_from_slice(bytes);
                    let coverage = match shape_draws::path_bounds(&path) {
                        Some(local) => self
                            .with_shape_context(composition, matrix, |context| {
                                shape_draws::path_coverage_sampled_where_edges_coincide(
                                    context,
                                    &key,
                                    fill_rule_of(fill.winding_rule),
                                    local,
                                    &path,
                                )
                            })
                            .ok()?,
                        None => None,
                    };
                    return Some((memory_coverage_draw(coverage, color, clip), NativeKind::MemoryFillPath));
                };
                let draw = MemoryDraw {
                    rect: rect.intersected(clip),
                    source: MemorySource::Color(color),
                    blend,
                    cleared: cleared_by(blend),
                };
                Some((draw, NativeKind::MemoryFillRect))
            }
            DisplayListCommandType::Canvas2DStrokePath => {
                let stroke = read_command::<Canvas2DStrokePath>(payload);
                if stroke.paint.kind != Canvas2DPaintKind::Color
                    || memory_blend(&stroke.compositing)? != MemoryBlend::SourceOver
                    || stroke.thickness.is_nan()
                    || stroke.thickness <= 0.0
                {
                    return None;
                }
                let dash_array = dashes_of(&stroke, payload).ok()?;
                let mut storage = Vec::new();
                let payload = payload_with_path_of_shape(command.command_type, payload, &mut storage);
                let bytes = span_bytes(payload, read_command::<Canvas2DStrokePath>(payload).path_data);
                let mut shapes = self
                    .stroke_outline(
                        composition,
                        &stroke,
                        bytes,
                        dash_array,
                        Fill::Color(stroke.paint.color),
                        BlendMode::SourceOver,
                    )
                    .ok()?;
                // The outline as one coverage alone: other strokes are shapes of the GPU.
                let coverage = match (shapes.draws.len(), shapes.cutout.is_some(), shapes.draws.pop()) {
                    (0, false, _) => None,
                    (1, false, Some((ShapeDraw::FillCoverage { coverage, .. }, _))) => Some(coverage),
                    _ => return None,
                };
                let color = premultiplied_color(stroke.paint.color, stroke.compositing.global_alpha);
                Some((
                    memory_coverage_draw(coverage, color, clip),
                    NativeKind::MemoryStrokePath,
                ))
            }
            DisplayListCommandType::Canvas2DDrawImageFrame => {
                let image = read_command::<Canvas2DDrawImageFrame>(payload);
                let blend = memory_blend(&image.compositing)?;
                let (rect, source) = texel_for_pixel(matrix, image.src_rect, image.dst_rect)?;
                let visible = rect.intersected(clip);
                let part = IntRect::new(
                    source.x + visible.x - rect.x,
                    source.y + visible.y - rect.y,
                    visible.width,
                    visible.height,
                );
                let bytes = if visible.is_empty() {
                    Vec::new()
                } else {
                    self.frame_pixels(painting, image.frame_id.0, part)?
                };
                let draw = MemoryDraw {
                    rect: visible,
                    source: MemorySource::Pixels {
                        bytes,
                        opacity: (image.compositing.global_alpha * 255.0) as u8,
                    },
                    blend,
                    cleared: cleared_by(blend),
                };
                Some((draw, NativeKind::MemoryDrawImage))
            }
            DisplayListCommandType::Canvas2DDrawCanvas => {
                let draw = read_command::<Canvas2DDrawCanvas>(payload);
                let blend = memory_blend(&draw.compositing)?;
                let (rect, source) = texel_for_pixel(matrix, draw.src_rect, draw.dst_rect)?;
                let visible = rect.intersected(clip);
                let part = IntRect::new(
                    source.x + visible.x - rect.x,
                    source.y + visible.y - rect.y,
                    visible.width,
                    visible.height,
                );
                // The source is this canvas, whose memory is current, or another one whose memory is current too, in
                // the same color space.
                let source_surface = if draw.source_canvas_id.0 == self.canvas_id {
                    self.surface.clone()
                } else {
                    let surface = painting.canvas_surface(draw.source_canvas_id.0)?;
                    if Rc::ptr_eq(&surface, &self.surface) || !composition.canvas_memory_is_current(&surface) {
                        return None;
                    }
                    surface
                };
                if !rect_of_size(source_surface.size()).contains_rect(source) {
                    return None;
                }
                let (pixels, stride, source_pixels) = composition.memory_pixels_of_any_kind(&source_surface, false)?;
                if !source_pixels.same_color_space(&self.pixels) {
                    return None;
                }
                let bytes = copy_rows(pixels, stride, part);
                // Skia draws a canvas without alpha with source-over and no global alpha as a copy of its bytes,
                // whatever alpha they hold, see `CanvasPixels::opaque`. The copy leaves the rest of the clip as it is.
                let copies_bytes =
                    source_pixels.opaque && blend == MemoryBlend::SourceOver && draw.compositing.global_alpha >= 1.0;
                let draw = MemoryDraw {
                    rect: visible,
                    source: MemorySource::Pixels {
                        bytes,
                        opacity: (draw.compositing.global_alpha * 255.0) as u8,
                    },
                    blend: if copies_bytes { MemoryBlend::Copy } else { blend },
                    cleared: cleared_by(blend),
                };
                Some((draw, NativeKind::MemoryDrawCanvas))
            }
            _ => None,
        }
    }

    /// The pixels of `part` of an image frame as premultiplied BGRA rows, where the frame holds them in a layout and a
    /// color space that a draw into memory copies as Skia does: premultiplied or opaque pixels in the color space of
    /// the canvas. None for any other frame, and where there is no such frame.
    fn frame_pixels(&self, painting: &Canvas2DPainting<'_>, frame_id: u64, part: IntRect) -> Option<Vec<u8>> {
        struct Receiver {
            to_xyz_d50: Option<[[f32; 3]; 3]>,
            linear: bool,
            part: IntRect,
            bytes: Option<Vec<u8>>,
        }
        unsafe extern "C" fn receive(receiver: *mut c_void, pixels: *const FfiImageFramePixels) {
            // SAFETY: The receiver is the one below, and the host lends the pixels for the call.
            let (receiver, pixels) = unsafe { (&mut *receiver.cast::<Receiver>(), &*pixels) };
            let part = receiver.part;
            let (swaps, opaque) = match pixels.format {
                ImageFramePixelFormat::Bgra8888Premultiplied => (false, false),
                ImageFramePixelFormat::Rgba8888Premultiplied => (true, false),
                ImageFramePixelFormat::Bgrx8888 => (false, true),
                ImageFramePixelFormat::Rgbx8888 => (true, true),
                _ => return,
            };
            let size = IntRect::new(0, 0, pixels.size.width, pixels.size.height);
            if receiver.linear
                || !is_in_color_space(&pixels.color_space, receiver.to_xyz_d50)
                || !size.contains_rect(part)
                || pixels.stride < pixels.size.width as usize * 4
            {
                return;
            }
            let row_size = part.width as usize * 4;
            let mut bytes = vec![0u8; row_size * part.height as usize];
            for (y, row) in bytes.chunks_exact_mut(row_size).enumerate() {
                let start = (part.y as usize + y) * pixels.stride + part.x as usize * 4;
                // SAFETY: The frame holds `stride` bytes for each of its rows, and the part lies inside it.
                let source = unsafe { ak::slice_from_raw_parts(pixels.data.add(start), row_size) };
                for (into, from) in row.as_chunks_mut::<4>().0.iter_mut().zip(source.as_chunks::<4>().0) {
                    let mut pixel = if swaps {
                        [from[2], from[1], from[0], from[3]]
                    } else {
                        *from
                    };
                    if opaque {
                        pixel[3] = 255;
                    }
                    *into = pixel;
                }
            }
            receiver.bytes = Some(bytes);
        }
        let mut receiver = Receiver {
            to_xyz_d50: self.pixels.to_xyz_d50,
            linear: self.pixels.linear,
            part,
            bytes: None,
        };
        // SAFETY: `receive` takes the receiver during the call.
        let identity = unsafe { painting.lend_image_frame_pixels(frame_id, 0, (&raw mut receiver).cast(), receive) };
        if identity == 0 {
            return None;
        }
        receiver.bytes
    }

    /// In the differential mode, for a draw into memory: Skia draws the command into memory too, from the same pixels,
    /// and the pixels of both are compared around the pixels that the draw changes. Memory then holds those of the draw.
    fn compare_memory_draw_with_skia(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
        draw: &MemoryDraw,
        kind: NativeKind,
    ) {
        let region = draw
            .touched()
            .inflated(BOUNDS_MARGIN as i32, BOUNDS_MARGIN as i32)
            .intersected(rect_of_size(self.size));
        let Some((memory, stride, _)) = composition.memory_pixels_of_any_kind(&self.surface, true) else {
            return;
        };
        let before = copy_rows(memory, stride, region);
        draw.draw(memory, stride);
        let ours = copy_rows(memory, stride, region);
        write_rows(memory, stride, region, &before);
        let mut storage = Vec::new();
        painting.play_command(
            command.command_type,
            payload_with_path_of_shape(command.command_type, command.payload, &mut storage),
        );
        let surface = self.surface.clone();
        let Some((memory, stride, _)) = composition.memory_pixels_of_any_kind(&surface, true) else {
            return;
        };
        self.record_comparison(composition, command, kind, region, memory, stride, &ours);
    }

    /// The masks of the glyphs of a text in a color, under a matrix that scales by positive factors and translates, see
    /// glyph_masks.rs. The Skia player draws each run with its font, and blends each glyph alone. Other text, and glyphs
    /// that the masks do not hold, fill their outlines, see `glyph_outlines()`.
    fn glyph_runs(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
    ) -> Result<NativeKind, Reason> {
        let draw = read_command::<Canvas2DDrawGlyphRuns>(command.payload);
        let blend_mode = native_blend_mode(draw.compositing.compositing_and_blending_operator);
        // The glyphs would composite as one layer.
        if is_layered(blend_mode) {
            return Err(Reason::OperatorLayered);
        }
        let matrix = self.state.matrix;
        if !takes_masks(&draw, &self.state) {
            return self.glyph_outlines(composition, painting, command, &draw, blend_mode);
        }
        let color = color_with_alpha(draw.paint.color, draw.compositing.global_alpha);
        if color.alpha() == 0 && blend_mode == BlendMode::SourceOver {
            return Ok(NativeKind::Text);
        }
        let runs = span_bytes(command.payload, draw.runs);
        let glyphs = span_bytes(command.payload, draw.glyphs);
        // The masks of glyphs outside the clip whose shadow falls inside it are placed too.
        let mut device_clip = self.state.scissor;
        if draw.compositing.has_shadow {
            let shadow = draw.compositing.shadow;
            let reach = (1.5 * shadow.blur).ceil().clamp(0.0, 4096.0) as i32 + 1;
            let moved = IntRect::new(
                device_clip.x.saturating_sub(shadow.offset_x as i32),
                device_clip.y.saturating_sub(shadow.offset_y as i32),
                device_clip.width,
                device_clip.height,
            );
            device_clip = device_clip.united(moved.inflated(reach, reach));
        }
        // Condensed text takes the masks of a strike scaled along x, as the Skia player scales its font. The positions of
        // the glyphs, which it scales too, then come from the translation divided by that scale.
        let horizontal_scale = draw.horizontal_scale;
        let state = FfiCanvasState {
            is_scale_translate: true,
            scale_x: matrix.a() * horizontal_scale,
            scale_y: matrix.d(),
            translate_x: matrix.e(),
            translate_y: matrix.f(),
            clip_is_rect: !self.state.has_shapes,
            device_clip,
            draws_lcd_text: false,
        };
        let mut masks = Vec::new();
        let mut first = 0usize;
        for run in runs.as_chunks::<{ size_of::<Canvas2DGlyphRun>() }>().0 {
            let run = read_command::<Canvas2DGlyphRun>(run);
            let count = usize::try_from(run.glyph_count).map_err(|_| Reason::Text)?;
            if count > MOST_GLYPHS_OF_A_RUN {
                return Err(Reason::Text);
            }
            let Some(run_glyphs) = glyphs.get(first * GLYPH_RECORD_SIZE..(first + count) * GLYPH_RECORD_SIZE) else {
                return Err(Reason::Text);
            };
            first += count;
            if count == 0 {
                continue;
            }
            let request = FfiGlyphRun {
                context_id: self.client,
                resources: PaintingResources::Page,
                font_id: run.font_id.0,
                scale: 1.0,
                font_smoothing: CANVAS_FONT_SMOOTHING,
                matrix_scale_x: matrix.a() * horizontal_scale,
                matrix_scale_y: matrix.d(),
                matrix_skew_x: 0.0,
                matrix_skew_y: 0.0,
                surface: Rc::as_ptr(&self.surface),
                lcd: false,
                canvas_text: true,
            };
            let to_place = RunToPlace {
                glyphs: run_glyphs,
                scale: 1.0,
                translation: FloatPoint {
                    x: draw.translation.x / horizontal_scale,
                    y: draw.translation.y,
                },
                // The masks depend on the color as Skia sees it, in sRGB.
                color: match self.pixels.to_xyz_d50 {
                    Some(to_xyz_d50) => color_in_srgb(color, to_xyz_d50, self.pixels.linear),
                    None => color,
                },
                state: &state,
                matrix: None,
                alpha_of_color: false,
                snaps_baseline: false,
            };
            if composition.place_glyph_run(&request, &to_place, &mut masks).is_err() {
                return self.glyph_outlines(composition, painting, command, &draw, blend_mode);
            }
        }
        let shadow = self.shadow_of_glyphs(&draw.compositing, color, &masks)?;
        let kind = self
            .push_shadow(composition, shadow, command.bounds)
            .unwrap_or(NativeKind::Text);
        if !masks.is_empty() {
            let draw = PendingDraw {
                leaf: Leaf::Masks {
                    masks,
                    color: GpuColor::from_argb(color.0),
                    blend_mode,
                },
                scissor: self.state.scissor,
                clip: self.state.clip.clone(),
                layered: false,
            };
            self.push(composition, draw, command.bounds);
        }
        Ok(kind)
    }

    /// Text drawn as the outlines of its glyphs, filled with the paint of the draw with the nonzero rule: text with a
    /// gradient or a pattern, text under a matrix that turns, skews or flips, and glyphs that the masks do not hold, as
    /// those larger than 255 pixels, which Skia fills as paths too. Elsewhere the masks of Skia and the
    /// outlines differ at the antialiased edges alone, and glyphs of a run that overlap blend once. The glyphs are where
    /// the Skia player puts them: each at its position times the horizontal scale, on the baseline below the top of the
    /// line by the ascent, condensed along x by the horizontal scale. A font with glyphs in color, or with a synthetic
    /// bold, which Skia grows, is left to Skia.
    fn glyph_outlines(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
        draw: &Canvas2DDrawGlyphRuns,
        blend_mode: BlendMode,
    ) -> Result<NativeKind, Reason> {
        let horizontal_scale = draw.horizontal_scale;
        if !horizontal_scale.is_finite() || horizontal_scale <= 0.0 {
            return Err(Reason::Text);
        }
        let Some(fill) = self.fill_of_paint(
            composition,
            painting,
            &draw.paint,
            draw.compositing.global_alpha,
            command.payload,
        )?
        else {
            return Ok(NativeKind::Text);
        };
        let runs = span_bytes(command.payload, draw.runs);
        let glyphs = span_bytes(command.payload, draw.glyphs);
        let mut outlines: Vec<(Path, Vec<u8>)> = Vec::new();
        let mut first = 0usize;
        for run in runs.as_chunks::<{ size_of::<Canvas2DGlyphRun>() }>().0 {
            let run = read_command::<Canvas2DGlyphRun>(run);
            let count = usize::try_from(run.glyph_count).map_err(|_| Reason::Text)?;
            let Some(run_glyphs) = glyphs.get(first * GLYPH_RECORD_SIZE..(first + count) * GLYPH_RECORD_SIZE) else {
                return Err(Reason::Text);
            };
            first += count;
            // NB: Skia draws nothing of a run with more glyphs, see glyph_masks.rs.
            if count == 0 || count > MOST_GLYPHS_OF_A_RUN {
                continue;
            }
            let request = |skew: f32| FfiGlyphRun {
                context_id: self.client,
                resources: PaintingResources::Page,
                font_id: run.font_id.0,
                scale: 1.0,
                font_smoothing: CANVAS_FONT_SMOOTHING,
                matrix_scale_x: 1.0,
                matrix_scale_y: 1.0,
                matrix_skew_x: skew,
                matrix_skew_y: 0.0,
                surface: Rc::as_ptr(&self.surface),
                lcd: false,
                canvas_text: true,
            };
            // A request under a skew tells a font with glyphs in color apart.
            if composition.glyph_run_drawing(&request(0.5)) == GlyphRunDrawing::ColorGlyphs {
                return Err(Reason::Text);
            }
            // The Skia player draws nothing of a run whose font it does not hold.
            let Some(font) = composition.glyph_run_font(&request(0.0)) else {
                continue;
            };
            let facts = font.facts();
            if facts.has_synthetic_bold {
                return Err(Reason::Text);
            }
            let ascent = facts.ascent;
            let mapped: Vec<(u16, libgfx_rust::AffineTransform)> = run_glyphs
                .as_chunks::<GLYPH_RECORD_SIZE>()
                .0
                .iter()
                .map(|record| {
                    let (words, _) = record.as_chunks::<4>();
                    let x = f32::from_ne_bytes(words[0]);
                    let y = f32::from_ne_bytes(words[1]);
                    // NB: Skia takes 16 bits of a glyph id.
                    let glyph_id = u32::from_ne_bytes(words[2]) as u16;
                    let transform = AffineTransform::new(
                        horizontal_scale,
                        0.0,
                        0.0,
                        1.0,
                        draw.translation.x + x * horizontal_scale,
                        draw.translation.y + y + ascent,
                    );
                    (glyph_id, transform)
                })
                .collect();
            let path = Path::from_mapped_glyphs(&font, &mapped);
            let mut key = vec![b'G'];
            key.extend_from_slice(&run.font_id.0.to_le_bytes());
            for value in mapped.iter().flat_map(|(_, transform)| transform.values) {
                key.extend_from_slice(&value.to_bits().to_le_bytes());
            }
            for (glyph_id, _) in &mapped {
                key.extend_from_slice(&glyph_id.to_le_bytes());
            }
            outlines.push((path, key));
        }
        // A shadow in one color: the coverage of the outlines moved by the offset, see `shadow_of_coverage()`. Text with
        // another paint casts its shadow through a layer, see `shadow_fallback()`.
        let paint_alpha = f32::from(draw.paint.color.alpha()) / 255.0 * draw.compositing.global_alpha.clamp(0.0, 1.0);
        let mut kind = NativeKind::Text;
        for (path, key) in &outlines {
            let Some(local) = shape_draws::path_bounds(path) else {
                continue;
            };
            let shadow = self.shadow_of_coverage(composition, &draw.compositing, paint_alpha, |context, margin| {
                shape_draws::path_coverage(
                    context,
                    key,
                    compositor_renderer::FillRule::NonZero,
                    local,
                    margin,
                    || {
                        Some(path_elements(
                            path.verbs().iter().copied(),
                            path.points(),
                            path.conic_weights(),
                        ))
                    },
                )
            })?;
            kind = self.push_shadow(composition, shadow, command.bounds).unwrap_or(kind);
        }
        let matrix = matrix_4x4(self.state.matrix);
        for (path, key) in &outlines {
            let Some(local) = shape_draws::path_bounds(path) else {
                continue;
            };
            let coverage = self
                .with_shape_context(composition, self.state.matrix, |context| {
                    shape_draws::path_coverage(context, key, compositor_renderer::FillRule::NonZero, local, 0, || {
                        Some(path_elements(
                            path.verbs().iter().copied(),
                            path.points(),
                            path.conic_weights(),
                        ))
                    })
                })
                .map_err(Reason::of_leaf_fallback)?;
            let Some(coverage) = coverage else {
                continue;
            };
            let paint = fill
                .paint(&mut composition.gradients().borrow_mut(), [0, 0], Some(&matrix))
                .map_err(Reason::of_leaf_fallback)?;
            let mut shapes = Shapes::default();
            shapes.draws.push((
                ShapeDraw::FillCoverage {
                    coverage,
                    paint,
                    opacity: fill.opacity(),
                    blend_mode,
                },
                false,
            ));
            self.push_shapes(composition, shapes, command.bounds);
        }
        Ok(kind)
    }

    /// The fill of the paint of a draw with the global alpha, or None where the Skia player draws nothing, as for a
    /// pattern whose image is missing.
    fn fill_of_paint(
        &self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        paint: &Canvas2DPaint,
        global_alpha: f32,
        payload: &[u8],
    ) -> Result<Option<Fill>, Reason> {
        let pattern = match paint.kind {
            Canvas2DPaintKind::Color => return Ok(Some(Fill::Color(color_with_alpha(paint.color, global_alpha)))),
            Canvas2DPaintKind::Pattern if paint.pattern_has_image => {
                match self.image_texture(composition, painting, paint.pattern_image_id.0) {
                    // A pattern draws the texels of the color space of the canvas alone.
                    Ok(texture) if texture.is_converted() => Some(self.pattern_copy_of(composition, texture)),
                    Ok(texture) => Some(texture),
                    Err(ImageFallback::Missing) => return Ok(None),
                    Err(_) => return Err(Reason::Image),
                }
            }
            _ => None,
        };
        let mut gradients = composition.gradients().borrow_mut();
        gradient_draws::canvas_fill(&mut gradients, paint, payload, global_alpha, pattern.as_ref())
            .map(Some)
            .map_err(Reason::of_leaf_fallback)
    }

    /// The texture of an image frame that the canvas draws, which converts the pixels of the frame to the color space of
    /// the canvas: through the cache of image textures, see `GpuComposition::canvas_image_texture()`, and for a canvas
    /// in linear light, through another handle to the texels in sRGB that leaves the converted color linear.
    fn image_texture(
        &self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        frame_id: u64,
    ) -> Result<Texture, ImageFallback> {
        let lend = |held, receiver, receive| {
            // SAFETY: The cache hands over the receiver that `receive` takes.
            unsafe { painting.lend_image_frame_pixels(frame_id, held, receiver, receive) }
        };
        match self.pixels.to_xyz_d50 {
            Some(target) if self.pixels.linear => composition
                .canvas_image_texture(self.client, frame_id, None, lend)?
                .in_linear_light(&target)
                .map_err(|_| ImageFallback::ColorSpace),
            target => composition.canvas_image_texture(self.client, frame_id, target, lend),
        }
    }

    /// A copy of an image texture in another color space than that of the canvas, converted to it, which a pattern
    /// draws. The copies of the last few such images are kept.
    fn pattern_copy_of(&self, composition: &Rc<GpuComposition>, texture: Texture) -> Texture {
        let mut copies = self.pattern_copies.borrow_mut();
        if let Some(index) = copies
            .iter()
            .position(|(image, _)| image.wgpu_texture() == texture.wgpu_texture())
        {
            let entry = copies.remove(index);
            let copy = entry.1.clone();
            copies.push(entry);
            return copy;
        }
        let (width, height) = (texture.width(), texture.height());
        let copy = composition.take_layer_texture(IntSize {
            width: width as i32,
            height: height as i32,
        });
        let whole = Rect::new(0.0, 0.0, width as f32, height as f32);
        composition.render(
            &copy,
            &[Draw::DrawImage {
                texture: &texture,
                source: whole,
                destination: whole,
                transform: Transform::IDENTITY,
                filter: Filter::Nearest,
                constraint: SourceConstraint::Strict,
                antialias: false,
                clip: None,
                opacity: 1.0,
                blend_mode: BlendMode::Source,
            }],
        );
        // A draw that waits keeps the copy that it fills with.
        if copies.len() >= MOST_PATTERN_COPIES {
            copies.remove(0);
        }
        copies.push((texture, copy.clone()));
        copy
    }

    fn fill_path(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
    ) -> Result<NativeKind, Reason> {
        let fill_command = read_command::<Canvas2DFillPath>(command.payload);
        let blend_mode = native_blend_mode(fill_command.compositing.compositing_and_blending_operator);
        let paint_kind = match fill_command.paint.kind {
            Canvas2DPaintKind::Color => None,
            Canvas2DPaintKind::Pattern => Some(NativeKind::FillPattern),
            _ => Some(NativeKind::FillGradient),
        };
        let Some(fill) = self.fill_of_paint(
            composition,
            painting,
            &fill_command.paint,
            fill_command.compositing.global_alpha,
            command.payload,
        )?
        else {
            return Ok(paint_kind.unwrap_or(NativeKind::FillPath));
        };
        // A shape draw has no opacity, so a paint other than a color with an opacity fills the coverage of the path.
        let as_shape = matches!(fill, Fill::Color(_)) || fill.opacity() >= 1.0;
        let shape = ShapeOfPath::read(fill_command.shape, command.payload).filter(|_| as_shape);
        let mut shapes = Shapes::default();
        let kind = match shape {
            Some(shape) => {
                let matrix = shape
                    .transform
                    .map_or(self.state.matrix, |transform| multiply(self.state.matrix, transform));
                let shape_fill = |extra: AffineTransform| {
                    let local_to_command = shape.transform.map_or(extra, |transform| multiply(transform, extra));
                    fill.in_local_space(local_to_command).ok_or(Reason::Geometry)
                };
                match shape.shape {
                    Shape::Rect { x0, y0, x1, y1 } => {
                        let rect = sorted_rect(x0, y0, x1, y1);
                        let fill = shape_fill(AffineTransform::identity())?;
                        self.with_shape_context(composition, matrix, |context| {
                            shape_draws::fill_rect(context, rect, &fill, blend_mode, true, &mut shapes)
                        })
                        .map_err(Reason::of_leaf_fallback)?;
                        NativeKind::FillRect
                    }
                    Shape::RoundRect { x0, y0, x1, y1, radii } => {
                        let (rect, radii) = sorted_rounded_rect(x0, y0, x1, y1, radii);
                        let fill = shape_fill(AffineTransform::identity())?;
                        self.with_shape_context(composition, matrix, |context| {
                            shape_draws::fill_shape(context, rect, radii, &fill, blend_mode, &mut shapes)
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
                        let turn = rotation_about(center, rotation);
                        let matrix = multiply(matrix, turn);
                        let fill = shape_fill(turn)?;
                        let rect = Rect::new(
                            center.x - radii.width,
                            center.y - radii.height,
                            radii.width * 2.0,
                            radii.height * 2.0,
                        );
                        let corners = elliptical_corners(radii.width, radii.height);
                        self.with_shape_context(composition, matrix, |context| {
                            shape_draws::fill_shape(context, rect, corners, &fill, blend_mode, &mut shapes)
                        })
                        .map_err(Reason::of_leaf_fallback)?;
                        NativeKind::FillEllipse
                    }
                    // A line has no area.
                    Shape::Line { .. } => return Ok(NativeKind::FillPath),
                }
            }
            None => {
                let mut storage = Vec::new();
                let payload = payload_with_path_of_shape(command.command_type, command.payload, &mut storage);
                let bytes = span_bytes(payload, read_command::<Canvas2DFillPath>(payload).path_data);
                let path = Path::from_serialized_bytes(bytes);
                let Some(local) = shape_draws::path_bounds(&path) else {
                    return Ok(paint_kind.unwrap_or(NativeKind::FillPath));
                };
                let mut key = vec![b'f'];
                key.extend_from_slice(bytes);
                let fill_rule = fill_rule_of(fill_command.winding_rule);
                let coverage = self
                    .with_shape_context(composition, self.state.matrix, |context| {
                        shape_draws::path_coverage_sampled_where_edges_coincide(context, &key, fill_rule, local, &path)
                    })
                    .map_err(Reason::of_leaf_fallback)?;
                if let Some(coverage) = coverage {
                    let matrix = matrix_4x4(self.state.matrix);
                    let paint = fill
                        .paint(&mut composition.gradients().borrow_mut(), [0, 0], Some(&matrix))
                        .map_err(Reason::of_leaf_fallback)?;
                    shapes.draws.push((
                        ShapeDraw::FillCoverage {
                            coverage,
                            paint,
                            opacity: fill.opacity(),
                            blend_mode,
                        },
                        false,
                    ));
                }
                NativeKind::FillPath
            }
        };
        let shadow = self.shadow_of_path(composition, command)?;
        if is_layered(blend_mode) {
            self.push_layered_shapes(composition, shapes, command.bounds)?;
        } else {
            let kind = self.push_shadow(composition, shadow, command.bounds).unwrap_or(kind);
            self.push_shapes(composition, shapes, command.bounds);
            return Ok(if kind == NativeKind::WithShadow {
                kind
            } else {
                paint_kind.unwrap_or(kind)
            });
        }
        Ok(paint_kind.unwrap_or(kind))
    }

    fn stroke_path(
        &mut self,
        composition: &Rc<GpuComposition>,
        painting: &Canvas2DPainting<'_>,
        command: &Planned<'_>,
    ) -> Result<NativeKind, Reason> {
        let stroke = read_command::<Canvas2DStrokePath>(command.payload);
        let blend_mode = native_blend_mode(stroke.compositing.compositing_and_blending_operator);
        let thickness = stroke.thickness;
        if thickness.is_nan() {
            return Err(Reason::StrokeGeometry);
        }
        let paint_kind = match stroke.paint.kind {
            Canvas2DPaintKind::Color => None,
            Canvas2DPaintKind::Pattern => Some(NativeKind::StrokePattern),
            _ => Some(NativeKind::StrokeGradient),
        };
        // Skia would draw a stroke without width as a hairline, which the Skia player leaves out.
        if thickness <= 0.0 {
            return Ok(paint_kind.unwrap_or(NativeKind::StrokePath));
        }
        let Some(fill) = self.fill_of_paint(
            composition,
            painting,
            &stroke.paint,
            stroke.compositing.global_alpha,
            command.payload,
        )?
        else {
            return Ok(paint_kind.unwrap_or(NativeKind::StrokePath));
        };
        let dash_array = dashes_of(&stroke, command.payload)?;
        let has_dashes = !dash_array.is_empty();
        // The width of a stroke is in the coordinates of the draw, so a shape that a transform maps to them is stroked
        // as its path, which is in those coordinates.
        let shape = ShapeOfPath::read(stroke.shape, command.payload).filter(|shape| shape.transform.is_none());
        if !has_dashes
            && !is_layered(blend_mode)
            && !stroke.compositing.has_shadow
            && let Some(shape) = shape
        {
            let matrix = self.state.matrix;
            if let Some(kind) = self.stroke_shape(composition, &shape, matrix, &stroke, &fill, blend_mode, command)? {
                return Ok(paint_kind.unwrap_or(kind));
            }
        }
        let bytes = span_bytes(command.payload, stroke.path_data);
        let path = Path::from_serialized_bytes(bytes);
        if !has_dashes
            && blend_mode == BlendMode::SourceOver
            && !stroke.compositing.has_shadow
            && matches!(stroke.cap_style, CapStyle::Butt | CapStyle::Square)
            && let Fill::Color(color) = fill
            && let Some(lines) = separate_lines_of(&path)
            && !shape_draws::has_coinciding_edges(&path)
        {
            self.stroke_lines_in_layer(composition, &lines, &stroke, color, command)?;
            return Ok(NativeKind::StrokeLines);
        }
        let shapes = self.stroke_outline(composition, &stroke, bytes, dash_array, fill, blend_mode)?;
        let shadow = self.shadow_of_path(composition, command)?;
        if is_layered(blend_mode) {
            self.push_layered_shapes(composition, shapes, command.bounds)?;
        } else if let Some(kind) = self.push_shadow(composition, shadow, command.bounds) {
            self.push_shapes(composition, shapes, command.bounds);
            return Ok(kind);
        } else {
            self.push_shapes(composition, shapes, command.bounds);
        }
        Ok(paint_kind.unwrap_or(NativeKind::StrokePath))
    }

    /// The coverage of the outline that LibGfx makes of a stroke of the path, filled with the fill, as shape draws. A
    /// subpath without length is left out of the stroke, as the Skia player prunes it: LibGfx would cap it. With butt
    /// caps, both draw nothing for it.
    fn stroke_outline(
        &self,
        composition: &Rc<GpuComposition>,
        stroke: &Canvas2DStrokePath,
        bytes: &[u8],
        dash_array: Vec<f32>,
        fill: Fill,
        blend_mode: BlendMode,
    ) -> Result<Shapes, Reason> {
        let path = Path::from_serialized_bytes(bytes);
        let pruned;
        let (path, bytes) = if stroke.cap_style != CapStyle::Butt && has_subpath_without_length(&path) {
            pruned = pruned_for_stroking(&path).ok_or(Reason::StrokeDegenerate)?;
            (Path::from_serialized_bytes(&pruned), &pruned[..])
        } else {
            (path, bytes)
        };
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
                        thickness: stroke.thickness,
                        cap_style: stroke.cap_style,
                        join_style: stroke.join_style,
                        miter_limit: stroke.miter_limit,
                        dash_array,
                        dash_offset: stroke.dash_offset,
                    },
                    fill,
                    key: &key,
                    blend_mode,
                    // Samples of each pixel cost much more on large paths, so they are taken only where they show.
                    sampling: OverlapSampling::WhereEdgesCoincide,
                    margin: 0,
                },
                &mut shapes,
            )
        })
        .map_err(Reason::of_leaf_fallback)?;
        Ok(shapes)
    }

    /// The stroke of a line, a rect or a circle without dashes, where it is a rect or a ring. None for any other.
    #[allow(clippy::too_many_arguments)]
    fn stroke_shape(
        &mut self,
        composition: &Rc<GpuComposition>,
        shape: &ShapeOfPath,
        matrix: AffineTransform,
        stroke: &Canvas2DStrokePath,
        fill: &Fill,
        blend_mode: BlendMode,
        command: &Planned<'_>,
    ) -> Result<Option<NativeKind>, Reason> {
        let half = stroke.thickness / 2.0;
        // The rings take a color only.
        let color = match fill {
            Fill::Color(color) => Some(*color),
            _ => None,
        };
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
                // A shape draw has no opacity.
                if fill.opacity() < 1.0 && color.is_none() {
                    return Ok(None);
                }
                let Some(fill) = fill.in_local_space(along) else {
                    return Ok(None);
                };
                let mut shapes = Shapes::default();
                self.with_shape_context(composition, multiply(matrix, along), |context| {
                    shape_draws::fill_rect(context, rect, &fill, blend_mode, true, &mut shapes)
                })
                .map_err(Reason::of_leaf_fallback)?;
                self.push_shapes(composition, shapes, command.bounds);
                Ok(Some(NativeKind::StrokeLine))
            }
            Shape::Rect { x0, y0, x1, y1 } => {
                let Some(color) = color else {
                    return Ok(None);
                };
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
                let Some(color) = color else {
                    return Ok(None);
                };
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

    /// The stroke of lines that each go from one point to another, as charts and animations draw them: each line is a
    /// turned rect, which a layer takes in the opaque color, where the rects cover each pixel once, as the stroke of
    /// the whole path covers it. The layer then composites with the alpha of the color. So no coverage of the path is
    /// made. Where the edges of two lines cross in a pixel, the pixel gets 1 - (1 - a) * (1 - b) of their coverages a
    /// and b, close to the area of their union.
    fn stroke_lines_in_layer(
        &mut self,
        composition: &Rc<GpuComposition>,
        lines: &[(FloatPoint, FloatPoint)],
        stroke: &Canvas2DStrokePath,
        color: Color,
        command: &Planned<'_>,
    ) -> Result<(), Reason> {
        let region = command
            .bounds
            .intersected(self.state.scissor)
            .intersected(rect_of_size(self.size));
        if region.is_empty() || color.alpha() == 0 {
            return Ok(());
        }
        let half = stroke.thickness / 2.0;
        let reach = if stroke.cap_style == CapStyle::Square {
            half
        } else {
            0.0
        };
        let opaque = Fill::Color(Color((color.0 & 0x00ff_ffff) | 0xff00_0000));
        let mut shapes = Shapes::default();
        for &(from, to) in lines {
            let (dx, dy) = (to.x - from.x, to.y - from.y);
            let length = ak::math::hypot(dx, dy);
            let (cos, sin) = (dx / length, dy / length);
            let along = AffineTransform::new(cos, sin, -sin, cos, from.x, from.y);
            let rect = FloatRect::new(-reach, -half, length + 2.0 * reach, stroke.thickness);
            self.with_shape_context(composition, multiply(self.state.matrix, along), |context| {
                shape_draws::fill_rect(context, rect, &opaque, BlendMode::SourceOver, true, &mut shapes)
            })
            .map_err(Reason::of_leaf_fallback)?;
        }
        // Each layer takes a texture of the size of the canvas until the list renders.
        let layers_waiting = self.list.borrow().draws.iter().filter(|draw| draw.is_layer()).count();
        if layers_waiting >= MOST_WAITING_LAYERS {
            self.render_pending(composition);
        }
        let layer = composition.take_layer_texture(self.size);
        let scissor = GpuIntRect::new(region.x, region.y, region.width, region.height);
        let mut draws = vec![Draw::SetScissor(Some(scissor)), Draw::Clear(GpuColor::default())];
        draws.extend(shapes.draws.iter().map(|(draw, _)| draw.as_draw(None)));
        composition.render(&layer, &draws);
        let rect = Rect::new(
            region.x as f32,
            region.y as f32,
            region.width as f32,
            region.height as f32,
        );
        let draw = PendingDraw {
            leaf: Leaf::Image {
                texture: layer,
                source: rect,
                destination: rect,
                transform: Transform::IDENTITY,
                filter: Filter::Nearest,
                opacity: f32::from(color.alpha()) / 255.0,
                blend_mode: BlendMode::SourceOver,
                is_layer: true,
            },
            scissor: self.state.scissor,
            clip: self.state.clip.clone(),
            layered: false,
        };
        self.push(composition, draw, region);
        Ok(())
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
            layered: false,
        };
        self.push(composition, draw, command.bounds);
        Ok(())
    }

    /// Pushes an image draw. With source-in, source-out, destination-in and destination-atop, which the renderer does
    /// not take for an image, the image is the pattern of the rect that it covers, which the layer of the operator
    /// takes, see `Draw::Layered`. The pattern filters linearly: an image without smoothing goes so only where it maps
    /// texel for pixel.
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
    ) -> Result<(), Reason> {
        // As the Skia player sets the alpha of the paint, which drops the fraction.
        let opacity = f32::from((global_alpha * 255.0) as u8) / 255.0;
        if is_layered(blend_mode) && blend_mode != BlendMode::Source {
            return self.push_image_as_pattern(
                composition,
                &texture,
                source,
                destination,
                scaling_mode,
                opacity,
                blend_mode,
                bounds,
            );
        }
        let draw = PendingDraw {
            leaf: Leaf::Image {
                texture,
                source: Rect::new(source.x, source.y, source.width, source.height),
                destination: Rect::new(destination.x, destination.y, destination.width, destination.height),
                transform: transform_of(self.state.matrix),
                filter: crate::surfaces::image_draws::filter_of(scaling_mode),
                opacity,
                blend_mode,
                is_layer: false,
            },
            scissor: self.state.scissor,
            clip: self.state.clip.clone(),
            layered: is_layered(blend_mode),
        };
        self.push(composition, draw, bounds);
        Ok(())
    }

    /// See `push_image()`.
    #[allow(clippy::too_many_arguments)]
    fn push_image_as_pattern(
        &mut self,
        composition: &Rc<GpuComposition>,
        texture: &Texture,
        source: FloatRect,
        destination: FloatRect,
        scaling_mode: libgfx_rust::ScalingMode,
        opacity: f32,
        blend_mode: BlendMode,
        bounds: IntRect,
    ) -> Result<(), Reason> {
        let matrix = self.state.matrix;
        let [left, top, right, bottom] = map_rect(
            matrix,
            [destination.x, destination.y, destination.right(), destination.bottom()],
        );
        let whole_pixels = is_scale_translate(matrix)
            && [left, top, right, bottom]
                .iter()
                .all(|edge| edge.is_finite() && *edge == edge.floor());
        let texel_for_pixel = whole_pixels && right - left == source.width.abs() && bottom - top == source.height.abs();
        let smooth = !matches!(
            scaling_mode,
            libgfx_rust::ScalingMode::None | libgfx_rust::ScalingMode::NearestNeighbor
        );
        // A rect of whole pixels has the same pixels with antialiasing and without, so its coverage can carry the
        // opacity of the image.
        if (!smooth && !texel_for_pixel) || (opacity < 1.0 && !whole_pixels) || texture.is_converted() {
            return Err(Reason::OperatorLayered);
        }
        let destination = sorted_rect(destination.x, destination.y, destination.right(), destination.bottom());
        let fill = gradient_draws::image_fill(texture, source, destination, opacity).ok_or(Reason::Geometry)?;
        let mut shapes = Shapes::default();
        if opacity >= 1.0 {
            self.with_shape_context(composition, matrix, |context| {
                shape_draws::fill_rect(context, destination, &fill, blend_mode, false, &mut shapes)
            })
            .map_err(Reason::of_leaf_fallback)?;
        } else {
            let mut path = Path::new();
            path.move_to(FloatPoint {
                x: destination.x,
                y: destination.y,
            });
            path.line_to(FloatPoint {
                x: destination.right(),
                y: destination.y,
            });
            path.line_to(FloatPoint {
                x: destination.right(),
                y: destination.bottom(),
            });
            path.line_to(FloatPoint {
                x: destination.x,
                y: destination.bottom(),
            });
            path.close();
            let Some(local) = shape_draws::path_bounds(&path) else {
                return Ok(());
            };
            let mut key = vec![b'f'];
            key.extend_from_slice(&path.serialize_to_bytes());
            let coverage = self
                .with_shape_context(composition, matrix, |context| {
                    shape_draws::path_coverage_sampled_where_edges_coincide(
                        context,
                        &key,
                        compositor_renderer::FillRule::NonZero,
                        local,
                        &path,
                    )
                })
                .map_err(Reason::of_leaf_fallback)?;
            if let Some(coverage) = coverage {
                let paint = fill
                    .paint(
                        &mut composition.gradients().borrow_mut(),
                        [0, 0],
                        Some(&matrix_4x4(matrix)),
                    )
                    .map_err(Reason::of_leaf_fallback)?;
                shapes.draws.push((
                    ShapeDraw::FillCoverage {
                        coverage,
                        paint,
                        opacity,
                        blend_mode,
                    },
                    false,
                ));
            }
        }
        self.push_layered_shapes(composition, shapes, bounds)
    }

    /// The texture of a canvas whose pixels are `pixels` as an image draw into this canvas reads it: a canvas in another
    /// color space than this one through a handle that converts to this one. A canvas without alpha draws as any other,
    /// see `CanvasPixels::opaque`.
    fn texture_in_own_pixels(&self, texture: Texture, pixels: CanvasPixels) -> Result<Texture, Reason> {
        if pixels.same_color_space(&self.pixels) {
            return Ok(texture);
        }
        if let (Some(target), true) = (self.pixels.to_xyz_d50, self.pixels.linear) {
            // Into linear light, through the texels converted to sRGB.
            let in_srgb = match color_space_into(pixels.to_xyz_d50, pixels.transfer(), None) {
                Some(color_space) => texture
                    .with_color_space(&color_space)
                    .map_err(|_| Reason::SourceCanvas)?,
                None => texture,
            };
            return in_srgb.in_linear_light(&target).map_err(|_| Reason::SourceCanvas);
        }
        let color_space = color_space_into(pixels.to_xyz_d50, pixels.transfer(), self.pixels.to_xyz_d50)
            .ok_or(Reason::SourceCanvas)?;
        texture.with_color_space(&color_space).map_err(|_| Reason::SourceCanvas)
    }

    /// A copy of the texture of the canvas, with what was drawn so far.
    fn copy_of_itself(&mut self, composition: &Rc<GpuComposition>) -> Result<Texture, Reason> {
        let texture = composition
            .canvas_texture(&self.surface)
            .map_err(|_| Reason::SourceCanvas)?;
        let copy = match &self.copy_of_itself {
            Some(copy) => copy.clone(),
            None => {
                let copy = composition.take_layer_texture(self.surface.size());
                self.copy_of_itself = Some(copy.clone());
                copy
            }
        };
        // The size of the canvas, which a draw into a layer does not change, see `draw_into_layer()`.
        let size = self.surface.size();
        let whole = Rect::new(0.0, 0.0, size.width as f32, size.height as f32);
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
                layered: false,
            };
            self.push(composition, draw, bounds);
        }
    }

    /// The shadow of a fill or a stroke, which the Skia player draws as the shadow of a layer that holds the draw, made
    /// with an image filter: the coverage of the path, filled or stroked, moved by the offset in pixels, blurred with a
    /// sigma of half the blur, in the color of the shadow times the alpha of the paint. This is the shadow of the layer
    /// where the paint has one alpha everywhere, as a color or a gradient of opaque stops, see `shadow_fallback()`.
    fn shadow_of_path(
        &self,
        composition: &Rc<GpuComposition>,
        command: &Planned<'_>,
    ) -> Result<Option<ShadowDraw>, Reason> {
        let (compositing, paint) = match command.command_type {
            DisplayListCommandType::Canvas2DFillPath => {
                let fill = read_command::<Canvas2DFillPath>(command.payload);
                (fill.compositing, fill.paint)
            }
            _ => {
                let stroke = read_command::<Canvas2DStrokePath>(command.payload);
                (stroke.compositing, stroke.paint)
            }
        };
        if !compositing.has_shadow {
            return Ok(None);
        }
        if let Some(reason) = shadow_fallback(command.command_type, command.payload) {
            return Err(reason);
        }
        let paint_alpha = match paint.kind {
            Canvas2DPaintKind::Color => f32::from(paint.color.alpha()) / 255.0,
            _ => 1.0,
        } * compositing.global_alpha.clamp(0.0, 1.0);
        let mut storage = Vec::new();
        let payload = payload_with_path_of_shape(command.command_type, command.payload, &mut storage);
        if command.command_type == DisplayListCommandType::Canvas2DFillPath {
            let fill = read_command::<Canvas2DFillPath>(payload);
            let bytes = span_bytes(payload, fill.path_data);
            let path = Path::from_serialized_bytes(bytes);
            let Some(local) = shape_draws::path_bounds(&path) else {
                return Ok(None);
            };
            let mut key = vec![b'f'];
            key.extend_from_slice(bytes);
            return self.shadow_of_coverage(composition, &compositing, paint_alpha, |context, margin| {
                shape_draws::path_coverage(context, &key, fill_rule_of(fill.winding_rule), local, margin, || {
                    Some(path_elements(
                        path.verbs().iter().copied(),
                        path.points(),
                        path.conic_weights(),
                    ))
                })
            });
        }
        let stroke = read_command::<Canvas2DStrokePath>(payload);
        let bytes = span_bytes(payload, stroke.path_data);
        let pruned;
        let bytes =
            if stroke.cap_style != CapStyle::Butt && has_subpath_without_length(&Path::from_serialized_bytes(bytes)) {
                pruned = pruned_for_stroking(&Path::from_serialized_bytes(bytes)).ok_or(Reason::StrokeDegenerate)?;
                &pruned[..]
            } else {
                bytes
            };
        let dash_array: Vec<f32> = span_bytes(payload, stroke.dash_array)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_ne_bytes(*bytes))
            .collect();
        let mut key = vec![b'S'];
        key.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        key.extend_from_slice(bytes);
        self.shadow_of_coverage(composition, &compositing, paint_alpha, |context, margin| {
            let mut shapes = Shapes::default();
            shape_draws::stroke(
                context,
                shape_draws::Stroke {
                    path: Path::from_serialized_bytes(bytes),
                    style: StrokeStyle {
                        thickness: stroke.thickness,
                        cap_style: stroke.cap_style,
                        join_style: stroke.join_style,
                        miter_limit: stroke.miter_limit,
                        dash_array,
                        dash_offset: stroke.dash_offset,
                    },
                    fill: Fill::Color(Color(0xff00_0000)),
                    key: &key,
                    blend_mode: BlendMode::SourceOver,
                    sampling: OverlapSampling::WhereEdgesCoincide,
                    margin,
                },
                &mut shapes,
            )?;
            Ok(match shapes.draws.pop() {
                Some((ShapeDraw::FillCoverage { coverage, .. }, _)) => Some(coverage),
                _ => None,
            })
        })
    }

    /// The shadow of a fill or a stroke in one alpha, whose coverage `coverage_of` makes in a context under the matrix
    /// moved by the offset of the shadow in pixels, with a margin for the blur: that coverage blurred with a sigma of
    /// half the blur, in the color of the shadow times the alpha of the paint, see `shadow_of_path()`.
    fn shadow_of_coverage(
        &self,
        composition: &Rc<GpuComposition>,
        compositing: &Canvas2DCompositing,
        paint_alpha: f32,
        coverage_of: impl FnOnce(
            &mut ShapeContext<'_>,
            i32,
        ) -> Result<Option<Rc<compositor_renderer::Coverage>>, LeafFallback>,
    ) -> Result<Option<ShadowDraw>, Reason> {
        if !compositing.has_shadow {
            return Ok(None);
        }
        let shadow = compositing.shadow;
        let color = shadow_color(shadow.color, paint_alpha);
        if color.alpha == 0 {
            return Ok(None);
        }
        let sigma = shadow.blur / 2.0;
        let margin = (3.0 * sigma).ceil().clamp(0.0, 4096.0) as i32 + 1;
        let moved = multiply(
            AffineTransform::new(1.0, 0.0, 0.0, 1.0, shadow.offset_x, shadow.offset_y),
            self.state.matrix,
        );
        let coverage = self
            .with_shape_context(composition, moved, |context| coverage_of(context, margin))
            .map_err(Reason::of_leaf_fallback)?;
        let Some(coverage) = coverage else {
            return Ok(None);
        };
        let draw = ShadowDraw {
            shape: ShadowDrawShape::Coverage(coverage),
            transform: Transform::IDENTITY,
            sigma,
            color,
            clip: ShadowDrawClip::None,
            device_sigma: sigma,
        };
        shadow_draws::renderer_draws(&draw, self.state.scissor).map_err(|_| Reason::Shadow)?;
        Ok(Some(draw))
    }

    /// The shadow of text: the masks of its glyphs moved by the offset of the shadow, which is in whole pixels, blurred
    /// as Skia's image filter blurs them, in the color of the shadow times the alpha of the text.
    fn shadow_of_glyphs(
        &self,
        compositing: &Canvas2DCompositing,
        color: Color,
        masks: &[PlacedMask],
    ) -> Result<Option<ShadowDraw>, Reason> {
        if !compositing.has_shadow || masks.is_empty() {
            return Ok(None);
        }
        let shadow = compositing.shadow;
        let shadow_color = shadow_color(shadow.color, f32::from(color.alpha()) / 255.0);
        if shadow_color.alpha == 0 {
            return Ok(None);
        }
        // A shadow blurs coverage, which masks in color do not hold.
        if masks.iter().any(|mask| mask.format != GlyphMaskFormat::Coverage) {
            return Err(Reason::Shadow);
        }
        let (dx, dy) = (shadow.offset_x as i32, shadow.offset_y as i32);
        let placements = masks
            .iter()
            .map(|mask| MaskPlacement {
                location: mask.location,
                x: mask.x + dx,
                y: mask.y + dy,
            })
            .collect();
        let sigma = shadow.blur / 2.0;
        let draw = ShadowDraw {
            shape: ShadowDrawShape::Masks(placements),
            transform: Transform::IDENTITY,
            sigma,
            color: shadow_color,
            clip: ShadowDrawClip::None,
            device_sigma: sigma,
        };
        shadow_draws::renderer_draws(&draw, self.state.scissor).map_err(|_| Reason::Shadow)?;
        Ok(Some(draw))
    }

    /// Pushes a shadow, before the draw that casts it, and answers the kind of draw for the counters.
    fn push_shadow(
        &mut self,
        composition: &Rc<GpuComposition>,
        shadow: Option<ShadowDraw>,
        bounds: IntRect,
    ) -> Option<NativeKind> {
        let draw = PendingDraw {
            leaf: Leaf::Shadow(shadow?),
            scissor: self.state.scissor,
            clip: self.state.clip.clone(),
            layered: false,
        };
        self.push(composition, draw, bounds);
        Some(NativeKind::WithShadow)
    }

    /// Pushes the one draw of a shape with an operator that changes the pixels outside the shape, as a layer. A shape
    /// of more draws, or of none, which would still change the pixels of the clip, is left to Skia.
    fn push_layered_shapes(
        &mut self,
        composition: &Rc<GpuComposition>,
        mut shapes: Shapes,
        bounds: IntRect,
    ) -> Result<(), Reason> {
        if shapes.draws.len() != 1 || shapes.cutout.is_some() {
            return Err(Reason::OperatorLayered);
        }
        let (draw, _) = shapes.draws.remove(0);
        let draw = PendingDraw {
            leaf: Leaf::Shape(draw),
            scissor: self.state.scissor,
            clip: self.state.clip.clone(),
            layered: true,
        };
        self.push(composition, draw, bounds);
        Ok(())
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
        let surface = self.surface.clone();
        let Some((memory, stride, _)) = composition.memory_pixels_of_any_kind(&surface, true) else {
            GpuComposition::set_residency(&self.surface, CurrentPixels::InTexture, whole);
            return;
        };
        self.record_comparison(composition, command, kind, region, memory, stride, &native);
        GpuComposition::set_residency(&self.surface, CurrentPixels::InBoth, IntRect::default());
    }

    /// Compares the pixels that Skia drew into `region` of memory with ours, as rows of the region, counts and logs the
    /// differences, and writes ours into memory.
    #[allow(clippy::too_many_arguments)]
    fn record_comparison(
        &mut self,
        composition: &Rc<GpuComposition>,
        command: &Planned<'_>,
        kind: NativeKind,
        region: IntRect,
        memory: &mut [u8],
        stride: usize,
        native: &[u8],
    ) {
        let row_size = region.width as usize * 4;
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
    /// The number of the play of a canvas in which the player last played, by which the canvases that played least
    /// recently go back to memory first.
    last_play: u64,
    /// Where the draws render while the player draws into a layer, see `CanvasPlayer::draw_through_layer()`, in place
    /// of the texture of the canvas.
    layer_target: Option<Texture>,
}

/// The most draws that a list of a canvas holds before it renders.
const MOST_WAITING_DRAWS: usize = 4096;

/// The most copies of images in another color space that a player keeps for patterns.
const MOST_PATTERN_COPIES: usize = 4;

/// The most layers that a list of a canvas holds before it renders, see `CanvasPlayer::stroke_lines_in_layer()`.
const MOST_WAITING_LAYERS: usize = 4;

impl CanvasDrawList {
    pub fn surface(&self) -> &Rc<PaintingSurface> {
        &self.surface
    }

    pub fn is_empty(&self) -> bool {
        self.draws.is_empty()
    }

    pub fn last_play(&self) -> u64 {
        self.last_play
    }

    /// Adds a draw. The draws so far render first where it would take the list past its budget.
    fn push(&mut self, composition: &GpuComposition, draw: PendingDraw, bounds: IntRect) {
        let cost_of = |counted_clip: &Option<Rc<NativeClip>>| {
            let mut cost = ListBudget::default();
            match &draw.leaf {
                Leaf::Shape(shape) => {
                    cost.coverage_bytes = shape.coverage_bytes();
                    cost.gradient_texels = shape.gradient_texels();
                }
                Leaf::Ring(_) => cost.clip_data_texels = RING_DATA_TEXELS,
                Leaf::Shadow(shadow) => {
                    cost.coverage_bytes = shadow.coverage_bytes();
                    cost.shadow_texels = shadow.region_texels(draw.scissor);
                }
                Leaf::Image { .. } | Leaf::Clear(_) | Leaf::Masks { .. } => {}
                Leaf::Filtered { region, .. } => {
                    cost.shadow_texels = u64::from(region.width.max(0) as u32) * u64::from(region.height.max(0) as u32);
                }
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
            render_draws(
                composition,
                &self.surface,
                self.layer_target.as_ref(),
                &waiting,
                bounds_so_far,
            );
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
    let layer_target = list_now.layer_target.clone();
    drop(list_now);
    render_draws(composition, &surface, layer_target.as_ref(), &draws, bounds);
}

/// Renders native draws of a canvas into the texture of its surface, which changes the pixels within `bounds`, or into
/// a layer of the player.
fn render_draws(
    composition: &GpuComposition,
    surface: &PaintingSurface,
    layer: Option<&Texture>,
    pending: &[PendingDraw],
    bounds: IntRect,
) {
    let texture = match layer {
        Some(layer) => layer.clone(),
        None => match composition.texture_for_canvas_draws(surface) {
            Some(texture) => texture,
            None => return,
        },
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
    // The patterns that shape draws fill with, which the draws borrow.
    let patterns: Vec<_> = pending
        .iter()
        .map(|draw| match &draw.leaf {
            Leaf::Shape(shape) => shape.pattern(),
            _ => None,
        })
        .collect();
    let glyphs = composition.glyphs();
    let shadows: Vec<_> = pending
        .iter()
        .map(|draw| match &draw.leaf {
            Leaf::Shadow(shadow) => Some(shadow.as_shadow(glyphs.atlas())),
            _ => None,
        })
        .collect();
    let graphs: Vec<_> = pending
        .iter()
        .map(|draw| match &draw.leaf {
            Leaf::Filtered { graph, .. } => Some(graph.graph()),
            _ => None,
        })
        .collect();
    let filtered: Vec<_> = pending
        .iter()
        .zip(&graphs)
        .map(|(draw, graph)| match (&draw.leaf, graph) {
            (
                Leaf::Filtered {
                    layer,
                    texels,
                    region,
                    blend_mode,
                    ..
                },
                Some(graph),
            ) => Some(FilteredTexture {
                texture: layer,
                source: GpuIntRect::new(texels.x, texels.y, texels.width, texels.height),
                x: region.x,
                y: region.y,
                graph,
                opacity: 1.0,
                blend_mode: *blend_mode,
            }),
            _ => None,
        })
        .collect();
    // The draws that composite as layers, which the layered draws borrow.
    let inner: Vec<Option<Draw<'_>>> = pending
        .iter()
        .zip(&patterns)
        .map(|(draw, pattern)| draw.layered.then(|| leaf_draw(&draw.leaf, pattern.as_ref())))
        .collect();
    let mut draws = Vec::with_capacity(pending.len() * 2);
    let mut scissor = None;
    let mut clip_index = None;
    for ((((draw, pattern), inner), shadow), filtered) in
        pending.iter().zip(&patterns).zip(&inner).zip(&shadows).zip(&filtered)
    {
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
        if let (Leaf::Shadow(leaf), Some(shadow)) = (&draw.leaf, shadow) {
            leaf.push_draws(shadow, glyphs.atlas(), &mut draws);
            continue;
        }
        if let Some(filtered) = filtered {
            draws.push(Draw::DrawFiltered(filtered));
            continue;
        }
        if let Leaf::Masks {
            masks,
            color,
            blend_mode,
        } = &draw.leaf
        {
            draws.extend(masks.iter().map(|mask| Draw::DrawMask {
                atlas: glyphs.atlas_of(mask.format),
                location: mask.location,
                x: mask.x,
                y: mask.y,
                color: *color,
                opacity: 1.0,
                blend_mode: *blend_mode,
            }));
            continue;
        }
        draws.push(match inner {
            Some(inner) => Draw::Layered(inner),
            None => leaf_draw(&draw.leaf, pattern.as_ref()),
        });
    }
    composition.render(&texture, &draws);
    drop(draws);
    drop(filtered);
    drop(graphs);
    drop(glyphs);
    for draw in pending {
        match &draw.leaf {
            Leaf::Image {
                texture,
                is_layer: true,
                ..
            }
            | Leaf::Filtered {
                layer: texture,
                spares_layer: true,
                ..
            } => composition.spare_texture(texture.clone()),
            _ => {}
        }
    }
    if layer.is_none() {
        GpuComposition::canvas_texture_written(surface, bounds);
    }
}

/// The draw of the renderer for a leaf other than masks.
fn leaf_draw<'a>(leaf: &'a Leaf, pattern: Option<&'a compositor_renderer::Pattern<'a>>) -> Draw<'a> {
    match leaf {
        Leaf::Shape(shape) => shape.as_draw(pattern),
        Leaf::Ring(ring) => Draw::FillRoundedRectRing(ring),
        Leaf::Image {
            texture,
            source,
            destination,
            transform,
            filter,
            opacity,
            blend_mode,
            ..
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
        Leaf::Masks { .. } | Leaf::Shadow(_) | Leaf::Filtered { .. } => {
            unreachable!("masks, shadows and filtered layers are drawn apart")
        }
    }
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

/// The color that a filter graph of color nodes alone makes of a color, where the graph leaves transparent pixels so.
/// None for any other graph.
fn filtered_color(graph: &FilterGraph<'_>, color: Color) -> Option<Color> {
    let mut value = [color.red(), color.green(), color.blue(), color.alpha()].map(|channel| f32::from(channel) / 255.0);
    for (index, node) in graph.nodes.iter().enumerate() {
        let follows = |input: FilterInput| match input {
            FilterInput::Source => index == 0,
            FilterInput::Node(previous) => previous + 1 == index,
        };
        match *node {
            FilterNode::ColorMatrix { input, matrix } if follows(input) && matrix[19] <= 0.0 => {
                let [r, g, b, a] = value;
                value = std::array::from_fn(|row| {
                    let m = &matrix[row * 5..row * 5 + 5];
                    (m[0] * r + m[1] * g + m[2] * b + m[3] * a + m[4]).clamp(0.0, 1.0)
                });
            }
            FilterNode::ColorTable {
                input,
                red,
                green,
                blue,
                alpha,
            } if follows(input) && alpha.is_none_or(|table| table[0] == 0) => {
                let tables = [red, green, blue, alpha];
                for (channel, table) in value.iter_mut().zip(tables) {
                    if let Some(table) = table {
                        let level = (*channel * 255.0 + 0.5).floor().clamp(0.0, 255.0) as usize;
                        *channel = f32::from(table[level]) / 255.0;
                    }
                }
            }
            _ => return None,
        }
    }
    let [r, g, b, a] = value.map(|channel| (channel * 255.0 + 0.5).floor().clamp(0.0, 255.0) as u8);
    Some(Color::from_rgba(r, g, b, a))
}

/// The drop shadow alone of the shadow of a draw, as the Skia player makes its layer: the offset and the blur in pixels
/// of the canvas, with a sigma of half the blur. The renderer moves the shadow by whole pixels, where Skia moves it by
/// the fraction too, which a blur of less than a pixel leaves visible. With `splits_offset`, the node moves by the whole
/// pixels of the offset, and its fraction is answered, by which the draw moves into its layer. Else a shadow whose
/// offset has a fraction and whose blur is less than a pixel is refused.
fn shadow_node(
    compositing: &Canvas2DCompositing,
    splits_offset: bool,
) -> Result<(FilterNode<'static>, [f32; 2]), Reason> {
    let shadow = compositing.shadow;
    let sigma = shadow.blur / 2.0;
    if !(shadow.offset_x.is_finite() && shadow.offset_y.is_finite() && sigma.is_finite() && sigma >= 0.0)
        || sigma > filter_graphs::LARGEST_MEASURED_SIGMA
    {
        return Err(Reason::Shadow);
    }
    let whole_offset = shadow.offset_x == shadow.offset_x.round() && shadow.offset_y == shadow.offset_y.round();
    let (dx, dy, fraction) = if splits_offset {
        let (dx, dy) = (shadow.offset_x.floor(), shadow.offset_y.floor());
        (dx, dy, [shadow.offset_x - dx, shadow.offset_y - dy])
    } else if !whole_offset && sigma < 1.0 {
        return Err(Reason::Shadow);
    } else {
        (shadow.offset_x, shadow.offset_y, [0.0, 0.0])
    };
    let node = FilterNode::DropShadowOnly {
        input: FilterInput::Source,
        dx,
        dy,
        sigma_x: sigma,
        sigma_y: sigma,
        color: GpuColor::from_argb(shadow.color.0),
    };
    Ok((node, fraction))
}

/// What Skia reads around the blur of a drop shadow on an axis: 3 sigmas, rounded up.
fn shadow_reach(sigma: f32) -> i64 {
    if sigma > 0.0 {
        (3.0 * f64::from(sigma)).ceil().min(1e6) as i64
    } else {
        0
    }
}

fn union_of_edges(a: [i64; 4], b: [i64; 4]) -> [i64; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn intersection_of_edges(a: [i64; 4], b: [i64; 4]) -> Option<[i64; 4]> {
    let edges = [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])];
    (edges[0] < edges[2] && edges[1] < edges[3]).then_some(edges)
}

/// The rect of the edges (left, top, right, bottom), within the range of rects of pixels.
fn rect_of_edges(edges: [i64; 4]) -> IntRect {
    let fit = |value: i64| value.clamp(i64::from(i32::MIN / 4), i64::from(i32::MAX / 4)) as i32;
    let (left, top) = (fit(edges[0]), fit(edges[1]));
    IntRect::new(left, top, fit(edges[2]) - left, fit(edges[3]) - top)
}

/// The kind of a draw that draws nothing, for the counters.
fn draw_kind_of(command_type: DisplayListCommandType) -> NativeKind {
    match command_type {
        DisplayListCommandType::Canvas2DFillPath => NativeKind::FillPath,
        DisplayListCommandType::Canvas2DStrokePath => NativeKind::StrokePath,
        DisplayListCommandType::Canvas2DDrawGlyphRuns => NativeKind::Text,
        DisplayListCommandType::Canvas2DDrawImageFrame => NativeKind::DrawImage,
        DisplayListCommandType::Canvas2DDrawVideoFrame => NativeKind::DrawVideo,
        DisplayListCommandType::Canvas2DDrawCanvas => NativeKind::DrawCanvas,
        _ => NativeKind::FillPath,
    }
}

/// The dashes of a stroke, or none where Skia makes no dashes of the array, as of an array that it does not take.
fn dashes_of(stroke: &Canvas2DStrokePath, payload: &[u8]) -> Result<Vec<f32>, Reason> {
    let dash_array: Vec<f32> = span_bytes(payload, stroke.dash_array)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_ne_bytes(*bytes))
        .collect();
    let has_dashes = dash_array.len() >= 2
        && dash_array.len().is_multiple_of(2)
        && dash_array.iter().all(|length| length.is_finite() && *length >= 0.0)
        && dash_array.iter().sum::<f32>() > 0.0;
    if has_dashes && !stroke.dash_offset.is_finite() {
        return Err(Reason::StrokeGeometry);
    }
    Ok(if has_dashes { dash_array } else { Vec::new() })
}

/// How a draw into memory blends, see canvas_memory_draws.rs: source-over or copy, without a shadow or a filter. None for
/// any other compositing.
fn memory_blend(compositing: &Canvas2DCompositing) -> Option<MemoryBlend> {
    if compositing.has_shadow || compositing.has_filter || !(0.0..=1.0).contains(&compositing.global_alpha) {
        return None;
    }
    match compositing.compositing_and_blending_operator {
        CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver => {
            Some(MemoryBlend::SourceOver)
        }
        CompositingAndBlendingOperator::Copy => Some(MemoryBlend::Copy),
        _ => None,
    }
}

/// The pixels of a rect under a matrix that scales and translates, where its edges land on whole pixels. None for any
/// other rect or matrix.
fn whole_pixels_of(matrix: AffineTransform, rect: FloatRect) -> Option<IntRect> {
    if !is_scale_translate(matrix) {
        return None;
    }
    let mapped = map_rect(matrix, [rect.x, rect.y, rect.right(), rect.bottom()]);
    if !mapped
        .iter()
        .all(|edge| edge.is_finite() && *edge == edge.floor() && edge.abs() < 1e9)
    {
        return None;
    }
    Some(IntRect::new(
        mapped[0] as i32,
        mapped[1] as i32,
        (mapped[2] - mapped[0]) as i32,
        (mapped[3] - mapped[1]) as i32,
    ))
}

/// The draw into memory of a coverage of a path in the premultiplied color, within the clip. None draws nothing.
fn memory_coverage_draw(
    coverage: Option<Rc<compositor_renderer::Coverage>>,
    color: [u8; 4],
    clip: IntRect,
) -> MemoryDraw {
    let rect = coverage.as_ref().map_or(IntRect::default(), |coverage| {
        let region = coverage.clip();
        IntRect::new(region.x, region.y, region.width, region.height).intersected(clip)
    });
    MemoryDraw {
        rect,
        source: match coverage {
            Some(coverage) => MemorySource::Coverage { coverage, color },
            None => MemorySource::Color([0; 4]),
        },
        blend: MemoryBlend::SourceOver,
        cleared: IntRect::default(),
    }
}

/// Where an image draw maps the texels of its source rect one for one onto whole pixels, under a matrix that scales by
/// positive factors and translates: the pixels of the destination and the texels of the source. None for any other.
fn texel_for_pixel(matrix: AffineTransform, source: FloatRect, destination: FloatRect) -> Option<(IntRect, IntRect)> {
    if !(matrix.a() > 0.0 && matrix.d() > 0.0) || destination.width <= 0.0 || destination.height <= 0.0 {
        return None;
    }
    let texels = whole_pixels_of(AffineTransform::identity(), source)?;
    let pixels = whole_pixels_of(matrix, destination)?;
    (texels.x >= 0 && texels.y >= 0 && texels.width == pixels.width && texels.height == pixels.height)
        .then_some((pixels, texels))
}

/// Whether pixels in the color space are in that of a canvas whose map to XYZ D50 is `to_xyz_d50`, None for sRGB.
fn is_in_color_space(color_space: &crate::raster_host::FfiColorSpace, to_xyz_d50: Option<[[f32; 3]; 3]>) -> bool {
    let same_matrix = |matrix: [[f32; 3]; 3]| {
        color_space
            .to_xyz_d50
            .iter()
            .flatten()
            .zip(matrix.iter().flatten())
            .all(|(a, b)| (a - b).abs() < 1e-4)
    };
    let parametric_srgb_curve = color_space.kind == ColorSpaceKind::Parametric && has_srgb_curve(&color_space.transfer);
    match to_xyz_d50 {
        None => {
            color_space.kind == ColorSpaceKind::Srgb
                || (parametric_srgb_curve
                    && same_matrix(compositor_renderer::srgb_to_xyz_d50().map(|row| row.map(|value| value as f32))))
        }
        Some(to_xyz_d50) => parametric_srgb_curve && same_matrix(to_xyz_d50),
    }
}

/// The bytes of the rows of a rect of pixels whose rows are `stride` bytes apart.
fn copy_rows(pixels: &[u8], stride: usize, rect: IntRect) -> Vec<u8> {
    let row_size = rect.width.max(0) as usize * 4;
    let mut bytes = Vec::with_capacity(row_size * rect.height.max(0) as usize);
    for y in 0..rect.height.max(0) as usize {
        let start = (rect.y as usize + y) * stride + rect.x as usize * 4;
        bytes.extend_from_slice(&pixels[start..start + row_size]);
    }
    bytes
}

/// Writes rows of a rect, as `copy_rows()` gives them, into pixels whose rows are `stride` bytes apart.
fn write_rows(pixels: &mut [u8], stride: usize, rect: IntRect, bytes: &[u8]) {
    let row_size = rect.width.max(0) as usize * 4;
    for (y, row) in bytes
        .chunks_exact(row_size.max(1))
        .take(rect.height.max(0) as usize)
        .enumerate()
    {
        let start = (rect.y as usize + y) * stride + rect.x as usize * 4;
        pixels[start..start + row_size].copy_from_slice(row);
    }
}

/// Why a draw cannot be drawn natively, as far as the command tells, or None where it can. A filter or a shadow draws
/// through a layer where the direct draws do not take it, see `CanvasPlayer::draw_through_layer()`.
fn plan_draw(command_type: DisplayListCommandType, state: &DrawState) -> Option<Reason> {
    match command_type {
        DisplayListCommandType::Canvas2DFillPath
        | DisplayListCommandType::Canvas2DStrokePath
        | DisplayListCommandType::Canvas2DDrawImageFrame
        | DisplayListCommandType::Canvas2DDrawCanvas
        | DisplayListCommandType::Canvas2DDrawVideoFrame
        | DisplayListCommandType::Canvas2DDrawGlyphRuns
        | DisplayListCommandType::Canvas2DClearRect => state.clip_fallback,
        DisplayListCommandType::Canvas2DPutImageFrame | DisplayListCommandType::Canvas2DClearCanvas => None,
        _ => Some(Reason::Geometry),
    }
}

/// The compositing of a draw that has one.
fn compositing_of(command_type: DisplayListCommandType, payload: &[u8]) -> Option<Canvas2DCompositing> {
    Some(match command_type {
        DisplayListCommandType::Canvas2DFillPath => read_command::<Canvas2DFillPath>(payload).compositing,
        DisplayListCommandType::Canvas2DStrokePath => read_command::<Canvas2DStrokePath>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawGlyphRuns => read_command::<Canvas2DDrawGlyphRuns>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawImageFrame => read_command::<Canvas2DDrawImageFrame>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawCanvas => read_command::<Canvas2DDrawCanvas>(payload).compositing,
        DisplayListCommandType::Canvas2DDrawVideoFrame => read_command::<Canvas2DDrawVideoFrame>(payload).compositing,
        _ => return None,
    })
}

/// A copy of the payload of a draw whose compositing `change` changes. The data that the payload holds stays at its
/// place, as a payload is a copy of its command followed by that data.
fn payload_with_compositing(
    command_type: DisplayListCommandType,
    payload: &[u8],
    change: impl FnOnce(&mut Canvas2DCompositing),
) -> Option<Vec<u8>> {
    fn changed<C: Copy>(payload: &[u8], change: impl FnOnce(&mut C)) -> Vec<u8> {
        let mut command = read_command::<C>(payload);
        change(&mut command);
        let mut copy = payload.to_vec();
        // SAFETY: The copy holds at least one command, as `read_command()` checked, and the command is `Copy`.
        unsafe { std::ptr::write_unaligned(copy.as_mut_ptr().cast::<C>(), command) };
        copy
    }
    Some(match command_type {
        DisplayListCommandType::Canvas2DFillPath => {
            changed::<Canvas2DFillPath>(payload, |command| change(&mut command.compositing))
        }
        DisplayListCommandType::Canvas2DStrokePath => {
            changed::<Canvas2DStrokePath>(payload, |command| change(&mut command.compositing))
        }
        DisplayListCommandType::Canvas2DDrawGlyphRuns => {
            changed::<Canvas2DDrawGlyphRuns>(payload, |command| change(&mut command.compositing))
        }
        DisplayListCommandType::Canvas2DDrawImageFrame => {
            changed::<Canvas2DDrawImageFrame>(payload, |command| change(&mut command.compositing))
        }
        DisplayListCommandType::Canvas2DDrawCanvas => {
            changed::<Canvas2DDrawCanvas>(payload, |command| change(&mut command.compositing))
        }
        DisplayListCommandType::Canvas2DDrawVideoFrame => {
            changed::<Canvas2DDrawVideoFrame>(payload, |command| change(&mut command.compositing))
        }
        _ => return None,
    })
}

/// Why the shadow of a draw cannot be drawn natively: only fills and strokes with source-over and a paint of one
/// alpha, and text with source-over and an offset of whole pixels, cast native shadows.
fn shadow_fallback(command_type: DisplayListCommandType, payload: &[u8]) -> Option<Reason> {
    let source_over = |compositing: &Canvas2DCompositing| {
        matches!(
            compositing.compositing_and_blending_operator,
            CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver
        )
    };
    let usable = match command_type {
        DisplayListCommandType::Canvas2DFillPath | DisplayListCommandType::Canvas2DStrokePath => {
            let (compositing, paint) = if command_type == DisplayListCommandType::Canvas2DFillPath {
                let fill = read_command::<Canvas2DFillPath>(payload);
                (fill.compositing, fill.paint)
            } else {
                let stroke = read_command::<Canvas2DStrokePath>(payload);
                (stroke.compositing, stroke.paint)
            };
            let one_alpha = match paint.kind {
                Canvas2DPaintKind::Color => true,
                Canvas2DPaintKind::Pattern => false,
                _ => paint_is_opaque(&paint, payload),
            };
            source_over(&compositing) && one_alpha
        }
        DisplayListCommandType::Canvas2DDrawGlyphRuns => {
            let draw = read_command::<Canvas2DDrawGlyphRuns>(payload);
            let shadow = draw.compositing.shadow;
            source_over(&draw.compositing)
                && draw.paint.kind == Canvas2DPaintKind::Color
                && shadow.offset_x == shadow.offset_x.round()
                && shadow.offset_y == shadow.offset_y.round()
                && shadow.offset_x.abs() < 1e6
                && shadow.offset_y.abs() < 1e6
        }
        _ => false,
    };
    (!usable).then_some(Reason::Shadow)
}

/// The color of a shadow, with its alpha times the alpha of the draw that casts it, as the Skia player multiplies them
/// in floats.
fn shadow_color(color: Color, alpha_of_draw: f32) -> GpuColor {
    let alpha = (f32::from(color.alpha()) * alpha_of_draw).round().clamp(0.0, 255.0) as u32;
    GpuColor::from_argb((color.0 & 0x00ff_ffff) | (alpha << 24))
}

/// Whether glyph masks can draw the text: text in a color, under a matrix that scales by positive factors and
/// translates. Other text fills the outlines of its glyphs, see `CanvasPlayer::glyph_outlines()`.
fn takes_masks(draw: &Canvas2DDrawGlyphRuns, state: &DrawState) -> bool {
    let matrix = state.matrix;
    let upright = is_scale_translate(matrix) && matrix.a() > 0.0 && matrix.d() > 0.0;
    let scale = draw.horizontal_scale;
    draw.paint.kind == Canvas2DPaintKind::Color && upright && scale.is_finite() && scale > 0.0
}

/// The blend mode of the renderer for an operator of the canvas, see the module comment. The operators that change
/// the pixels outside the shape draw as a layer, see `is_layered()`. The renderer blends clear, plus-lighter and
/// plus-darker as the blenders that the Skia player makes of them. An image draws as a layer only with copy, so the other
/// operators that change the pixels outside the shape draw an image as the pattern of a rect, see
/// `CanvasPlayer::push_image()`.
fn native_blend_mode(operator: CompositingAndBlendingOperator) -> BlendMode {
    shape_draws::blend_mode_of_operator(operator)
}

/// Whether a draw with the blend mode changes the pixels outside its shape: copy, source-in, source-out,
/// destination-in and destination-atop, which the Skia player draws as a layer.
fn is_layered(blend_mode: BlendMode) -> bool {
    matches!(
        blend_mode,
        BlendMode::Source
            | BlendMode::SourceIn
            | BlendMode::SourceOut
            | BlendMode::DestinationIn
            | BlendMode::DestinationAtop
    )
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

/// The most lines of a stroke that `separate_lines_of()` gives.
const MOST_SEPARATE_LINES: usize = 4096;

/// The lines of a path of at least two subpaths that are each one line with a length, from a move to a line, which the
/// stroke draws as turned rects, see `CanvasPlayer::stroke_lines_in_layer()`. A subpath without length is left out,
/// as Skia prunes it. None for any other path. Lines that lie on each other are drawn as other strokes: in a layer,
/// the pixels at their edges would get more coverage than one of them.
fn separate_lines_of(path: &Path) -> Option<Vec<(FloatPoint, FloatPoint)>> {
    let verbs = path.verbs();
    let points = path.points();
    if verbs.len() < 4 || !verbs.len().is_multiple_of(2) || verbs.len() / 2 > MOST_SEPARATE_LINES {
        return None;
    }
    let mut lines = Vec::with_capacity(verbs.len() / 2);
    for (pair, ends) in verbs.as_chunks::<2>().0.iter().zip(points.as_chunks::<2>().0) {
        if *pair != [PathVerb::Move, PathVerb::Line] {
            return None;
        }
        let (from, to) = (ends[0], ends[1]);
        if !(from.x.is_finite() && from.y.is_finite() && to.x.is_finite() && to.y.is_finite()) {
            return None;
        }
        if from != to {
            lines.push((from, to));
        }
    }
    (points.len() == verbs.len()).then_some(lines)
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

/// The bytes of the path without its segments that have no length, and without the subpaths that are left with no
/// segment, as the Skia player prunes a path before it strokes it, see Canvas2DCommandPlayer.cpp. None where the path
/// has more points or weights than its verbs take.
fn pruned_for_stroking(path: &Path) -> Option<Vec<u8>> {
    let (verbs, points, weights) = (path.verbs(), path.points(), path.conic_weights());
    let mut kept_verbs = Vec::with_capacity(verbs.len());
    let mut kept_points = Vec::with_capacity(points.len());
    let mut kept_weights = Vec::new();
    let (mut next_point, mut next_weight) = (0, 0);
    let mut current = FloatPoint { x: 0.0, y: 0.0 };
    let mut subpath_has_segments = false;
    for &verb in verbs {
        let count = verb.stored_point_count();
        let stored = points.get(next_point..next_point + count)?;
        next_point += count;
        let weight = if verb == PathVerb::Conic {
            next_weight += 1;
            Some(*weights.get(next_weight - 1)?)
        } else {
            None
        };
        match verb {
            PathVerb::Move => {
                current = stored[0];
                subpath_has_segments = false;
            }
            PathVerb::Close => {
                if subpath_has_segments {
                    kept_verbs.push(PathVerb::Close);
                }
                subpath_has_segments = false;
            }
            _ => {
                let start = current;
                current = stored[count - 1];
                if stored.iter().all(|point| *point == start) {
                    continue;
                }
                if !subpath_has_segments {
                    kept_verbs.push(PathVerb::Move);
                    kept_points.push(start);
                    subpath_has_segments = true;
                }
                kept_verbs.push(verb);
                kept_points.extend_from_slice(stored);
                kept_weights.extend(weight);
            }
        }
    }
    // The bytes of libgfx_rust::path::encoding: a version, the fill rule, two zero bytes, the counts, the verbs padded to
    // four bytes, the points and the weights, all little-endian.
    let serialized = path.serialize_to_bytes();
    let mut bytes = Vec::with_capacity(16 + kept_verbs.len().next_multiple_of(4) + kept_points.len() * 8);
    bytes.extend_from_slice(serialized.get(..4)?);
    for count in [kept_verbs.len(), kept_points.len(), kept_weights.len()] {
        bytes.extend_from_slice(&u32::try_from(count).ok()?.to_le_bytes());
    }
    bytes.extend(kept_verbs.iter().map(|verb| *verb as u8));
    bytes.resize(16 + kept_verbs.len().next_multiple_of(4), 0);
    for point in &kept_points {
        bytes.extend_from_slice(&point.x.to_le_bytes());
        bytes.extend_from_slice(&point.y.to_le_bytes());
    }
    for weight in &kept_weights {
        bytes.extend_from_slice(&weight.to_le_bytes());
    }
    Some(bytes)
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

/// The color in sRGB of a color in the color space whose map to XYZ D50 is `to_xyz_d50` and whose curve is that of
/// sRGB, or linear, cut to the gamut of sRGB.
fn color_in_srgb(color: Color, to_xyz_d50: [[f32; 3]; 3], linear: bool) -> Color {
    let decode = |channel: u8| {
        let value = f64::from(channel) / 255.0;
        if linear {
            value
        } else if value <= 0.04045 {
            value / 12.92
        } else {
            ak::math::pow((value + 0.055) / 1.055, 2.4)
        }
    };
    let encode = |value: f64| {
        let value = value.clamp(0.0, 1.0);
        let encoded = if value <= 0.003_130_8 {
            value * 12.92
        } else {
            1.055 * ak::math::pow(value, 1.0 / 2.4) - 0.055
        };
        (encoded * 255.0).round().clamp(0.0, 255.0) as u8
    };
    let linear = [decode(color.red()), decode(color.green()), decode(color.blue())];
    let xyz: [f64; 3] = std::array::from_fn(|row| (0..3).map(|k| f64::from(to_xyz_d50[row][k]) * linear[k]).sum());
    let srgb = compositor_renderer::srgb_to_xyz_d50();
    let Some(inverse) = crate::surfaces::gpu_composition::invert3(&srgb) else {
        return color;
    };
    let rgb: [f64; 3] = std::array::from_fn(|row| (0..3).map(|k| inverse[row][k] * xyz[k]).sum());
    Color::from_rgba(encode(rgb[0]), encode(rgb[1]), encode(rgb[2]), color.alpha())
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
