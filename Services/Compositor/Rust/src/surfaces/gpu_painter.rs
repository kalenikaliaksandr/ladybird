/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A painter that draws what it can through wgpu and has Skia draw the rest, with the pixels that Skia alone makes.
//!
//! The painter keeps the matrix, the clips and the layers of the save stack itself, as Skia's raster canvas keeps them,
//! see canvas_state.rs. It answers the queries of the replay from them, and takes the matrix and the clip of each GPU
//! draw from them. For what Skia draws, it keeps a shadow: a Skia painter on a scratch surface in memory, of the size of
//! the target, which is transparent where nothing is pending in it. The shadow starts at the first call that needs Skia,
//! see `GpuPainter::ensure_shadow()`, so a paint that the GPU draws entirely makes no call into Skia. paint_classes.rs
//! gives each call one of five classes:
//!
//! 1. A call of the state changes the save stack of the painter, which answers the queries. Where only Skia knows the
//!    clip exactly, as on a rounded corner or a path, the answers come from the bounds of the shapes of the clip, see
//!    canvas_state.rs, and only where those are not known either, the shadow answers. Before the shadow takes any call,
//!    it is brought in step: it pops the levels that the painter popped since, and makes the calls that opened the
//!    levels it does not hold yet.
//! 2. A native leaf does not go to the shadow. It goes to the list of GPU draws of the target, with the matrix and the
//!    clip of the painter. A clip that is not one rect goes to the renderer as its shapes, see native_clips.rs.
//! 3. A self-contained fallback goes to the shadow, which draws it into the scratch. Before the next GPU draw, before a
//!    native layer opens or closes, and at the end of the paint, the scratch is cut: the part that holds pixels is
//!    uploaded and drawn over the target with source-over, and set back to transparent in memory. Skia drew into a
//!    transparent scratch what it would draw over the target, so source-over of the scratch gives the same pixels.
//! 4. A destination-reading fallback needs the true pixels below it. The scratch is cut, the GPU draws run, and the
//!    pixels of the target are read back into the scratch. Skia then draws over them, the result replaces those pixels
//!    of the target, and the scratch is set back to transparent.
//! 5. A native layer gets a texture of its own that holds the pixels of its bounds, see `Renderer::render_part()`. The
//!    GPU draws inside go to it, and it is drawn into its parent when the layer closes, through the clip that it was
//!    pushed under: with the opacity and the blend mode, through the filter graph of its filter, see filter_graphs.rs,
//!    or multiplied by the texture of a mask layer that closed over it first. A mask and an isolated group open the
//!    same levels as Skia: a clip, the layer of the content, and later the layer of the mask. A backdrop filter on a
//!    layer without other effects is drawn in place, and a plain level stands for the layer; with other effects, the
//!    texture of the layer starts with the backdrop filter of the texture of its parent. The texture of the layer of a
//!    filter holds what the filter reads, also past the edges of the target. Where the shadow is brought in step inside
//!    a layer, it opens the same layer, without a backdrop filter, so that Skia draws what falls back inside it at the
//!    same pixels as without the GPU. Cuts and destination reads then take the pixels of that layer, and the layer is
//!    transparent when it closes, so it leaves the scratch below as it was. A filter whose result is transparent where
//!    its source is keeps it so. A filter that draws where its source is transparent, as a flood, is followed in the
//!    layer of the shadow by a color matrix that makes every pixel transparent.
//!
//! The records of a tile go into a raster of their own, which a painter of the GPU on a surface of its own paints, see
//! tile_rasters.rs. Where the command that draws the raster falls back, Skia first takes the raster from that surface.
//!
//! A fallback that opens something, such as a layer, makes a range: every call goes to the shadow until the call that
//! closes it, and the save stack of the painter does not change. A self-contained range that draws in place, such as a
//! vector image, can hold a call that reads the destination. The range then reads the target back at that call, and
//! replaces the pixels of its bound at its end.
//!
//! Ranges are not cut, so the only Skia layers open at a cut are those of native layers, and the cut takes the
//! innermost one, which is where Skia draws. Skia only draws after the shadow is brought in step, and every native
//! layer cuts when it opens or closes, so the scratch holds pending pixels only while the innermost layer of the shadow
//! is that of the painter.
//!
//! Where the painting allows LCD text, the painter follows the rule of the Skia player: an opaque fill of normal blend
//! at the base of the save stack under a matrix that only translates makes its pixels, rounded inwards, the opaque text
//! background, and a later such fill replaces it where it contains it. A glyph run under such a matrix, horizontal,
//! without a stroke and with no layer open, whose bounds grown by 2 pixels lie inside that background, draws LCD masks,
//! see `run_draws_lcd_text()`; other runs draw gray masks. A layer that can draw directly for LCD text is a plain level
//! where there is such a background. The shadow draws gray text only, as it draws over transparent pixels.

use crate::raster_host::{FfiCanvasState, FfiGlyphRun, GlyphMaskFormat, GlyphRunDrawing, PaintingResources};
use crate::surfaces::canvas_state::{
    self, CanvasState, ClipElement, Coverage, Edges, LayerBounds, MatrixClass, Opener, normalized_perspective,
};
use crate::surfaces::filter_graphs::{self, FilterSpace, OwnedGraph};
use crate::surfaces::glyph_masks::{
    GLYPH_RECORD_SIZE, GlyphCache, MOST_GLYPHS_OF_A_RUN, PlacedMask, RunFallback, RunMatrix, RunToPlace,
};
use crate::surfaces::gpu_composition::{self, Fallback as SurfaceFallback, GpuComposition, GpuSide, ListBudget};
use crate::surfaces::gradient_draws::{self, Fill};
use crate::surfaces::image_draws::{self, ImageDraw, ImageShape};
use crate::surfaces::image_textures::ImageFallback;
use crate::surfaces::native_clips::{
    self, ClipFallback, NativeClip, NativeClips, NativeElement, NativeShape, Placement,
};
use crate::surfaces::paint_classes::{Bound, Class, Fallback, class_of};
use crate::surfaces::painter_calls::{self, Answer, CALL_ROW_COUNT, Call, CallHandler, Isolation, row_name};
use crate::surfaces::painter_differential::{AnswerKind, CheckKind, MaskRole, MaskSource, Reference};
use crate::surfaces::painting_surface::PaintingSurface;
use crate::surfaces::shadow_draws::{self, ShadowDraw, ShadowDrawClip, ShadowDrawShape};
use crate::surfaces::shape_draws::{self, ShapeContext, ShapeDraw, Shapes};
use crate::surfaces::tile_rasters::TileRasterKey;
use crate::surfaces::video_textures::VideoFallback;
use compositor_renderer::{
    Atlas, BackdropFilter, BackdropTexture, BlendMode, Clip, Color as GpuColor, Draw, Filter, FilterGraph,
    FilteredTexture, MaskKind, MaskPlacement, Pattern, Rect, RoundedRect, RoundedRectRing, Shadow as RendererShadow,
    SourceConstraint, TargetPart, Texture, Tiling, Transform,
};
use libcompositing_rust::display_list::commands::{
    ClipMode, DisplayListCommandType, DisplayListDataSpan, DrawCanvas, DrawEllipse, DrawGlyphRun, DrawLine, DrawRect,
    DrawRepeatedDecodedImageFrame, DrawRepeatedTile, DrawScaledDecodedImageFrame, DrawTiledDecodedImageFrame,
    DrawVideoFrame, FillPath, FillRoundedRectRing, PaintCaret, PaintConicGradient, PaintInnerBoxShadow,
    PaintLinearGradient, PaintOuterBoxShadow, PaintPathBoxShadow, PaintRadialGradient, PaintTextShadow, ReplayClip,
    ReplayLayer, StrokePath, TextShadowLayer,
};
use libcompositing_rust::host::{
    CompositedContextDraw, FfiRasterPainter, ResolvedFillRect, SurfaceDraw, TileRaster, VectorImagePlacement,
    VectorImageReplay,
};
use libgfx_rust::filter::Filter as GfxFilter;
use libgfx_rust::{
    AffineTransform, CompositingAndBlendingOperator, FloatMatrix4x4, FloatRect, GlyphRunOrientation, IntPoint, IntRect,
    IntSize,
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
    /// Where the texture lies in the target of the painter, see `Renderer::render_part()`. The draws are in pixels of
    /// the target of the painter.
    pub part: TargetPart,
    draws: Vec<ListedDraw>,
    scissor: Option<IntRect>,
    /// The clips that the draws set, by their index, and the one that the last draw set.
    pub clips: Vec<Rc<NativeClip>>,
    clip: Option<usize>,
    /// The rects of the cut texture that the draws read.
    cut_regions: Vec<IntRect>,
    /// The masks that the glyph runs of the list draw.
    glyph_masks: Vec<PlacedMask>,
    /// The image draws of the list.
    images: Vec<ImageDraw>,
    /// The shape draws of the list.
    shapes: Vec<ShapeDraw>,
    /// The rings of the list: shape draws under a cutout that the renderer draws as one draw each.
    rings: Vec<RoundedRectRing<'static>>,
    /// The box and text shadows of the list.
    shadow_draws: Vec<ShadowDraw>,
    /// The draws through filter graphs of the list.
    filter_draws: Vec<FilterDraw>,
    /// What the draws take of what one render holds, see `ListBudget`.
    used: ListBudget,
    /// Textures of native layers that the draws read, which go back to the spares once the draws ran.
    pub textures_to_release: Vec<Texture>,
}

impl DrawList {
    pub fn new(target: Texture) -> Self {
        let part = TargetPart {
            x: 0,
            y: 0,
            width: target.width(),
            height: target.height(),
        };
        Self::of_part(target, part)
    }

    fn of_part(target: Texture, part: TargetPart) -> Self {
        Self {
            target,
            part,
            draws: Vec::new(),
            scissor: None,
            clips: Vec::new(),
            clip: None,
            cut_regions: Vec::new(),
            glyph_masks: Vec::new(),
            images: Vec::new(),
            shapes: Vec::new(),
            rings: Vec::new(),
            shadow_draws: Vec::new(),
            filter_draws: Vec::new(),
            used: ListBudget::default(),
            textures_to_release: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.draws.is_empty()
    }

    /// The pixels of the target of the painter that the texture holds.
    fn texture_rect(&self) -> IntRect {
        IntRect::new(
            self.part.x,
            self.part.y,
            self.target.width() as i32,
            self.target.height() as i32,
        )
    }

    fn push(&mut self, placement: &Placement, draw: ListedDraw) {
        self.set_clip(placement.clip.as_ref());
        if self.scissor != Some(placement.scissor) {
            self.draws.push(ListedDraw::Scissor(placement.scissor));
            self.scissor = Some(placement.scissor);
        }
        self.draws.push(draw);
    }

    /// The index of the clip in the list. A clip that one of the last draws set has its index already.
    fn clip_index(&mut self, clip: &Rc<NativeClip>) -> usize {
        const RECENT_CLIPS: usize = 4;
        let recent = self.clips.len().saturating_sub(RECENT_CLIPS);
        if let Some(index) = self.clips[recent..].iter().rposition(|listed| Rc::ptr_eq(listed, clip)) {
            return recent + index;
        }
        self.used.add_clip(clip);
        self.clips.push(clip.clone());
        self.clips.len() - 1
    }

    fn set_clip(&mut self, clip: Option<&Rc<NativeClip>>) {
        let index = clip.map(|clip| self.clip_index(clip));
        if self.clip != index {
            self.draws.push(ListedDraw::Clip(index));
            self.clip = index;
        }
    }

    /// Whether the list can take draws at these placements, which take `more` besides their clips, besides the draws
    /// it holds, with what one render holds.
    fn fits(&self, placements: [Option<&Placement>; 2], more: &ListBudget, budget: &ListBudget) -> bool {
        let mut used = self.used;
        for placement in placements.into_iter().flatten() {
            if let Some(clip) = &placement.clip {
                used.add_clip(clip);
            }
        }
        used.add(more);
        used.fits(budget)
    }

    fn push_glyphs(&mut self, placement: &Placement, color: GpuColor, masks: &[PlacedMask]) {
        let start = self.glyph_masks.len();
        self.glyph_masks.extend_from_slice(masks);
        self.push(
            placement,
            ListedDraw::Glyphs {
                color,
                masks: start..self.glyph_masks.len(),
            },
        );
    }

    fn push_images(&mut self, placement: &Placement, images: &[ImageDraw]) {
        let start = self.images.len();
        self.images.extend_from_slice(images);
        self.push(placement, ListedDraw::Images(start..self.images.len()));
    }

    /// Adds the draws of a shape command. The draws that the cutout takes away from go to `cut`, which is where they
    /// land with the cutout, or become rings where the renderer has a ring for each. Answers whether they became rings.
    fn push_shapes(&mut self, placement: &Placement, cut: Option<&Placement>, shapes: &Shapes) -> bool {
        let mut index = 0;
        let mut has_rings = false;
        while index < shapes.draws.len() {
            let is_cut = shapes.draws[index].1;
            let end = shapes.draws[index..]
                .iter()
                .position(|(_, cut)| *cut != is_cut)
                .map_or(shapes.draws.len(), |length| index + length);
            if is_cut
                && let (Some(cut), Some(cutout)) = (cut, &shapes.cutout)
                && shapes.draws[index..end]
                    .iter()
                    .all(|(draw, _)| draw.as_ring(cutout).is_some())
            {
                // Under a clip with a mask, the renderer makes the clip with the cutout itself, so the list counts it.
                if let Some(clip) = &cut.clip {
                    self.used.add_clip(clip);
                }
                let start = self.rings.len();
                let rings = shapes.draws[index..end]
                    .iter()
                    .filter_map(|(draw, _)| draw.as_ring(cutout));
                self.rings.extend(rings);
                self.used.gradient_texels += (self.rings.len() - start) * shape_draws::RING_DATA_TEXELS;
                self.push(placement, ListedDraw::Rings(start..self.rings.len()));
                has_rings = true;
                index = end;
                continue;
            }
            let start = self.shapes.len();
            for (draw, _) in &shapes.draws[index..end] {
                self.used.coverage_bytes += draw.coverage_bytes();
                self.used.gradient_texels += draw.gradient_texels();
                self.shapes.push(draw.clone());
            }
            let placement = match (cut, is_cut) {
                (Some(cut), true) => cut,
                _ => placement,
            };
            self.push(placement, ListedDraw::Shapes(start..self.shapes.len()));
            index = end;
        }
        has_rings
    }

    fn push_filter(&mut self, placement: &Placement, draw: FilterDraw) {
        self.filter_draws.push(draw);
        self.push(placement, ListedDraw::Filter(self.filter_draws.len() - 1));
    }

    fn push_shadows(&mut self, placement: &Placement, shadows: &[ShadowDraw]) {
        let start = self.shadow_draws.len();
        for shadow in shadows {
            self.used.coverage_bytes += shadow.coverage_bytes();
            self.used.shadow_texels += shadow.region_texels(placement.scissor);
            self.used.gradient_texels += shadow_draws::CACHED_SHADOW_DATA_TEXELS;
            self.shadow_draws.push(shadow.clone());
        }
        self.push(placement, ListedDraw::Shadows(start..self.shadow_draws.len()));
    }

    /// The shadows of the list for the renderer, which `draws()` takes.
    pub fn renderer_shadows<'a>(&'a self, glyph_atlas: &'a Atlas) -> Vec<RendererShadow<'a>> {
        self.shadow_draws
            .iter()
            .map(|shadow| shadow.as_shadow(glyph_atlas))
            .collect()
    }

    /// The filter graphs of the list for the renderer, which `renderer_filters()` takes.
    pub fn renderer_filter_graphs(&self) -> Vec<FilterGraph<'_>> {
        self.filter_draws.iter().map(|draw| draw.graph.graph()).collect()
    }

    /// The draws through filter graphs of the list for the renderer, which `draws()` takes.
    pub fn renderer_filters<'a>(&'a self, graphs: &'a [FilterGraph<'a>]) -> Vec<RendererFilter<'a>> {
        self.filter_draws
            .iter()
            .zip(graphs)
            .map(|(draw, graph)| draw.as_filter(graph))
            .collect()
    }

    /// The patterns of the shape draws of the list for the renderer, one for each shape draw, which `draws()` takes.
    pub fn renderer_patterns(&self) -> Vec<Option<Pattern<'_>>> {
        self.shapes.iter().map(ShapeDraw::pattern).collect()
    }

    /// The draws for the renderer, which borrow the textures of the list, the atlases of glyph masks, the clips that
    /// `clips()` lent, the shadows that `renderer_shadows()` lent, the filters that `renderer_filters()` lent and the
    /// patterns that `renderer_patterns()` lent.
    pub fn draws<'a>(
        &'a self,
        glyphs: &'a GlyphCache,
        clips: &'a [Clip<'a>],
        shadows: &'a [RendererShadow<'a>],
        filters: &'a [RendererFilter<'a>],
        patterns: &'a [Option<Pattern<'a>>],
    ) -> Vec<Draw<'a>> {
        let mut draws = Vec::with_capacity(self.draws.len());
        for draw in &self.draws {
            match draw {
                ListedDraw::Clip(index) => draws.push(Draw::SetClip(index.map(|index| &clips[index]))),
                ListedDraw::Shadows(range) => {
                    for (draw, shadow) in self.shadow_draws[range.clone()].iter().zip(&shadows[range.clone()]) {
                        draw.push_draws(shadow, glyphs.atlas(), &mut draws);
                    }
                }
                ListedDraw::Shapes(range) => draws.extend(
                    self.shapes[range.clone()]
                        .iter()
                        .zip(&patterns[range.clone()])
                        .map(|(draw, pattern)| draw.as_draw(pattern.as_ref())),
                ),
                ListedDraw::Rings(range) => {
                    draws.extend(self.rings[range.clone()].iter().map(Draw::FillRoundedRectRing));
                }
                ListedDraw::Glyphs { color, masks } => {
                    draws.extend(self.glyph_masks[masks.clone()].iter().map(|mask| Draw::DrawMask {
                        atlas: glyphs.atlas_of(mask.format),
                        location: mask.location,
                        x: mask.x,
                        y: mask.y,
                        color: *color,
                        opacity: 1.0,
                        blend_mode: BlendMode::SourceOver,
                    }));
                }
                ListedDraw::Images(range) => draws.extend(self.images[range.clone()].iter().map(ImageDraw::as_draw)),
                ListedDraw::Filter(index) => draws.push(match &filters[*index] {
                    RendererFilter::Backdrop(backdrop) => Draw::BackdropFilter(backdrop),
                    RendererFilter::Filtered(filtered) => Draw::DrawFiltered(filtered),
                }),
                draw => draws.push(draw.as_draw()),
            }
        }
        draws
    }

    /// Forgets the draws after they ran. Answers the textures that they no longer read.
    pub fn did_render(&mut self) -> Vec<Texture> {
        self.draws.clear();
        self.scissor = None;
        self.clips.clear();
        self.clip = None;
        self.cut_regions.clear();
        self.glyph_masks.clear();
        self.images.clear();
        self.shapes.clear();
        self.rings.clear();
        self.shadow_draws.clear();
        self.filter_draws.clear();
        self.used = ListBudget::default();
        std::mem::take(&mut self.textures_to_release)
    }
}

/// A draw in a list, which holds the textures that it reads.
enum ListedDraw {
    Scissor(IntRect),
    /// Sets the clip of this index in `DrawList::clips`, or no clip.
    Clip(Option<usize>),
    /// Makes the pixels transparent. As the first draw of a list, this applies to the whole target.
    Clear,
    /// Draws in `DrawList::shapes`.
    Shapes(std::ops::Range<usize>),
    /// Draws in `DrawList::rings`.
    Rings(std::ops::Range<usize>),
    /// Boxed, as the handles of the texture make it much larger than the other draws.
    Texture(Box<TextureDraw>),
    /// The masks of a glyph run in `DrawList::glyph_masks`, in the color of the run.
    Glyphs {
        color: GpuColor,
        masks: std::ops::Range<usize>,
    },
    /// Draws in `DrawList::images`.
    Images(std::ops::Range<usize>),
    /// Draws in `DrawList::shadow_draws`.
    Shadows(std::ops::Range<usize>),
    /// The draw of this index in `DrawList::filter_draws`.
    Filter(usize),
    /// Boxed, as the handles of the textures make it much larger than the other draws.
    MaskedTexture(Box<MaskedTextureDraw>),
}

#[derive(Clone)]
struct TextureDraw {
    texture: Texture,
    source: Rect,
    destination: Rect,
    transform: Transform,
    filter: Filter,
    opacity: f32,
    blend_mode: BlendMode,
}

/// A texture multiplied by a mask, see `Draw::DrawMaskedTexture`.
struct MaskedTextureDraw {
    texture: Texture,
    source: Rect,
    mask: Texture,
    mask_source: Rect,
    kind: MaskKind,
    destination: Rect,
    opacity: f32,
}

/// A draw through a filter graph, which `DrawList::filter_draws` holds.
struct FilterDraw {
    graph: OwnedGraph,
    kind: FilterDrawKind,
}

enum FilterDrawKind {
    /// The backdrop of the region, filtered, over the backdrop, see `Draw::BackdropFilter`.
    Backdrop {
        region: RoundedRect,
        base_color: GpuColor,
        /// The pixels that hold the backdrop, where it is a layer.
        backdrop: Option<IntRect>,
        /// The texture that holds the backdrop, and the pixel of the target that its top-left texel holds, where it is
        /// not the target of the list.
        source: Option<(Texture, i32, i32)>,
    },
    /// A texture through the graph, see `Draw::DrawFiltered`.
    Filtered {
        texture: Texture,
        source: compositor_renderer::IntRect,
        x: i32,
        y: i32,
        opacity: f32,
        blend_mode: BlendMode,
    },
}

/// A draw through a filter graph as the renderer takes it.
pub enum RendererFilter<'a> {
    Backdrop(BackdropFilter<'a>),
    Filtered(FilteredTexture<'a>),
}

impl FilterDraw {
    fn as_filter<'a>(&'a self, graph: &'a FilterGraph<'a>) -> RendererFilter<'a> {
        match &self.kind {
            FilterDrawKind::Backdrop {
                region,
                base_color,
                backdrop,
                source,
            } => RendererFilter::Backdrop(BackdropFilter {
                region: *region,
                graph,
                base_color: *base_color,
                backdrop: backdrop.map(to_gpu_int_rect),
                source: source
                    .as_ref()
                    .map(|(texture, x, y)| BackdropTexture { texture, x: *x, y: *y }),
            }),
            FilterDrawKind::Filtered {
                texture,
                source,
                x,
                y,
                opacity,
                blend_mode,
            } => RendererFilter::Filtered(FilteredTexture {
                texture,
                source: *source,
                x: *x,
                y: *y,
                graph,
                opacity: *opacity,
                blend_mode: *blend_mode,
            }),
        }
    }
}

