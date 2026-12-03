/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A painter that draws what it can through wgpu and has Skia draw the rest, with the pixels that Skia alone makes.
//!
//! The painter keeps a shadow: a Skia painter on a scratch surface in memory, of the size of the target, which is
//! transparent where nothing is pending in it. paint_classes.rs gives each call one of five classes:
//!
//! 1. The shadow takes every call of the state, so that its canvas holds the true matrix and clip at every moment, and
//!    it answers every query. So the replay decides as it does without the GPU.
//! 2. A native leaf does not go to the shadow. It goes to the list of GPU draws of the target, with the matrix and the
//!    clip that the canvas of the shadow holds.
//! 3. A self-contained fallback goes to the shadow, which draws it into the scratch. Before the next GPU draw, before a
//!    native layer opens or closes, and at the end of the paint, the scratch is cut: the part that holds pixels is
//!    uploaded and drawn over the target with source-over, and set back to transparent in memory. Skia drew into a
//!    transparent scratch what it would draw over the target, so source-over of the scratch gives the same pixels.
//! 4. A destination-reading fallback needs the true pixels below it. The scratch is cut, the GPU draws run, and the
//!    pixels of the target are read back into the scratch. Skia then draws over them, the result replaces those pixels
//!    of the target, and the scratch is set back to transparent.
//! 5. A native layer gets a texture of its own, which the GPU draws inside go to, and which is drawn into its parent
//!    with the opacity when the layer closes. The shadow opens the same layer, so that Skia draws what falls back inside
//!    it at the same pixels as without the GPU. Cuts and destination reads then take the pixels of that layer, and the
//!    layer is transparent when it closes, so it leaves the scratch below as it was.
//!
//! A fallback that opens something, such as a layer, makes a range: every call goes to the shadow until the call that
//! closes it. A self-contained range that draws in place, such as a vector image, can hold a call that reads the
//! destination. The range then reads the target back at that call, and replaces the pixels of its bound at its end.
//!
//! Ranges are not cut, so the only Skia layers open at a cut are those of native layers, and the cut takes the
//! innermost one, which is where Skia draws.

use crate::raster_host::{FfiCanvasState, FfiGlyphRun, GlyphRunDrawing, PaintingResources};
use crate::surfaces::glyph_masks::{GLYPH_RECORD_SIZE, MOST_GLYPHS_OF_A_RUN, PlacedMask, RunFallback, RunToPlace};
use crate::surfaces::gpu_composition::{self, Fallback as SurfaceFallback, GpuComposition, GpuSide};
use crate::surfaces::image_draws::{self, ImageDraw, ImageShape};
use crate::surfaces::image_textures::ImageFallback;
use crate::surfaces::paint_classes::{Bound, Class, Fallback, class_of};
use crate::surfaces::painter_calls::{self, Answer, CALL_ROW_COUNT, Call, CallHandler, Isolation, row_name};
use crate::surfaces::painter_differential::Reference;
use crate::surfaces::painting_surface::PaintingSurface;
use compositor_renderer::{
    Atlas, BlendMode, Color as GpuColor, Draw, Filter, Rect, SourceConstraint, Texture, Tiling, Transform,
};
use libcompositing_rust::display_list::commands::{
    DisplayListCommandType, DrawCanvas, DrawGlyphRun, DrawRepeatedDecodedImageFrame, DrawScaledDecodedImageFrame,
    DrawTiledDecodedImageFrame, PaintCaret, ReplayLayer,
};
use libcompositing_rust::host::FfiRasterPainter;
use libgfx_rust::{
    Color, CompositingAndBlendingOperator, FloatMatrix4x4, FloatRect, GlyphRunOrientation, IntRect, IntSize,
};
use std::fmt::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// How far antialiasing and the rounding of glyphs can reach past the bounds of a draw, in pixels of the target.
const BOUND_MARGIN: i32 = 3;

/// A surface in memory that the shadow paints into, and the texture that cuts of it are uploaded to.
pub struct Scratch {
    pub surface: Rc<PaintingSurface>,
    pub cut_texture: Texture,
}

/// The draws of one target that wait for the next render.
pub struct DrawList {
    pub target: Texture,
    draws: Vec<ListedDraw>,
    scissor: Option<IntRect>,
    /// The rects of the cut texture that the draws read.
    cut_regions: Vec<IntRect>,
    /// The masks that the glyph runs of the list draw.
    glyph_masks: Vec<PlacedMask>,
    /// The image draws of the list.
    images: Vec<ImageDraw>,
    /// Textures of native layers that the draws read, which go back to the spares once the draws ran.
    pub textures_to_release: Vec<Texture>,
}

impl DrawList {
    pub fn new(target: Texture) -> Self {
        Self {
            target,
            draws: Vec::new(),
            scissor: None,
            cut_regions: Vec::new(),
            glyph_masks: Vec::new(),
            images: Vec::new(),
            textures_to_release: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.draws.is_empty()
    }

    fn push(&mut self, scissor: IntRect, draw: ListedDraw) {
        if self.scissor != Some(scissor) {
            self.draws.push(ListedDraw::Scissor(scissor));
            self.scissor = Some(scissor);
        }
        self.draws.push(draw);
    }

    fn push_glyphs(&mut self, scissor: IntRect, color: GpuColor, masks: &[PlacedMask]) {
        let start = self.glyph_masks.len();
        self.glyph_masks.extend_from_slice(masks);
        self.push(
            scissor,
            ListedDraw::Glyphs {
                color,
                masks: start..self.glyph_masks.len(),
            },
        );
    }

    fn push_images(&mut self, scissor: IntRect, images: &[ImageDraw]) {
        let start = self.images.len();
        self.images.extend_from_slice(images);
        self.push(scissor, ListedDraw::Images(start..self.images.len()));
    }

    /// The draws for the renderer, which borrow the textures of the list and the atlas of glyph masks.
    pub fn draws<'a>(&'a self, glyph_atlas: &'a Atlas) -> Vec<Draw<'a>> {
        let mut draws = Vec::with_capacity(self.draws.len());
        for draw in &self.draws {
            match draw {
                ListedDraw::Glyphs { color, masks } => {
                    draws.extend(self.glyph_masks[masks.clone()].iter().map(|mask| Draw::DrawMask {
                        atlas: glyph_atlas,
                        location: mask.location,
                        x: mask.x,
                        y: mask.y,
                        color: *color,
                        opacity: 1.0,
                    }));
                }
                ListedDraw::Images(range) => draws.extend(self.images[range.clone()].iter().map(ImageDraw::as_draw)),
                draw => draws.push(draw.as_draw()),
            }
        }
        draws
    }

    /// Forgets the draws after they ran. Answers the textures that they no longer read.
    pub fn did_render(&mut self) -> Vec<Texture> {
        self.draws.clear();
        self.scissor = None;
        self.cut_regions.clear();
        self.glyph_masks.clear();
        self.images.clear();
        std::mem::take(&mut self.textures_to_release)
    }
}

/// A draw in a list, which holds the textures that it reads.
enum ListedDraw {
    Scissor(IntRect),
    /// Makes the pixels transparent. As the first draw of a list, this applies to the whole target.
    Clear,
    Fill {
        rect: IntRect,
        color: GpuColor,
        blend_mode: BlendMode,
    },
    /// Boxed, as the handles of the texture make it much larger than the other draws.
    Texture(Box<TextureDraw>),
    /// The masks of a glyph run in `DrawList::glyph_masks`, in the color of the run.
    Glyphs {
        color: GpuColor,
        masks: std::ops::Range<usize>,
    },
    /// Draws in `DrawList::images`.
    Images(std::ops::Range<usize>),
}

struct TextureDraw {
    texture: Texture,
    source: Rect,
    destination: Rect,
    transform: Transform,
    filter: Filter,
    opacity: f32,
}

impl ListedDraw {
    fn as_draw(&self) -> Draw<'_> {
        match self {
            Self::Scissor(rect) => Draw::SetScissor(Some(to_gpu_int_rect(*rect))),
            Self::Clear => Draw::Clear(GpuColor::default()),
            Self::Fill {
                rect,
                color,
                blend_mode,
            } => Draw::FillRect {
                rect: to_gpu_rect(rect.to_float()),
                transform: Transform::IDENTITY,
                paint: (*color).into(),
                blend_mode: *blend_mode,
                antialias: false,
            },
            Self::Texture(draw) => Draw::DrawTexture {
                texture: &draw.texture,
                source: draw.source,
                destination: draw.destination,
                transform: draw.transform,
                filter: draw.filter,
                opacity: draw.opacity,
                blend_mode: BlendMode::SourceOver,
            },
            Self::Glyphs { .. } | Self::Images(_) => {
                unreachable!("DrawList::draws() draws the masks of glyph runs and the images")
            }
        }
    }
}

/// What a native leaf draws.
enum NativeDraw {
    Draw(ListedDraw),
    /// The masks of a glyph run, which `GpuPainter::glyph_masks` holds, in the color of the run.
    Glyphs(GpuColor),
    /// The draws in `GpuPainter::image_draws`.
    Images,
}

/// The draws of a painter that is open: in the list of its target, and in that of each native layer that is open,
/// innermost last.
pub struct PainterLists {
    pub target: Rc<PaintingSurface>,
    pub lists: Vec<DrawList>,
}

impl PainterLists {
    fn current(&mut self) -> &mut DrawList {
        self.lists.last_mut().expect("a painter has the list of its target")
    }
}

/// What is open outside ranges, innermost last.
enum Open {
    /// A clip or a transform, which only the shadow holds.
    State,
    /// Boxed, so that a clip or a transform stays small.
    NativeLayer(Box<NativeLayer>),
}

struct NativeLayer {
    bounds: IntRect,
    opacity: f32,
    texture: Texture,
}

/// Calls that all go to the shadow, from the call that opened something to the call that closes it.
struct Range {
    /// What the calls in the range opened and did not close yet, outermost first.
    open: Vec<Isolation>,
    /// The pixels the range can draw into.
    bound: IntRect,
    /// Set once the shadow draws over the pixels of the target.
    destination: Option<DestinationRead>,
}

#[derive(Clone, Copy)]
struct DestinationRead {
    /// What the shadow can change, which replaces those pixels of the target at the end.
    writes: IntRect,
    /// What was read back into the scratch, which is set back to transparent at the end.
    reads: IntRect,
}

/// Why a paint went to Skia whole, without a painter of the GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WholeSkiaPaint {
    /// Skia can draw LCD text, which takes the colors below it into account.
    LcdText,
    /// The matrix of the target does more than scale and translate, or its clip is not one rect.
    TargetState,
    /// The target cannot have a texture.
    NoTexture,
    /// No scratch surface could be made.
    NoScratch,
}

impl WholeSkiaPaint {
    pub const ALL: [Self; 4] = [Self::LcdText, Self::TargetState, Self::NoTexture, Self::NoScratch];

    fn name(self) -> &'static str {
        match self {
            Self::LcdText => "lcd_text",
            Self::TargetState => "target_state",
            Self::NoTexture => "no_texture",
            Self::NoScratch => "no_scratch",
        }
    }
}

/// Why a call that the GPU can draw went to the shadow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LeafFallback {
    ClipNotRect,
    /// The matrix does more than scale and translate.
    Matrix,
    /// The draw is not at whole pixels, or not at the size of its source, where Skia rounds or filters otherwise.
    Geometry,
    /// The draw holds a shape that the GPU does not draw, as the outline of a scrollbar thumb.
    Shape,
    /// The surface drawn cannot have a texture.
    SourceTexture,
    /// The surface drawn is the target of a painter that is open.
    SourceIsTarget,
    /// Skia strokes the outlines of the glyphs.
    TextStroke,
    /// The run is vertical, which Skia draws under a rotation.
    TextVertical,
    /// Skia draws the glyphs with LCD antialiasing.
    TextLcd,
    /// The font has glyphs in color.
    TextColorGlyphs,
    /// The glyphs are so large that Skia draws them as paths.
    TextPaths,
    /// The host does not hold the font of the run.
    TextFont,
    /// Skia places the glyphs in a way that was not measured.
    TextPlacement,
    /// The run has more glyphs than Skia draws.
    TextGlyphCount,
    /// A glyph has no mask that the atlas can hold.
    TextMask,
    /// The context holds no such image frame.
    ImageMissing,
    /// The pixels of the image are not 8-bit BGRA or BGRx.
    ImageFormat,
    /// Skia changes the color space of the pixels of the image.
    ImageColorSpace,
    /// The image is larger than a texture can be, or than the share of the budget that one image may take.
    ImageTooLarge,
    ImageTextureCreationFailed,
    /// Skia filters the image for force dark.
    ImageForceDark,
    /// The image blends with an operator other than source-over and copy.
    ImageOperator,
    /// The image blends with a backdrop color first.
    ImageBackdrop,
    /// The copies of a tiled image are not at whole pixels, where Skia filters them twice.
    ImageFractionalTiles,
    /// A tiled image has more copies than the GPU draws.
    ImageTileCount,
    /// An image without filtering is not drawn at its own size at whole pixels, where Skia and the GPU can pick other
    /// texels where two texels meet.
    ImageNearestScaled,
}

impl LeafFallback {
    const ALL: [Self; 26] = [
        Self::ClipNotRect,
        Self::Matrix,
        Self::Geometry,
        Self::Shape,
        Self::SourceTexture,
        Self::SourceIsTarget,
        Self::TextStroke,
        Self::TextVertical,
        Self::TextLcd,
        Self::TextColorGlyphs,
        Self::TextPaths,
        Self::TextFont,
        Self::TextPlacement,
        Self::TextGlyphCount,
        Self::TextMask,
        Self::ImageMissing,
        Self::ImageFormat,
        Self::ImageColorSpace,
        Self::ImageTooLarge,
        Self::ImageTextureCreationFailed,
        Self::ImageForceDark,
        Self::ImageOperator,
        Self::ImageBackdrop,
        Self::ImageFractionalTiles,
        Self::ImageTileCount,
        Self::ImageNearestScaled,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::ClipNotRect => "clip_not_rect",
            Self::Matrix => "matrix",
            Self::Geometry => "geometry",
            Self::Shape => "shape",
            Self::SourceTexture => "source_texture",
            Self::SourceIsTarget => "source_is_target",
            Self::TextStroke => "text_stroke",
            Self::TextVertical => "text_vertical",
            Self::TextLcd => "text_lcd",
            Self::TextColorGlyphs => "text_color_glyphs",
            Self::TextPaths => "text_paths",
            Self::TextFont => "text_font",
            Self::TextPlacement => "text_placement",
            Self::TextGlyphCount => "text_glyph_count",
            Self::TextMask => "text_mask",
            Self::ImageMissing => "image_missing",
            Self::ImageFormat => "image_format",
            Self::ImageColorSpace => "image_color_space",
            Self::ImageTooLarge => "image_too_large",
            Self::ImageTextureCreationFailed => "image_texture_creation_failed",
            Self::ImageForceDark => "image_force_dark",
            Self::ImageOperator => "image_operator",
            Self::ImageBackdrop => "image_backdrop",
            Self::ImageFractionalTiles => "image_fractional_tiles",
            Self::ImageTileCount => "image_tile_count",
            Self::ImageNearestScaled => "image_nearest_scaled",
        }
    }

    fn from_image_fallback(fallback: ImageFallback) -> Self {
        match fallback {
            ImageFallback::Missing => Self::ImageMissing,
            ImageFallback::Format => Self::ImageFormat,
            ImageFallback::ColorSpace => Self::ImageColorSpace,
            ImageFallback::TooLarge => Self::ImageTooLarge,
            ImageFallback::TextureCreationFailed => Self::ImageTextureCreationFailed,
        }
    }

    fn from_run_fallback(fallback: RunFallback) -> Self {
        match fallback {
            RunFallback::Drawing(GlyphRunDrawing::ColorGlyphs) => Self::TextColorGlyphs,
            RunFallback::Drawing(GlyphRunDrawing::Paths) => Self::TextPaths,
            RunFallback::Drawing(GlyphRunDrawing::SubpixelAntialiasing) => Self::TextLcd,
            RunFallback::Drawing(GlyphRunDrawing::UnmeasuredPlacement) => Self::TextPlacement,
            RunFallback::Drawing(_) => Self::TextFont,
            RunFallback::Mask => Self::TextMask,
        }
    }

    fn from_surface_fallback(fallback: SurfaceFallback) -> Self {
        match fallback {
            SurfaceFallback::ClipNotRect => Self::ClipNotRect,
            SurfaceFallback::Transform => Self::Matrix,
            SurfaceFallback::NearestNotAtWholePixels | SurfaceFallback::SourceRectOutsideSurface => Self::Geometry,
            SurfaceFallback::SameSurface => Self::SourceIsTarget,
            SurfaceFallback::PixelFormat | SurfaceFallback::TooLarge | SurfaceFallback::TextureCreationFailed => {
                Self::SourceTexture
            }
        }
    }
}