impl ListedDraw {
    fn as_draw(&self) -> Draw<'_> {
        match self {
            Self::Scissor(rect) => Draw::SetScissor(Some(to_gpu_int_rect(*rect))),
            Self::Clear => Draw::Clear(GpuColor::default()),
            Self::MaskedTexture(draw) => Draw::DrawMaskedTexture {
                texture: &draw.texture,
                source: draw.source,
                mask: &draw.mask,
                mask_source: draw.mask_source,
                kind: draw.kind,
                destination: draw.destination,
                transform: Transform::IDENTITY,
                filter: Filter::Nearest,
                opacity: draw.opacity,
            },
            Self::Texture(draw) => Draw::DrawTexture {
                texture: &draw.texture,
                source: draw.source,
                destination: draw.destination,
                transform: draw.transform,
                filter: draw.filter,
                opacity: draw.opacity,
                blend_mode: draw.blend_mode,
            },
            Self::Glyphs { .. }
            | Self::Images(_)
            | Self::Shapes(_)
            | Self::Rings(_)
            | Self::Shadows(_)
            | Self::Filter(_)
            | Self::Clip(_) => {
                unreachable!(
                    "DrawList::draws() draws the masks of glyph runs, the images, the shapes, the shadows, the filters \
                     and the clips"
                )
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
    /// The draws in `GpuPainter::shapes`.
    Shapes,
    /// The draws in `GpuPainter::shadow_draws`.
    Shadows,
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

/// A layer that the GPU draws, which the level of `serial` of the save stack opened.
struct NativeLayer {
    serial: u64,
    /// The pixels that the texture holds, within those of the layer.
    bounds: IntRect,
    /// The pixels of the layer, as Skia makes it.
    layer_bounds: IntRect,
    opacity: f32,
    blend_mode: BlendMode,
    /// The filter that the texture goes through into the parent.
    filter: Option<OwnedGraph>,
    role: LayerRole,
    /// The mask that the texture is multiplied by before its effects apply.
    mask: Option<LayerMask>,
    texture: Texture,
    /// The pixel of the target of the painter that the top-left texel of the texture holds.
    origin: (i32, i32),
    /// Whether it is composited through the clip that it was pushed under, which is not one rect.
    through_clip: bool,
    /// The bytes of the filter of the layer that the shadow opens for it, where they are not those of the replay, see
    /// `shadow_filter()`. The level of the layer points to them.
    _shadow_filter: Option<Box<[u8]>>,
}

/// What a native layer is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayerRole {
    /// It goes into its parent with its effects: a layer of push_layer, the content of a mask, or a group.
    Content,
    /// It holds a mask of the layer below it, which takes the alpha or the luminance of its pixels.
    Mask(MaskKind),
}

/// The pixels of a mask layer that closed, which the layer below it is multiplied by.
struct LayerMask {
    texture: Texture,
    origin: (i32, i32),
    kind: MaskKind,
}

/// A mask or a group that the GPU draws, by the serials of the levels of the save stack that it opened.
#[derive(Clone, Copy, Debug)]
struct OpenMask {
    kind: MaskOpener,
    /// The level of the layer of its content, which is over the level of the clip around it.
    content: u64,
    /// The levels of the layer of the mask and of the clip in it, once the mask began.
    mask: Option<(u64, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MaskOpener {
    PushMask,
    Group,
}

/// The raster of a tile on the GPU, see tile_rasters.rs.
#[derive(Clone)]
struct NativeTile {
    surface: Rc<PaintingSurface>,
    texture: Texture,
    /// The size of the tile and the raster scale, as the replay gave them.
    size: IntSize,
    raster_scale: i32,
}

/// The raster of a tile that a painter of the GPU paints now.
struct TilePaint<'a> {
    painter: GpuPainter<'a>,
    tile: NativeTile,
    /// The key in the cache, for a raster that can be kept.
    key: Option<TileRasterKey>,
}

/// The Skia painter on a scratch surface, which draws what the GPU does not.
struct Shadow {
    painter: FfiRasterPainter,
    scratch: Scratch,
    save_count_of_scratch: i32,
    /// The calls of the save stack that the shadow holds, outermost first, see `GpuPainter::bring_shadow_in_step()`.
    holds: Vec<Held>,
    /// Whether the shadow was brought in step since it started.
    was_brought_in_step: bool,
    /// The version of the save stack that the shadow was last brought in step with.
    in_step_with: Option<u64>,
    /// Whether the shadow began painting after the reference of the check against Skia, so that it ends first.
    began_after_reference: bool,
}

/// A call of the save stack that the shadow holds: the call that opened a level, or the last set_matrix in it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Held {
    serial: u64,
    opens: bool,
}

/// Why the shadow of a paint started: the first call that needed Skia.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadowStart {
    /// A leaf that the GPU does not draw.
    Leaf,
    /// A layer, a mask or a group that the GPU does not draw.
    Range,
    /// A call that Skia draws over the pixels of the target.
    DestinationRead,
    /// Only Skia knows whether it replays the records of a tile.
    TileRaster,
    /// Only Skia knows the clip, as for a rounded corner or a path.
    Clip,
    /// Only Skia knows the bounds of a layer, as under perspective.
    LayerBounds,
    /// The check against Skia compares every answer from the start.
    Check,
}

impl ShadowStart {
    const ALL: [Self; 7] = [
        Self::Leaf,
        Self::Range,
        Self::DestinationRead,
        Self::TileRaster,
        Self::Clip,
        Self::LayerBounds,
        Self::Check,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Leaf => "leaf",
            Self::Range => "range",
            Self::DestinationRead => "destination_read",
            Self::TileRaster => "tile_raster",
            Self::Clip => "clip",
            Self::LayerBounds => "layer_bounds",
            Self::Check => "check",
        }
    }

    fn of_fallback(call: &Call<'_>, fallback: Fallback) -> Self {
        match (fallback, call) {
            (Fallback::ReadsDestination { .. }, _) => Self::DestinationRead,
            (_, Call::BeginTileRaster(_)) => Self::TileRaster,
            (_, Call::PushLayer(_) | Call::PushMask { .. } | Call::BeginIsolatedGroup(_)) => Self::Range,
            _ => Self::Leaf,
        }
    }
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
    /// The matrix of the target does more than scale and translate, or its clip is not one rect.
    TargetState,
    /// The target cannot have a texture.
    NoTexture,
}

impl WholeSkiaPaint {
    pub const ALL: [Self; 2] = [Self::TargetState, Self::NoTexture];

    fn name(self) -> &'static str {
        match self {
            Self::TargetState => "target_state",
            Self::NoTexture => "no_texture",
        }
    }
}

/// Why a call that the GPU can draw went to the shadow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LeafFallback {
    /// The renderer does not take the clip, for a reason of `ClipFallback`.
    ClipNotRect,
    /// The matrix does more than scale and translate.
    Matrix,
    /// The matrix has perspective, where the rasterizer of paths does not take it, or a corner of the shape is behind
    /// the viewer.
    Perspective,
    /// Skia draws a stroke without width as a hairline.
    Hairline,
    /// The shape is filled or stroked with a pattern.
    ShapePaintStyle,
    /// The gradient interpolates in a color space that Skia does not know.
    GradientColorSpace,
    /// The geometry of the gradient has no size, which Skia draws in a way that was not measured.
    GradientDegenerate,
    /// A gradient on coverage in pixels of the target, under a matrix with perspective.
    GradientPerspective,
    /// The data of the gradient is larger than what one render holds.
    GradientTooLarge,
    /// A shadow of a path under a matrix with perspective.
    ShadowPerspective,
    /// A text shadow under a matrix that scales x and y apart, which Skia blurs apart.
    ShadowScale,
    /// The blur of the shadow needs a region larger than the renderer makes.
    ShadowTooLarge,
    /// The sigma of the blur is larger than the renderer blurs with.
    ShadowLargeBlur,
    /// The rasterizer of paths refused the path, or its coverage is larger than one render holds.
    PathRefused,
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
    /// The font asks for LCD antialiasing where the GPU does not draw it, as a font smoothing of macOS does.
    TextSubpixelSmoothing,
    /// The font has glyphs in color, and the run is under a matrix that turns, skews or flips, with a color that is not
    /// opaque.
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
    /// The run is under a matrix that turns, skews or flips, and its masks would take more than such masks may take in a
    /// frame.
    TextMaskBudget,
    /// The context holds no such image frame.
    ImageMissing,
    /// The pixels of the image are not 8 bits per channel with four channels.
    ImageFormat,
    /// The renderer cannot convert from the color space of the pixels of the image as Skia does.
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
    /// The frame of the video is in a surface of a hardware decoder, not in memory.
    VideoSurface,
    /// The planes of the frame of the video do not hold it, or the renderer does not take their layout.
    VideoFormat,
    /// The renderer cannot convert from the color space of the frame of the video as Skia does.
    VideoColorSpace,
    /// Skia made the raster of the tile that the command draws.
    TileRasterInSkia,
}