/// Why a layer was not native.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayerFallback {
    Blend,
    Filter,
    Backdrop,
    ClipNotRect,
    /// Skia made no layer with pixels in memory, as for an empty clip.
    NoLayerPixels,
}

impl LayerFallback {
    const ALL: [Self; 5] = [
        Self::Blend,
        Self::Filter,
        Self::Backdrop,
        Self::ClipNotRect,
        Self::NoLayerPixels,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Blend => "blend",
            Self::Filter => "filter",
            Self::Backdrop => "backdrop",
            Self::ClipNotRect => "clip_not_rect",
            Self::NoLayerPixels => "no_layer_pixels",
        }
    }

    fn of_layer(layer: &ReplayLayer) -> Self {
        if layer.backdrop_filter_bytes_size != 0 {
            Self::Backdrop
        } else if !matches!(
            layer.blend_mode,
            CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver
        ) {
            Self::Blend
        } else {
            Self::Filter
        }
    }
}

/// Columns of `PainterCounters::calls_by_row`.
const NATIVE: usize = 0;
const SELF_CONTAINED: usize = 1;
const READS_DESTINATION: usize = 2;
const INSIDE_RANGE: usize = 3;

/// What GPU painters did.
#[derive(Clone, Copy)]
pub struct PainterCounters {
    pub paints: u64,
    /// By `WholeSkiaPaint::ALL`.
    pub whole_skia_paints: [u64; WholeSkiaPaint::ALL.len()],
    /// Calls outside ranges by class: state, native leaf, self-contained, reads destination, native layer. Then the
    /// calls inside ranges.
    pub calls_by_class: [u64; 6],
    /// Per row of `Call::row()`: native, self-contained, reads destination, inside a range.
    pub calls_by_row: [[u64; 4]; CALL_ROW_COUNT],
    pub cuts: u64,
    pub cut_bytes: u64,
    pub destination_reads: u64,
    pub destination_read_bytes: u64,
    /// Self-contained ranges that met a call that reads the destination.
    pub promotions: u64,
    pub native_layers: u64,
    /// By `LayerFallback::ALL`.
    pub layer_fallbacks: [u64; LayerFallback::ALL.len()],
    /// Calls that the GPU can draw that went to the shadow, by `LeafFallback::ALL`.
    pub leaf_fallbacks: [u64; LeafFallback::ALL.len()],
    /// Time in the shadow for what it draws.
    pub shadow: Duration,
}

impl Default for PainterCounters {
    fn default() -> Self {
        Self {
            paints: 0,
            whole_skia_paints: [0; WholeSkiaPaint::ALL.len()],
            calls_by_class: [0; 6],
            calls_by_row: [[0; 4]; CALL_ROW_COUNT],
            cuts: 0,
            cut_bytes: 0,
            destination_reads: 0,
            destination_read_bytes: 0,
            promotions: 0,
            native_layers: 0,
            layer_fallbacks: [0; LayerFallback::ALL.len()],
            leaf_fallbacks: [0; LeafFallback::ALL.len()],
            shadow: Duration::ZERO,
        }
    }
}

impl PainterCounters {
    pub fn add(&mut self, other: &Self) {
        let add = |a: &mut [u64], b: &[u64]| a.iter_mut().zip(b).for_each(|(a, b)| *a += b);
        self.paints += other.paints;
        add(&mut self.whole_skia_paints, &other.whole_skia_paints);
        add(&mut self.calls_by_class, &other.calls_by_class);
        for (row, other_row) in self.calls_by_row.iter_mut().zip(&other.calls_by_row) {
            add(row, other_row);
        }
        self.cuts += other.cuts;
        self.cut_bytes += other.cut_bytes;
        self.destination_reads += other.destination_reads;
        self.destination_read_bytes += other.destination_read_bytes;
        self.promotions += other.promotions;
        self.native_layers += other.native_layers;
        add(&mut self.layer_fallbacks, &other.layer_fallbacks);
        add(&mut self.leaf_fallbacks, &other.leaf_fallbacks);
        self.shadow += other.shadow;
    }

    /// A JSON object. `calls_by_row` lists the rows that are not all zero, as [native, self-contained, reads
    /// destination, inside a range].
    pub fn to_json(&self) -> String {
        let mut json = format!(
            "{{\"paints\":{},\"shadow_us\":{},\"cuts\":{},\"cut_bytes\":{},\"destination_reads\":{},\
             \"destination_read_bytes\":{},\"promotions\":{},\"native_layers\":{}",
            self.paints,
            self.shadow.as_micros(),
            self.cuts,
            self.cut_bytes,
            self.destination_reads,
            self.destination_read_bytes,
            self.promotions,
            self.native_layers,
        );
        let classes = [
            "state",
            "native_leaf",
            "self_contained",
            "reads_destination",
            "native_layer",
            "inside_ranges",
        ];
        let mut object = |name: &str, fields: &mut dyn Iterator<Item = (String, String)>| {
            let _ = write!(json, ",\"{name}\":{{");
            for (index, (key, value)) in fields.enumerate() {
                let _ = write!(json, "{}\"{key}\":{value}", if index == 0 { "" } else { "," });
            }
            json.push('}');
        };
        object(
            "whole_skia_paints",
            &mut WholeSkiaPaint::ALL
                .iter()
                .zip(self.whole_skia_paints)
                .map(|(reason, count)| (reason.name().to_string(), count.to_string())),
        );
        object(
            "calls_by_class",
            &mut classes
                .iter()
                .zip(self.calls_by_class)
                .map(|(name, count)| (name.to_string(), count.to_string())),
        );
        object(
            "layers_not_native",
            &mut LayerFallback::ALL
                .iter()
                .zip(self.layer_fallbacks)
                .map(|(reason, count)| (reason.name().to_string(), count.to_string())),
        );
        object(
            "native_capable_fell_back",
            &mut LeafFallback::ALL
                .iter()
                .zip(self.leaf_fallbacks)
                .map(|(reason, count)| (reason.name().to_string(), count.to_string())),
        );
        object(
            "calls_by_row",
            &mut self
                .calls_by_row
                .iter()
                .enumerate()
                .filter(|(_, counts)| counts.iter().any(|count| *count != 0))
                .map(|(row, counts)| (row_name(row), format!("{counts:?}"))),
        );
        json.push('}');
        json
    }
}

pub struct GpuPainter<'a> {
    composition: &'a Rc<GpuComposition>,
    /// The index of the lists of this painter in those of the composition.
    depth: usize,
    size: IntSize,
    context_id: u64,
    resources: PaintingResources,
    allows_lcd_text: bool,
    shadow: FfiRasterPainter,
    scratch: Option<Scratch>,
    save_count_of_scratch: i32,
    open: Vec<Open>,
    range: Option<Range>,
    /// The part of the scratch that Skia can have drawn into since the last cut.
    dirty: IntRect,
    /// The masks of the glyph run that is drawn now.
    glyph_masks: Vec<PlacedMask>,
    /// The draws of the image command that is drawn now.
    image_draws: Vec<ImageDraw>,
    pub counters: PainterCounters,
    /// A developer mode, see painter_differential.rs.
    pub reference: Option<Reference>,
}

impl<'a> GpuPainter<'a> {
    /// Opens a painter on the target, whose texture holds its current pixels, and whose canvas only scales and
    /// translates and clips to one rect.
    pub fn begin(
        composition: &'a Rc<GpuComposition>,
        target: &Rc<PaintingSurface>,
        scratch: Scratch,
        context_id: u64,
        resources: PaintingResources,
        allows_lcd_text: bool,
    ) -> Self {
        let host = composition.host();
        let state = composition.canvas_state(target);
        let scratch_surface = Rc::as_ptr(&scratch.surface);
        // SAFETY: The host outlives this, and the scratch is live. The canvas of the scratch has no matrix and no clip
        //         while no painter uses it.
        let save_count_of_scratch = unsafe {
            let save_count = (host.surface_save)(scratch_surface);
            (host.surface_clip_rect)(scratch_surface, state.device_clip);
            (host.surface_translate)(scratch_surface, state.translate_x, state.translate_y);
            (host.surface_scale)(scratch_surface, state.scale_x, state.scale_y);
            save_count
        };
        let shadow = composition.begin_painting(context_id, &scratch.surface, resources, allows_lcd_text);
        let target_texture = match &*target.gpu_side().borrow() {
            GpuSide::Texture(side) => side.texture().clone(),
            _ => unreachable!("a painter of the GPU paints into a surface with a texture"),
        };
        let mut painters = composition.painters.borrow_mut();
        let depth = painters.len();
        painters.push(PainterLists {
            target: target.clone(),
            lists: vec![DrawList::new(target_texture)],
        });
        drop(painters);
        Self {
            composition,
            depth,
            size: target.size(),
            context_id,
            resources,
            allows_lcd_text,
            shadow,
            scratch: Some(scratch),
            save_count_of_scratch,
            open: Vec::new(),
            range: None,
            dirty: IntRect::default(),
            glyph_masks: Vec::new(),
            image_draws: Vec::new(),
            counters: PainterCounters {
                paints: 1,
                ..Default::default()
            },
            reference: None,
        }
    }

    /// Closes what the replay left open, cuts the scratch, and runs the GPU draws. Answers the scratch, which is
    /// transparent again, the counters of the paint, and the reference of the developer mode.
    pub fn finish(mut self) -> (Scratch, PainterCounters, Option<Reference>) {
        if let Some(read) = self.range.take().and_then(|range| range.destination) {
            self.end_destination_read(read);
        }
        while let Some(open) = self.open.pop() {
            if let Open::NativeLayer(layer) = open {
                self.close_native_layer(*layer);
            }
        }
        self.cut();
        self.composition.flush_painter(self.depth);
        let mut painters = self.composition.painters.borrow_mut();
        assert_eq!(
            painters.len(),
            self.depth + 1,
            "painters close in the order they opened"
        );
        painters.pop();
        drop(painters);
        // The paintings end in the reverse order they began.
        let reference = self.reference.take().map(|reference| reference.end(self.composition));
        self.composition.end_painting();
        let scratch = self
            .scratch
            .take()
            .expect("the painter has its scratch until it finishes");
        let restore_to_count = self.composition.host().surface_restore_to_count;
        // SAFETY: The host outlives this, and the scratch is live.
        unsafe { restore_to_count(Rc::as_ptr(&scratch.surface), self.save_count_of_scratch) };
        (scratch, self.counters, reference)
    }

    fn scratch(&self) -> &Scratch {
        self.scratch
            .as_ref()
            .expect("the painter has its scratch until it finishes")
    }

    fn shadow_state(&self) -> FfiCanvasState {
        self.composition.canvas_state(&self.scratch().surface)
    }

    /// Hands the call to the shadow.
    fn forward(&mut self, call: Call<'_>) -> Answer {
        painter_calls::forward(&self.shadow, call)
    }

    /// Hands a call that draws to the shadow, and counts the time it takes.
    fn forward_draw(&mut self, call: Call<'_>) -> Answer {
        let start = Instant::now();
        let answer = painter_calls::forward(&self.shadow, call);
        self.counters.shadow += start.elapsed();
        answer
    }

    fn count(&mut self, call: &Call<'_>, column: usize) {
        self.counters.calls_by_row[call.row()][column] += 1;
        let class = match column {
            NATIVE => 1,
            SELF_CONTAINED => 2,
            READS_DESTINATION => 3,
            _ => 5,
        };
        self.counters.calls_by_class[class] += 1;
    }

    fn handle_state(&mut self, call: Call<'_>) -> Answer {
        self.counters.calls_by_class[0] += 1;
        if matches!(call, Call::Pop)
            && let Some(Open::NativeLayer(_)) = self.open.last()
        {
            let Some(Open::NativeLayer(layer)) = self.open.pop() else {
                unreachable!()
            };
            self.close_native_layer(*layer);
            return Answer::Nothing;
        }
        let answer = self.forward(call);
        if call.opens(answer).is_some() {
            self.open.push(Open::State);
        } else if call.closes() {
            self.open.pop();
        }
        answer
    }

    fn draw_leaf(&mut self, call: Call<'_>, fallback: Fallback) -> Answer {
        match self.native_draw(call) {
            Ok(draw) => {
                self.count(&call, NATIVE);
                if let Some((scissor, draw)) = draw {
                    self.cut();
                    let is_glyph_run = matches!(draw, NativeDraw::Glyphs(_));
                    let is_image = matches!(draw, NativeDraw::Images);
                    let mut painters = self.composition.painters.borrow_mut();
                    let list = painters[self.depth].current();
                    match draw {
                        NativeDraw::Draw(draw) => list.push(scissor, draw),
                        NativeDraw::Glyphs(color) => list.push_glyphs(scissor, color, &self.glyph_masks),
                        NativeDraw::Images => list.push_images(scissor, &self.image_draws),
                    }
                    drop(painters);
                    if let Some(reference) = &mut self.reference {
                        reference.note("native", call.row(), scissor);
                        if is_glyph_run {
                            self.check_glyph_run(call);
                        }
                        if is_image {
                            self.check_image_draws(call, scissor);
                        }
                    }
                }
                Answer::Nothing
            }
            Err(reason) => {
                self.counters.leaf_fallbacks[reason as usize] += 1;
                let fallback = match (reason, fallback) {
                    // Skia reads the pixels of the target, which only its texture and the scratch hold.
                    (LeafFallback::SourceIsTarget, Fallback::SelfContained(bound)) => Fallback::ReadsDestination {
                        writes: bound,
                        reads_around: false,
                    },
                    _ => fallback,
                };
                self.fall_back(call, fallback)
            }
        }
    }