impl LeafFallback {
    const ALL: [Self; 41] = [
        Self::ClipNotRect,
        Self::Matrix,
        Self::Perspective,
        Self::Hairline,
        Self::ShapePaintStyle,
        Self::GradientColorSpace,
        Self::GradientDegenerate,
        Self::GradientPerspective,
        Self::GradientTooLarge,
        Self::ShadowPerspective,
        Self::ShadowScale,
        Self::ShadowTooLarge,
        Self::ShadowLargeBlur,
        Self::PathRefused,
        Self::Geometry,
        Self::Shape,
        Self::SourceTexture,
        Self::SourceIsTarget,
        Self::TextStroke,
        Self::TextSubpixelSmoothing,
        Self::TextColorGlyphs,
        Self::TextPaths,
        Self::TextFont,
        Self::TextPlacement,
        Self::TextGlyphCount,
        Self::TextMask,
        Self::TextMaskBudget,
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
        Self::VideoSurface,
        Self::VideoFormat,
        Self::VideoColorSpace,
        Self::TileRasterInSkia,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::ClipNotRect => "clip_not_rect",
            Self::Matrix => "matrix",
            Self::Perspective => "perspective",
            Self::Hairline => "hairline",
            Self::ShapePaintStyle => "shape_paint_style",
            Self::GradientColorSpace => "gradient_color_space",
            Self::GradientDegenerate => "gradient_degenerate",
            Self::GradientPerspective => "gradient_perspective",
            Self::GradientTooLarge => "gradient_too_large",
            Self::ShadowPerspective => "shadow_perspective",
            Self::ShadowScale => "shadow_scale",
            Self::ShadowTooLarge => "shadow_too_large",
            Self::ShadowLargeBlur => "shadow_large_blur",
            Self::PathRefused => "path_refused",
            Self::Geometry => "geometry",
            Self::Shape => "shape",
            Self::SourceTexture => "source_texture",
            Self::SourceIsTarget => "source_is_target",
            Self::TextStroke => "text_stroke",
            Self::TextSubpixelSmoothing => "text_subpixel_smoothing",
            Self::TextColorGlyphs => "text_color_glyphs",
            Self::TextPaths => "text_paths",
            Self::TextFont => "text_font",
            Self::TextPlacement => "text_placement",
            Self::TextGlyphCount => "text_glyph_count",
            Self::TextMask => "text_mask",
            Self::TextMaskBudget => "text_mask_budget",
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
            Self::VideoSurface => "video_surface",
            Self::VideoFormat => "video_format",
            Self::VideoColorSpace => "video_color_space",
            Self::TileRasterInSkia => "tile_raster_in_skia",
        }
    }

    fn from_video_fallback(fallback: VideoFallback) -> Self {
        match fallback {
            VideoFallback::Surface => Self::VideoSurface,
            VideoFallback::Format => Self::VideoFormat,
            VideoFallback::ColorSpace => Self::VideoColorSpace,
            VideoFallback::TooLarge => Self::ImageTooLarge,
            VideoFallback::TextureCreationFailed => Self::ImageTextureCreationFailed,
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
            RunFallback::Drawing(GlyphRunDrawing::SubpixelAntialiasing) => Self::TextSubpixelSmoothing,
            RunFallback::Drawing(GlyphRunDrawing::UnmeasuredPlacement) => Self::TextPlacement,
            RunFallback::Drawing(_) => Self::TextFont,
            RunFallback::Mask => Self::TextMask,
            RunFallback::TransformedMaskBudget => Self::TextMaskBudget,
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

/// Why a layer, a backdrop filter, a mask or a group was not native.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayerFallback {
    /// The bytes of a filter hold a graph that the renderer does not draw as Skia does, as one with an image that has
    /// no texture.
    FilterGraph,
    /// The filter can draw where its source is transparent, as a flood does, and the shadow has no filter for it that
    /// draws nothing, as for a graph nested too deep.
    FilterWithoutSource,
    /// A blur of the filter is wider than any that was measured against Skia.
    FilterLargeBlur,
    /// The matrix does more than scale by positive factors and translate, where the parameters of a filter map, and the
    /// filter does more than change each pixel alone.
    FilterMatrix,
    /// Only Skia knows the bounds of the layer, as under perspective.
    LayerBounds,
    /// No texture can hold what the layer holds, as for the layer of a wide filter.
    LayerTooLarge,
    /// A backdrop filter whose blur mirrors at an edge outside the target.
    BackdropEdge,
    ClipNotRect,
    /// Skia made no layer with pixels in memory, as for an empty clip.
    NoLayerPixels,
}

impl LayerFallback {
    const ALL: [Self; 9] = [
        Self::FilterGraph,
        Self::FilterWithoutSource,
        Self::FilterLargeBlur,
        Self::FilterMatrix,
        Self::LayerBounds,
        Self::LayerTooLarge,
        Self::BackdropEdge,
        Self::ClipNotRect,
        Self::NoLayerPixels,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::FilterGraph => "filter_graph",
            Self::FilterWithoutSource => "filter_without_source",
            Self::FilterLargeBlur => "filter_large_blur",
            Self::FilterMatrix => "filter_matrix",
            Self::LayerBounds => "layer_bounds",
            Self::LayerTooLarge => "layer_too_large",
            Self::BackdropEdge => "backdrop_edge",
            Self::ClipNotRect => "clip_not_rect",
            Self::NoLayerPixels => "no_layer_pixels",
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
    /// Backdrop filters that the GPU drew in place.
    pub native_backdrops: u64,
    /// Native layers that went through a filter.
    pub native_filters: u64,
    /// Native layers that a mask multiplied.
    pub native_masks: u64,
    /// By `LayerFallback::ALL`.
    pub layer_fallbacks: [u64; LayerFallback::ALL.len()],
    /// Calls that the GPU can draw that went to the shadow, by `LeafFallback::ALL`.
    pub leaf_fallbacks: [u64; LeafFallback::ALL.len()],
    /// Of those, the calls under a matrix that does more than scale and translate.
    pub transformed_leaf_fallbacks: [u64; LeafFallback::ALL.len()],
    /// Calls that the GPU can draw, per row of `Call::row()` and by `MatrixClass::ALL` of their matrix: native, and gone
    /// to the shadow.
    pub leaves_by_matrix: [[[u64; 2]; MatrixClass::ALL.len()]; CALL_ROW_COUNT],
    /// Time in the shadow for what it draws.
    pub shadow: Duration,
    /// Paints that never started their shadow.
    pub paints_without_shadow: u64,
    /// Paints that started their shadow, by `ShadowStart::ALL` of the first call that needed Skia, and by its row.
    pub shadow_starts: [u64; ShadowStart::ALL.len()],
    pub shadow_starts_by_row: [u64; CALL_ROW_COUNT],
    /// Shadows that could not start, after which Skia drew nothing in the paint.
    pub shadow_start_failures: u64,
    /// Calls of the state made to the shadow when it was first brought in step, and later to keep it in step.
    pub state_calls_replayed: u64,
    pub state_calls_forwarded: u64,
    /// Calls into the C++ painter of the shadow, with those that begin and end its painting.
    pub shadow_painter_calls: u64,
    /// Calls into the host for the canvas and the pixels of the scratch.
    pub scratch_host_calls: u64,
    /// Queries, draws and layers that the shadow answered, as only Skia knew the clip or the bounds of a layer.
    pub answers_from_skia: u64,
    /// Layers that Skia sized other than the painter, which should not happen.
    pub layer_bounds_differed: u64,
    /// Layers that empty the clip, inside which nothing draws.
    pub empty_layers: u64,
    /// Native draws and layers whose clip the renderer did not take, by `ClipFallback::ALL`.
    pub clip_fallbacks: [u64; ClipFallback::ALL.len()],
    /// Native draws by their clip: only a scissor rect where the clip is a rect that Skia knows, only a scissor rect
    /// made of the clips, and a clip of the renderer. Then the native layers composited through a clip of the renderer.
    pub draws_by_clip: [u64; 3],
    pub layers_through_clips: u64,
    /// Shape commands drawn under a cutout of their own, and those drawn as rings of the renderer instead.
    pub cutouts: u64,
    pub rings: u64,
    /// Box and text shadows that the renderer draws, one for each layer of a text shadow.
    pub shadow_draws: u64,
    /// Renders of the lists of a painter that ran early, as a list held what one render can hold.
    pub early_renders: u64,
    /// Answers that came from the bounds of a clip that only Skia knows exactly.
    pub answers_from_shape_bounds: u64,
    /// Rasters of tiles that the GPU painted, those that came from the cache instead, and those that Skia took from the
    /// GPU, as the command that draws them fell back.
    pub tile_rasters: u64,
    pub tile_raster_hits: u64,
    pub tiles_given_to_skia: u64,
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
            native_backdrops: 0,
            native_filters: 0,
            native_masks: 0,
            layer_fallbacks: [0; LayerFallback::ALL.len()],
            leaf_fallbacks: [0; LeafFallback::ALL.len()],
            transformed_leaf_fallbacks: [0; LeafFallback::ALL.len()],
            leaves_by_matrix: [[[0; 2]; MatrixClass::ALL.len()]; CALL_ROW_COUNT],
            shadow: Duration::ZERO,
            paints_without_shadow: 0,
            shadow_starts: [0; ShadowStart::ALL.len()],
            shadow_starts_by_row: [0; CALL_ROW_COUNT],
            shadow_start_failures: 0,
            state_calls_replayed: 0,
            state_calls_forwarded: 0,
            shadow_painter_calls: 0,
            scratch_host_calls: 0,
            answers_from_skia: 0,
            layer_bounds_differed: 0,
            empty_layers: 0,
            clip_fallbacks: [0; ClipFallback::ALL.len()],
            draws_by_clip: [0; 3],
            layers_through_clips: 0,
            cutouts: 0,
            rings: 0,
            shadow_draws: 0,
            early_renders: 0,
            answers_from_shape_bounds: 0,
            tile_rasters: 0,
            tile_raster_hits: 0,
            tiles_given_to_skia: 0,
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
        self.native_backdrops += other.native_backdrops;
        self.native_filters += other.native_filters;
        self.native_masks += other.native_masks;
        add(&mut self.layer_fallbacks, &other.layer_fallbacks);
        add(&mut self.leaf_fallbacks, &other.leaf_fallbacks);
        add(&mut self.transformed_leaf_fallbacks, &other.transformed_leaf_fallbacks);
        for (row, other_row) in self.leaves_by_matrix.iter_mut().zip(&other.leaves_by_matrix) {
            for (class, other_class) in row.iter_mut().zip(other_row) {
                add(class, other_class);
            }
        }
        self.shadow += other.shadow;
        self.paints_without_shadow += other.paints_without_shadow;
        add(&mut self.shadow_starts, &other.shadow_starts);
        add(&mut self.shadow_starts_by_row, &other.shadow_starts_by_row);
        self.shadow_start_failures += other.shadow_start_failures;
        self.state_calls_replayed += other.state_calls_replayed;
        self.state_calls_forwarded += other.state_calls_forwarded;
        self.shadow_painter_calls += other.shadow_painter_calls;
        self.scratch_host_calls += other.scratch_host_calls;
        self.answers_from_skia += other.answers_from_skia;
        self.layer_bounds_differed += other.layer_bounds_differed;
        self.empty_layers += other.empty_layers;
        add(&mut self.clip_fallbacks, &other.clip_fallbacks);
        add(&mut self.draws_by_clip, &other.draws_by_clip);
        self.layers_through_clips += other.layers_through_clips;
        self.cutouts += other.cutouts;
        self.rings += other.rings;
        self.shadow_draws += other.shadow_draws;
        self.early_renders += other.early_renders;
        self.answers_from_shape_bounds += other.answers_from_shape_bounds;
        self.tile_rasters += other.tile_rasters;
        self.tile_raster_hits += other.tile_raster_hits;
        self.tiles_given_to_skia += other.tiles_given_to_skia;
    }

    /// A JSON object. `calls_by_row` lists the rows that are not all zero, as [native, self-contained, reads
    /// destination, inside a range].
    pub fn to_json(&self) -> String {
        let mut json = format!(
            "{{\"paints\":{},\"shadow_us\":{},\"cuts\":{},\"cut_bytes\":{},\"destination_reads\":{},\
             \"destination_read_bytes\":{},\"promotions\":{},\"native_layers\":{},\"native_backdrops\":{},\
             \"native_filters\":{},\"native_masks\":{},\"empty_layers\":{},\
             \"paints_without_shadow\":{},\"shadow_start_failures\":{},\"state_calls_replayed\":{},\
             \"state_calls_forwarded\":{},\"shadow_painter_calls\":{},\"scratch_host_calls\":{},\
             \"answers_from_skia\":{},\"layer_bounds_differed\":{},\"draws_by_clip\":{:?},\
             \"layers_through_clips\":{},\"cutouts\":{},\"rings\":{},\"shadow_draws\":{},\"early_renders\":{},\
             \"answers_from_shape_bounds\":{},\"tile_rasters\":{},\"tile_raster_hits\":{},\"tiles_given_to_skia\":{}",
            self.paints,
            self.shadow.as_micros(),
            self.cuts,
            self.cut_bytes,
            self.destination_reads,
            self.destination_read_bytes,
            self.promotions,
            self.native_layers,
            self.native_backdrops,
            self.native_filters,
            self.native_masks,
            self.empty_layers,
            self.paints_without_shadow,
            self.shadow_start_failures,
            self.state_calls_replayed,
            self.state_calls_forwarded,
            self.shadow_painter_calls,
            self.scratch_host_calls,
            self.answers_from_skia,
            self.layer_bounds_differed,
            self.draws_by_clip,
            self.layers_through_clips,
            self.cutouts,
            self.rings,
            self.shadow_draws,
            self.early_renders,
            self.answers_from_shape_bounds,
            self.tile_rasters,
            self.tile_raster_hits,
            self.tiles_given_to_skia,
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
            "transformed_fell_back",
            &mut LeafFallback::ALL
                .iter()
                .zip(self.transformed_leaf_fallbacks)
                .filter(|(_, count)| *count != 0)
                .map(|(reason, count)| (reason.name().to_string(), count.to_string())),
        );
        object(
            "leaves_by_matrix",
            &mut self
                .leaves_by_matrix
                .iter()
                .enumerate()
                .filter(|(_, classes)| classes.iter().flatten().any(|count| *count != 0))
                .map(|(row, classes)| {
                    let classes: Vec<String> = MatrixClass::ALL
                        .iter()
                        .zip(classes)
                        .map(|(class, counts)| format!("\"{}\":{counts:?}", class.name()))
                        .collect();
                    (row_name(row), format!("{{{}}}", classes.join(",")))
                }),
        );
        object(
            "clips_not_taken",
            &mut ClipFallback::ALL
                .iter()
                .zip(self.clip_fallbacks)
                .map(|(reason, count)| (reason.name().to_string(), count.to_string())),
        );
        object(
            "shadow_starts",
            &mut ShadowStart::ALL
                .iter()
                .zip(self.shadow_starts)
                .map(|(reason, count)| (reason.name().to_string(), count.to_string())),
        );
        object(
            "shadow_starts_by_row",
            &mut self
                .shadow_starts_by_row
                .iter()
                .enumerate()
                .filter(|(_, count)| **count != 0)
                .map(|(row, count)| (row_name(row), count.to_string())),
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
    target: Rc<PaintingSurface>,
    /// The matrix and the clip of the canvas of the target, which the paint starts from.
    target_state: FfiCanvasState,
    size: IntSize,
    context_id: u64,
    resources: PaintingResources,
    allows_lcd_text: bool,
    state: CanvasState,
    /// Starts at the first call that needs Skia.
    shadow: Option<Shadow>,
    /// Set where the shadow could not start, after which Skia draws nothing in the paint.
    shadow_failed: bool,
    /// The native layers that are open, innermost last.
    layers: Vec<NativeLayer>,
    /// The masks and groups that the GPU draws that are open, innermost last.
    masks: Vec<OpenMask>,
    range: Option<Range>,
    /// For each vector image that is replayed in place, the count of levels of the save stack before it began.
    vector_images: Vec<usize>,
    /// The part of the scratch that Skia can have drawn into since the last cut.
    dirty: IntRect,
    /// The pixels where Skia knows the target to be opaque below text, see the docs at the top. Empty where none are.
    opaque_text_background: IntRect,
    /// The masks of the glyph run that is drawn now, and whether they can differ from the coverage that Skia draws.
    glyph_masks: Vec<PlacedMask>,
    glyph_masks_differ_from_skia: bool,
    /// The draws of the image command that is drawn now.
    image_draws: Vec<ImageDraw>,
    /// The draws of the shape command that is drawn now.
    shapes: Shapes,
    /// The box or text shadows of the shadow command that is drawn now.
    shadow_draws: Vec<ShadowDraw>,
    /// The clips of the save stack as the renderer takes them.
    native_clips: NativeClips,
    /// The raster of a tile that a painter of the GPU paints now, which takes every call up to its end.
    tile: Option<Box<TilePaint<'a>>>,
    /// The raster of a tile that the GPU painted, which the next command draws.
    next_tile: Option<NativeTile>,
    pub counters: PainterCounters,
    /// A developer mode, see painter_differential.rs.
    pub reference: Option<Reference>,
}

impl<'a> GpuPainter<'a> {
    /// Opens a painter on the target, whose texture holds its current pixels, and whose canvas has `target_state`: a
    /// matrix that only scales and translates, and a clip of one rect.
    pub fn begin(
        composition: &'a Rc<GpuComposition>,
        target: &Rc<PaintingSurface>,
        target_state: FfiCanvasState,
        context_id: u64,
        resources: PaintingResources,
        allows_lcd_text: bool,
    ) -> Self {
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
        let mut painter = Self {
            composition,
            depth,
            target: target.clone(),
            target_state,
            size: target.size(),
            context_id,
            resources,
            allows_lcd_text,
            state: CanvasState::new(&target_state, target.size()),
            shadow: None,
            shadow_failed: false,
            layers: Vec::new(),
            masks: Vec::new(),
            range: None,
            vector_images: Vec::new(),
            dirty: IntRect::default(),
            opaque_text_background: IntRect::default(),
            glyph_masks: Vec::new(),
            glyph_masks_differ_from_skia: false,
            image_draws: Vec::new(),
            shapes: Shapes::default(),
            shadow_draws: Vec::new(),
            native_clips: NativeClips::default(),
            tile: None,
            next_tile: None,
            counters: PainterCounters {
                paints: 1,
                ..Default::default()
            },
            reference: None,
        };
        if composition.checks_answers() {
            painter.ensure_shadow(ShadowStart::Check, painter_calls::Entry::SetMatrix as usize);
        }
        painter
    }

    /// Closes what the replay left open, cuts the scratch, and runs the GPU draws. Answers the scratch where the shadow
    /// started, which is transparent again, the counters of the paint, and the reference of the developer mode.
    pub fn finish(mut self) -> (Option<Scratch>, PainterCounters, Option<Reference>) {
        if self.tile.is_some() {
            self.end_tile_raster();
        }
        if let Some(read) = self.range.take().and_then(|range| range.destination) {
            self.end_destination_read(read);
        }
        while let Some(layer) = self.layers.pop() {
            while self.state.top_serial() != layer.serial && self.state.pop().is_some() {}
            self.close_native_layer(layer);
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
        let shadow = self.shadow.take();
        let mut reference = self.reference.take();
        if !shadow.as_ref().is_some_and(|shadow| shadow.began_after_reference) {
            reference = reference.map(|reference| reference.end(self.composition));
        }
        let scratch = shadow.map(|shadow| {
            self.composition.end_painting();
            let restore_to_count = self.composition.host().surface_restore_to_count;
            // SAFETY: The host outlives this, and the scratch is live.
            unsafe { restore_to_count(Rc::as_ptr(&shadow.scratch.surface), shadow.save_count_of_scratch) };
            self.counters.shadow_painter_calls += 1;
            self.counters.scratch_host_calls += 1;
            if shadow.began_after_reference {
                reference = reference.take().map(|reference| reference.end(self.composition));
            }
            shadow.scratch
        });
        if scratch.is_none() {
            self.counters.paints_without_shadow += 1;
        }
        (scratch, self.counters, reference)
    }

    /// The rule for when the shadow starts: at the first call that needs Skia, which `reason` and `row` name. Brings the
    /// shadow in step with the save stack. Answers false where no shadow could start.
    fn ensure_shadow(&mut self, reason: ShadowStart, row: usize) -> bool {
        if self.shadow.is_none() && !self.start_shadow(reason, row) {
            return false;
        }
        self.bring_shadow_in_step();
        true
    }

    /// Starts a Skia painter on a transparent scratch surface, with the matrix and the clip that the paint began with.
    fn start_shadow(&mut self, reason: ShadowStart, row: usize) -> bool {
        if self.shadow_failed {
            return false;
        }
        let Some(scratch) = self.composition.take_scratch(&self.target) else {
            ak::warnln!("Compositor: No scratch surface could be made, so Skia draws nothing in this paint");
            self.shadow_failed = true;
            self.counters.shadow_start_failures += 1;
            return false;
        };
        let host = self.composition.host();
        let state = &self.target_state;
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
        // NB: Skia draws LCD text only over opaque pixels, which the scratch does not hold.
        let painter = self
            .composition
            .begin_painting(self.context_id, &scratch.surface, self.resources, false);
        self.shadow = Some(Shadow {
            painter,
            scratch,
            save_count_of_scratch,
            holds: Vec::new(),
            was_brought_in_step: false,
            in_step_with: None,
            began_after_reference: self.reference.is_some(),
        });
        self.counters.shadow_starts[reason as usize] += 1;
        self.counters.shadow_starts_by_row[row] += 1;
        self.counters.shadow_painter_calls += 1;
        self.counters.scratch_host_calls += 4;
        true
    }

    /// Makes the save stack of the shadow that of the painter. Each level of the painter was opened by one call, and can
    /// hold the last set_matrix made in it. The shadow pops the levels that it holds and the painter popped since, then
    /// makes the calls of the levels that it does not hold yet, in order.
    fn bring_shadow_in_step(&mut self) {
        let composition = self.composition;
        let Some(shadow) = self.shadow.as_mut() else {
            return;
        };
        if shadow.in_step_with == Some(self.state.version()) {
            return;
        }
        let levels = self.state.levels();
        let common = shadow
            .holds
            .iter()
            .zip(self.state.calls())
            .take_while(|(held, (_, opens, serial))| held.serial == *serial && held.opens == *opens)
            .count();
        let mut calls = 0;
        for held in shadow.holds.drain(common..).rev() {
            if held.opens {
                painter_calls::forward(&shadow.painter, Call::Pop);
                calls += 1;
            }
        }
        for (index, opens, serial) in self.state.calls().skip(common) {
            let level = &levels[index];
            if !opens {
                let (_, matrix) = level.set_matrix.expect("the level holds a set_matrix");
                painter_calls::forward(&shadow.painter, Call::SetMatrix(&matrix));
            } else if let Opener::Layer(layer) = &level.opener {
                // The shadow opens the same layer as the painter, which must have the same pixels.
                let pixels_before = composition.top_layer_pixels(&shadow.scratch.surface);
                let pixels_before = pixels_before.map(|(pixels, _, rect, _)| (pixels.as_ptr(), rect));
                painter_calls::forward(&shadow.painter, Call::PushLayer(layer));
                let pixels_after = composition.top_layer_pixels(&shadow.scratch.surface);
                let opened = pixels_after
                    .map(|(pixels, _, rect, _)| (pixels.as_ptr(), rect))
                    .filter(|after| Some(*after) != pixels_before)
                    .map(|(_, rect)| Edges::of(rect))
                    .unwrap_or(Edges::EMPTY);
                self.counters.scratch_host_calls += 2;
                let mut bounds = level.layer_bounds().unwrap_or(Edges::EMPTY);
                // Skia makes the pixels of the layer of a filter one pixel larger than its clip on each side.
                if layer.filter_bytes_size != 0 && !bounds.is_empty() {
                    bounds = Edges::of(bounds.to_int_rect().inflated(2, 2));
                }
                if opened != bounds {
                    // Under a clip that only Skia knows exactly, the bounds come from those of the clip, which can be
                    // larger.
                    let wider = levels[index - 1].coverage() == Coverage::Unknown
                        && (opened.is_empty() || bounds.contains(opened));
                    self.counters.layer_bounds_differed += u64::from(!wider);
                    composition
                        .differential_counters()
                        .count_layer_bounds(bounds, opened, wider);
                }
            } else {
                level
                    .opener
                    .with_call(|call| painter_calls::forward(&shadow.painter, call));
            }
            shadow.holds.push(Held { serial, opens });
            calls += 1;
        }
        if shadow.was_brought_in_step {
            self.counters.state_calls_forwarded += calls;
        } else {
            self.counters.state_calls_replayed += calls;
        }
        self.counters.shadow_painter_calls += calls;
        shadow.was_brought_in_step = true;
        shadow.in_step_with = Some(self.state.version());
    }

    /// Pops the levels that the shadow holds and the painter popped since, as when a native layer closes.
    fn pop_shadow_to_state(&mut self) {
        let Some(shadow) = self.shadow.as_mut() else {
            return;
        };
        let common = shadow
            .holds
            .iter()
            .zip(self.state.calls())
            .take_while(|(held, (_, opens, serial))| held.serial == *serial && held.opens == *opens)
            .count();
        for held in shadow.holds.drain(common..).rev() {
            if held.opens {
                painter_calls::forward(&shadow.painter, Call::Pop);
                self.counters.state_calls_forwarded += 1;
                self.counters.shadow_painter_calls += 1;
            }
        }
    }

    fn shadow(&self) -> &Shadow {
        self.shadow.as_ref().expect("the shadow runs")
    }

    /// The matrix and the clip of the canvas of the shadow, which must be in step.
    fn shadow_canvas_state(&mut self) -> FfiCanvasState {
        self.counters.scratch_host_calls += 1;
        self.composition.canvas_state(&self.shadow().scratch.surface)
    }

    /// The matrix and the clip that a draw has now: from the save stack of the painter, or from the shadow where only
    /// Skia knows the clip. None where no shadow could start. In the check against Skia, compares both.
    fn canvas_state(&mut self, row: usize) -> Option<FfiCanvasState> {
        let state = self.current_canvas_state(row);
        if let Some(state) = &state
            && self.composition.checks_answers()
        {
            self.check_draw_state(state, row);
        }
        state
    }

    fn current_canvas_state(&mut self, row: usize) -> Option<FfiCanvasState> {
        if let Some(state) = self.state.draw_state(self.target_state.draws_lcd_text) {
            return Some(state);
        }
        self.counters.answers_from_skia += 1;
        if !self.ensure_shadow(ShadowStart::Clip, row) {
            return None;
        }
        Some(self.shadow_canvas_state())
    }

    /// Hands the call to the shadow.
    fn forward(&mut self, call: Call<'_>) -> Answer {
        self.counters.shadow_painter_calls += 1;
        painter_calls::forward(&self.shadow().painter, call)
    }

    /// Hands a call that draws to the shadow, and counts the time it takes.
    fn forward_draw(&mut self, call: Call<'_>) -> Answer {
        let start = Instant::now();
        let answer = self.forward(call);
        self.counters.shadow += start.elapsed();
        answer
    }

    /// What Skia answers to a call that it does not take, as when no shadow could start.
    fn answer_without_skia(&self, call: Call<'_>) -> Answer {
        match call {
            Call::CanvasMatrix => Answer::Matrix(self.state.matrix()),
            Call::WouldBeFullyClippedByPainter(_) | Call::BeginTileRaster(_) => Answer::Bool(false),
            Call::DeviceClipBounds => Answer::Rect(self.target_state.device_clip),
            Call::BeginVectorImage { .. } => Answer::VectorImage(VectorImageReplay::Skipped),
            _ => Answer::Nothing,
        }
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
        match call {
            Call::CanvasMatrix => self.answer(call, Some(Answer::Matrix(self.state.matrix()))),
            Call::WouldBeFullyClippedByPainter(rect) => {
                let answer = self.state.would_be_fully_clipped(rect).map(Answer::Bool);
                self.answer(call, answer)
            }
            Call::DeviceClipBounds => {
                let answer = self.state.device_clip_bounds().map(Answer::Rect);
                self.answer(call, answer)
            }
            Call::Pop => {
                self.pop_level();
                Answer::Nothing
            }
            Call::BeginVectorImage { placement, .. } => self.begin_vector_image(placement),
            Call::EndVectorImage => {
                let start = self.vector_images.pop().expect("a vector image began");
                while self.state.levels().len() > start {
                    self.pop_level();
                }
                Answer::Nothing
            }
            _ => {
                self.state.apply(call);
                Answer::Nothing
            }
        }
    }

    /// Replays the records of a vector image in place, as the player does without a raster: clipped to its rect, and
    /// with a matrix that maps its recorded size into the rect. Where the matrix only scales by positive factors and
    /// translates, the rect is first rounded to whole pixels, and the matrix maps into the rounded rect. The levels
    /// are those of the save stack, so the shadow opens them too where a call inside falls back.
    fn begin_vector_image(&mut self, placement: &VectorImagePlacement) -> Answer {
        let rect = placement.rect;
        let (recorded_width, recorded_height) = (
            placement.recorded_size.width as f32,
            placement.recorded_size.height as f32,
        );
        let bounds = libgfx_rust::enclosing_int_rect(rect);
        if rect.is_empty() || self.state.would_be_fully_clipped(bounds) == Some(true) {
            return Answer::VectorImage(VectorImageReplay::Skipped);
        }
        self.vector_images.push(self.state.levels().len());
        let matrix = self.state.matrix();
        let m = &matrix.elements;
        let [left, top, right, bottom] = canvas_state::map_rect_scale_translate(
            &matrix,
            [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height],
        )
        .map(f32::round);
        let has_size = recorded_width > 0.0 && recorded_height > 0.0;
        if canvas_state::is_scale_translate(&matrix)
            && m[0][0] > 0.0
            && m[1][1] > 0.0
            && has_size
            && right > left
            && bottom > top
        {
            let snapped = FloatMatrix4x4 {
                elements: [
                    [(right - left) / recorded_width, 0.0, 0.0, left],
                    [0.0, (bottom - top) / recorded_height, 0.0, top],
                    [0.0, 0.0, 1.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ],
            };
            self.state.apply(Call::PushTransform(&AffineTransform::identity()));
            self.state.apply(Call::SetMatrix(&snapped));
            self.state.apply(Call::PushClip(&ReplayClip {
                rect: FloatRect::new(0.0, 0.0, recorded_width, recorded_height),
                corner_radii: Default::default(),
                mode: ClipMode::Intersect,
            }));
        } else {
            self.state.apply(Call::PushClip(&ReplayClip {
                rect,
                corner_radii: Default::default(),
                mode: ClipMode::Intersect,
            }));
            let (scale_x, scale_y) = if has_size && !rect.is_empty() {
                (rect.width / recorded_width, rect.height / recorded_height)
            } else {
                (1.0, 1.0)
            };
            self.state.apply(Call::PushTransform(&AffineTransform {
                values: [scale_x, 0.0, 0.0, scale_y, rect.x, rect.y],
            }));
        }
        Answer::VectorImage(VectorImageReplay::Directly)
    }

    /// Answers a query from the save stack where it tells, and in the check against Skia compares that answer with
    /// Skia's. Else the shadow answers.
    fn answer(&mut self, call: Call<'_>, answer: Option<Answer>) -> Answer {
        if let Some(answer) = answer {
            let from_shape_bounds = self.state.answers_from_shape_bounds() && !matches!(call, Call::CanvasMatrix);
            self.counters.answers_from_shape_bounds += u64::from(from_shape_bounds);
            if self.composition.checks_answers() {
                if from_shape_bounds {
                    self.check_answer_from_shape_bounds(call, answer);
                } else {
                    self.check_answer(call, answer);
                }
            }
            return answer;
        }
        self.counters.answers_from_skia += 1;
        if !self.ensure_shadow(ShadowStart::Clip, call.row()) {
            return self.answer_without_skia(call);
        }
        self.forward(call)
    }

    /// In the check against Skia, compares an answer of the save stack with that of the shadow.
    fn check_answer(&mut self, call: Call<'_>, answer: Answer) {
        if !self.ensure_shadow(ShadowStart::Check, call.row()) {
            return;
        }
        let skia = self.forward(call);
        let kind = match (answer, skia) {
            (Answer::Matrix(ours), Answer::Matrix(skia)) => {
                let same = ours
                    .elements
                    .iter()
                    .flatten()
                    .zip(skia.elements.iter().flatten())
                    .all(|(a, b)| a == b || (a.is_nan() && b.is_nan()));
                (!same).then_some(AnswerKind::CanvasMatrix)
            }
            (Answer::Bool(ours), Answer::Bool(skia)) => (ours != skia).then_some(AnswerKind::WouldBeFullyClipped),
            (Answer::Rect(ours), Answer::Rect(skia)) => (ours != skia).then_some(AnswerKind::DeviceClipBounds),
            _ => unreachable!("both painters answer a query alike"),
        };
        self.note_answer(kind, call.row(), || format!("{answer:?} where Skia answers {skia:?}"));
    }

    /// In the check against Skia, compares an answer from the bounds of the clip with Skia's. These bounds contain Skia's
    /// and can be larger, which the check counts apart. Where they are larger, the paint is checked for pixels that
    /// differ in the pixels that only they hold.
    fn check_answer_from_shape_bounds(&mut self, call: Call<'_>, answer: Answer) {
        if !self.ensure_shadow(ShadowStart::Check, call.row()) {
            return;
        }
        let skia = self.forward(call);
        let Answer::Rect(skia_bounds) = self.forward(Call::DeviceClipBounds) else {
            unreachable!("Skia answers device_clip_bounds with a rect")
        };
        let ours_bounds = self.state.device_clip_bounds().unwrap_or_default();
        // Equal, ours wider (ours contains Skia's, or ours draws where Skia culls), or ours narrower.
        let (outcome, kind) = match (answer, skia) {
            (Answer::Bool(ours), Answer::Bool(skia)) if ours == skia => (0, AnswerKind::WouldBeFullyClipped),
            (Answer::Bool(false), Answer::Bool(true)) => (1, AnswerKind::WouldBeFullyClipped),
            (Answer::Bool(_), Answer::Bool(_)) => (2, AnswerKind::WouldBeFullyClipped),
            (Answer::Rect(ours), Answer::Rect(skia)) if ours == skia => (0, AnswerKind::DeviceClipBounds),
            (Answer::Rect(ours), Answer::Rect(skia)) if skia.is_empty() || ours.contains_rect(skia) => {
                (1, AnswerKind::DeviceClipBounds)
            }
            (Answer::Rect(_), Answer::Rect(_)) => (2, AnswerKind::DeviceClipBounds),
            _ => unreachable!("both painters answer a query alike"),
        };
        let logs = self
            .composition
            .differential_counters()
            .count_shape_bounds_answer(kind, outcome);
        if outcome != 0
            && let Some(reference) = &mut self.reference
        {
            reference.note_wider_bounds(ours_bounds, skia_bounds);
        }
        if logs {
            let elements: Vec<String> = self
                .state
                .clip_elements()
                .map(|element| format!("{element:?}"))
                .collect();
            ak::warnln!(
                "Compositor: wgpu paint check: {kind:?} from the bounds of the clip {} Skia's: {answer:?} where Skia \
                 answers {skia:?}; bounds {ours_bounds:?} where Skia has {skia_bounds:?}; clips {}",
                if outcome == 1 {
                    "is wider than"
                } else {
                    "is narrower than"
                },
                elements.join("; ")
            );
        }
    }

    /// In the check against Skia, compares the matrix and the clip of a draw with those of the shadow, where the
    /// painter knows the clip.
    fn check_draw_state(&mut self, state: &FfiCanvasState, row: usize) {
        if self.state.coverage() == Coverage::Unknown || !self.ensure_shadow(ShadowStart::Check, row) {
            return;
        }
        let skia = self.shadow_canvas_state();
        let kind = if state.clip_is_rect != skia.clip_is_rect || state.device_clip != skia.device_clip {
            Some(AnswerKind::DrawClip)
        } else if state.is_scale_translate != skia.is_scale_translate
            || state.scale_x != skia.scale_x
            || state.scale_y != skia.scale_y
            || state.translate_x != skia.translate_x
            || state.translate_y != skia.translate_y
        {
            Some(AnswerKind::DrawMatrix)
        } else {
            None
        };
        self.note_answer(kind, row, || format!("{state:?} where Skia has {skia:?}"));
    }

    fn note_answer(&mut self, mismatch: Option<AnswerKind>, row: usize, describe: impl FnOnce() -> String) {
        let logs = self.composition.differential_counters().count_answer(mismatch);
        if let (Some(kind), true) = (mismatch, logs) {
            let elements: Vec<String> = self
                .state
                .clip_elements()
                .map(|element| format!("{element:?}"))
                .collect();
            ak::warnln!(
                "Compositor: wgpu paint check: {kind:?} of {} differs: {}; clip {:?}, matrix {:?}, clips {}",
                row_name(row),
                describe(),
                self.state.coverage(),
                self.state.matrix().elements,
                elements.join("; ")
            );
        }
    }

    fn draw_leaf(&mut self, call: Call<'_>, fallback: Fallback) -> Answer {
        let matrix_class = MatrixClass::of(&self.state.matrix());
        let native = self.native_draw(call);
        self.counters.leaves_by_matrix[call.row()][matrix_class as usize][usize::from(native.is_err())] += 1;
        match native {
            Ok(draw) => {
                self.count(&call, NATIVE);
                if let Some((placement, draw)) = draw {
                    self.cut();
                    let cut = match (&draw, &self.shapes.cutout) {
                        (NativeDraw::Shapes, Some(cutout)) => Some(cut_placement(&placement, cutout)),
                        _ => None,
                    };
                    self.make_room(&placement, cut.as_ref(), &draw);
                    let kind = if placement.clip.is_some() {
                        2
                    } else if matches!(self.state.coverage(), Coverage::Rect(_)) {
                        0
                    } else {
                        1
                    };
                    self.counters.draws_by_clip[kind] += 1;
                    let mut painters = self.composition.painters.borrow_mut();
                    let list = painters[self.depth].current();
                    let mut checked_texture = None;
                    let check = match draw {
                        NativeDraw::Draw(draw) => {
                            if let (ListedDraw::Texture(texture), true) = (&draw, self.reference.is_some()) {
                                checked_texture = Some((**texture).clone());
                            }
                            list.push(&placement, draw);
                            NativeCheck::Clipped
                        }
                        NativeDraw::Glyphs(color) => {
                            list.push_glyphs(&placement, color, &self.glyph_masks);
                            NativeCheck::GlyphRun
                        }
                        NativeDraw::Images => {
                            list.push_images(&placement, &self.image_draws);
                            NativeCheck::Images
                        }
                        NativeDraw::Shapes => {
                            let has_rings = list.push_shapes(&placement, cut.as_ref(), &self.shapes);
                            self.counters.rings += u64::from(has_rings);
                            self.counters.cutouts += u64::from(cut.is_some() && !has_rings);
                            // Fills of whole pixels without a clip were native before shapes, and the check of the
                            // whole paint covers them.
                            let plain_fills = placement.clip.is_none()
                                && self.shapes.draws.iter().all(|(draw, _)| {
                                    matches!(
                                        draw,
                                        ShapeDraw::FillRect {
                                            antialias: false,
                                            paint: shape_draws::ShapePaint::Color(_),
                                            ..
                                        }
                                    )
                                });
                            if self.shapes.has_gradient() {
                                NativeCheck::Gradient
                            } else if plain_fills {
                                NativeCheck::PlainFills
                            } else {
                                NativeCheck::Shapes
                            }
                        }
                        NativeDraw::Shadows => {
                            list.push_shadows(&placement, &self.shadow_draws);
                            self.counters.shadow_draws += self.shadow_draws.len() as u64;
                            NativeCheck::Shadows
                        }
                    };
                    drop(painters);
                    if let Some(reference) = &mut self.reference {
                        reference.note("native", call.row(), placement.scissor);
                        // NB: Skia draws a repeated tile or a pattern alone from no raster, so the check of the whole
                        //     paint covers them.
                        let draws_tile = matches!(
                            call,
                            Call::PlayCommand {
                                command_type: DisplayListCommandType::DrawRepeatedTile,
                                ..
                            }
                        ) || self.shapes.has_pattern();
                        match check {
                            NativeCheck::GlyphRun => self.check_glyph_run(call),
                            NativeCheck::Images if !draws_tile => self.check_image_draws(call, placement.scissor),
                            _ => {}
                        }
                        if !draws_tile
                            && (matches!(
                                check,
                                NativeCheck::Shapes | NativeCheck::Gradient | NativeCheck::Shadows
                            ) || (placement.clip.is_some() && check != NativeCheck::PlainFills))
                        {
                            self.check_native_draws(call, &placement, cut.as_ref(), check, checked_texture.as_ref());
                        }
                    }
                }
                Answer::Nothing
            }
            Err(reason) => {
                self.counters.leaf_fallbacks[reason as usize] += 1;
                if matrix_class != MatrixClass::ScaleTranslate {
                    self.counters.transformed_leaf_fallbacks[reason as usize] += 1;
                }
                // Skia draws the command from a raster of its own, which it takes from the pixels of the GPU.
                if let Some(tile) = self.next_tile.take() {
                    self.give_tile_to_shadow(tile, call.row());
                }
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

    /// Renders the lists of the painter before a draw that the current list cannot hold besides its draws.
    fn make_room(&mut self, placement: &Placement, cut: Option<&Placement>, draw: &NativeDraw) {
        let more = self.budget_of(placement, draw);
        let budget = self.composition.list_budget();
        let painters = self.composition.painters.borrow();
        let list = &painters[self.depth].lists[painters[self.depth].lists.len() - 1];
        let fits = list.fits([Some(placement), cut], &more, &budget);
        drop(painters);
        if !fits {
            self.counters.early_renders += 1;
            self.composition.flush_painter(self.depth);
        }
    }

    /// What the draws of a native draw take of what one render holds, besides their clips.
    fn budget_of(&self, placement: &Placement, draw: &NativeDraw) -> ListBudget {
        let mut budget = ListBudget::default();
        match draw {
            NativeDraw::Shapes => {
                for (draw, is_cut) in &self.shapes.draws {
                    budget.coverage_bytes += draw.coverage_bytes();
                    budget.gradient_texels += draw.gradient_texels();
                    // It can become a ring.
                    budget.gradient_texels += usize::from(*is_cut) * shape_draws::RING_DATA_TEXELS;
                }
            }
            NativeDraw::Shadows => {
                for shadow in &self.shadow_draws {
                    budget.coverage_bytes += shadow.coverage_bytes();
                    budget.shadow_texels += shadow.region_texels(placement.scissor);
                    budget.gradient_texels += shadow_draws::CACHED_SHADOW_DATA_TEXELS;
                }
            }
            _ => {}
        }
        budget
    }

    /// Where a native draw lands now: within the clip where Skia knows it to be one rect, else within the bounds of the
    /// clip and under its shapes, as the renderer takes them. Fails where the renderer does not take the clip.
    fn placement(&mut self, state: &FfiCanvasState) -> Result<Placement, LeafFallback> {
        if state.clip_is_rect {
            return Ok(Placement::rect(state.device_clip));
        }
        self.native_placement().map_err(|reason| {
            self.counters.clip_fallbacks[reason as usize] += 1;
            LeafFallback::ClipNotRect
        })
    }

    /// Where a native draw lands under the clip of the save stack, as the renderer takes it.
    fn native_placement(&mut self) -> Result<Placement, ClipFallback> {
        let max_texture_side = self.composition.max_texture_side();
        let mut coverages = self.composition.coverages().borrow_mut();
        self.native_clips
            .placement(&self.state, &mut coverages, max_texture_side)
    }

    /// The draw of a native leaf, with where it lands, or None where it draws nothing. Fails where the GPU cannot draw it
    /// as Skia does.
    fn native_draw(&mut self, call: Call<'_>) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        if let Call::PlayCommand {
            command_type: DisplayListCommandType::BackdropFilterRegion,
            ..
        } = call
        {
            return Ok(None);
        }
        let Some(state) = self.canvas_state(call.row()) else {
            return Ok(None);
        };
        let placement = self.placement(&state)?;
        // The draws below take the scissor rect as the clip. The shapes of the clip apply to them where it has any.
        let state = FfiCanvasState {
            clip_is_rect: true,
            device_clip: placement.scissor,
            ..state
        };
        let place = |scissor: IntRect| Placement {
            scissor,
            clip: placement.clip.clone(),
        };
        if let Call::PlayCommand {
            command_type:
                command_type @ (DisplayListCommandType::DrawScaledDecodedImageFrame
                | DisplayListCommandType::DrawRepeatedDecodedImageFrame
                | DisplayListCommandType::DrawTiledDecodedImageFrame
                | DisplayListCommandType::DrawCanvas
                | DisplayListCommandType::DrawVideoFrame
                | DisplayListCommandType::DrawRepeatedTile),
            ..
        } = call
        {
            return Ok(self
                .native_image(call, command_type, &state)?
                .map(|(scissor, draw)| (place(scissor), draw)));
        }
        let clip = state.device_clip;
        if clip.is_empty() {
            return Ok(None);
        }
        match call {
            Call::FillRect(fill_rect) => {
                let blend_mode = shape_draws::blend_mode_of_operator(fill_rect.compositing_and_blending_operator);
                let rect = fill_rect.rect.to_float();
                let color = fill_rect.color;
                self.native_shapes(&placement, |context, out| {
                    shape_draws::fill_rect(context, rect, &Fill::Color(color), blend_mode, true, out)
                })
            }
            Call::PlayCommand {
                command_type: DisplayListCommandType::DrawGlyphRun,
                payload,
                ..
            } => {
                let run = call.command::<DrawGlyphRun>().ok_or(LeafFallback::Shape)?;
                if run.stroke_width > 0.0 {
                    return self.native_text_stroke(&run, payload, &placement);
                }
                Ok(self
                    .native_glyph_run(&state, &run, payload)?
                    .map(|(scissor, draw)| (place(scissor), draw)))
            }
            Call::PlayCommand {
                command_type:
                    command_type @ (DisplayListCommandType::PaintOuterBoxShadow
                    | DisplayListCommandType::PaintInnerBoxShadow
                    | DisplayListCommandType::PaintPathBoxShadow
                    | DisplayListCommandType::PaintTextShadow),
                payload,
                ..
            } => self.native_shadows(call, command_type, payload, &placement, &state),
            Call::PlayCommand {
                command_type, payload, ..
            } => self.native_shape_command(call, command_type, payload, &placement),
            Call::FillRectWithRoundedCorners(rounded) => {
                let rect = to_gpu_rect(rounded.rect.to_float());
                let radii = native_clips::radii_of(rounded.corner_radii);
                let color = rounded.color;
                self.native_shapes(&placement, |context, out| {
                    shape_draws::fill_rounded_rect(context, rect, radii, color, out)
                })
            }
            Call::PaintScrollbar(scrollbar) => {
                let scrollbar = *scrollbar;
                self.native_shapes(&placement, |context, out| {
                    shape_draws::scrollbar(context, &scrollbar, out)
                })
            }
            Call::DrawSurface(draw) => {
                // SAFETY: The replay keeps the surface alive during the call.
                let source = unsafe { PaintingSurface::retained_from_ffi(draw.surface.cast_const().cast()) };
                if self.composition.is_target_of_open_painter(&source) {
                    return Err(LeafFallback::SourceIsTarget);
                }
                if !(state.is_scale_translate && state.scale_x > 0.0 && state.scale_y > 0.0) {
                    return Ok(self
                        .native_transformed_surface(&state, &source, draw)?
                        .map(|(scissor, draw)| (place(scissor), draw)));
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
                    place(planned.scissor),
                    NativeDraw::Draw(ListedDraw::Texture(Box::new(TextureDraw {
                        texture,
                        source: planned.source,
                        destination: planned.destination,
                        transform: planned.transform,
                        filter: planned.filter,
                        opacity: 1.0,
                        blend_mode: BlendMode::SourceOver,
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
                // sampling. Other draws filter and antialias their edges, as an image rect.
                let upright = state.is_scale_translate && state.scale_x > 0.0 && state.scale_y > 0.0;
                let copy = upright
                    .then(|| whole_pixel_rect(&state, draw.dst_rect))
                    .flatten()
                    .zip(whole_rect(draw.src_rect))
                    .filter(|(destination, source_rect)| {
                        source_rect.width == destination.width
                            && source_rect.height == destination.height
                            && gpu_composition::rect_of_size(source.size()).contains_rect(*source_rect)
                    });
                let Some((destination, source_rect)) = copy else {
                    return Ok(self
                        .native_composited_context(&state, &source, draw)?
                        .map(|(scissor, draw)| (place(scissor), draw)));
                };
                if destination.intersected(clip).is_empty() {
                    return Ok(None);
                }
                let texture = self
                    .composition
                    .current_texture_of(&source)
                    .map_err(LeafFallback::from_surface_fallback)?;
                Ok(Some((
                    place(clip),
                    NativeDraw::Draw(ListedDraw::Texture(Box::new(TextureDraw {
                        texture,
                        source: to_gpu_rect(source_rect.to_float()),
                        destination: to_gpu_rect(destination.to_float()),
                        transform: Transform::IDENTITY,
                        filter: Filter::Nearest,
                        opacity: 1.0,
                        blend_mode: BlendMode::SourceOver,
                    }))),
                )))
            }
            _ => unreachable!("only the calls that paint_classes.rs makes native leaves get here"),
        }
    }

    /// The draws of a shape command of the display list, see shape_draws.rs.
    fn native_shape_command(
        &mut self,
        call: Call<'_>,
        command_type: DisplayListCommandType,
        payload: &[u8],
        placement: &Placement,
    ) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        use DisplayListCommandType as T;
        match command_type {
            T::PaintCaret => {
                let caret = call.command::<PaintCaret>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    shape_draws::fill_rect(
                        context,
                        caret.rect.to_float(),
                        &Fill::Color(caret.color),
                        BlendMode::SourceOver,
                        true,
                        out,
                    )
                })
            }
            T::FillRoundedRectRing => {
                let ring = call.command::<FillRoundedRectRing>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| shape_draws::ring(context, &ring, out))
            }
            T::FillPath => {
                let fill = call.command::<FillPath>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    shape_draws::fill_path(context, &fill, payload, out)
                })
            }
            T::StrokePath => {
                let stroke = call.command::<StrokePath>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    shape_draws::stroke_path(context, &stroke, payload, out)
                })
            }
            T::DrawLine => {
                let line = call.command::<DrawLine>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| shape_draws::line(context, &line, out))
            }
            T::DrawRect => {
                let rect = call.command::<DrawRect>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| shape_draws::rect_outline(context, &rect, out))
            }
            T::DrawEllipse => {
                let ellipse = call.command::<DrawEllipse>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| shape_draws::ellipse(context, &ellipse, out))
            }
            T::PaintLinearGradient => {
                let gradient = call.command::<PaintLinearGradient>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    gradient_draws::linear(context, &gradient, payload, out)
                })
            }
            T::PaintRadialGradient => {
                let gradient = call.command::<PaintRadialGradient>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    gradient_draws::radial(context, &gradient, payload, out)
                })
            }
            T::PaintConicGradient => {
                let gradient = call.command::<PaintConicGradient>().ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    gradient_draws::conic(context, &gradient, payload, out)
                })
            }
            _ => unreachable!("only the commands that paint_classes.rs makes native leaves get here"),
        }
    }

    /// The box or text shadows of a shadow command into `shadow_draws`, see shadow_draws.rs, or None where it draws
    /// nothing.
    fn native_shadows(
        &mut self,
        call: Call<'_>,
        command_type: DisplayListCommandType,
        payload: &[u8],
        placement: &Placement,
        state: &FfiCanvasState,
    ) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        use DisplayListCommandType as T;
        if placement.scissor.is_empty() {
            return Ok(None);
        }
        self.shadow_draws.clear();
        match command_type {
            T::PaintOuterBoxShadow => {
                let shadow = call.command::<PaintOuterBoxShadow>().ok_or(LeafFallback::Shape)?;
                if shadow_draws::is_unblurred(shadow.blur_radius) {
                    return self.native_shapes(placement, |context, out| {
                        shadow_draws::unblurred_outer_box_shadow(context, &shadow, out)
                    });
                }
                self.with_shape_context(placement, |context, _, out| {
                    shadow_draws::outer_box_shadow(context, &shadow, out)
                })?;
            }
            T::PaintInnerBoxShadow => {
                let shadow = call.command::<PaintInnerBoxShadow>().ok_or(LeafFallback::Shape)?;
                if shadow_draws::is_unblurred(shadow.blur_radius) {
                    return self.native_shapes(placement, |context, out| {
                        shadow_draws::unblurred_inner_box_shadow(context, &shadow, out)
                    });
                }
                self.with_shape_context(placement, |context, _, out| {
                    shadow_draws::inner_box_shadow(context, &shadow, out)
                })?;
            }
            T::PaintPathBoxShadow => {
                let shadow = call.command::<PaintPathBoxShadow>().ok_or(LeafFallback::Shape)?;
                self.with_shape_context(placement, |context, _, out| {
                    shadow_draws::path_box_shadow(context, &shadow, payload, out)
                })?;
            }
            _ => {
                let shadow = call.command::<PaintTextShadow>().ok_or(LeafFallback::Shape)?;
                self.native_text_shadow(&shadow, payload, state)?;
            }
        }
        if self.shadow_draws.is_empty() {
            return Ok(None);
        }
        // Regions larger than half of what one render holds go to Skia.
        let texels: u64 = self
            .shadow_draws
            .iter()
            .map(|shadow| shadow.region_texels(placement.scissor))
            .sum();
        let coverage_bytes: usize = self.shadow_draws.iter().map(ShadowDraw::coverage_bytes).sum();
        let budget = self.composition.list_budget();
        if texels > budget.shadow_texels / 2 || coverage_bytes > budget.coverage_bytes / 2 {
            return Err(LeafFallback::ShadowTooLarge);
        }
        Ok(Some((placement.clone(), NativeDraw::Shadows)))
    }

    /// The shadows of the layers of a text shadow, from the masks of the glyphs of the run, see glyph_masks.rs.
    fn native_text_shadow(
        &mut self,
        command: &PaintTextShadow,
        payload: &[u8],
        state: &FfiCanvasState,
    ) -> Result<(), LeafFallback> {
        let span = |span: DisplayListDataSpan| {
            let start = span.offset as usize;
            payload
                .get(start..start + span.size as usize)
                .ok_or(LeafFallback::Shape)
        };
        let glyphs = span(command.glyphs)?;
        if !glyphs.len().is_multiple_of(GLYPH_RECORD_SIZE) {
            return Err(LeafFallback::Shape);
        }
        if glyphs.is_empty() {
            return Ok(());
        }
        if glyphs.len() / GLYPH_RECORD_SIZE > MOST_GLYPHS_OF_A_RUN {
            return Err(LeafFallback::TextGlyphCount);
        }
        let layers: Vec<TextShadowLayer> = span(command.layers)?
            .as_chunks::<{ size_of::<TextShadowLayer>() }>()
            .0
            .iter()
            .map(|layer| libcompositing_rust::display_list::builder::read_command::<TextShadowLayer>(layer))
            .collect();
        // A vertical run turns about the corner of its rect, which each layer moves by its offset in whole pixels.
        let canvas = RunMatrix {
            a: state.scale_x,
            b: 0.0,
            c: 0.0,
            d: state.scale_y,
            e: state.translate_x,
            f: state.translate_y,
        };
        let matrix_of_layer = |rounded_offset: IntPoint| {
            RunMatrix::of_orientation(
                command.rect.translated(rounded_offset.x, rounded_offset.y),
                command.orientation,
            )
            .map(|turn| canvas.after(&turn))
        };
        let strike = matrix_of_layer(IntPoint { x: 0, y: 0 }).unwrap_or(canvas);
        // NB: The text settings of the target are those of the scratch, which is made like it. Text shadows are gray.
        let request = FfiGlyphRun {
            context_id: self.context_id,
            resources: self.resources,
            font_id: command.font_id.0,
            scale: command.scale,
            font_smoothing: command.font_smoothing,
            matrix_scale_x: strike.a,
            matrix_scale_y: strike.d,
            matrix_skew_x: strike.c,
            matrix_skew_y: strike.b,
            surface: Rc::as_ptr(&self.target),
            lcd: false,
        };
        let composition = self.composition;
        let mut place = |translation, rounded_offset, color, clip| {
            let state = FfiCanvasState {
                device_clip: clip,
                ..*state
            };
            let run = RunToPlace {
                glyphs,
                scale: command.scale,
                translation,
                color,
                state: &state,
                matrix: matrix_of_layer(rounded_offset),
                alpha_of_color: true,
            };
            let mut placed = Vec::new();
            let draws = composition
                .place_glyph_run(&request, &run, &mut placed)
                .map_err(LeafFallback::from_run_fallback)?;
            Ok(draws.then(|| {
                placed
                    .iter()
                    .map(|mask| MaskPlacement {
                        location: mask.location,
                        x: mask.x,
                        y: mask.y,
                    })
                    .collect()
            }))
        };
        let evictions = composition.glyphs().evictions();
        shadow_draws::text_shadow(command, &layers, state, &mut place, &mut self.shadow_draws)?;
        // The masks of the layers placed before the masks were dropped are gone.
        if composition.glyphs().evictions() != evictions {
            self.shadow_draws.clear();
            return Err(LeafFallback::TextMask);
        }
        Ok(())
    }

    /// Lends the matrix and the caches of the painter to shape and shadow draws.
    fn with_shape_context<R>(
        &mut self,
        placement: &Placement,
        work: impl FnOnce(&mut ShapeContext<'_>, &mut Shapes, &mut Vec<ShadowDraw>) -> R,
    ) -> R {
        let composition = self.composition;
        let mut coverages = composition.coverages().borrow_mut();
        let mut gradients = composition.gradients().borrow_mut();
        // NB: The texture of a layer can hold pixels past the target.
        let target = gpu_composition::rect_of_size(self.size);
        let mut context = ShapeContext {
            matrix: self.state.matrix(),
            scissor: placement.scissor,
            target: self.layers.last().map_or(target, |layer| target.united(layer.bounds)),
            coverages: &mut coverages,
            gradients: &mut gradients,
            dither_origin: self
                .layers
                .last()
                .map_or([0, 0], |layer| [layer.bounds.x, layer.bounds.y]),
            pattern: self.next_tile.as_ref().map(|tile| tile.texture.clone()),
        };
        work(&mut context, &mut self.shapes, &mut self.shadow_draws)
    }

    /// The draws of a shape into `shapes`, or None where it draws nothing.
    fn native_shapes(
        &mut self,
        placement: &Placement,
        build: impl FnOnce(&mut ShapeContext<'_>, &mut Shapes) -> Result<(), LeafFallback>,
    ) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        if placement.scissor.is_empty() {
            return Ok(None);
        }
        self.shapes.clear();
        self.with_shape_context(placement, |context, shapes, _| build(context, shapes))?;
        if self.shapes.draws.is_empty() {
            return Ok(None);
        }
        // A coverage or the data of gradients larger than half of what one render holds goes to Skia.
        let coverage_bytes: usize = self.shapes.draws.iter().map(|(draw, _)| draw.coverage_bytes()).sum();
        let budget = self.composition.list_budget();
        if coverage_bytes > budget.coverage_bytes / 2 {
            return Err(LeafFallback::PathRefused);
        }
        let gradient_texels: usize = self.shapes.draws.iter().map(|(draw, _)| draw.gradient_texels()).sum();
        if gradient_texels > budget.gradient_texels / 2 {
            return Err(LeafFallback::GradientTooLarge);
        }
        Ok(Some((placement.clone(), NativeDraw::Shapes)))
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
            Transform {
                elements: self.state.matrix().elements,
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
                // The draw fills the clip, which is a rect in pixels of the target. A pixel of margin keeps every pixel
                // of the clip inside the area.
                let area = if in_pixels {
                    Rect::new(
                        (clip.x - 1) as f32,
                        (clip.y - 1) as f32,
                        (clip.width + 2) as f32,
                        (clip.height + 2) as f32,
                    )
                } else {
                    image_draws::local_area_of_clip(&self.state.matrix(), clip).ok_or(LeafFallback::Perspective)?
                };
                let texture = self.image_frame_texture(command.frame_id.0)?;
                let tile = image_draws::first_copy_from_origin(
                    place(command.dst_rect.to_float()),
                    command.repeat.x,
                    command.repeat.y,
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
                return Ok(Some((copies.scissor, NativeDraw::Images)));
            }
            DisplayListCommandType::DrawRepeatedTile => {
                let command = call.command::<DrawRepeatedTile>().ok_or(LeafFallback::Shape)?;
                let tile = self.next_tile.as_ref().ok_or(LeafFallback::TileRasterInSkia)?;
                let blend_mode = shape_draws::blend_mode_of_operator(command.compositing_and_blending_operator);
                // Skia fills the whole clip with a shader that maps the raster onto the destination rect, and repeats
                // it every step of the command, with transparent gaps between the copies.
                let step = command.tile_step;
                let destination = command.dst_rect;
                if !(step.width >= destination.width && step.height >= destination.height) {
                    return Err(LeafFallback::Geometry);
                }
                let area = if in_pixels {
                    Rect::new(
                        (clip.x - 1) as f32,
                        (clip.y - 1) as f32,
                        (clip.width + 2) as f32,
                        (clip.height + 2) as f32,
                    )
                } else {
                    image_draws::local_area_of_clip(&self.state.matrix(), clip).ok_or(LeafFallback::Perspective)?
                };
                let (step_x, step_y) = if in_pixels {
                    (step.width * state.scale_x, step.height * state.scale_y)
                } else {
                    (step.width, step.height)
                };
                let tiling = Tiling {
                    tile: image_draws::first_copy_from_origin_with_step(
                        place(destination),
                        step_x,
                        step_y,
                        command.repeat.x,
                        command.repeat.y,
                    ),
                    step_x,
                    step_y,
                    repeat_x: command.repeat.x,
                    repeat_y: command.repeat.y,
                };
                // Skia reads no mip levels where the copies have gaps between them.
                let filter = match image_draws::filter_of(command.scaling_mode) {
                    Filter::BilinearMipmap if step.width != destination.width || step.height != destination.height => {
                        Filter::Bilinear
                    }
                    filter => filter,
                };
                self.image_draws.push(ImageDraw {
                    shape: ImageShape::Repeated {
                        source: texture_rect(&tile.texture),
                        tiling,
                        area,
                    },
                    texture: tile.texture.clone(),
                    transform,
                    filter,
                    // The clip is one rect of whole pixels, which Skia fills whole.
                    antialias: false,
                    blend_mode,
                });
            }
            DisplayListCommandType::DrawVideoFrame => {
                let command = call.command::<DrawVideoFrame>().ok_or(LeafFallback::Shape)?;
                // NB: Skia draws no video without the resources of a page.
                if outside_clip(command.dst_rect.to_float()) || self.resources != PaintingResources::Page {
                    return Ok(None);
                }
                let texture = self
                    .composition
                    .video_frame_texture(self.context_id, command.video_sink_handle.0)
                    .map_err(LeafFallback::from_video_fallback)?;
                let Some(texture) = texture else {
                    return Ok(None);
                };
                // Skia draws the whole frame as an image rect with antialiasing and the strict constraint.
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
        Ok(Some((clip, NativeDraw::Images)))
    }

    /// The draw of a surface under a matrix that does more than scale by positive factors and translate, as an image
    /// draw, see image_draws.rs.
    fn native_transformed_surface(
        &mut self,
        state: &FfiCanvasState,
        source: &Rc<PaintingSurface>,
        draw: &SurfaceDraw,
    ) -> Result<Option<(IntRect, NativeDraw)>, LeafFallback> {
        let clip = state.device_clip;
        if clip.is_empty() || draw.source_rect.is_empty() || draw.target_rect.is_empty() {
            return Ok(None);
        }
        if !gpu_composition::rect_of_size(source.size()).contains_rect(draw.source_rect) {
            return Err(LeafFallback::Geometry);
        }
        let texture = self
            .composition
            .current_texture_of(source)
            .map_err(LeafFallback::from_surface_fallback)?;
        let transform = Transform {
            elements: self.state.matrix().elements,
        };
        self.image_draws.clear();
        let filter = if draw.filtered {
            Filter::Bilinear
        } else {
            Filter::Nearest
        };
        self.image_draws.push(image_draws::surface_draw(
            texture,
            draw.source_rect,
            draw.target_rect,
            transform,
            filter,
        ));
        Ok(Some((clip, NativeDraw::Images)))
    }

    /// The draw of the frame of another context that Skia does not copy, as an image rect, as DrawCanvas draws.
    fn native_composited_context(
        &mut self,
        state: &FfiCanvasState,
        source: &Rc<PaintingSurface>,
        draw: &CompositedContextDraw,
    ) -> Result<Option<(IntRect, NativeDraw)>, LeafFallback> {
        let clip = state.device_clip;
        if clip.is_empty() {
            return Ok(None);
        }
        let in_pixels = state.is_scale_translate && state.scale_x > 0.0 && state.scale_y > 0.0;
        let (destination, transform) = if in_pixels {
            if image_draws::is_outside_clip(state, draw.dst_rect, clip) {
                return Ok(None);
            }
            (image_draws::map_to_pixels(state, draw.dst_rect), Transform::IDENTITY)
        } else {
            let elements = self.state.matrix().elements;
            (to_gpu_rect(draw.dst_rect), Transform { elements })
        };
        let texture = self
            .composition
            .current_texture_of(source)
            .map_err(LeafFallback::from_surface_fallback)?;
        self.image_draws.clear();
        self.image_draws.push(ImageDraw {
            texture,
            shape: ImageShape::Rect {
                source: to_gpu_rect(draw.src_rect),
                destination,
                constraint: SourceConstraint::Strict,
            },
            transform,
            filter: image_draws::filter_of(draw.scaling_mode),
            antialias: true,
            blend_mode: BlendMode::SourceOver,
        });
        Ok(Some((clip, NativeDraw::Images)))
    }

    /// In the check against Skia, compares the native draws of a call that were just made with what Skia draws for the
    /// call alone under the same clips, see painter_differential.rs.
    fn check_native_draws(
        &mut self,
        call: Call<'_>,
        placement: &Placement,
        cut: Option<&Placement>,
        check: NativeCheck,
        texture: Option<&TextureDraw>,
    ) {
        let matrix = self.state.matrix();
        let bound = match class_of(&call) {
            Class::NativeLeaf(Fallback::SelfContained(bound) | Fallback::ReadsDestination { writes: bound, .. }) => {
                bound
            }
            _ => Bound::Clip,
        };
        let region = self.device_rect(bound).intersected(placement.scissor);
        if region.is_empty() {
            return;
        }
        let Some(reference) = self.reference.as_mut() else {
            return;
        };
        // The clips of the draw for Skia: those since the innermost layer, each under the matrix of its push. The scissor
        // rect holds the bounds of that layer.
        let levels = &self.state.levels()[self.state.innermost_layer() + 1..];
        let replay = |painter: &FfiRasterPainter| {
            for level in levels {
                let Opener::Clip(element) = &level.opener else {
                    continue;
                };
                let clip_matrix = match element {
                    ClipElement::Rect { matrix, .. } | ClipElement::Path { matrix, .. } => *matrix,
                    ClipElement::Polygon(_) => FloatMatrix4x4::identity(),
                };
                painter_calls::forward(painter, Call::SetMatrix(&clip_matrix));
                level.opener.with_call(|call| painter_calls::forward(painter, call));
            }
            painter_calls::forward(painter, Call::SetMatrix(&matrix));
            painter_calls::forward(painter, call);
        };

        // The draws of the renderer and the masks of their shapes.
        let cut = cut.and_then(|cut| cut.clip.as_deref());
        let clips: Vec<&NativeClip> = placement.clip.iter().map(|clip| &**clip).chain(cut).collect();
        let elements: Vec<Vec<compositor_renderer::ClipElement<'_>>> = clips
            .iter()
            .map(|clip| clip.elements.iter().map(|element| element.as_element()).collect())
            .collect();
        let renderer_clips: Vec<Clip<'_>> = elements.iter().map(|elements| Clip { elements }).collect();
        let base_clip = placement.clip.as_ref().map(|_| &renderer_clips[0]);
        let cut_clip = cut.map(|_| &renderer_clips[renderer_clips.len() - 1]);
        let mut draws = vec![
            Draw::SetScissor(Some(to_gpu_int_rect(placement.scissor))),
            Draw::SetClip(base_clip),
        ];
        let mut sources = Vec::new();
        if let Some(clip) = &placement.clip {
            MaskSource::of_clip(clip, &mut sources);
        }
        let glyphs = self.composition.glyphs();
        let shadows: Vec<RendererShadow<'_>> = match check {
            NativeCheck::Shadows => self
                .shadow_draws
                .iter()
                .map(|shadow| shadow.as_shadow(glyphs.atlas()))
                .collect(),
            _ => Vec::new(),
        };
        let mut kind = CheckKind::Shapes;
        match check {
            NativeCheck::Shadows => {
                let mut sigma = 0.0f32;
                for (shadow, draw) in shadows.iter().zip(&self.shadow_draws) {
                    draw.push_draws(shadow, glyphs.atlas(), &mut draws);
                    sigma = sigma.max(draw.device_sigma);
                    let rounded = |role, rounded: &compositor_renderer::RoundedRect| {
                        (
                            role,
                            MaskSource::RoundedRect {
                                rect: rounded.rect,
                                radii: rounded.radii,
                                transform: draw.transform,
                            },
                        )
                    };
                    match &draw.clip {
                        ShadowDrawClip::InsideRoundedRect(clip) => sources.push(rounded(MaskRole::Intersect, clip)),
                        ShadowDrawClip::OutsideRoundedRect(clip) => sources.push(rounded(MaskRole::Difference, clip)),
                        ShadowDrawClip::InsideCoverage(clip) => {
                            sources.push((MaskRole::Intersect, MaskSource::Coverage(clip)));
                        }
                        ShadowDrawClip::OutsideCoverage(clip) => {
                            sources.push((MaskRole::Difference, MaskSource::Coverage(clip)));
                        }
                        ShadowDrawClip::None => {}
                    }
                    // A blur below sigma 8 does not hide the edges of the shape, see painter_differential.rs.
                    if draw.device_sigma < 8.0 {
                        let shape = |rounded: &compositor_renderer::RoundedRect| MaskSource::RoundedRect {
                            rect: rounded.rect,
                            radii: rounded.radii,
                            transform: draw.transform,
                        };
                        match &draw.shape {
                            ShadowDrawShape::RoundedRect(rounded) => {
                                sources.push((MaskRole::ShadowShape, shape(rounded)));
                            }
                            ShadowDrawShape::Ring { outer, inner } => {
                                sources.push((MaskRole::ShadowShape, shape(outer)));
                                sources.push((MaskRole::ShadowShape, shape(inner)));
                            }
                            ShadowDrawShape::Coverage(coverage) => {
                                sources.push((MaskRole::ShadowShape, MaskSource::Coverage(coverage)));
                            }
                            ShadowDrawShape::Masks(masks) => {
                                if let Some((rect, bytes)) = glyph_mask_bytes(self.composition, masks) {
                                    sources.push((MaskRole::ShadowShape, MaskSource::Bytes { rect, bytes }));
                                }
                            }
                        }
                    }
                }
                kind = CheckKind::Shadow { sigma };
            }
            NativeCheck::Shapes | NativeCheck::Gradient => {
                if check == NativeCheck::Gradient {
                    kind = CheckKind::Gradient;
                }
                for (draw, is_cut) in &self.shapes.draws {
                    draws.push(Draw::SetClip(if *is_cut { cut_clip } else { base_clip }));
                    draws.push(draw.as_draw(None));
                    let role = if *is_cut { MaskRole::CutShape } else { MaskRole::Shape };
                    sources.push((role, MaskSource::of_shape(draw)));
                }
                if let Some(NativeElement {
                    shape: NativeShape::RoundedRect { rect, radii, transform },
                    ..
                }) = &self.shapes.cutout
                {
                    sources.push((
                        MaskRole::Cutout,
                        MaskSource::RoundedRect {
                            rect: *rect,
                            radii: *radii,
                            transform: *transform,
                        },
                    ));
                }
            }
            NativeCheck::GlyphRun => {
                let color = match call.command::<DrawGlyphRun>() {
                    Some(run) => GpuColor::from_argb(run.color.0),
                    None => return,
                };
                let mut bounds: Option<IntRect> = None;
                for mask in &self.glyph_masks {
                    draws.push(Draw::DrawMask {
                        atlas: glyphs.atlas(),
                        location: mask.location,
                        x: mask.x,
                        y: mask.y,
                        color,
                        opacity: 1.0,
                        blend_mode: BlendMode::SourceOver,
                    });
                    let rect = IntRect::new(mask.x, mask.y, mask.location.rect.width, mask.location.rect.height);
                    bounds = Some(bounds.map_or(rect, |bounds| bounds.united(rect)));
                }
                let Some(bounds) = bounds else {
                    return;
                };
                let mut bytes = vec![0u8; bounds.width as usize * bounds.height as usize];
                for mask in &self.glyph_masks {
                    let Some(coverage) = self.composition.glyph_coverage(mask) else {
                        continue;
                    };
                    let (width, height) = (mask.location.rect.width, mask.location.rect.height);
                    for y in 0..height {
                        for x in 0..width {
                            let index = ((mask.y + y - bounds.y) * bounds.width + mask.x + x - bounds.x) as usize;
                            bytes[index] = bytes[index].max(coverage[(y * width + x) as usize]);
                        }
                    }
                }
                sources.push((MaskRole::Shape, MaskSource::Bytes { rect: bounds, bytes }));
            }
            NativeCheck::Images => {
                for image in &self.image_draws {
                    draws.push(image.as_draw());
                    if let Some(rect) = image.local_rect() {
                        sources.push((
                            MaskRole::Shape,
                            MaskSource::RoundedRect {
                                rect,
                                radii: compositor_renderer::CornerRadii::default(),
                                transform: image.transform,
                            },
                        ));
                    }
                }
            }
            NativeCheck::PlainFills => {
                for (draw, _) in &self.shapes.draws {
                    draws.push(draw.as_draw(None));
                    sources.push((MaskRole::Shape, MaskSource::of_shape(draw)));
                }
            }
            NativeCheck::Clipped => {
                let Some(texture) = texture else {
                    return;
                };
                draws.push(Draw::DrawTexture {
                    texture: &texture.texture,
                    source: texture.source,
                    destination: texture.destination,
                    transform: texture.transform,
                    filter: texture.filter,
                    opacity: texture.opacity,
                    blend_mode: BlendMode::SourceOver,
                });
                sources.push((
                    MaskRole::Shape,
                    MaskSource::RoundedRect {
                        rect: texture.destination,
                        radii: compositor_renderer::CornerRadii::default(),
                        transform: texture.transform,
                    },
                ));
            }
        }
        let masks = reference.masks(region, &sources);
        let describe = || {
            let clip: Vec<String> = clips
                .iter()
                .flat_map(|clip| {
                    clip.elements
                        .iter()
                        .map(|element| format!("{:?} {:?}", element.mode, element.shape))
                })
                .map(|text| text.chars().take(240).collect())
                .collect();
            let shapes: Vec<String> = self
                .shapes
                .draws
                .iter()
                .take(4)
                .map(|(draw, cut)| match draw {
                    ShapeDraw::FillCoverage {
                        coverage,
                        paint,
                        opacity,
                        blend_mode,
                    } => format!(
                        "coverage of {:?} with {} bytes in {paint:?} at {opacity} {blend_mode:?} cut {cut}",
                        coverage.clip(),
                        coverage.alphas().len()
                    ),
                    _ => format!("{draw:?} cut {cut}"),
                })
                .collect();
            let command = match call {
                Call::PlayCommand {
                    command_type,
                    command,
                    payload,
                } => shape_draws::describe_path_command(command_type, command, payload),
                _ => String::new(),
            };
            let shadows: Vec<String> = self
                .shadow_draws
                .iter()
                .take(4)
                .map(|shadow| {
                    let shape = match &shadow.shape {
                        ShadowDrawShape::Masks(masks) => format!("{} masks", masks.len()),
                        shape => format!("{shape:?}").chars().take(300).collect(),
                    };
                    format!(
                        "{shape}, sigma {} ({} in pixels), {:?}, clip {}",
                        shadow.sigma,
                        shadow.device_sigma,
                        shadow.color,
                        format!("{:?}", shadow.clip).chars().take(200).collect::<String>()
                    )
                })
                .collect();
            format!(
                "matrix {:?}, scissor {:?}, dither origin {:?}, clip [{}], {command}, draws [{}]",
                matrix.elements,
                placement.scissor,
                self.layers.last().map(|layer| (layer.bounds.x, layer.bounds.y)),
                clip.join("; "),
                match check {
                    NativeCheck::Shapes | NativeCheck::Gradient => shapes.join("; "),
                    NativeCheck::Shadows => shadows.join("; "),
                    _ => String::new(),
                }
            )
        };
        let target = self.target.clone();
        reference.check_native_draws(
            self.composition,
            &target,
            self.context_id,
            self.resources,
            call.row(),
            placement.clip.is_some(),
            region,
            &replay,
            &draws,
            &masks,
            kind,
            &describe,
        );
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
        let matrix = self.state.matrix();
        let Some(clip) = self.current_canvas_state(call.row()).map(|state| state.device_clip) else {
            return;
        };
        let bound = match class_of(&call) {
            Class::NativeLeaf(Fallback::SelfContained(bound) | Fallback::ReadsDestination { writes: bound, .. }) => {
                self.device_rect(bound)
            }
            _ => clip,
        };
        let target = self.target.clone();
        if let Some(reference) = &mut self.reference {
            reference.check_image_draws(
                self.composition,
                &target,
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

    /// Notes the pixels of an opaque fill as the opaque text background, by the rule in the docs at the top.
    fn note_opaque_text_background(&mut self, fill: &ResolvedFillRect) {
        let matrix = self.state.matrix();
        let fills_opaque_pixels = self.allows_lcd_text
            && self.target_state.draws_lcd_text
            && fill.color.alpha() == 255
            && fill.compositing_and_blending_operator == CompositingAndBlendingOperator::Normal
            && self.state.levels().len() == 1
            && is_translate(&matrix);
        if !fills_opaque_pixels {
            return;
        }
        let (x, y) = (matrix.elements[0][3], matrix.elements[1][3]);
        let rect = fill.rect;
        let left = (rect.x as f32 + x).ceil();
        let top = (rect.y as f32 + y).ceil();
        let right = ((rect.x + rect.width) as f32 + x).floor();
        let bottom = ((rect.y + rect.height) as f32 + y).floor();
        let edge = |value: f32| value.clamp(-1e9, 1e9) as i64;
        let (left, top, right, bottom) = (edge(left), edge(top), edge(right), edge(bottom));
        let clamp = |value: i64| value.clamp(i64::from(i32::MIN / 4), i64::from(i32::MAX / 4)) as i32;
        let filled = IntRect::new(
            clamp(left),
            clamp(top),
            clamp(right - left.min(right)),
            clamp(bottom - top.min(bottom)),
        );
        let background = self.opaque_text_background;
        if background.is_empty() || (!filled.is_empty() && filled.contains_rect(background)) {
            self.opaque_text_background = filled;
        }
    }

    /// Whether a glyph run draws LCD masks, by the rule in the docs at the top, where the renderer draws them.
    fn run_draws_lcd_text(&self, run: &DrawGlyphRun, state: &FfiCanvasState) -> bool {
        let background = self.opaque_text_background;
        let matrix = self.state.matrix();
        if background.is_empty()
            || !self.layers.is_empty()
            || run.stroke_width != 0.0
            || run.orientation != GlyphRunOrientation::Horizontal
            || !state.draws_lcd_text
            || !is_translate(&matrix)
            || !self.composition.supports_lcd_masks()
        {
            return false;
        }
        let (x, y) = (matrix.elements[0][3], matrix.elements[1][3]);
        let bounds = run.glyph_bounding_rect;
        let left = (bounds.x - 2) as f32 + x;
        let top = (bounds.y - 2) as f32 + y;
        let right = (bounds.x + bounds.width + 2) as f32 + x;
        let bottom = (bounds.y + bounds.height + 2) as f32 + y;
        left < right
            && top < bottom
            && background.x as f32 <= left
            && background.y as f32 <= top
            && background.right() as f32 >= right
            && background.bottom() as f32 >= bottom
    }

    /// The masks of a glyph run, which Skia blends with the color of the run at whole pixels where it fills the glyphs
    /// of a horizontal run under a matrix without perspective, see glyph_masks.rs.
    fn native_glyph_run(
        &mut self,
        state: &FfiCanvasState,
        run: &DrawGlyphRun,
        payload: &[u8],
    ) -> Result<Option<(IntRect, NativeDraw)>, LeafFallback> {
        if run.stroke_width > 0.0 {
            return Err(LeafFallback::TextStroke);
        }
        // Under a matrix that does more than scale by positive factors and translate, the masks are made under the
        // whole matrix, see rule 6 of glyph_masks.rs. A vertical run is a horizontal run under a quarter turn.
        let turn = RunMatrix::of_orientation(run.rect, run.orientation);
        let matrix = if turn.is_none() && state.is_scale_translate && state.scale_x > 0.0 && state.scale_y > 0.0 {
            None
        } else {
            Some(self.run_matrix(turn)?)
        };
        let (scale_x, scale_y) = matrix.map_or((state.scale_x, state.scale_y), |m| (m.a, m.d));
        let (skew_x, skew_y) = matrix.map_or((0.0, 0.0), |m| (m.c, m.b));
        let lcd = self.run_draws_lcd_text(run, state);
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
        // NB: The text settings of the target are those of the scratch, which is made like it.
        let request = FfiGlyphRun {
            context_id: self.context_id,
            resources: self.resources,
            font_id: run.font_id.0,
            scale: run.scale,
            font_smoothing: run.font_smoothing,
            matrix_scale_x: scale_x,
            matrix_scale_y: scale_y,
            matrix_skew_x: skew_x,
            matrix_skew_y: skew_y,
            surface: Rc::as_ptr(&self.target),
            lcd,
        };
        let to_place = RunToPlace {
            glyphs,
            scale: run.scale,
            translation: run.translation,
            color: run.color,
            state,
            matrix,
            alpha_of_color: false,
        };
        self.glyph_masks.clear();
        let placed = self
            .composition
            .place_glyph_run(&request, &to_place, &mut self.glyph_masks);
        self.glyph_masks_differ_from_skia = self.composition.glyphs().last_run_masks_differ_from_skia();
        if let (Err(RunFallback::Drawing(GlyphRunDrawing::ColorGlyphs)), Some(matrix)) = (&placed, matrix) {
            return self.native_turned_color_run(state, &to_place, &request, matrix);
        }
        let draws = placed.map_err(LeafFallback::from_run_fallback)?;
        if !draws || self.glyph_masks.is_empty() {
            return Ok(None);
        }
        Ok(Some((
            state.device_clip,
            NativeDraw::Glyphs(GpuColor::from_argb(run.color.0)),
        )))
    }

    /// A run of a font with glyphs in color under a matrix that turns, skews or flips, for which the host makes no
    /// masks: the masks of the glyphs upright, at the scales of the matrix along the axes of the run, drawn as images
    /// under the rest of the matrix.
    fn native_turned_color_run(
        &mut self,
        state: &FfiCanvasState,
        run: &RunToPlace<'_>,
        request: &FfiGlyphRun,
        matrix: RunMatrix,
    ) -> Result<Option<(IntRect, NativeDraw)>, LeafFallback> {
        // The renderer draws images without the alpha of a color.
        if run.color.alpha() != 255 {
            return Err(LeafFallback::TextColorGlyphs);
        }
        let scale_x = ak::math::hypot(matrix.a, matrix.b);
        let mut scale_y = ak::math::hypot(matrix.c, matrix.d);
        // NB: Glyphs in color take one scale for both axes, which a turn keeps up to the rounding of floats.
        if (scale_x - scale_y).abs() <= scale_x * 1e-6 {
            scale_y = scale_x;
        }
        if !(scale_x > 0.0 && scale_y > 0.0 && scale_x.is_finite() && scale_y.is_finite()) {
            return Err(LeafFallback::TextColorGlyphs);
        }
        let upright_request = FfiGlyphRun {
            matrix_scale_x: scale_x,
            matrix_scale_y: scale_y,
            matrix_skew_x: 0.0,
            matrix_skew_y: 0.0,
            lcd: false,
            ..*request
        };
        // The masks are placed in a space that only scales, where every mask lies within the clip.
        let upright_state = FfiCanvasState {
            is_scale_translate: true,
            scale_x,
            scale_y,
            translate_x: 0.0,
            translate_y: 0.0,
            device_clip: IntRect::new(i32::MIN / 4, i32::MIN / 4, i32::MAX / 2, i32::MAX / 2),
            ..*state
        };
        let upright_run = RunToPlace {
            state: &upright_state,
            matrix: None,
            ..*run
        };
        let mut placed = Vec::new();
        let draws = self
            .composition
            .place_glyph_run(&upright_request, &upright_run, &mut placed)
            .map_err(LeafFallback::from_run_fallback)?;
        if !draws || placed.is_empty() {
            return Ok(None);
        }
        // The space of the upright masks maps to the target through the matrix without its scales.
        let transform = Transform {
            elements: [
                [matrix.a / scale_x, matrix.c / scale_y, 0.0, matrix.e],
                [matrix.b / scale_x, matrix.d / scale_y, 0.0, matrix.f],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        };
        let glyphs = self.composition.glyphs();
        let atlas = glyphs.atlas_of(GlyphMaskFormat::Color);
        self.image_draws.clear();
        for mask in &placed {
            let texture = match mask.format {
                GlyphMaskFormat::Color => atlas.texture(mask.location.page as usize),
                _ => None,
            };
            let Some(texture) = texture else {
                self.image_draws.clear();
                return Err(LeafFallback::TextColorGlyphs);
            };
            let rect = mask.location.rect;
            let (width, height) = (rect.width as f32, rect.height as f32);
            self.image_draws.push(ImageDraw {
                texture: texture.clone(),
                shape: ImageShape::Rect {
                    source: Rect::new(rect.x as f32, rect.y as f32, width, height),
                    destination: Rect::new(mask.x as f32, mask.y as f32, width, height),
                    constraint: SourceConstraint::Strict,
                },
                transform,
                filter: Filter::Bilinear,
                antialias: true,
                blend_mode: BlendMode::SourceOver,
            });
        }
        Ok(Some((state.device_clip, NativeDraw::Images)))
    }

    /// The stroke of the outlines of the glyphs of a run with a stroke width, as Skia strokes them, see
    /// `shape_draws::stroke_glyphs()`. LibGfx gives the outlines, as for SVG text on a path, which are placed as the
    /// player places the glyphs. The outlines of a font with a synthetic oblique are slanted already, as HarfBuzz draws
    /// them.
    fn native_text_stroke(
        &mut self,
        run: &DrawGlyphRun,
        payload: &[u8],
        placement: &Placement,
    ) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        let start = run.glyphs.offset as usize;
        let glyphs = payload
            .get(start..start + run.glyphs.size as usize)
            .filter(|glyphs| glyphs.len().is_multiple_of(GLYPH_RECORD_SIZE))
            .ok_or(LeafFallback::Shape)?;
        if glyphs.is_empty() || run.color.alpha() == 0 || placement.scissor.is_empty() {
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
            matrix_scale_x: 1.0,
            matrix_scale_y: 1.0,
            matrix_skew_x: 0.0,
            matrix_skew_y: 0.0,
            surface: Rc::as_ptr(&self.target),
            lcd: false,
        };
        let font = self
            .composition
            .glyph_run_font(&request)
            .ok_or(LeafFallback::TextFont)?;
        let facts = font.facts();
        let (scale, ascent) = (run.scale, facts.ascent);
        // Skia strokes the outlines of a synthetic bold with a stroke that is wider by how much the bold grows them.
        let thickness = if facts.has_synthetic_bold {
            run.stroke_width + synthetic_bold_growth(facts.pixel_size * scale)
        } else {
            run.stroke_width
        };
        let turn = RunMatrix::of_orientation(run.rect, run.orientation);
        let mapped: Vec<(u16, AffineTransform)> = glyphs
            .as_chunks::<GLYPH_RECORD_SIZE>()
            .0
            .iter()
            .map(|record| {
                let (words, _) = record.as_chunks::<4>();
                let x = f32::from_ne_bytes(words[0]);
                let y = f32::from_ne_bytes(words[1]);
                // NB: Skia takes 16 bits of a glyph id.
                let glyph_id = u32::from_ne_bytes(words[2]) as u16;
                let glyph = RunMatrix {
                    a: scale,
                    b: 0.0,
                    c: 0.0,
                    d: scale,
                    e: x * scale + run.translation.x,
                    f: (y + ascent) * scale + run.translation.y,
                };
                let m = turn.map_or(glyph, |turn| turn.after(&glyph));
                (
                    glyph_id,
                    AffineTransform {
                        values: [m.a, m.b, m.c, m.d, m.e, m.f],
                    },
                )
            })
            .collect();
        let outlines = libgfx_rust::path::Path::from_mapped_glyphs(&font, &mapped);
        let mut key = vec![b'g'];
        key.extend_from_slice(&run.font_id.0.to_le_bytes());
        for value in mapped.iter().flat_map(|(_, transform)| transform.values) {
            key.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        for (glyph_id, _) in &mapped {
            key.extend_from_slice(&glyph_id.to_le_bytes());
        }
        let color = run.color;
        self.native_shapes(placement, |context, out| {
            shape_draws::stroke_glyphs(context, outlines, thickness, color, &key, out)
        })
    }

    /// The matrix of the canvas as the matrix of a run, after the quarter turn of a vertical run.
    fn run_matrix(&self, turn: Option<RunMatrix>) -> Result<RunMatrix, LeafFallback> {
        let device = normalized_perspective(&self.state.matrix());
        if MatrixClass::of(&device) == MatrixClass::Perspective {
            return Err(LeafFallback::Perspective);
        }
        let m = &device.elements;
        let canvas = RunMatrix {
            a: m[0][0],
            b: m[1][0],
            c: m[0][1],
            d: m[1][1],
            e: m[0][3],
            f: m[1][3],
        };
        Ok(turn.map_or(canvas, |turn| canvas.after(&turn)))
    }

    /// In the check against Skia, compares the masks of the glyph run that was just drawn with what Skia draws for it.
    fn check_glyph_run(&mut self, call: Call<'_>) {
        let matrix = self.state.matrix();
        let Some(clip) = self.current_canvas_state(call.row()).map(|state| state.device_clip) else {
            return;
        };
        let bound = match class_of(&call) {
            Class::NativeLeaf(Fallback::SelfContained(bound)) => self.device_rect(bound),
            _ => clip,
        };
        let target = self.target.clone();
        if let Some(reference) = &mut self.reference {
            reference.check_glyph_run(
                self.composition,
                &target,
                self.context_id,
                self.resources,
                call,
                &matrix,
                bound,
                clip,
                &self.glyph_masks,
                self.glyph_masks_differ_from_skia,
            );
        }
    }

    /// Takes the raster of a tile, see tile_rasters.rs: from the cache, or through a painter of the GPU on a surface of
    /// its own, which takes the records of the tile up to `end_tile_raster`. Skia rasters a tile that no texture can
    /// hold.
    fn begin_tile_raster(&mut self, call: Call<'_>, tile: &TileRaster, fallback: Fallback) -> Answer {
        let scale = tile.raster_scale.max(1);
        let raster = IntSize {
            width: tile.size.width.saturating_mul(scale),
            height: tile.size.height.saturating_mul(scale),
        };
        let native_tile = |surface: Rc<PaintingSurface>| {
            let texture = GpuComposition::texture_of(&surface)?;
            Some(NativeTile {
                surface,
                texture,
                size: tile.size,
                raster_scale: scale,
            })
        };
        // NB: In the check against Skia, Skia rasters every tile, and so does the painter.
        let key = (tile.cacheable && !self.composition.checks_paints()).then_some(TileRasterKey {
            context_id: self.context_id,
            resources: self.resources,
            key: tile.key,
            width: raster.width,
            height: raster.height,
        });
        if let Some(key) = &key
            && let Some(cached) = self.composition.tile_rasters().borrow_mut().get(key)
            && let Some(cached) = native_tile(cached)
        {
            self.counters.calls_by_row[call.row()][NATIVE] += 1;
            self.counters.calls_by_class[4] += 1;
            self.counters.tile_raster_hits += 1;
            self.next_tile = Some(cached);
            return Answer::Bool(false);
        }
        let max_side = self.composition.max_texture_side() as i32;
        let fits = raster.width > 0 && raster.height > 0 && raster.width <= max_side && raster.height <= max_side;
        let native = fits
            .then(|| self.composition.create_tile_surface(raster, &self.target))
            .flatten()
            .and_then(native_tile);
        let Some(native) = native else {
            return self.fall_back(call, fallback);
        };
        let target_state = FfiCanvasState {
            is_scale_translate: true,
            scale_x: scale as f32,
            scale_y: scale as f32,
            translate_x: 0.0,
            translate_y: 0.0,
            clip_is_rect: true,
            device_clip: IntRect::new(0, 0, raster.width, raster.height),
            draws_lcd_text: false,
        };
        // The painter of the raster starts with a transparent texture, and LCD text is not allowed in it.
        let painter = GpuPainter::begin(
            self.composition,
            &native.surface,
            target_state,
            self.context_id,
            self.resources,
            false,
        );
        self.composition.painters.borrow_mut()[painter.depth]
            .current()
            .draws
            .push(ListedDraw::Clear);
        self.counters.calls_by_row[call.row()][NATIVE] += 1;
        self.counters.calls_by_class[4] += 1;
        self.tile = Some(Box::new(TilePaint {
            painter,
            tile: native,
            key,
        }));
        Answer::Bool(true)
    }

    /// Finishes the raster of a tile that a painter of the GPU paints, which the next command draws.
    fn end_tile_raster(&mut self) {
        let TilePaint { painter, tile, key } = *self.tile.take().expect("a raster of a tile is open");
        let (scratch, counters, _) = painter.finish();
        if let Some(scratch) = scratch {
            self.composition.spare_scratch(scratch);
        }
        self.counters.add(&counters);
        self.counters.tile_rasters += 1;
        target_texture_is_current(&tile.surface);
        if let Some(key) = key {
            self.composition
                .tile_rasters()
                .borrow_mut()
                .add(key, tile.surface.clone());
        }
        self.next_tile = Some(tile);
    }

    /// Has Skia raster a tile from the pixels that the GPU painted, for a command that Skia draws.
    fn give_tile_to_shadow(&mut self, tile: NativeTile, row: usize) {
        if !self.ensure_shadow(ShadowStart::TileRaster, row) {
            return;
        }
        self.counters.tiles_given_to_skia += 1;
        let raster = TileRaster {
            key: 0,
            size: tile.size,
            raster_scale: tile.raster_scale,
            cacheable: false,
        };
        if !matches!(self.forward(Call::BeginTileRaster(&raster)), Answer::Bool(true)) {
            return;
        }
        let pixels = tile.surface.size();
        let draw = SurfaceDraw {
            surface: Rc::as_ptr(&tile.surface).cast_mut().cast(),
            source_rect: IntRect::new(0, 0, pixels.width, pixels.height),
            target_rect: IntRect::new(0, 0, tile.size.width, tile.size.height),
            filtered: false,
        };
        self.forward_draw(Call::DrawSurface(&draw));
        self.forward(Call::EndTileRaster);
    }

    fn push_layer(&mut self, call: Call<'_>, fallback: Fallback) -> Answer {
        let Call::PushLayer(layer) = call else {
            unreachable!("only push_layer opens a native layer");
        };
        // As Skia does, such a layer draws over the opaque text background, so LCD text inside sees opaque pixels.
        if layer.can_draw_directly_for_lcd_text && !self.opaque_text_background.is_empty() {
            self.counters.calls_by_class[0] += 1;
            self.state.apply(Call::PushTransform(&AffineTransform::identity()));
            if self.composition.checks_answers() {
                self.ensure_shadow(ShadowStart::Check, call.row());
            }
            return Answer::Nothing;
        }
        if layer.backdrop_filter_bytes_size != 0 {
            return self.push_backdrop(call, layer, fallback);
        }
        let filter = match self.layer_filter(layer) {
            Ok(filter) => filter,
            Err(reason) => {
                self.counters.layer_fallbacks[reason as usize] += 1;
                return self.fall_back(call, fallback);
            }
        };
        let has_filter = filter.is_some();
        match self.open_layer(call.row(), layer, filter, LayerRole::Content) {
            Ok(()) => Answer::Nothing,
            Err(LayerFallback::LayerBounds) if !has_filter => self.push_layer_that_skia_sizes(call, layer, fallback),
            Err(reason) => {
                self.counters.layer_fallbacks[reason as usize] += 1;
                self.fall_back(call, fallback)
            }
        }
    }

    /// Opens a native layer of the role on the save stack, where the painter knows its bounds and the renderer takes
    /// the clip that it is drawn through. Changes nothing where it fails.
    fn open_layer(
        &mut self,
        row: usize,
        layer: &ReplayLayer,
        filter: Option<OwnedGraph>,
        role: LayerRole,
    ) -> Result<(), LayerFallback> {
        // The GPU draws the layer into its parent within the bounds of the layer, which only stands for the clip that
        // the layer is drawn through where that clip is one rect. The layer of a filter holds what the filter reads to
        // give its result within the clip.
        // NB: Skia clips the layer of a filter to what the filter reads, within the content bounds.
        let bounds = match &filter {
            Some(graph) => self.state.layer_bounds_reading(layer, |clip| {
                let edges = [clip.left, clip.top, clip.right, clip.bottom].map(i64::from);
                let [left, top, right, bottom] = graph
                    .skia_source_rect(edges)?
                    .map(|edge| edge.clamp(i64::from(i32::MIN / 4), i64::from(i32::MAX / 4)) as i32);
                Some(Edges {
                    left,
                    top,
                    right,
                    bottom,
                })
            }),
            None => self.state.layer_bounds(layer),
        };
        let LayerBounds::Known(bounds) = bounds else {
            return Err(LayerFallback::LayerBounds);
        };
        if self.composition.checks_answers() {
            let _ = self.canvas_state(row);
        }
        // Under a clip that is not one rect, the layer is composited through the clip, which the renderer must take.
        let mut through_clip = false;
        if !bounds.is_empty() && !matches!(self.state.coverage(), Coverage::Rect(_)) {
            match self.native_placement() {
                Ok(placement) => through_clip = placement.clip.is_some(),
                Err(reason) => {
                    self.counters.clip_fallbacks[reason as usize] += 1;
                    return Err(LayerFallback::ClipNotRect);
                }
            }
        }
        // The texture of the layer holds its bounds, which can reach past the target, as those of a filter do.
        let content = self.state.layer_content_bounds(layer);
        // A filter that reads no source, as a flood alone, draws within the clip whatever the layer holds. Skia makes
        // such a layer empty, and the texture of the layer is then one transparent pixel that the filter goes through.
        let without_source = filter.as_ref().is_some_and(|graph| {
            graph.draws_without_source() && graph.skia_source_rect([0, 0, 1, 1]).is_none() && layer.opacity > 0.0
        });
        let texture_bounds = match self.state.bounds() {
            Some(clip) if bounds.is_empty() && without_source && !clip.is_empty() => {
                IntRect::new(clip.left, clip.top, 1, 1)
            }
            _ => bounds.to_int_rect(),
        };
        let part = if texture_bounds.is_empty() {
            None
        } else {
            Some(
                self.layer_part(texture_bounds, content, layer)
                    .ok_or(LayerFallback::LayerTooLarge)?,
            )
        };
        // A filter that draws without a source would draw when the layer of the shadow closes.
        let shadow_filter = filter
            .as_ref()
            .filter(|graph| part.is_some() && graph.draws_without_source())
            .and_then(|_| Self::shadow_filter(layer));
        let shadow_layer = shadow_filter.as_ref().map_or(*layer, |bytes| ReplayLayer {
            filter_bytes: bytes.as_ptr(),
            filter_bytes_size: bytes.len(),
            ..*layer
        });
        // What Skia drew before the layer goes below it.
        self.cut();
        self.counters.calls_by_class[4] += 1;
        self.state.push_layer(&shadow_layer, bounds);
        match part {
            Some(part) => {
                self.open_native_layer(texture_bounds, part, layer, through_clip, filter, role);
                let native = self.layers.last_mut().expect("the native layer was just opened");
                native._shadow_filter = shadow_filter;
            }
            // Skia makes no layer, and empties the clip, so nothing inside draws.
            None => self.counters.empty_layers += 1,
        }
        if self.composition.checks_answers() {
            // Brings the shadow in step, which checks the bounds of the layer.
            self.ensure_shadow(ShadowStart::Check, row);
        }
        Ok(())
    }

    /// Takes a layer with a backdrop filter. Without other effects, Skia draws the filtered backdrop over the backdrop
    /// inside the region, through the clip, and the content of the layer draws over that as without a layer. So the GPU
    /// draws the backdrop filter in place, and a plain level of the save stack stands for the layer. With effects, see
    /// `open_backdrop_layer()`.
    fn push_backdrop(&mut self, call: Call<'_>, layer: &ReplayLayer, fallback: Fallback) -> Answer {
        // NB: Skia takes an opacity that is not below 1, or that is not a number, as no opacity.
        let has_effects = layer.opacity < 1.0
            || !matches!(
                layer.blend_mode,
                CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver
            )
            || layer.filter_bytes_size != 0;
        if has_effects {
            return match self.open_backdrop_layer(call.row(), layer) {
                Ok(()) => Answer::Nothing,
                Err(reason) => {
                    self.counters.layer_fallbacks[reason as usize] += 1;
                    self.fall_back(call, fallback)
                }
            };
        }
        let drawn = self.draw_backdrop(call, layer);
        if let Err(reason) = drawn {
            self.counters.layer_fallbacks[reason as usize] += 1;
            return self.fall_back(call, fallback);
        }
        self.counters.calls_by_class[4] += 1;
        self.counters.native_backdrops += 1;
        self.state.apply(Call::PushTransform(&AffineTransform::identity()));
        if self.composition.checks_answers() {
            self.ensure_shadow(ShadowStart::Check, call.row());
        }
        Answer::Nothing
    }

    /// Takes a layer with a backdrop filter and an opacity, a blend mode or a filter. Skia starts the pixels of such a
    /// layer with the filtered backdrop inside the region, and draws the layer into its parent with its effects. The
    /// GPU opens a native layer, whose texture starts with the backdrop filter of the texture of the parent, see
    /// `BackdropFilter::source`.
    fn open_backdrop_layer(&mut self, row: usize, layer: &ReplayLayer) -> Result<(), LayerFallback> {
        let graph = self.backdrop_graph(layer)?;
        let filter = self.layer_filter(layer)?;
        let (rect, radii, _) = native_clips::mapped_rounded_rect(
            &self.state.matrix(),
            to_gpu_rect(layer.backdrop_region.to_float()),
            native_clips::radii_of(layer.backdrop_corner_radii),
        );
        // Inside a native layer, Skia reads the backdrop from the pixels of the layer alone.
        let backdrop = self.layers.last().map(|native| native.layer_bounds);
        // NB: Skia sizes such a layer by the clip, without content bounds. The shadow opens it without the backdrop
        //     filter, so that its pixels start transparent.
        let plain = ReplayLayer {
            backdrop_filter_bytes: std::ptr::null(),
            backdrop_filter_bytes_size: 0,
            content_bounds: Default::default(),
            ..*layer
        };
        // The backdrop is what the parent holds up to here.
        self.cut();
        self.composition.flush_painter(self.depth);
        let (parent, parent_rect) = self.current_target_texture();
        self.open_layer(row, &plain, filter, LayerRole::Content)?;
        let top = self.state.top_serial();
        let Some(native) = self.layers.last().filter(|native| native.serial == top) else {
            // The layer empties the clip, and nothing inside draws.
            return Ok(());
        };
        let held = native.bounds;
        let mut painters = self.composition.painters.borrow_mut();
        painters[self.depth].current().push_filter(
            &Placement::rect(held),
            FilterDraw {
                graph,
                kind: FilterDrawKind::Backdrop {
                    region: RoundedRect { rect, radii },
                    base_color: GpuColor::from_argb(layer.backdrop_base_color.0),
                    backdrop,
                    source: Some((parent, parent_rect.x, parent_rect.y)),
                },
            },
        );
        drop(painters);
        self.counters.native_backdrops += 1;
        if let Some(reference) = &mut self.reference {
            reference.note("native backdrop layer", row, held);
        }
        Ok(())
    }

    /// The graph of the backdrop filter of a layer, in pixels of the target.
    fn backdrop_graph(&self, layer: &ReplayLayer) -> Result<OwnedGraph, LayerFallback> {
        let space = self.filter_space().ok_or(LayerFallback::FilterMatrix)?;
        // SAFETY: The replay keeps the bytes of the filter alive during the call.
        let bytes = unsafe { ak::slice_from_raw_parts(layer.backdrop_filter_bytes, layer.backdrop_filter_bytes_size) };
        let filter = GfxFilter::deserialize(bytes).ok_or(LayerFallback::FilterGraph)?;
        // A blur() mirrors at the edge that the replay gives, mapped and rounded out to the pixels it touches, and cut to
        // the target, as the player gives it to Skia.
        let edge = if layer.backdrop_blur_edge.has_value {
            let mapped = space.map_rect(layer.backdrop_blur_edge.value);
            let edges =
                mapped.x.is_finite() && mapped.y.is_finite() && mapped.width.is_finite() && mapped.height.is_finite();
            if !edges {
                return Err(LayerFallback::BackdropEdge);
            }
            let rounded =
                canvas_state::round_out([mapped.x, mapped.y, mapped.x + mapped.width, mapped.y + mapped.height])
                    .intersected(Edges::of(gpu_composition::rect_of_size(self.size)));
            if rounded.is_empty() {
                return Err(LayerFallback::BackdropEdge);
            }
            Some(to_gpu_rect(rounded.to_int_rect().to_float()))
        } else {
            None
        };
        let image = |frame_id| self.image_frame_texture(frame_id).ok();
        let graph = filter_graphs::graph_of(&filter, space, edge, &image).ok_or(LayerFallback::FilterGraph)?;
        if graph.largest_sigma().is_nan() || graph.largest_sigma() > filter_graphs::LARGEST_MEASURED_SIGMA {
            return Err(LayerFallback::FilterLargeBlur);
        }
        Ok(graph)
    }

    /// Draws the backdrop filter of a layer in place, see `push_backdrop()`.
    fn draw_backdrop(&mut self, call: Call<'_>, layer: &ReplayLayer) -> Result<(), LayerFallback> {
        let graph = self.backdrop_graph(layer)?;
        // Inside a native layer, Skia reads the backdrop from the pixels of the layer alone.
        let backdrop = self.layers.last().map(|native| native.layer_bounds);
        let Some(state) = self.canvas_state(call.row()) else {
            return Ok(());
        };
        let placement = self.placement(&state).map_err(|_| LayerFallback::ClipNotRect)?;
        if placement.scissor.is_empty() {
            return Ok(());
        }
        let region = layer.backdrop_region;
        let (rect, radii, _) = native_clips::mapped_rounded_rect(
            &self.state.matrix(),
            to_gpu_rect(region.to_float()),
            native_clips::radii_of(layer.backdrop_corner_radii),
        );
        self.cut();
        self.make_room(&placement, None, &NativeDraw::Images);
        let mut painters = self.composition.painters.borrow_mut();
        painters[self.depth].current().push_filter(
            &placement,
            FilterDraw {
                graph,
                kind: FilterDrawKind::Backdrop {
                    region: RoundedRect { rect, radii },
                    base_color: GpuColor::from_argb(layer.backdrop_base_color.0),
                    backdrop,
                    source: None,
                },
            },
        );
        drop(painters);
        if let Some(reference) = &mut self.reference {
            reference.note("native backdrop", call.row(), placement.scissor);
        }
        Ok(())
    }

    /// The graph of the filter of a layer, where the layer has one. Fails where the renderer does not draw it as Skia
    /// does.
    fn layer_filter(&self, layer: &ReplayLayer) -> Result<Option<OwnedGraph>, LayerFallback> {
        if layer.filter_bytes_size == 0 {
            return Ok(None);
        }
        // SAFETY: The replay keeps the bytes of the filter alive during the paint.
        let bytes = unsafe { ak::slice_from_raw_parts(layer.filter_bytes, layer.filter_bytes_size) };
        let filter = GfxFilter::deserialize(bytes).ok_or(LayerFallback::FilterGraph)?;
        let image = |frame_id| self.image_frame_texture(frame_id).ok();
        if let Some(space) = self.turned_filter_space() {
            let graph = filter_graphs::graph_of(&filter, space, None, &image).ok_or(LayerFallback::FilterMatrix)?;
            if graph.largest_sigma().is_nan() || graph.largest_sigma() > filter_graphs::LARGEST_MEASURED_SIGMA {
                return Err(LayerFallback::FilterLargeBlur);
            }
            if graph.draws_without_source() && Self::shadow_filter(layer).is_none() {
                return Err(LayerFallback::FilterWithoutSource);
            }
            return Ok(Some(graph));
        }
        let Some(space) = self.filter_space() else {
            // A graph that changes each pixel by itself alone gives the same pixels in any space, so it filters the
            // pixels of the target under any matrix.
            let graph = filter_graphs::graph_of(&filter, FilterSpace::PIXELS, None, &image)
                .filter(OwnedGraph::is_pointwise)
                .ok_or(LayerFallback::FilterMatrix)?;
            return Ok(Some(graph));
        };
        let graph = filter_graphs::graph_of(&filter, space, None, &image).ok_or(LayerFallback::FilterGraph)?;
        if graph.largest_sigma().is_nan() || graph.largest_sigma() > filter_graphs::LARGEST_MEASURED_SIGMA {
            return Err(LayerFallback::FilterLargeBlur);
        }
        // Skia draws such a filter wherever the clip lets it, so the layer of the shadow takes a filter that draws
        // nothing, see `shadow_filter()`.
        if graph.draws_without_source() && Self::shadow_filter(layer).is_none() {
            return Err(LayerFallback::FilterWithoutSource);
        }
        Ok(Some(graph))
    }

    /// The filter of the layer that the shadow opens for a native layer whose filter draws where its source is
    /// transparent, as a flood does: the same filter, followed by a color matrix that makes every pixel transparent.
    /// The layer then has the same bounds in Skia, and leaves the pixels below it as they were when it closes, as other
    /// layers of the shadow do. None where the filter has no such bytes.
    fn shadow_filter(layer: &ReplayLayer) -> Option<Box<[u8]>> {
        // SAFETY: The replay keeps the bytes of the filter alive during the paint.
        let bytes = unsafe { ak::slice_from_raw_parts(layer.filter_bytes, layer.filter_bytes_size) };
        let filter = GfxFilter::deserialize(bytes)?;
        let transparent = GfxFilter::Compose {
            outer: Box::new(GfxFilter::ColorMatrix {
                matrix: [0.0; 20],
                input: None,
            }),
            inner: Box::new(filter),
        };
        Some(transparent.serialize_within_maximum_depth()?.into_boxed_slice())
    }

    /// How the parameters of a filter map into pixels of the target now, where the matrix only scales by positive
    /// factors and translates.
    fn filter_space(&self) -> Option<FilterSpace> {
        let matrix = normalized_perspective(&self.state.matrix());
        let m = &matrix.elements;
        (MatrixClass::of(&matrix) == MatrixClass::ScaleTranslate && m[0][0] > 0.0 && m[1][1] > 0.0).then(|| {
            FilterSpace {
                scale_x: m[0][0],
                scale_y: m[1][1],
                axes: [1.0, 0.0, 0.0, 1.0],
                translate_x: m[0][3],
                translate_y: m[1][3],
            }
        })
    }

    /// How the parameters of a filter map into pixels of the target now, where the matrix flips an axis or turns, and
    /// scales by positive factors, and translates, see `FilterSpace`. A filter whose parameters map so has the same
    /// pixels as one that Skia draws in a space that only scales, and flips or turns after it.
    fn turned_filter_space(&self) -> Option<FilterSpace> {
        let matrix = normalized_perspective(&self.state.matrix());
        if MatrixClass::of(&matrix) == MatrixClass::Perspective {
            return None;
        }
        let m = &matrix.elements;
        let (a, b, c, d) = (m[0][0], m[1][0], m[0][1], m[1][1]);
        let (scale_x, scale_y) = (ak::math::hypot(a, b), ak::math::hypot(c, d));
        if !(scale_x > 0.0 && scale_y > 0.0 && scale_x.is_finite() && scale_y.is_finite()) {
            return None;
        }
        // NB: The sine and the cosine of a quarter turn are not exact in floats, so values this close to 0 are 0.
        let snapped = |value: f32| if value.abs() <= 1e-6 { 0.0 } else { value };
        let axes = [
            snapped(a / scale_x),
            snapped(b / scale_x),
            snapped(c / scale_y),
            snapped(d / scale_y),
        ];
        let space = |axes: [f32; 4], scale_y| FilterSpace {
            scale_x,
            scale_y,
            axes,
            translate_x: m[0][3],
            translate_y: m[1][3],
        };
        // Axes that stay on those of the target: each scales apart. Without a flip, this is `filter_space()`.
        if axes[1] == 0.0 && axes[2] == 0.0 {
            let axes = [axes[0].signum(), 0.0, 0.0, axes[3].signum()];
            return (axes != [1.0, 0.0, 0.0, 1.0]).then(|| space(axes, scale_y));
        }
        if axes[0] == 0.0 && axes[3] == 0.0 {
            return Some(space([0.0, axes[1].signum(), axes[2].signum(), 0.0], scale_y));
        }
        // Any other turn, which keeps a right angle and scales both axes alike.
        let tolerance = 1e-6;
        let right_angle = (axes[0] * axes[2] + axes[1] * axes[3]).abs() <= tolerance;
        let alike = (scale_x - scale_y).abs() <= scale_x * tolerance;
        (right_angle && alike).then(|| space(axes, scale_x))
    }

    /// Opens a native layer where only Skia knows its bounds, or the clip around it.
    fn push_layer_that_skia_sizes(&mut self, call: Call<'_>, layer: &ReplayLayer, fallback: Fallback) -> Answer {
        let reason = if self.state.coverage() == Coverage::Unknown {
            ShadowStart::Clip
        } else {
            ShadowStart::LayerBounds
        };
        self.counters.answers_from_skia += 1;
        if !self.ensure_shadow(reason, call.row()) {
            // Nothing inside draws, as Skia draws nothing without a shadow.
            self.state.push_layer(layer, Edges::EMPTY);
            return Answer::Nothing;
        }
        // Under a clip that is not one rect, the layer is composited through the clip, which the renderer must take.
        let mut through_clip = false;
        if !self.shadow_canvas_state().clip_is_rect {
            match self.native_placement() {
                Ok(placement) => through_clip = placement.clip.is_some(),
                Err(reason) => {
                    self.counters.clip_fallbacks[reason as usize] += 1;
                    self.counters.layer_fallbacks[LayerFallback::ClipNotRect as usize] += 1;
                    return self.fall_back(call, fallback);
                }
            }
        }
        self.cut();
        // The shadow opens the same layer, so that Skia draws what falls back inside the layer into pixels of the
        // layer, as it does without the GPU. A cut takes them from there.
        let pixels_before = self.top_layer_pixels().map(|(pixels, ..)| pixels.as_ptr());
        self.forward_draw(call);
        let layer_pixels = self
            .top_layer_pixels()
            .filter(|(pixels, ..)| Some(pixels.as_ptr()) != pixels_before)
            .map(|(_, _, rect, _)| rect);
        let Some(bounds) = layer_pixels else {
            // Skia made no layer with pixels, as for an empty clip. Every call up to the pop goes to the shadow.
            self.counters.layer_fallbacks[LayerFallback::NoLayerPixels as usize] += 1;
            self.count(&call, SELF_CONTAINED);
            let clip = self.shadow_canvas_state().device_clip;
            self.dirty = self.dirty.united(clip);
            self.range = Some(Range {
                open: vec![Isolation::Layer],
                bound: clip,
                destination: None,
            });
            return Answer::Nothing;
        };
        self.counters.calls_by_class[4] += 1;
        let content = self.state.layer_content_bounds(layer);
        self.state.push_layer(layer, Edges::of(bounds));
        let serial = self.state.top_serial();
        let shadow = self.shadow.as_mut().expect("the shadow runs");
        shadow.holds.push(Held { serial, opens: true });
        // NB: Skia sizes such a layer within the clip, which lies within the target, and a texture holds that.
        let part = self
            .layer_part(bounds, content, layer)
            .expect("a texture holds the pixels of the target");
        self.open_native_layer(bounds, part, layer, through_clip, None, LayerRole::Content);
        Answer::Nothing
    }

    /// The pixels of a layer of these bounds that its texture holds, the texture, and where it lies, or None where a
    /// texture cannot hold them. Where the layer draws nothing outside its content bounds, the texture holds only
    /// those.
    fn layer_part(
        &self,
        bounds: IntRect,
        content: Option<Edges>,
        layer: &ReplayLayer,
    ) -> Option<(IntRect, Texture, TargetPart)> {
        let blend_mode = shape_draws::blend_mode_of_operator(layer.blend_mode);
        // Skia blends the whole layer, which is transparent outside the content bounds. These blend modes leave the
        // pixels below such pixels as they are.
        let held = match content {
            Some(content) if keeps_destination_under_transparent(blend_mode) => {
                Some(Edges::of(bounds).intersected(content).to_int_rect()).filter(|held| !held.is_empty())
            }
            _ => None,
        }
        .unwrap_or(bounds);
        let (texture, part) = self.composition.take_layer_part(held, self.size)?;
        Some((held, texture, part))
    }

    /// Gives the layer of the top level of the save stack the texture of `layer_part()`, which the GPU draws inside go
    /// to.
    fn open_native_layer(
        &mut self,
        bounds: IntRect,
        (held, texture, part): (IntRect, Texture, TargetPart),
        layer: &ReplayLayer,
        through_clip: bool,
        filter: Option<OwnedGraph>,
        role: LayerRole,
    ) {
        self.counters.native_layers += 1;
        self.counters.layers_through_clips += u64::from(through_clip);
        let blend_mode = shape_draws::blend_mode_of_operator(layer.blend_mode);
        let mut list = DrawList::of_part(texture.clone(), part);
        list.draws.push(ListedDraw::Clear);
        self.composition.painters.borrow_mut()[self.depth].lists.push(list);
        // NB: Skia takes an opacity that is not below 1, or that is not a number, as no opacity.
        let opacity = if layer.opacity < 1.0 {
            layer.opacity.max(0.0)
        } else {
            1.0
        };
        // NB: Skia makes the pixels of the layer of a filter one pixel larger than its clip on each side.
        let layer_bounds = if filter.is_some() {
            bounds.inflated(2, 2)
        } else {
            bounds
        };
        self.layers.push(NativeLayer {
            serial: self.state.top_serial(),
            bounds: held,
            layer_bounds,
            opacity,
            blend_mode,
            filter,
            role,
            mask: None,
            texture,
            origin: (part.x, part.y),
            through_clip,
            _shadow_filter: None,
        });
    }

    /// Closes the native layer of the top level of the save stack.
    fn close_native_layer(&mut self, mut layer: NativeLayer) {
        // What Skia drew inside the layer goes into it. The layer of the shadow is then transparent, so closing it
        // leaves the pixels below as they are.
        self.cut();
        self.state.pop();
        self.pop_shadow_to_state();
        let mut painters = self.composition.painters.borrow_mut();
        let mut list = painters[self.depth]
            .lists
            .pop()
            .expect("a native layer has a list of its own");
        drop(painters);
        self.composition.render_list(&mut list);
        if let LayerRole::Mask(kind) = layer.role {
            // The layer below takes the mask, and multiplies its pixels by it when it closes.
            let mask = LayerMask {
                texture: layer.texture,
                origin: layer.origin,
                kind,
            };
            match self.layers.last_mut() {
                Some(below) => below.mask = Some(mask),
                None => self.composition.painters.borrow_mut()[self.depth]
                    .current()
                    .textures_to_release
                    .push(mask.texture),
            }
            return;
        }
        let (x, y) = layer.origin;
        let source = layer.bounds.translated(-x, -y);
        if let Some(mask) = layer.mask.take() {
            let masked = MaskedTextureDraw {
                texture: layer.texture.clone(),
                source: to_gpu_rect(source.to_float()),
                mask: mask.texture.clone(),
                mask_source: to_gpu_rect(layer.bounds.translated(-mask.origin.0, -mask.origin.1).to_float()),
                kind: mask.kind,
                destination: to_gpu_rect(layer.bounds.to_float()),
                opacity: 1.0,
            };
            self.counters.native_masks += 1;
            if layer.filter.is_none() && layer.blend_mode == BlendMode::SourceOver {
                let placement = self.layer_placement(&layer);
                let mut painters = self.composition.painters.borrow_mut();
                let parent = painters[self.depth].current();
                if !placement.scissor.is_empty() && layer.opacity > 0.0 {
                    let draw = MaskedTextureDraw {
                        opacity: layer.opacity,
                        ..masked
                    };
                    parent.push(&placement, ListedDraw::MaskedTexture(Box::new(draw)));
                }
                parent.textures_to_release.push(layer.texture);
                parent.textures_to_release.push(mask.texture);
                drop(painters);
                if let Some(reference) = &mut self.reference {
                    reference.note(
                        "native masked layer",
                        painter_calls::Entry::PushMask as usize,
                        layer.bounds,
                    );
                }
                return;
            }
            // The masked pixels go into a texture of their own, which goes into the parent with the effects.
            let (texture, part) = self
                .composition
                .take_layer_part(layer.bounds, self.size)
                .expect("a texture holds the bounds that the texture of the layer holds");
            let mut list = DrawList::of_part(texture.clone(), part);
            list.draws.push(ListedDraw::Clear);
            list.push(
                &Placement::rect(layer.bounds),
                ListedDraw::MaskedTexture(Box::new(masked)),
            );
            list.textures_to_release
                .push(std::mem::replace(&mut layer.texture, texture));
            list.textures_to_release.push(mask.texture);
            self.composition.render_list(&mut list);
            layer.origin = (part.x, part.y);
        }
        let (x, y) = layer.origin;
        let source = layer.bounds.translated(-x, -y);
        // The layer goes through the clip that it was pushed under, which the save stack holds again.
        if let Some(graph) = layer.filter {
            // What the filter draws can reach past the layer, within the clip.
            let placement = self
                .native_placement()
                .unwrap_or_else(|_| Placement::rect(layer.bounds));
            let mut painters = self.composition.painters.borrow_mut();
            let parent = painters[self.depth].current();
            if !placement.scissor.is_empty() && layer.opacity > 0.0 {
                parent.push_filter(
                    &placement,
                    FilterDraw {
                        graph,
                        kind: FilterDrawKind::Filtered {
                            texture: layer.texture.clone(),
                            source: to_gpu_int_rect(source),
                            x: layer.bounds.x,
                            y: layer.bounds.y,
                            opacity: layer.opacity,
                            blend_mode: layer.blend_mode,
                        },
                    },
                );
            }
            parent.textures_to_release.push(layer.texture);
            drop(painters);
            self.counters.native_filters += 1;
            if let Some(reference) = &mut self.reference {
                reference.note(
                    "native filter layer",
                    painter_calls::Entry::PushLayer as usize,
                    placement.scissor,
                );
            }
            return;
        }
        let placement = self.layer_placement(&layer);
        let mut painters = self.composition.painters.borrow_mut();
        let parent = painters[self.depth].current();
        if !layer.bounds.is_empty() && layer.opacity > 0.0 {
            parent.push(
                &placement,
                ListedDraw::Texture(Box::new(TextureDraw {
                    texture: layer.texture.clone(),
                    source: to_gpu_rect(source.to_float()),
                    destination: to_gpu_rect(layer.bounds.to_float()),
                    transform: Transform::IDENTITY,
                    filter: Filter::Nearest,
                    opacity: layer.opacity,
                    blend_mode: layer.blend_mode,
                })),
            );
        }
        parent.textures_to_release.push(layer.texture);
        drop(painters);
        if let Some(reference) = &mut self.reference {
            reference.note("native layer", painter_calls::Entry::PushLayer as usize, layer.bounds);
        }
    }

    /// Where a layer without a filter goes into its parent: within its bounds, through the clip that it was pushed
    /// under, which the save stack holds again.
    fn layer_placement(&mut self, layer: &NativeLayer) -> Placement {
        match layer.through_clip.then(|| self.native_placement()) {
            Some(Ok(placement)) => Placement {
                scissor: placement.scissor.intersected(layer.bounds),
                clip: placement.clip,
            },
            _ => Placement::rect(layer.bounds),
        }
    }

    /// Pops the top level of the save stack, and closes its native layer where it has one.
    fn pop_level(&mut self) {
        if let Some(layer) = self.layers.pop_if(|layer| layer.serial == self.state.top_serial()) {
            self.close_native_layer(layer);
        } else {
            self.state.pop();
        }
    }

    /// Takes a mask. Without a backdrop, Skia clips to the rect of the mask with antialiasing, and opens a plain layer
    /// for the content, into which the mask layer of `begin_mask_content` is multiplied when the mask closes. The GPU
    /// opens the same levels, with a native layer for the content.
    fn push_mask(&mut self, call: Call<'_>, fallback: Fallback) -> Answer {
        let Call::PushMask { mask, backdrop } = call else {
            unreachable!("only push_mask opens a mask");
        };
        let opened = match backdrop.filter(|backdrop| backdrop.backdrop_filter_bytes_size != 0) {
            Some(backdrop) => self.open_mask_with_backdrop(call.row(), mask.rect.to_float(), backdrop),
            None => self.open_mask(
                call.row(),
                mask.rect.to_float(),
                &plain_layer(),
                None,
                MaskOpener::PushMask,
            ),
        };
        match opened {
            Ok(()) => Answer::Nothing,
            Err(reason) => {
                self.counters.layer_fallbacks[reason as usize] += 1;
                self.fall_back(call, fallback)
            }
        }
    }

    /// Takes an isolated group: Skia clips to its rect with antialiasing, and opens a layer with its opacity, its
    /// blend mode and its filter, which a mask layer can multiply before it closes.
    fn begin_group(&mut self, call: Call<'_>, fallback: Fallback) -> Answer {
        let Call::BeginIsolatedGroup(group) = call else {
            unreachable!("only begin_isolated_group opens a group");
        };
        let layer = ReplayLayer {
            opacity: group.opacity,
            blend_mode: group.compositing_and_blending_operator,
            filter_bytes: group.filter_bytes,
            filter_bytes_size: group.filter_bytes_size,
            ..plain_layer()
        };
        let opened = self
            .layer_filter(&layer)
            .and_then(|filter| self.open_mask(call.row(), group.clip_rect, &layer, filter, MaskOpener::Group));
        match opened {
            Ok(()) => Answer::Nothing,
            Err(reason) => {
                self.counters.layer_fallbacks[reason as usize] += 1;
                self.fall_back(call, fallback)
            }
        }
    }

    /// Pushes the clip of a mask or a group, and the layer of its content. Changes nothing where it fails.
    fn open_mask(
        &mut self,
        row: usize,
        rect: FloatRect,
        layer: &ReplayLayer,
        filter: Option<OwnedGraph>,
        kind: MaskOpener,
    ) -> Result<(), LayerFallback> {
        let clip = ReplayClip {
            rect,
            corner_radii: Default::default(),
            mode: ClipMode::Intersect,
        };
        self.state.apply(Call::PushClip(&clip));
        if let Err(reason) = self.open_layer(row, layer, filter, LayerRole::Content) {
            self.state.pop();
            return Err(reason);
        }
        self.masks.push(OpenMask {
            kind,
            content: self.state.top_serial(),
            mask: None,
        });
        Ok(())
    }

    /// Pushes the clip of a mask whose content starts with a filtered backdrop, and the layer of its content. Skia
    /// starts that layer with the backdrop filter of the layer, within its region, and composites it with its opacity
    /// and its blend mode, but without its filter, see `open_backdrop_layer()`. Changes nothing where it fails.
    fn open_mask_with_backdrop(
        &mut self,
        row: usize,
        rect: FloatRect,
        backdrop: &ReplayLayer,
    ) -> Result<(), LayerFallback> {
        let clip = ReplayClip {
            rect,
            corner_radii: Default::default(),
            mode: ClipMode::Intersect,
        };
        self.state.apply(Call::PushClip(&clip));
        let layer = ReplayLayer {
            filter_bytes: std::ptr::null(),
            filter_bytes_size: 0,
            ..*backdrop
        };
        if let Err(reason) = self.open_backdrop_layer(row, &layer) {
            self.state.pop();
            return Err(reason);
        }
        self.masks.push(OpenMask {
            kind: MaskOpener::PushMask,
            content: self.state.top_serial(),
            mask: None,
        });
        Ok(())
    }

    /// Takes a call that goes on with a mask or a group that the GPU draws. None for a call that does not, which is
    /// then not expected outside a range.
    fn handle_native_mask_call(&mut self, call: Call<'_>) -> Option<Answer> {
        let open = *self.masks.last()?;
        let top = self.state.top_serial();
        match call {
            Call::BeginMaskContent(mask) if open.kind == MaskOpener::PushMask && open.content == top => {
                self.open_mask_layer(open, mask.kind, Some(mask.rect.to_float()));
            }
            Call::BeginIsolatedGroupMask(kind) if open.kind == MaskOpener::Group && open.content == top => {
                self.open_mask_layer(open, kind, None);
            }
            Call::PopMask if open.kind == MaskOpener::PushMask && open.mask.is_some_and(|(_, clip)| clip == top) => {
                self.pop_level();
                self.pop_level();
                self.pop_level();
                self.pop_level();
                self.masks.pop();
            }
            Call::EndIsolatedGroupMask if open.mask.is_some_and(|(layer, _)| layer == top) => {
                self.pop_level();
                if let Some(open) = self.masks.last_mut() {
                    open.mask = None;
                }
            }
            Call::EndIsolatedGroup if open.kind == MaskOpener::Group && open.content == top => {
                self.pop_level();
                self.pop_level();
                self.masks.pop();
            }
            _ => return None,
        }
        self.counters.calls_by_class[4] += 1;
        Some(Answer::Nothing)
    }

    /// Opens the layer of the pixels of a mask over the layer of the content, as Skia opens it: within the bounds of
    /// the content, with the clip of the rect of the mask inside, where it has one.
    fn open_mask_layer(&mut self, open: OpenMask, kind: libgfx_rust::MaskKind, rect: Option<FloatRect>) {
        let kind = match kind {
            libgfx_rust::MaskKind::Alpha => MaskKind::Alpha,
            libgfx_rust::MaskKind::Luminance => MaskKind::Luminance,
        };
        let row = painter_calls::Entry::BeginMaskContent as usize;
        if self
            .open_layer(row, &plain_layer(), None, LayerRole::Mask(kind))
            .is_err()
        {
            // The bounds of the layer of the content are known, so this does not happen. An empty layer stands for it.
            self.state.push_layer(&plain_layer(), Edges::EMPTY);
        }
        let layer_serial = self.state.top_serial();
        if let Some(rect) = rect {
            let clip = ReplayClip {
                rect: self.rect_of_whole_pixels(rect),
                corner_radii: Default::default(),
                mode: ClipMode::Intersect,
            };
            self.state.apply(Call::PushClip(&clip));
        }
        let clip_serial = self.state.top_serial();
        if let Some(last) = self.masks.last_mut() {
            *last = OpenMask {
                mask: Some((layer_serial, clip_serial)),
                ..open
            };
        }
    }

    /// The rect that Skia clips to without antialiasing, where the matrix only scales by positive factors and
    /// translates: each edge in pixels rounded, halves up, and mapped back. Under other matrices, the rect, which the
    /// clip then antialiases.
    fn rect_of_whole_pixels(&self, rect: FloatRect) -> FloatRect {
        let state = self.matrix_state();
        if !(state.is_scale_translate && state.scale_x > 0.0 && state.scale_y > 0.0) {
            return rect;
        }
        let [left, top, right, bottom] =
            map_scale_translate(&state, rect).map(|edge| canvas_state::round_to_int(edge) as f32);
        let local_x = |x: f32| (x - state.translate_x) / state.scale_x;
        let local_y = |y: f32| (y - state.translate_y) / state.scale_y;
        let rounded = FloatRect::new(
            local_x(left),
            local_y(top),
            local_x(right) - local_x(left),
            local_y(bottom) - local_y(top),
        );
        if [rounded.x, rounded.y, rounded.width, rounded.height]
            .iter()
            .all(|value| value.is_finite())
        {
            rounded
        } else {
            rect
        }
    }

    /// The matrix as the draws of a leaf take it, for the tests of whole pixels.
    fn matrix_state(&self) -> FfiCanvasState {
        let matrix = normalized_perspective(&self.state.matrix());
        let m = &matrix.elements;
        FfiCanvasState {
            is_scale_translate: MatrixClass::of(&matrix) == MatrixClass::ScaleTranslate,
            scale_x: m[0][0],
            scale_y: m[1][1],
            translate_x: m[0][3],
            translate_y: m[1][3],
            ..Default::default()
        }
    }

    fn fall_back(&mut self, call: Call<'_>, fallback: Fallback) -> Answer {
        if !self.ensure_shadow(ShadowStart::of_fallback(&call, fallback), call.row()) {
            return self.skip(call);
        }
        match fallback {
            Fallback::SelfContained(bound) => {
                self.count(&call, SELF_CONTAINED);
                // The clip that the call sets lies within the clip before it. Inside a layer with an image filter, the
                // canvas of the shadow does not tell that clip in pixels of the target, so the clip before it bounds it.
                let bound = self.device_rect(if bound == Bound::ClipAfterCall {
                    Bound::Clip
                } else {
                    bound
                });
                let answer = self.forward_draw(call);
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

    /// Takes a call for Skia where no shadow could start: Skia draws nothing, and the calls up to the one that closes
    /// what the call opens are taken in a range that also draws nothing.
    fn skip(&mut self, call: Call<'_>) -> Answer {
        let answer = self.answer_without_skia(call);
        if let Some(isolation) = call.opens(answer) {
            self.range = Some(Range {
                open: vec![isolation],
                bound: IntRect::default(),
                destination: None,
            });
        }
        answer
    }

    fn handle_in_range(&mut self, call: Call<'_>, class: Class) -> Answer {
        if self.shadow.is_none() {
            let answer = self.answer_without_skia(call);
            let range = self.range.as_mut().expect("the call is in a range");
            if let Some(isolation) = call.opens(answer) {
                range.open.push(isolation);
            } else if call.closes() {
                range.open.pop();
                if range.open.is_empty() {
                    self.range = None;
                }
            }
            return answer;
        }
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
        let Some(state) = self.current_canvas_state(painter_calls::Entry::PlayCommand as usize) else {
            return IntRect::default();
        };
        let clip = state.device_clip;
        let rect = match bound {
            Bound::Nothing => return IntRect::default(),
            Bound::Clip | Bound::ClipAfterCall => return clip,
            Bound::Local(rect) => rect,
        };
        let mapped = if state.is_scale_translate {
            Some(map_scale_translate(&state, rect))
        } else {
            map_projective(&self.state.matrix(), rect)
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
    fn top_layer_pixels(&mut self) -> Option<(&mut [u8], usize, IntRect, bool)> {
        self.counters.scratch_host_calls += 1;
        self.composition.top_layer_pixels(&self.shadow().scratch.surface)
    }

    /// Puts what Skia drew since the last cut over the current target, and makes those pixels transparent again.
    fn cut(&mut self) {
        let dirty = std::mem::take(&mut self.dirty);
        if dirty.is_empty() {
            return;
        }
        self.counters.scratch_host_calls += 1;
        let scratch = &self.shadow().scratch;
        let Some((pixels, stride, layer, red_first)) = self.composition.top_layer_pixels(&scratch.surface) else {
            unreachable!("the shadow draws into pixels in memory");
        };
        let dirty = dirty.intersected(layer).translated(-layer.x, -layer.y);
        let Some(drawn) = bounds_of_drawn_pixels(pixels, stride, dirty) else {
            return;
        };
        let drawn_on_target = drawn.translated(layer.x, layer.y);
        // The pixels are cleared after the upload, so the order can change in place.
        if red_first {
            swap_red_and_blue(pixels, stride, drawn);
        }
        let cut_texture = &scratch.cut_texture;
        let cut_texture_rect = IntRect::new(0, 0, cut_texture.width() as i32, cut_texture.height() as i32);
        if !cut_texture_rect.contains_rect(drawn_on_target) {
            // Skia drew into pixels of a layer past the target, which go through a texture of their own.
            let texture = self.composition.take_layer_texture(IntSize {
                width: drawn.width,
                height: drawn.height,
            });
            let local = IntRect::new(0, 0, drawn.width, drawn.height);
            self.composition
                .upload_pixels(&texture, local, &pixels[offset_of(drawn, stride)..], stride);
            clear_pixels(pixels, stride, drawn);
            let mut painters = self.composition.painters.borrow_mut();
            let list = painters[self.depth].current();
            list.push(
                &Placement::rect(drawn_on_target),
                ListedDraw::Texture(Box::new(TextureDraw {
                    texture: texture.clone(),
                    source: to_gpu_rect(local.to_float()),
                    destination: to_gpu_rect(drawn_on_target.to_float()),
                    transform: Transform::IDENTITY,
                    filter: Filter::Nearest,
                    opacity: 1.0,
                    blend_mode: BlendMode::SourceOver,
                })),
            );
            list.textures_to_release.push(texture);
            drop(painters);
            self.counters.cuts += 1;
            self.counters.cut_bytes += byte_count(drawn);
            if let Some(reference) = &mut self.reference {
                reference.note("cut", 0, drawn_on_target);
            }
            return;
        }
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
            &Placement::rect(drawn_on_target),
            ListedDraw::Texture(Box::new(TextureDraw {
                texture: scratch.cut_texture.clone(),
                source: rect,
                destination: rect,
                transform: Transform::IDENTITY,
                filter: Filter::Nearest,
                opacity: 1.0,
                blend_mode: BlendMode::SourceOver,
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
        let (target, held) = self.current_target_texture();
        self.counters.scratch_host_calls += 1;
        let scratch = &self.shadow().scratch;
        let Some((pixels, stride, layer, red_first)) = self.composition.top_layer_pixels(&scratch.surface) else {
            unreachable!("the shadow draws into pixels in memory");
        };
        let writes = writes.intersected(layer).intersected(held);
        let reads = if reads_around { layer.intersected(held) } else { writes };
        let local = reads.translated(-layer.x, -layer.y);
        self.composition.read_back_pixels(
            &target,
            reads.translated(-held.x, -held.y),
            &mut pixels[offset_of(local, stride)..],
            stride,
        );
        if red_first {
            swap_red_and_blue(pixels, stride, local);
        }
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
        let (target, held) = self.current_target_texture();
        self.counters.scratch_host_calls += 1;
        let scratch = &self.shadow().scratch;
        let Some((pixels, stride, layer, red_first)) = self.composition.top_layer_pixels(&scratch.surface) else {
            unreachable!("the shadow draws into pixels in memory");
        };
        let writes = read.writes.translated(-layer.x, -layer.y);
        // The pixels are cleared after the upload, so the order can change in place.
        if red_first {
            swap_red_and_blue(pixels, stride, writes);
        }
        self.composition.upload_pixels(
            &target,
            read.writes.translated(-held.x, -held.y),
            &pixels[offset_of(writes, stride)..],
            stride,
        );
        clear_pixels(pixels, stride, read.reads.translated(-layer.x, -layer.y));
    }

    /// The texture that the draws go to now, and the pixels of the target of the painter that it holds.
    fn current_target_texture(&self) -> (Texture, IntRect) {
        let painters = self.composition.painters.borrow();
        let list = painters[self.depth]
            .lists
            .last()
            .expect("a painter has the list of its target");
        (list.target.clone(), list.texture_rect())
    }
}

impl CallHandler for GpuPainter<'_> {
    fn handle(&mut self, call: Call<'_>) -> Answer {
        if let Some(reference) = &mut self.reference {
            match call {
                // Skia rasters every tile for the reference, as the painter does not answer from the cache of Skia.
                Call::BeginTileRaster(tile) => reference.forward(Call::BeginTileRaster(&TileRaster {
                    cacheable: false,
                    ..*tile
                })),
                _ => reference.forward(call),
            }
        }
        if let Some(tile) = &mut self.tile {
            if matches!(call, Call::EndTileRaster) && tile.painter.tile.is_none() {
                self.end_tile_raster();
                return Answer::Nothing;
            }
            return tile.painter.handle(call);
        }
        // The raster of a tile is for the command right after it.
        let next_tile_draws = matches!(
            call,
            Call::PlayCommand {
                command_type: DisplayListCommandType::DrawRepeatedTile
                    | DisplayListCommandType::FillPath
                    | DisplayListCommandType::StrokePath,
                ..
            }
        );
        if !next_tile_draws {
            self.next_tile = None;
        }
        let class = class_of(&call);
        if self.range.is_some() {
            if let Some(tile) = self.next_tile.take() {
                self.give_tile_to_shadow(tile, call.row());
            }
            return self.handle_in_range(call, class);
        }
        if let Call::FillRect(fill) = call {
            self.note_opaque_text_background(fill);
        }
        let answer = match class {
            Class::State => self.handle_state(call),
            Class::NativeLeaf(fallback) => self.draw_leaf(call, fallback),
            Class::NativeLayer(fallback) => match call {
                Call::PushMask { .. } => self.push_mask(call, fallback),
                Call::BeginIsolatedGroup(_) => self.begin_group(call, fallback),
                Call::BeginTileRaster(tile) => self.begin_tile_raster(call, tile, fallback),
                _ => self.push_layer(call, fallback),
            },
            Class::Fallback(fallback) => self.fall_back(call, fallback),
            // Such a call outside a range goes on with a mask or a group that the GPU draws. Else it is not expected,
            // and reading the destination is right for any call.
            Class::InsideRange => match self.handle_native_mask_call(call) {
                Some(answer) => answer,
                None => self.fall_back(
                    call,
                    Fallback::ReadsDestination {
                        writes: Bound::Clip,
                        reads_around: false,
                    },
                ),
            },
        };
        if next_tile_draws {
            self.next_tile = None;
        }
        answer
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

/// What the check against Skia compares for a native draw.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeCheck {
    Clipped,
    GlyphRun,
    Images,
    Shapes,
    /// Shapes of which one paints with a gradient.
    Gradient,
    Shadows,
    /// Fills of whole pixels, which are checked only under a clip of the renderer.
    PlainFills,
}

/// Where the draws of a shape command that the cutout takes away from land.
fn cut_placement(placement: &Placement, cutout: &NativeElement) -> Placement {
    let clip = match &placement.clip {
        Some(clip) => clip.with(cutout.clone()),
        None => NativeClip {
            elements: vec![cutout.clone()],
            bounds: placement.scissor,
        },
    };
    Placement {
        scissor: placement.scissor,
        clip: Some(Rc::new(clip)),
    }
}

/// Whether the 3x3 matrix that Skia makes of the 4x4 one only translates, see SkMatrix::isTranslate().
fn is_translate(matrix: &FloatMatrix4x4) -> bool {
    canvas_state::is_scale_translate(matrix) && matrix.elements[0][0] == 1.0 && matrix.elements[1][1] == 1.0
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

/// Swaps the first and the third byte of each pixel of the rect, from red first to blue first or back.
fn swap_red_and_blue(pixels: &mut [u8], stride: usize, rect: IntRect) {
    for y in rect.y..rect.bottom() {
        let start = y as usize * stride + rect.x as usize * 4;
        for pixel in pixels[start..start + rect.width as usize * 4].as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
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

/// A layer without effects and without content bounds.
fn plain_layer() -> ReplayLayer {
    ReplayLayer {
        opacity: 1.0,
        blend_mode: CompositingAndBlendingOperator::Normal,
        can_draw_directly_for_lcd_text: false,
        filter_bytes: std::ptr::null(),
        filter_bytes_size: 0,
        backdrop_filter_bytes: std::ptr::null(),
        backdrop_filter_bytes_size: 0,
        backdrop_region: IntRect::default(),
        backdrop_corner_radii: Default::default(),
        backdrop_base_color: libgfx_rust::Color::TRANSPARENT,
        backdrop_blur_edge: Default::default(),
        filter_cache_key: 0,
        content_bounds: Default::default(),
    }
}

/// Whether a layer that is drawn with the blend mode leaves the pixels below its transparent pixels as they are.
fn keeps_destination_under_transparent(blend_mode: BlendMode) -> bool {
    !matches!(
        blend_mode,
        BlendMode::Source
            | BlendMode::Clear
            | BlendMode::SourceIn
            | BlendMode::DestinationIn
            | BlendMode::SourceOut
            | BlendMode::DestinationAtop
    )
}

/// Marks the pixels in the texture of the target as current after the paint.
pub fn target_texture_is_current(target: &PaintingSurface) {
    gpu_composition::texture_alone_is_current(target);
}

/// The masks of glyphs laid over each other, from the copies that the check against Skia keeps.
fn glyph_mask_bytes(composition: &GpuComposition, masks: &[MaskPlacement]) -> Option<(IntRect, Vec<u8>)> {
    let rect_of =
        |mask: &MaskPlacement| IntRect::new(mask.x, mask.y, mask.location.rect.width, mask.location.rect.height);
    let bounds = masks.iter().map(rect_of).reduce(|a, b| a.united(b))?;
    let mut bytes = vec![0u8; bounds.width as usize * bounds.height as usize];
    for mask in masks {
        let placed = PlacedMask {
            location: mask.location,
            x: mask.x,
            y: mask.y,
            format: GlyphMaskFormat::Coverage,
        };
        let Some(coverage) = composition.glyph_coverage(&placed) else {
            continue;
        };
        let rect = rect_of(mask);
        for y in 0..rect.height {
            for x in 0..rect.width {
                let index = ((rect.y + y - bounds.y) * bounds.width + rect.x + x - bounds.x) as usize;
                bytes[index] = bytes[index].max(coverage[(y * rect.width + x) as usize]);
            }
        }
    }
    Some((bounds, bytes))
}

/// How much a synthetic bold grows a glyph of this size in local units, in all: 1/24 of the size at 9 units, falling to
/// 1/32 at 5 units and at 36 units and above, as synthetic_bold_strength() of GlyphMasksFreeType.cpp grows the masks.
/// Skia was measured to stroke the outlines of a synthetic bold with a stroke that much wider, within 0.02 units.
fn synthetic_bold_growth(size: f32) -> f32 {
    let mix = |a: f32, b: f32, t: f32| a + (b - a) * t.clamp(0.0, 1.0);
    let share = if size < 9.0 {
        mix(1.0 / 32.0, 1.0 / 24.0, (size - 5.0) / 4.0)
    } else {
        mix(1.0 / 24.0, 1.0 / 32.0, (size - 9.0) / 27.0)
    };
    size * share
}