    /// The draw of a native leaf, with its scissor, or None where it draws nothing. Fails where the GPU cannot draw it
    /// as Skia does.
    fn native_draw(&mut self, call: Call<'_>) -> Result<Option<(IntRect, NativeDraw)>, LeafFallback> {
        let state = self.shadow_state();
        if !state.clip_is_rect {
            return Err(LeafFallback::ClipNotRect);
        }
        if let Call::PlayCommand {
            command_type:
                command_type @ (DisplayListCommandType::DrawScaledDecodedImageFrame
                | DisplayListCommandType::DrawRepeatedDecodedImageFrame
                | DisplayListCommandType::DrawTiledDecodedImageFrame
                | DisplayListCommandType::DrawCanvas),
            ..
        } = call
        {
            return self.native_image(call, command_type, &state);
        }
        if !state.is_scale_translate {
            return Err(LeafFallback::Matrix);
        }
        let clip = state.device_clip;
        if clip.is_empty() {
            return Ok(None);
        }
        let fill = |rect: FloatRect, color: Color, blend_mode: BlendMode| {
            let rect = whole_pixel_rect(&state, rect).ok_or(LeafFallback::Geometry)?;
            let rect = rect.intersected(clip);
            let draws_nothing = rect.is_empty() || (color.alpha() == 0 && blend_mode == BlendMode::SourceOver);
            Ok((!draws_nothing).then_some((
                clip,
                NativeDraw::Draw(ListedDraw::Fill {
                    rect,
                    color: GpuColor::from_argb(color.0),
                    blend_mode,
                }),
            )))
        };
        match call {
            Call::FillRect(fill_rect) => {
                let blend_mode = match fill_rect.compositing_and_blending_operator {
                    CompositingAndBlendingOperator::Copy => BlendMode::Source,
                    _ => BlendMode::SourceOver,
                };
                fill(fill_rect.rect.to_float(), fill_rect.color, blend_mode)
            }
            Call::PlayCommand {
                command_type: DisplayListCommandType::DrawGlyphRun,
                payload,
                ..
            } => {
                let run = call.command::<DrawGlyphRun>().ok_or(LeafFallback::Shape)?;
                self.native_glyph_run(&state, &run, payload)
            }
            Call::PlayCommand { .. } => {
                let caret = call.command::<PaintCaret>().ok_or(LeafFallback::Shape)?;
                fill(caret.rect.to_float(), caret.color, BlendMode::SourceOver)
            }
            Call::FillRectWithRoundedCorners(rounded) => {
                fill(rounded.rect.to_float(), rounded.color, BlendMode::SourceOver)
            }
            Call::PaintScrollbar(scrollbar) => {
                if scrollbar.opacity <= 0.0 {
                    return Ok(None);
                }
                if !scrollbar.thumb_rect.is_empty() {
                    return Err(LeafFallback::Shape);
                }
                let alpha = f32::from(scrollbar.track_color.alpha()) / 255.0 * scrollbar.opacity;
                if alpha <= 0.0 {
                    return Ok(None);
                }
                let color = scrollbar
                    .track_color
                    .with_alpha((alpha * 255.0).round().clamp(0.0, 255.0) as u8);
                fill(scrollbar.gutter_rect, color, BlendMode::SourceOver)
            }
            Call::DrawSurface(draw) => {
                // SAFETY: The replay keeps the surface alive during the call.
                let source = unsafe { PaintingSurface::retained_from_ffi(draw.surface.cast_const().cast()) };
                if self.composition.is_target_of_open_painter(&source) {
                    return Err(LeafFallback::SourceIsTarget);
                }
                let sampling = if draw.filtered {
                    crate::raster_host::SurfaceSampling::Linear
                } else {
                    crate::raster_host::SurfaceSampling::Nearest
                };
                let planned = gpu_composition::plan_surface_draw(
                    &state,
                    source.size(),
                    draw.source_rect,
                    draw.target_rect,
                    self.size,
                    sampling,
                )
                .map_err(LeafFallback::from_surface_fallback)?;
                let Some(planned) = planned else {
                    return Ok(None);
                };
                let texture = self
                    .composition
                    .current_texture_of(&source)
                    .map_err(LeafFallback::from_surface_fallback)?;
                Ok(Some((
                    planned.scissor,
                    NativeDraw::Draw(ListedDraw::Texture(Box::new(TextureDraw {
                        texture,
                        source: planned.source,
                        destination: planned.destination,
                        transform: planned.transform,
                        filter: planned.filter,
                        opacity: 1.0,
                    }))),
                )))
            }
            Call::DrawCompositedContext(draw) => {
                if draw.surface.is_null() {
                    return Ok(None);
                }
                // SAFETY: The replay keeps the surface alive during the call.
                let source = unsafe { PaintingSurface::retained_from_ffi(draw.surface.cast_const().cast()) };
                if self.composition.is_target_of_open_painter(&source) {
                    return Err(LeafFallback::SourceIsTarget);
                }
                // Skia copies the pixels where the source rect lands on whole pixels at its own size, whatever the
                // sampling. Other draws filter and antialias their edges.
                let destination = whole_pixel_rect(&state, draw.dst_rect).ok_or(LeafFallback::Geometry)?;
                let source_rect = whole_rect(draw.src_rect).ok_or(LeafFallback::Geometry)?;
                if source_rect.width != destination.width
                    || source_rect.height != destination.height
                    || !gpu_composition::rect_of_size(source.size()).contains_rect(source_rect)
                {
                    return Err(LeafFallback::Geometry);
                }
                if destination.intersected(clip).is_empty() {
                    return Ok(None);
                }
                let texture = self
                    .composition
                    .current_texture_of(&source)
                    .map_err(LeafFallback::from_surface_fallback)?;
                Ok(Some((
                    clip,
                    NativeDraw::Draw(ListedDraw::Texture(Box::new(TextureDraw {
                        texture,
                        source: to_gpu_rect(source_rect.to_float()),
                        destination: to_gpu_rect(destination.to_float()),
                        transform: Transform::IDENTITY,
                        filter: Filter::Nearest,
                        opacity: 1.0,
                    }))),
                )))
            }
            _ => unreachable!("only the calls that paint_classes.rs makes native leaves get here"),
        }
    }

    /// The draws of an image command into `image_draws`, with their scissor, as Skia draws the command, see
    /// image_draws.rs.
    fn native_image(
        &mut self,
        call: Call<'_>,
        command_type: DisplayListCommandType,
        state: &FfiCanvasState,
    ) -> Result<Option<(IntRect, NativeDraw)>, LeafFallback> {
        let clip = state.device_clip;
        if clip.is_empty() {
            return Ok(None);
        }
        self.image_draws.clear();
        // Under a matrix that only scales by positive factors and translates, the draws are made in pixels of the
        // target, with their rects mapped as Skia maps them. Then two commands that land on the same pixels draw the
        // same edges, whatever matrix each is drawn under. The commands draw under other matrices too, except where
        // noted below.
        let in_pixels = state.is_scale_translate && state.scale_x > 0.0 && state.scale_y > 0.0;
        let transform = if in_pixels {
            Transform::IDENTITY
        } else if state.is_scale_translate {
            image_draws::scale_translate_transform(state)
        } else {
            let Answer::Matrix(matrix) = self.forward(Call::CanvasMatrix) else {
                unreachable!("a painter answers canvas_matrix with a matrix");
            };
            Transform {
                elements: matrix.elements,
            }
        };
        let place = |rect: FloatRect| {
            if in_pixels {
                image_draws::map_to_pixels(state, rect)
            } else {
                to_gpu_rect(rect)
            }
        };
        let outside_clip =
            |rect: FloatRect| state.is_scale_translate && image_draws::is_outside_clip(state, rect, clip);
        match command_type {
            DisplayListCommandType::DrawScaledDecodedImageFrame => {
                let command = call
                    .command::<DrawScaledDecodedImageFrame>()
                    .ok_or(LeafFallback::Shape)?;
                if command.isolated_backdrop_color.has_value {
                    return Err(LeafFallback::ImageBackdrop);
                }
                if command.apply_force_dark {
                    return Err(LeafFallback::ImageForceDark);
                }
                let blend_mode = image_draws::blend_mode_of(command.compositing_and_blending_operator)?;
                if outside_clip(command.dst_rect) {
                    return Ok(None);
                }
                let texture = self.image_frame_texture(command.frame_id.0)?;
                let (source, constraint) = match command.src_rect.get() {
                    Some(source) => (to_gpu_rect(source), SourceConstraint::Strict),
                    None => (texture_rect(&texture), SourceConstraint::Fast),
                };
                self.image_draws.push(ImageDraw {
                    texture,
                    shape: ImageShape::Rect {
                        source,
                        destination: place(command.dst_rect),
                        constraint,
                    },
                    transform,
                    filter: image_draws::filter_of(command.scaling_mode),
                    antialias: true,
                    blend_mode,
                });
            }
            DisplayListCommandType::DrawRepeatedDecodedImageFrame => {
                let command = call
                    .command::<DrawRepeatedDecodedImageFrame>()
                    .ok_or(LeafFallback::Shape)?;
                if command.isolated_backdrop_color.has_value {
                    return Err(LeafFallback::ImageBackdrop);
                }
                if command.apply_force_dark {
                    return Err(LeafFallback::ImageForceDark);
                }
                let blend_mode = image_draws::blend_mode_of(command.compositing_and_blending_operator)?;
                // The draw fills the clip, which is a rect in pixels of the target.
                if !in_pixels {
                    return Err(LeafFallback::Matrix);
                }
                let texture = self.image_frame_texture(command.frame_id.0)?;
                let tile = image_draws::first_copy_from_origin(
                    place(command.dst_rect.to_float()),
                    command.repeat.x,
                    command.repeat.y,
                );
                // A pixel of margin keeps every pixel of the clip inside the area.
                let area = Rect::new(
                    (clip.x - 1) as f32,
                    (clip.y - 1) as f32,
                    (clip.width + 2) as f32,
                    (clip.height + 2) as f32,
                );
                self.image_draws.push(ImageDraw {
                    shape: ImageShape::Repeated {
                        source: texture_rect(&texture),
                        tiling: Tiling {
                            tile,
                            step_x: tile.width,
                            step_y: tile.height,
                            repeat_x: command.repeat.x,
                            repeat_y: command.repeat.y,
                        },
                        area,
                    },
                    texture,
                    transform,
                    filter: image_draws::filter_of(command.scaling_mode),
                    // The clip is one rect of whole pixels, which Skia fills whole.
                    antialias: false,
                    blend_mode,
                });
            }
            DisplayListCommandType::DrawTiledDecodedImageFrame => {
                let command = call
                    .command::<DrawTiledDecodedImageFrame>()
                    .ok_or(LeafFallback::Shape)?;
                if command.apply_force_dark {
                    return Err(LeafFallback::ImageForceDark);
                }
                if !state.is_scale_translate {
                    return Err(LeafFallback::Matrix);
                }
                let Some(copies) = image_draws::tile_copies(&command, state, clip)? else {
                    return Ok(None);
                };
                let texture = self.image_frame_texture(command.frame_id.0)?;
                let filter = image_draws::filter_of(command.scaling_mode);
                for destination in copies.rects() {
                    self.image_draws.push(ImageDraw {
                        texture: texture.clone(),
                        shape: ImageShape::Rect {
                            source: to_gpu_rect(command.src_rect),
                            destination,
                            constraint: SourceConstraint::Strict,
                        },
                        transform: Transform::IDENTITY,
                        filter,
                        antialias: true,
                        blend_mode: BlendMode::SourceOver,
                    });
                }
                self.check_nearest_draws(true)?;
                return Ok(Some((copies.scissor, NativeDraw::Images)));
            }
            _ => {
                let command = call.command::<DrawCanvas>().ok_or(LeafFallback::Shape)?;
                if outside_clip(command.dst_rect.to_float()) {
                    return Ok(None);
                }
                if self.resources != PaintingResources::Page {
                    return Err(LeafFallback::SourceTexture);
                }
                let Some(surface) = self.composition.canvas_surface(self.context_id, command.canvas_id.0) else {
                    return Ok(None);
                };
                if self.composition.is_target_of_open_painter(&surface) {
                    return Err(LeafFallback::SourceIsTarget);
                }
                let texture = self
                    .composition
                    .current_texture_of(&surface)
                    .map_err(LeafFallback::from_surface_fallback)?;
                self.image_draws.push(ImageDraw {
                    shape: ImageShape::Rect {
                        source: texture_rect(&texture),
                        destination: place(command.dst_rect.to_float()),
                        constraint: SourceConstraint::Strict,
                    },
                    texture,
                    transform,
                    filter: image_draws::filter_of(command.scaling_mode),
                    antialias: true,
                    blend_mode: BlendMode::SourceOver,
                });
            }
        }
        self.check_nearest_draws(in_pixels)?;
        Ok(Some((clip, NativeDraw::Images)))
    }

    /// Fails where an image draw without filtering samples other places than the centers of texels.
    fn check_nearest_draws(&self, in_pixels: bool) -> Result<(), LeafFallback> {
        let samples_texel_centers =
            |draw: &ImageDraw| draw.filter != Filter::Nearest || (in_pixels && draw.samples_texel_centers());
        if self.image_draws.iter().all(samples_texel_centers) {
            Ok(())
        } else {
            Err(LeafFallback::ImageNearestScaled)
        }
    }

    /// The texture of an image frame of the page that is painted.
    fn image_frame_texture(&self, frame_id: u64) -> Result<Texture, LeafFallback> {
        if self.resources != PaintingResources::Page {
            return Err(LeafFallback::ImageMissing);
        }
        self.composition
            .image_frame_texture(self.context_id, frame_id)
            .map_err(LeafFallback::from_image_fallback)
    }

    /// In the check against Skia, compares the image draws that were just made with what Skia draws for the command.
    fn check_image_draws(&mut self, call: Call<'_>, scissor: IntRect) {
        let Answer::Matrix(matrix) = self.forward(Call::CanvasMatrix) else {
            unreachable!("a painter answers canvas_matrix with a matrix");
        };
        let clip = self.shadow_state().device_clip;
        let bound = match class_of(&call) {
            Class::NativeLeaf(Fallback::SelfContained(bound) | Fallback::ReadsDestination { writes: bound, .. }) => {
                self.device_rect(bound)
            }
            _ => clip,
        };
        let scratch = self.scratch().surface.clone();
        if let Some(reference) = &mut self.reference {
            reference.check_image_draws(
                self.composition,
                &scratch,
                self.context_id,
                self.resources,
                call,
                &matrix,
                bound,
                clip,
                scissor,
                &self.image_draws,
            );
        }
    }

    /// The masks of a glyph run, which Skia blends with the color of the run at whole pixels where it fills the glyphs
    /// of a horizontal run under a matrix that scales by positive factors, see glyph_masks.rs.
    fn native_glyph_run(
        &mut self,
        state: &FfiCanvasState,
        run: &DrawGlyphRun,
        payload: &[u8],
    ) -> Result<Option<(IntRect, NativeDraw)>, LeafFallback> {
        if run.stroke_width > 0.0 {
            return Err(LeafFallback::TextStroke);
        }
        if run.orientation != GlyphRunOrientation::Horizontal {
            return Err(LeafFallback::TextVertical);
        }
        if !(state.scale_x > 0.0 && state.scale_y > 0.0) {
            return Err(LeafFallback::Matrix);
        }
        // NB: A painting with LCD text goes to Skia whole, see GpuComposition::paint().
        if self.allows_lcd_text && state.draws_lcd_text {
            return Err(LeafFallback::TextLcd);
        }
        let start = run.glyphs.offset as usize;
        let glyphs = payload
            .get(start..start + run.glyphs.size as usize)
            .filter(|glyphs| glyphs.len().is_multiple_of(GLYPH_RECORD_SIZE))
            .ok_or(LeafFallback::Shape)?;
        if glyphs.is_empty() || run.color.alpha() == 0 {
            return Ok(None);
        }
        if glyphs.len() / GLYPH_RECORD_SIZE > MOST_GLYPHS_OF_A_RUN {
            return Err(LeafFallback::TextGlyphCount);
        }
        let request = FfiGlyphRun {
            context_id: self.context_id,
            resources: self.resources,
            font_id: run.font_id.0,
            scale: run.scale,
            font_smoothing: run.font_smoothing,
            matrix_scale_x: state.scale_x,
            matrix_scale_y: state.scale_y,
            surface: Rc::as_ptr(&self.scratch().surface),
        };
        let to_place = RunToPlace {
            glyphs,
            scale: run.scale,
            translation: run.translation,
            color: run.color,
            state,
        };
        self.glyph_masks.clear();
        let draws = self
            .composition
            .place_glyph_run(&request, &to_place, &mut self.glyph_masks)
            .map_err(LeafFallback::from_run_fallback)?;
        if !draws || self.glyph_masks.is_empty() {
            return Ok(None);
        }
        Ok(Some((
            state.device_clip,
            NativeDraw::Glyphs(GpuColor::from_argb(run.color.0)),
        )))
    }

    /// In the check against Skia, compares the masks of the glyph run that was just drawn with what Skia draws for it.
    fn check_glyph_run(&mut self, call: Call<'_>) {
        let Answer::Matrix(matrix) = self.forward(Call::CanvasMatrix) else {
            unreachable!("a painter answers canvas_matrix with a matrix");
        };
        let clip = self.shadow_state().device_clip;
        let bound = match class_of(&call) {
            Class::NativeLeaf(Fallback::SelfContained(bound)) => self.device_rect(bound),
            _ => clip,
        };
        let scratch = self.scratch().surface.clone();
        if let Some(reference) = &mut self.reference {
            reference.check_glyph_run(
                self.composition,
                &scratch,
                self.context_id,
                self.resources,
                call,
                &matrix,
                bound,
                clip,
                &self.glyph_masks,
            );
        }
    }

    fn push_layer(&mut self, call: Call<'_>) -> Answer {
        let Call::PushLayer(layer) = call else {
            unreachable!("only push_layer opens a native layer");
        };
        // The GPU draws the layer into its parent within the bounds of the layer, which only stands for the clip that
        // the layer is drawn through where that clip is one rect.
        let state = self.shadow_state();
        if !state.clip_is_rect {
            self.counters.layer_fallbacks[LayerFallback::ClipNotRect as usize] += 1;
            return self.fall_back(call, Fallback::SelfContained(Bound::Clip));
        }
        // What Skia drew before the layer goes below it.
        self.cut();
        // The shadow opens the same layer, so that Skia draws what falls back inside the layer into pixels of the
        // layer, as it does without the GPU. A cut takes them from there.
        let pixels_before = self.top_layer_pixels().map(|(pixels, _, _)| pixels.as_ptr());
        self.forward_draw(call);
        let layer_pixels = self
            .top_layer_pixels()
            .filter(|(pixels, _, _)| Some(pixels.as_ptr()) != pixels_before)
            .map(|(_, _, rect)| rect);
        let Some(bounds) = layer_pixels else {
            // Skia made no layer with pixels, as for an empty clip. Every call up to the pop goes to the shadow.
            self.counters.layer_fallbacks[LayerFallback::NoLayerPixels as usize] += 1;
            self.count(&call, SELF_CONTAINED);
            self.dirty = self.dirty.united(state.device_clip);
            self.range = Some(Range {
                open: vec![Isolation::Layer],
                bound: state.device_clip,
                destination: None,
            });
            return Answer::Nothing;
        };
        self.counters.calls_by_class[4] += 1;
        self.counters.native_layers += 1;
        let texture = self.composition.take_layer_texture(self.size);
        let mut list = DrawList::new(texture.clone());
        list.draws.push(ListedDraw::Clear);
        self.composition.painters.borrow_mut()[self.depth].lists.push(list);
        // NB: Skia takes an opacity that is not below 1, or that is not a number, as no opacity.
        let opacity = if layer.opacity < 1.0 {
            layer.opacity.max(0.0)
        } else {
            1.0
        };
        self.open.push(Open::NativeLayer(Box::new(NativeLayer {
            bounds,
            opacity,
            texture,
        })));
        Answer::Nothing
    }

    fn close_native_layer(&mut self, layer: NativeLayer) {
        // What Skia drew inside the layer goes into it. The layer of the shadow is then transparent, so closing it
        // leaves the pixels below as they are.
        self.cut();
        self.forward(Call::Pop);
        let mut painters = self.composition.painters.borrow_mut();
        let mut list = painters[self.depth]
            .lists
            .pop()
            .expect("a native layer has a list of its own");
        drop(painters);
        self.composition.render_list(&mut list);
        let mut painters = self.composition.painters.borrow_mut();
        let parent = painters[self.depth].current();
        if !layer.bounds.is_empty() && layer.opacity > 0.0 {
            let rect = to_gpu_rect(layer.bounds.to_float());
            parent.push(
                layer.bounds,
                ListedDraw::Texture(Box::new(TextureDraw {
                    texture: layer.texture.clone(),
                    source: rect,
                    destination: rect,
                    transform: Transform::IDENTITY,
                    filter: Filter::Nearest,
                    opacity: layer.opacity,
                })),
            );
        }
        parent.textures_to_release.push(layer.texture);
        drop(painters);
        if let Some(reference) = &mut self.reference {
            reference.note("native layer", painter_calls::Entry::PushLayer as usize, layer.bounds);
        }
    }

    fn fall_back(&mut self, call: Call<'_>, fallback: Fallback) -> Answer {
        match fallback {
            Fallback::SelfContained(bound) => {
                self.count(&call, SELF_CONTAINED);
                let bound_before = (bound != Bound::ClipAfterCall).then(|| self.device_rect(bound));
                let answer = self.forward_draw(call);
                let bound = bound_before.unwrap_or_else(|| self.device_rect(Bound::Clip));
                self.dirty = self.dirty.united(bound);
                if let Some(isolation) = call.opens(answer) {
                    self.range = Some(Range {
                        open: vec![isolation],
                        bound,
                        destination: None,
                    });
                }
                answer
            }
            Fallback::ReadsDestination { writes, reads_around } => {
                self.count(&call, READS_DESTINATION);
                let writes = self.device_rect(writes);
                if writes.is_empty() {
                    // Skia draws nothing then, and a backdrop filter reads nothing.
                    let answer = self.forward_draw(call);
                    if let Some(isolation) = call.opens(answer) {
                        self.range = Some(Range {
                            open: vec![isolation],
                            bound: writes,
                            destination: None,
                        });
                    }
                    return answer;
                }
                let read = self.begin_destination_read(writes, reads_around);
                let answer = self.forward_draw(call);
                if let Some(isolation) = call.opens(answer) {
                    self.range = Some(Range {
                        open: vec![isolation],
                        bound: writes,
                        destination: Some(read),
                    });
                } else {
                    self.end_destination_read(read);
                }
                answer
            }
        }
    }

    fn handle_in_range(&mut self, call: Call<'_>, class: Class) -> Answer {
        let range = self.range.as_ref().expect("the call is in a range");
        let draws_in_place = range.open.iter().all(|isolation| *isolation == Isolation::None);
        if range.destination.is_none() && draws_in_place {
            let reads_destination = match class {
                Class::NativeLeaf(fallback) | Class::Fallback(fallback) => match fallback {
                    Fallback::ReadsDestination { reads_around, .. } => Some(reads_around),
                    Fallback::SelfContained(_) => None,
                },
                _ => None,
            };
            if let Some(reads_around) = reads_destination {
                // What the range drew so far goes to the target, which is read back below what the range draws next.
                self.counters.promotions += 1;
                let bound = range.bound;
                let read = self.begin_destination_read(bound, reads_around);
                self.range.as_mut().expect("the call is in a range").destination = Some(read);
            }
        }
        self.counters.calls_by_row[call.row()][INSIDE_RANGE] += 1;
        self.counters.calls_by_class[5] += 1;
        let answer = self.forward_draw(call);
        let range = self.range.as_mut().expect("the call is in a range");
        if let Some(isolation) = call.opens(answer) {
            range.open.push(isolation);
        } else if call.closes() {
            range.open.pop();
            if range.open.is_empty() {
                let range = self.range.take().expect("the call is in a range");
                if let Some(read) = range.destination {
                    self.end_destination_read(read);
                }
            }
        }
        answer
    }

    /// The pixels of the target that a bound covers now, within the clip.
    fn device_rect(&mut self, bound: Bound) -> IntRect {
        let state = self.shadow_state();
        let clip = state.device_clip;
        let rect = match bound {
            Bound::Nothing => return IntRect::default(),
            Bound::Clip | Bound::ClipAfterCall => return clip,
            Bound::Local(rect) => rect,
        };
        let mapped = if state.is_scale_translate {
            Some(map_scale_translate(&state, rect))
        } else {
            let Answer::Matrix(matrix) = self.forward(Call::CanvasMatrix) else {
                unreachable!("a painter answers canvas_matrix with a matrix");
            };
            map_projective(&matrix, rect)
        };
        let Some([left, top, right, bottom]) = mapped.filter(|edges| edges.iter().all(|edge| edge.is_finite())) else {
            return clip;
        };
        let edge = |value: f32| value.clamp(-1e9, 1e9) as i64;
        let margin = i64::from(BOUND_MARGIN);
        let left = edge(left.floor()) - margin;
        let top = edge(top.floor()) - margin;
        let right = edge(right.ceil()) + margin;
        let bottom = edge(bottom.ceil()) + margin;
        let clamp = |value: i64| value.clamp(i64::from(i32::MIN / 4), i64::from(i32::MAX / 4)) as i32;
        let (left, top, right, bottom) = (clamp(left), clamp(top), clamp(right), clamp(bottom));
        IntRect::new(left, top, right - left, bottom - top).intersected(clip)
    }

    /// The pixels that Skia draws into now: those of the innermost layer open on the shadow, or of the scratch.
    fn top_layer_pixels(&self) -> Option<(&mut [u8], usize, IntRect)> {
        self.composition.top_layer_pixels(&self.scratch().surface)
    }

    /// Puts what Skia drew since the last cut over the current target, and makes those pixels transparent again.
    fn cut(&mut self) {
        let dirty = std::mem::take(&mut self.dirty);
        if dirty.is_empty() {
            return;
        }
        let scratch = self
            .scratch
            .as_ref()
            .expect("the painter has its scratch until it finishes");
        let Some((pixels, stride, layer)) = self.composition.top_layer_pixels(&scratch.surface) else {
            unreachable!("the shadow draws into pixels in memory");
        };
        let dirty = dirty.intersected(layer).translated(-layer.x, -layer.y);
        let Some(drawn) = bounds_of_drawn_pixels(pixels, stride, dirty) else {
            return;
        };
        let drawn_on_target = drawn.translated(layer.x, layer.y);
        let painters = self.composition.painters.borrow();
        let overlaps_pending_cut = painters[self.depth].lists.iter().any(|list| {
            list.cut_regions
                .iter()
                .any(|region| !region.intersected(drawn_on_target).is_empty())
        });
        drop(painters);
        // The texture gets the upload before the next render, so a draw that still waits must not read that part.
        if overlaps_pending_cut {
            self.composition.flush_painter(self.depth);
        }
        self.composition.upload_pixels(
            &scratch.cut_texture,
            drawn_on_target,
            &pixels[offset_of(drawn, stride)..],
            stride,
        );
        clear_pixels(pixels, stride, drawn);
        let rect = to_gpu_rect(drawn_on_target.to_float());
        let mut painters = self.composition.painters.borrow_mut();
        let list = painters[self.depth].current();
        list.push(
            drawn_on_target,
            ListedDraw::Texture(Box::new(TextureDraw {
                texture: scratch.cut_texture.clone(),
                source: rect,
                destination: rect,
                transform: Transform::IDENTITY,
                filter: Filter::Nearest,
                opacity: 1.0,
            })),
        );
        list.cut_regions.push(drawn_on_target);
        drop(painters);
        self.counters.cuts += 1;
        self.counters.cut_bytes += byte_count(drawn);
        if let Some(reference) = &mut self.reference {
            reference.note("cut", 0, drawn_on_target);
        }
    }

    /// Cuts, runs the GPU draws, and reads the pixels of the current target back into the pixels that Skia draws into
    /// now: all of them where `reads_around` is set, else those of `writes`.
    fn begin_destination_read(&mut self, writes: IntRect, reads_around: bool) -> DestinationRead {
        self.cut();
        self.composition.flush_painters();
        let target = self.current_target_texture();
        let scratch = self
            .scratch
            .as_ref()
            .expect("the painter has its scratch until it finishes");
        let Some((pixels, stride, layer)) = self.composition.top_layer_pixels(&scratch.surface) else {
            unreachable!("the shadow draws into pixels in memory");
        };
        let writes = writes.intersected(layer);
        let reads = if reads_around { layer } else { writes };
        let local = reads.translated(-layer.x, -layer.y);
        self.composition
            .read_back_pixels(&target, reads, &mut pixels[offset_of(local, stride)..], stride);
        self.counters.destination_reads += 1;
        self.counters.destination_read_bytes += byte_count(reads);
        if let Some(reference) = &mut self.reference {
            reference.note("destination read", 0, writes);
        }
        DestinationRead { writes, reads }
    }

    /// Replaces the pixels of the current target that Skia could change, and makes the pixels it drew into transparent.
    fn end_destination_read(&mut self, read: DestinationRead) {
        // The upload lands before the next render, so no draw of this painter may wait.
        let lists_are_empty = self.composition.painters.borrow()[self.depth]
            .lists
            .iter()
            .all(DrawList::is_empty);
        assert!(lists_are_empty, "no GPU draw waits during a destination read");
        let target = self.current_target_texture();
        let scratch = self
            .scratch
            .as_ref()
            .expect("the painter has its scratch until it finishes");
        let Some((pixels, stride, layer)) = self.composition.top_layer_pixels(&scratch.surface) else {
            unreachable!("the shadow draws into pixels in memory");
        };
        let writes = read.writes.translated(-layer.x, -layer.y);
        self.composition
            .upload_pixels(&target, read.writes, &pixels[offset_of(writes, stride)..], stride);
        clear_pixels(pixels, stride, read.reads.translated(-layer.x, -layer.y));
    }

    fn current_target_texture(&self) -> Texture {
        self.composition.painters.borrow()[self.depth]
            .lists
            .last()
            .expect("a painter has the list of its target")
            .target
            .clone()
    }
}

impl CallHandler for GpuPainter<'_> {
    fn handle(&mut self, call: Call<'_>) -> Answer {
        if let Some(reference) = &mut self.reference {
            reference.forward(call);
        }
        let class = class_of(&call);
        if self.range.is_some() {
            return self.handle_in_range(call, class);
        }
        match class {
            Class::State => self.handle_state(call),
            Class::NativeLeaf(fallback) => self.draw_leaf(call, fallback),
            Class::NativeLayer => self.push_layer(call),
            Class::Fallback(fallback) => {
                if let Call::PushLayer(layer) = call {
                    self.counters.layer_fallbacks[LayerFallback::of_layer(layer) as usize] += 1;
                }
                self.fall_back(call, fallback)
            }
            // Such a call outside a range is not expected. Reading the destination is right for any call.
            Class::InsideRange => self.fall_back(
                call,
                Fallback::ReadsDestination {
                    writes: Bound::Clip,
                    reads_around: false,
                },
            ),
        }
    }
}

/// Maps a rect through a matrix that only scales and translates, as Skia does, and answers its edges in order.
fn map_scale_translate(state: &FfiCanvasState, rect: FloatRect) -> [f32; 4] {
    let x0 = rect.x * state.scale_x + state.translate_x;
    let x1 = (rect.x + rect.width) * state.scale_x + state.translate_x;
    let y0 = rect.y * state.scale_y + state.translate_y;
    let y1 = (rect.y + rect.height) * state.scale_y + state.translate_y;
    [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)]
}

/// The edges of the bounds of a rect mapped through a 4x4 matrix, or None where a corner is not in front.
fn map_projective(matrix: &FloatMatrix4x4, rect: FloatRect) -> Option<[f32; 4]> {
    let mut edges = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
    for (x, y) in [
        (rect.x, rect.y),
        (rect.x + rect.width, rect.y),
        (rect.x, rect.y + rect.height),
        (rect.x + rect.width, rect.y + rect.height),
    ] {
        let [x, y, _, w] = matrix.map_vector4([x, y, 0.0, 1.0]);
        if w.is_nan() || w <= 1e-6 || !x.is_finite() || !y.is_finite() {
            return None;
        }
        edges = [
            edges[0].min(x / w),
            edges[1].min(y / w),
            edges[2].max(x / w),
            edges[3].max(y / w),
        ];
    }
    Some(edges)
}

/// The pixels that a rect covers under a matrix that only scales and translates, where every edge lands on a whole
/// pixel. Skia fills exactly those pixels then, with or without antialiasing. None for other rects.
fn whole_pixel_rect(state: &FfiCanvasState, rect: FloatRect) -> Option<IntRect> {
    let edges = map_scale_translate(state, rect);
    let fits = |value: f32| value.is_finite() && value == value.floor() && value.abs() < 1e9;
    if !edges.iter().all(|edge| fits(*edge)) {
        return None;
    }
    let [left, top, right, bottom] = edges.map(|edge| edge as i32);
    Some(IntRect::new(left, top, right - left, bottom - top))
}

fn whole_rect(rect: FloatRect) -> Option<IntRect> {
    let edges = [rect.x, rect.y, rect.width, rect.height];
    let fits = |value: f32| value.is_finite() && value == value.floor() && value.abs() < 1e9;
    edges
        .iter()
        .all(|edge| fits(*edge))
        .then(|| IntRect::new(rect.x as i32, rect.y as i32, rect.width as i32, rect.height as i32))
}

/// The bounds of the pixels within `rect` that are not transparent, or None where all are.
fn bounds_of_drawn_pixels(pixels: &[u8], stride: usize, rect: IntRect) -> Option<IntRect> {
    let mut bounds: Option<IntRect> = None;
    for y in rect.y..rect.bottom() {
        let start = y as usize * stride + rect.x as usize * 4;
        let row = &pixels[start..start + rect.width as usize * 4];
        // NB: An OR over the whole row runs fast, as it has no early exit.
        if row.iter().fold(0, |any, byte| any | byte) == 0 {
            continue;
        }
        let texels = row.as_chunks::<4>().0;
        let first = texels.iter().position(|texel| *texel != [0; 4]).unwrap_or(0) as i32;
        let last = texels.iter().rposition(|texel| *texel != [0; 4]).unwrap_or(0) as i32;
        let row_bounds = IntRect::new(rect.x + first, y, last - first + 1, 1);
        bounds = Some(bounds.map_or(row_bounds, |bounds| bounds.united(row_bounds)));
    }
    bounds
}

/// Where the first pixel of the rect is in memory.
fn offset_of(rect: IntRect, stride: usize) -> usize {
    rect.y as usize * stride + rect.x as usize * 4
}

fn clear_pixels(pixels: &mut [u8], stride: usize, rect: IntRect) {
    for y in rect.y..rect.bottom() {
        let start = y as usize * stride + rect.x as usize * 4;
        pixels[start..start + rect.width as usize * 4].fill(0);
    }
}

fn byte_count(rect: IntRect) -> u64 {
    rect.width.max(0) as u64 * rect.height.max(0) as u64 * 4
}

fn to_gpu_rect(rect: FloatRect) -> Rect {
    Rect::new(rect.x, rect.y, rect.width, rect.height)
}

fn texture_rect(texture: &Texture) -> Rect {
    Rect::new(0.0, 0.0, texture.width() as f32, texture.height() as f32)
}

fn to_gpu_int_rect(rect: IntRect) -> compositor_renderer::IntRect {
    compositor_renderer::IntRect::new(rect.x, rect.y, rect.width, rect.height)
}

/// Marks the pixels in the texture of the target as current after the paint.
pub fn target_texture_is_current(target: &PaintingSurface) {
    gpu_composition::texture_alone_is_current(target);
}
