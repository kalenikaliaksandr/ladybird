/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A painter that draws the data of a paint through wgpu, see paint_data.rs of LibCompositing, or gives the paint up so
//! that Skia paints all of the target.
//!
//! The painter takes the items of the paint in order. Each draws under the matrix of its transform and inside the clips
//! of its chain, see native_clips.rs:
//!
//! 1. A draw goes to the list of GPU draws of the target or of the offscreen that it is in. A clip that is not one rect
//!    goes to the renderer as its shapes.
//! 2. An offscreen gets a texture of its own that holds the pixels of its bounds, see `Renderer::render_part()`, and its
//!    items draw into it. It is drawn into its parent through the clip of its chain: with the opacity and the blend
//!    mode, through the filter graph of its filter, see filter_graphs.rs, or multiplied by the texture of the pixels of
//!    its mask. A backdrop filter on a layer without other effects is drawn in place, and the items of the layer draw
//!    into the parent; with other effects, the texture of the layer starts with the backdrop filter of the texture of
//!    its parent. The texture of the layer of a filter holds what the filter reads, also past the edges of the target. A
//!    layer whose filter moves or spreads pixels under a matrix that skews, or turns and scales the axes apart, has its
//!    pixels in a space of its own, see `LayerSpace`, and so does a backdrop filter that does so under a matrix that
//!    turns or skews, see `draw_turned_backdrop()`.
//! 3. An item under perspective that the GPU cannot draw through its matrix, and the items after it in the same plane,
//!    draw into a texture in the space of the plane, which goes into its parent as one image under the perspective,
//!    see `GpuPainter::flat_plane()` and flat_planes.rs.
//!
//! Finished lists queue in paint order. At the texture limit, the painter can run a prefix and wait for it. If that
//! prefix writes the target, it writes to a copy. The painter updates the target only when the paint succeeds, so a
//! paint that gives up leaves the original pixels available, see `GpuComposition::paint()`.
//!
//! The raster of a tile goes into a texture of its own, which a painter of the GPU on a surface of its own paints, see
//! tile_rasters.rs. Its queue goes into the queue of the painter of the target. Where that painter gives its paint up,
//! the painter of the target gives up its paint too.
//!
//! Where the painting allows LCD text, the painter follows the rule of the Skia player: an opaque fill of normal blend
//! in the target, outside every clip and offscreen, under a matrix that only translates, makes its pixels, rounded
//! inwards, the opaque text background, and a later such fill replaces it where it contains it. A glyph run under such
//! a matrix, horizontal, without a stroke and with no layer open, whose bounds grown by 2 pixels lie inside that
//! background, draws LCD masks, see `run_draws_lcd_text()`; other runs draw gray masks. The items of a layer that can
//! draw directly for LCD text go into the target where there is such a background.

use crate::raster_host::{FfiCanvasState, FfiGlyphRun, GlyphMaskFormat, GlyphRunDrawing, PaintingResources};
use crate::surfaces::canvas_state::{self, ClipElement, ClipPath, Edges, MatrixClass, normalized_perspective};
use crate::surfaces::filter_graphs::{self, FilterSpace, OwnedGraph};
use crate::surfaces::flat_planes::{self, Band, FlatRaster, Plane};
use crate::surfaces::glyph_masks::{
    GLYPH_RECORD_SIZE, GlyphCache, MOST_GLYPHS_OF_A_RUN, PlacedMask, RunFallback, RunMatrix, RunToPlace,
};
use crate::surfaces::gpu_composition::{
    self, Counter, Fallback as SurfaceFallback, GlyphOutlines, GpuComposition, GpuSide, LayerPart, ListBudget,
    counters, write_counts,
};
use crate::surfaces::gradient_draws::{self, Fill};
use crate::surfaces::image_draws::{self, ImageDraw, ImageShape};
use crate::surfaces::image_textures::ImageFallback;
use crate::surfaces::native_clips::{self, ChainClip, ClipFallback, NativeClip, Placement};
use crate::surfaces::painting_surface::PaintingSurface;
use crate::surfaces::shadow_draws::{self, ShadowDraw};
use crate::surfaces::shape_draws::{self, ShapeContext, ShapeDraw, Shapes, to_gpu_int_rect};
use crate::surfaces::tile_rasters::TileRasterKey;
use crate::surfaces::video_textures::VideoFallback;
use compositor_renderer::{
    Atlas, BackdropFilter, BackdropTexture, BlendMode, Clip, Color as GpuColor, Draw, Filter, FilterGraph,
    FilteredTexture, MaskKind, MaskPlacement, Pattern, Rect, RoundedRect, Shadow as RendererShadow, SourceConstraint,
    TargetPart, Texture, Tiling, Transform,
};
use libcompositing_rust::display_list::builder::read_command;
use libcompositing_rust::display_list::commands::command_bounding_rect_computed_from_payload;
use libcompositing_rust::display_list::commands::{
    ClipMode, DisplayListCommand, DisplayListCommandType, DrawCanvas, DrawEllipse, DrawGlyphRun, DrawLine,
    DrawRepeatedDecodedImageFrame, DrawRepeatedTile, DrawScaledDecodedImageFrame, DrawTiledDecodedImageFrame,
    DrawVideoFrame, FillPath, FillRoundedRectRing, PaintCaret, PaintConicGradient, PaintInnerBoxShadow,
    PaintLinearGradient, PaintOuterBoxShadow, PaintPathBoxShadow, PaintRadialGradient, PaintTextShadow, ReplayClip,
    ReplayLayer, StrokePath, TextShadowLayer,
};
use libcompositing_rust::display_list::paint_data::{ClipShape, Item, ItemDraw, Offscreen, OffscreenKind, PaintData};
use libcompositing_rust::host::{CanvasAtStart, CompositedContextDraw, ResolvedFillRect, SurfaceDraw};
use libgfx_rust::filter::Filter as GfxFilter;
use libgfx_rust::{
    AffineTransform, CompositingAndBlendingOperator, FloatMatrix4x4, FloatRect, GlyphRunOrientation, IntPoint, IntRect,
    IntSize,
};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

#[derive(Clone)]
enum ListTarget {
    Texture(Texture),
    Layer { part: LayerPart, row: usize },
}

/// The draws of one target that wait for the next render. An open layer takes its texture when a list goes into
/// the queue or when the painter reads the texture.
pub struct DrawList {
    target: ListTarget,
    /// Where the texture lies in the target of the painter, see `Renderer::render_part()`. The draws are in pixels of
    /// the target of the painter.
    pub part: TargetPart,
    draws: Vec<ListedDraw>,
    scissor: Option<IntRect>,
    /// The clips that the draws set, by their index, and the one that the last draw set.
    pub clips: Vec<Rc<NativeClip>>,
    clip: Option<usize>,
    glyph_masks: Vec<PlacedMask>,
    images: Vec<ImageDraw>,
    shapes: Vec<ShapeDraw>,
    shadow_draws: Vec<ShadowDraw>,
    filter_draws: Vec<FilterDraw>,
    /// What the draws take of what one render holds, see `ListBudget`.
    used: ListBudget,
    /// Textures of native layers that the draws read. They go back to the spares when the list goes into the queue.
    pub textures_to_release: Vec<Texture>,
    /// Whether the list took a draw other than a clear since it was made, also one that a render already ran.
    drew: bool,
    rendered: bool,
}

impl DrawList {
    const RECENT_CLIPS: usize = 4;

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
        Self::with_target(ListTarget::Texture(target), part)
    }

    fn of_layer(part: LayerPart, row: usize) -> Self {
        Self::with_target(ListTarget::Layer { part, row }, part.part)
    }

    fn with_target(target: ListTarget, part: TargetPart) -> Self {
        Self {
            target,
            part,
            draws: Vec::new(),
            scissor: None,
            clips: Vec::new(),
            clip: None,
            glyph_masks: Vec::new(),
            images: Vec::new(),
            shapes: Vec::new(),
            shadow_draws: Vec::new(),
            filter_draws: Vec::new(),
            used: ListBudget::default(),
            textures_to_release: Vec::new(),
            drew: false,
            rendered: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.draws.is_empty()
    }

    /// An empty list into the same part of the same target, which keeps whether this one drew.
    pub fn emptied(&self) -> Self {
        Self {
            drew: self.drew,
            rendered: self.rendered,
            ..Self::with_target(self.target.clone(), self.part)
        }
    }

    /// Takes the draws of the list for a render, as `GpuComposition::render_list()` takes them, and leaves an empty list
    /// into the same part of the same target in its place.
    fn take_for_render(&mut self) -> Self {
        let mut rest = self.emptied();
        rest.rendered |= self
            .draws
            .iter()
            .any(|draw| !matches!(draw, ListedDraw::Clear | ListedDraw::Scissor(_) | ListedDraw::Clip(_)));
        std::mem::replace(self, rest)
    }

    /// Moves the draw of the list of a layer into the list of its parent, as the parent draws it where the layer goes
    /// into it with source-over and an opacity of 1, at `placement`: the layer then changes nothing. The draw takes the
    /// scissor rect and the clip of both. Only a list of one draw that blends with source-over moves, where no render
    /// ran it and the parent can hold it, and not a glyph run.
    ///
    /// The pixels can differ by a level where the draw has some alpha: the layer rounds them to 8 bits before they go
    /// into the parent. Glyph runs stay in their layers, as the antialiased edges of text show such differences most.
    /// Answers whether the draw moved.
    fn move_into(&mut self, parent: &mut DrawList, placement: &Placement, budget: &ListBudget) -> bool {
        let draws = self
            .draws
            .iter()
            .filter(|draw| !matches!(draw, ListedDraw::Clear | ListedDraw::Scissor(_) | ListedDraw::Clip(_)))
            .count();
        if self.rendered || draws != 1 {
            return false;
        }
        let source_over = |blend_mode: BlendMode| blend_mode == BlendMode::SourceOver;
        let movable = self.draws.iter().enumerate().all(|(index, draw)| match draw {
            ListedDraw::Clear => index == 0,
            ListedDraw::Scissor(_) | ListedDraw::Clip(_) | ListedDraw::Shadows(_) => true,
            ListedDraw::MaskedTexture(_) => true,
            ListedDraw::Texture(draw) => source_over(draw.blend_mode),
            ListedDraw::Images(range) => self.images[range.clone()]
                .iter()
                .all(|image| source_over(image.blend_mode)),
            ListedDraw::Shapes(range) => self.shapes[range.clone()].iter().all(|shape| match shape {
                ShapeDraw::FillRect { blend_mode, .. }
                | ShapeDraw::FillRoundedRect { blend_mode, .. }
                | ShapeDraw::FillCoverage { blend_mode, .. } => source_over(*blend_mode),
                ShapeDraw::Ring(ring) => source_over(ring.blend_mode),
            }),
            ListedDraw::Glyphs { .. } | ListedDraw::Filter(_) => false,
        });
        if !movable {
            return false;
        }
        // The clips of the draws, each with the clip of the placement, made once for each clip of the list.
        let combined: Vec<Rc<NativeClip>> = self
            .clips
            .iter()
            .map(|clip| match &placement.clip {
                Some(outer) => {
                    let mut elements = outer.elements.clone();
                    elements.extend(clip.elements.iter().cloned());
                    Rc::new(NativeClip {
                        elements,
                        bounds: intersect_int_rects(outer.bounds, clip.bounds),
                    })
                }
                None => clip.clone(),
            })
            .collect();
        let mut used = parent.used;
        used.add(&self.used);
        for clip in combined.iter().chain(placement.clip.as_ref()) {
            used.add_clip(clip);
        }
        if !used.fits(budget) {
            return false;
        }
        let mut scissor = placement.scissor;
        let mut clip = placement.clip.clone();
        for draw in std::mem::take(&mut self.draws) {
            match draw {
                ListedDraw::Clear => {}
                ListedDraw::Scissor(rect) => scissor = intersect_int_rects(placement.scissor, rect),
                ListedDraw::Clip(index) => {
                    clip = match index {
                        Some(index) => Some(combined[index].clone()),
                        None => placement.clip.clone(),
                    }
                }
                ListedDraw::Images(range) => {
                    let placed = Placement {
                        scissor,
                        clip: clip.clone(),
                    };
                    parent.push_images(&placed, &self.images[range]);
                }
                ListedDraw::Shapes(range) => {
                    let placed = Placement {
                        scissor,
                        clip: clip.clone(),
                    };
                    let start = parent.shapes.len();
                    for shape in &self.shapes[range] {
                        parent.used.coverage_bytes += shape.coverage_bytes();
                        parent.used.gradient_texels += shape.gradient_texels();
                        parent.shapes.push(shape.clone());
                    }
                    let end = parent.shapes.len();
                    parent.push(&placed, ListedDraw::Shapes(start..end));
                }
                ListedDraw::Shadows(range) => {
                    let placed = Placement {
                        scissor,
                        clip: clip.clone(),
                    };
                    parent.push_shadows(&placed, &self.shadow_draws[range]);
                }
                draw @ (ListedDraw::Texture(_) | ListedDraw::MaskedTexture(_)) => {
                    let placed = Placement {
                        scissor,
                        clip: clip.clone(),
                    };
                    parent.push(&placed, draw);
                }
                ListedDraw::Glyphs { .. } | ListedDraw::Filter(_) => {
                    unreachable!("a list with these draws does not move")
                }
            }
        }
        parent.textures_to_release.append(&mut self.textures_to_release);
        true
    }

    pub(super) fn target_texture(&self) -> Option<&Texture> {
        match &self.target {
            ListTarget::Texture(texture) => Some(texture),
            ListTarget::Layer { .. } => None,
        }
    }

    fn target_bytes(&self) -> u64 {
        match &self.target {
            ListTarget::Texture(texture) => texture.memory_bytes(),
            ListTarget::Layer { part, .. } => part.memory_bytes(),
        }
    }

    fn replace_target(&mut self, from: &Texture, to: &Texture) {
        let replace = |texture: &mut Texture| {
            if texture.ptr_eq(from) {
                *texture = to.clone();
            }
        };
        if let ListTarget::Texture(texture) = &mut self.target {
            replace(texture);
        }
        for draw in &mut self.draws {
            if let ListedDraw::Texture(draw) = draw {
                replace(&mut draw.texture);
            }
        }
        for draw in &mut self.filter_draws {
            if let FilterDrawKind::Backdrop {
                source: Some((texture, ..)),
                ..
            } = &mut draw.kind
            {
                replace(texture);
            }
        }
    }

    fn push(&mut self, placement: &Placement, draw: ListedDraw) {
        self.drew = true;
        self.set_clip(placement.clip.as_ref());
        if self.scissor != Some(placement.scissor) {
            self.draws.push(ListedDraw::Scissor(placement.scissor));
            self.scissor = Some(placement.scissor);
        }
        self.draws.push(draw);
    }

    /// The index of the clip in the list. A clip that one of the last draws set has its index already.
    fn clip_index(&mut self, clip: &Rc<NativeClip>) -> usize {
        let recent = self.clips.len().saturating_sub(Self::RECENT_CLIPS);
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

    /// Whether the list can take draws at this placement, which take `more` besides their clip, besides the draws it
    /// holds, with what one render holds.
    fn fits(&self, placement: &Placement, more: &ListBudget, budget: &ListBudget) -> bool {
        let mut used = self.used;
        if let Some(clip) = &placement.clip {
            used.add_clip(clip);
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

    fn push_shapes(&mut self, placement: &Placement, shapes: &Shapes) {
        let start = self.shapes.len();
        for draw in &shapes.draws {
            self.used.coverage_bytes += draw.coverage_bytes();
            self.used.gradient_texels += draw.gradient_texels();
            self.shapes.push(draw.clone());
        }
        self.push(placement, ListedDraw::Shapes(start..self.shapes.len()));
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
        self.rendered |= self
            .draws
            .iter()
            .any(|draw| !matches!(draw, ListedDraw::Clear | ListedDraw::Scissor(_) | ListedDraw::Clip(_)));
        self.draws.clear();
        self.scissor = None;
        self.clips.clear();
        self.clip = None;
        self.glyph_masks.clear();
        self.images.clear();
        self.shapes.clear();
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
    Shapes(std::ops::Range<usize>),
    /// Boxed, as the handles of the texture make it much larger than the other draws.
    Texture(Box<TextureDraw>),
    /// The masks of a glyph run in `DrawList::glyph_masks`, in the color of the run.
    Glyphs {
        color: GpuColor,
        masks: std::ops::Range<usize>,
    },
    Images(std::ops::Range<usize>),
    Shadows(std::ops::Range<usize>),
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
    /// See `Draw::DrawTexture`.
    opaque: bool,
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
                opaque: draw.opaque,
            },
            Self::Glyphs { .. }
            | Self::Images(_)
            | Self::Shapes(_)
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
    Images,
    Shapes,
    Shadows,
}

/// The texture of a layer that a part of a split 3D plane drew, which later parts of the paint draw again, see
/// `PaintData::is_layer_on_polygon()`.
struct KeptLayer {
    offscreen: u32,
    texture: Texture,
    /// The pixels that the texture holds, and the pixel of the target that its top-left texel holds.
    bounds: IntRect,
    origin: (i32, i32),
}

/// The most bytes of the textures that a painter keeps for later parts of split 3D planes.
const MOST_KEPT_LAYER_BYTES: u64 = 32 << 20;

/// Queue when as many textures wait as the pool keeps, or at half of its bytes, which leaves room for textures from
/// other lists. A lower count queues the lists of pages with a few small layers in every frame and frees no memory.
const WAITING_TEXTURE_LIMITS: (usize, u64) = {
    let (count, bytes) = GpuComposition::spare_texture_limits();
    (count, bytes / 2)
};

/// The list that the draws go to now: that of the innermost native layer that is open, or that of the target.
fn current(lists: &mut [DrawList]) -> &mut DrawList {
    lists.last_mut().expect("a painter has the list of its target")
}

/// What a painter leaves when it closes.
struct Closed {
    counters: PainterCounters,
    given_up: Option<(GiveUp, usize)>,
    /// The lists to render, in their order.
    renders: Vec<DrawList>,
    staged_target: Option<Texture>,
    /// The rasters of tiles that the queue paints, which the cache takes once they are rendered.
    rastered_tiles: Vec<(TileRasterKey, Rc<PaintingSurface>)>,
}

/// A layer that the GPU draws.
struct NativeLayer {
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
    /// Whether a mask layer that drew nothing closed over it, which leaves none of its pixels.
    masked_out: bool,
    /// Whether it is composited through the clip that it was pushed under, which is not one rect.
    through_clip: bool,
    /// Where its pixels are in a space of their own, see `LayerSpace`: the space, and the pixels of the space where the
    /// result of the filter is drawn.
    space: Option<(LayerSpace, IntRect)>,
    /// Whether it holds a plane drawn flat, see `flat_plane()`, whose pixels are in the space of the plane.
    flat: bool,
}

impl NativeLayer {
    fn allows_draw_to_move(&self) -> bool {
        !self.flat
            && self.role == LayerRole::Content
            && self.opacity >= 1.0
            && self.blend_mode == BlendMode::SourceOver
            && self.filter.is_none()
            && self.mask.is_none()
            && self.space.is_none()
            && !self.masked_out
    }
}

/// The filter of a layer, as a graph of the renderer, with the space where it filters the pixels of the layer where
/// that is not the space of the target.
struct LayerFilter {
    graph: OwnedGraph,
    space: Option<LayerSpace>,
}

/// A space of its own for the pixels of a layer whose filter moves or spreads pixels under a matrix that does more than
/// scale, turn and translate, as a blur under a skew. Skia was measured to draw the content of such a layer under the
/// scales of the matrix alone, the lengths that it gives to the x and y units, to filter it there, and to draw the
/// result into the parent under the rest of the matrix, with bilinear filtering. The painter does the same.
#[derive(Clone, Copy, Debug)]
struct LayerSpace {
    scale_x: f32,
    scale_y: f32,
    /// Maps pixels of the space to pixels of the parent, as x' = a x + c y + e and y' = b x + d y + f, in the order
    /// [a, b, c, d, e, f].
    to_parent: [f32; 6],
    /// The inverse of `to_parent`.
    to_space: [f32; 6],
}

impl LayerSpace {
    /// The space for a layer under the matrix, which has no perspective. None where it cannot be inverted.
    fn of(matrix: &FloatMatrix4x4) -> Option<Self> {
        let m = &matrix.elements;
        let (a, b, c, d, e, f) = (m[0][0], m[1][0], m[0][1], m[1][1], m[0][3], m[1][3]);
        let (scale_x, scale_y) = (ak::math::hypot(a, b), ak::math::hypot(c, d));
        if !(scale_x > 0.0 && scale_y > 0.0 && scale_x.is_finite() && scale_y.is_finite()) {
            return None;
        }
        let [a, b, c, d] = [a / scale_x, b / scale_x, c / scale_y, d / scale_y];
        let determinant = a * d - b * c;
        if !(determinant.is_finite() && determinant.abs() > 1e-6 && e.is_finite() && f.is_finite()) {
            return None;
        }
        let to_space = [
            d / determinant,
            -b / determinant,
            -c / determinant,
            a / determinant,
            (c * f - d * e) / determinant,
            (b * e - a * f) / determinant,
        ];
        Some(Self {
            scale_x,
            scale_y,
            to_parent: [a, b, c, d, e, f],
            to_space,
        })
    }

    /// How the parameters of a filter map into pixels of the space.
    fn filter_space(&self) -> FilterSpace {
        FilterSpace {
            scale_x: self.scale_x,
            scale_y: self.scale_y,
            ..FilterSpace::PIXELS
        }
    }

    /// The matrix of the layer in pixels of the space.
    fn matrix(&self) -> FloatMatrix4x4 {
        FloatMatrix4x4 {
            elements: [
                [self.scale_x, 0.0, 0.0, 0.0],
                [0.0, self.scale_y, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        }
    }

    fn as_matrix([a, b, c, d, e, f]: [f32; 6]) -> FloatMatrix4x4 {
        FloatMatrix4x4 {
            elements: [
                [a, c, 0.0, e],
                [b, d, 0.0, f],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        }
    }

    /// The pixels of the space that hold pixels of the parent within the edges.
    fn edges_in_space(&self, edges: Edges) -> Edges {
        if edges.is_empty() {
            return Edges::EMPTY;
        }
        let [a, b, c, d, e, f] = self.to_space;
        let corners = [
            (edges.left, edges.top),
            (edges.right, edges.top),
            (edges.left, edges.bottom),
            (edges.right, edges.bottom),
        ]
        .map(|(x, y)| {
            let (x, y) = (x as f32, y as f32);
            (a * x + c * y + e, b * x + d * y + f)
        });
        let left = corners.iter().map(|corner| corner.0).fold(f32::INFINITY, f32::min);
        let top = corners.iter().map(|corner| corner.1).fold(f32::INFINITY, f32::min);
        let right = corners.iter().map(|corner| corner.0).fold(f32::NEG_INFINITY, f32::max);
        let bottom = corners.iter().map(|corner| corner.1).fold(f32::NEG_INFINITY, f32::max);
        let limit = (i32::MAX / 4) as f32;
        canvas_state::round_out([left, top, right, bottom].map(|edge| edge.clamp(-limit, limit)))
    }
}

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

/// The pixels that the items of an offscreen draw into: the bounds of the offscreen, the map from pixels of the target
/// into those of the offscreen where they are in a space of their own, see `LayerSpace`, and a clip of the pixels of a
/// mask inside all of them. `serial` tells apart the offscreens that the paint draws, for the clips that it keeps.
#[derive(Clone, Copy)]
struct Level {
    bounds: Edges,
    to_space: Option<FloatMatrix4x4>,
    mask_rect: Option<(ReplayClip, FloatMatrix4x4)>,
    serial: u64,
}

#[derive(Clone, Copy)]
struct ItemRun<'p> {
    items: &'p [Item<'p>],
    base: u32,
    level: Level,
}

#[derive(Clone, Copy)]
struct FlatRun<'p> {
    run: ItemRun<'p>,
    above: u32,
    row: usize,
}

type PaintWork<'a, 'p> = Vec<PaintTask<'a, 'p>>;
type ResumePaint<'a, 'p> = Box<dyn FnOnce(&mut GpuPainter<'a>, &mut PaintWork<'a, 'p>) + 'p>;

enum PaintTask<'a, 'p> {
    Resume(ResumePaint<'a, 'p>),
    EnterTile(Box<PaintTile<'a>>),
    CloseTile,
}

struct PaintTile<'a> {
    painter: GpuPainter<'a>,
    native: NativeTile,
    key: Option<TileRasterKey>,
}

/// The raster of a tile on the GPU, see tile_rasters.rs.
#[derive(Clone)]
struct NativeTile {
    surface: Rc<PaintingSurface>,
    texture: Texture,
    /// For a raster larger than a texture, the part of it that the next command shows, see `TileRaster::shown`, in
    /// pixels of the raster, which the texture holds. None where the texture holds the whole raster.
    part: Option<IntRect>,
    /// The size of the whole raster, in pixels.
    raster: IntSize,
}

/// The most bytes that the part of a raster of a tile larger than a texture takes.
const MOST_TILE_PART_BYTES: u64 = 64 << 20;

/// The most flat planes that are open one inside the other, see `GpuPainter::flat_plane()`.
const MOST_FLAT_PLANES_OPEN: u32 = 4;

/// The longest side of a part of a clip that `GpuPainter::leaf_in_parts()` splits further.
const SMALLEST_LEAF_PART_SIDE: i32 = 256;

/// The stack to leave for one more level and its leaf draws, path rasterization, and calls into the host and wgpu.
/// At least twice the largest drop from a level's entry measured with stack probes in LibWeb Ref and Screenshot tests
/// with Rust optimizations on and off.
const STACK_HEADROOM_FOR_LEVEL: usize = 256 * 1024;

/// The most levels of items that can be open where the bounds of the stack are unknown.
const MOST_NESTED_LEVELS_WITHOUT_STACK_BOUNDS: u32 = 128;

/// Why a paint went to Skia whole, without a painter of the GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WholeSkiaPaint {
    /// The matrix of the target does more than scale and translate, or its clip is not one rect.
    TargetState,
    NoTexture,
    /// The GPU gave up the last paint of the same content, see `GpuComposition::paint()`.
    Remembered,
}

impl WholeSkiaPaint {
    pub const ALL: [Self; 3] = [Self::TargetState, Self::NoTexture, Self::Remembered];

    fn name(self) -> &'static str {
        match self {
            Self::TargetState => "target_state",
            Self::NoTexture => "no_texture",
            Self::Remembered => "remembered",
        }
    }
}

/// Why the painter gave a paint up: the first item that the GPU could not draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GiveUp {
    Leaf(LeafFallback),
    Layer(LayerFallback),
    NotNative,
}

impl GiveUp {
    const OTHER_NAMES: [&str; 1] = ["not_native"];
}

/// Why the GPU could not draw a call that it can draw in other states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafFallback {
    /// The renderer does not take the clip, for a reason of `ClipFallback`.
    ClipNotRect,
    /// The matrix does more than scale and translate.
    Matrix,
    /// The draw does not take the matrix with perspective, as the rasterizer of paths, the blur of a shadow of a path or a
    /// gradient on coverage do not, or a corner of the shape is behind the viewer. The painter draws the plane of such a
    /// draw flat, see `flat_plane()`.
    Perspective,
    /// The shape is filled or stroked with a pattern.
    ShapePaintStyle,
    /// A repeating gradient has no size, where it takes the average of its colors.
    GradientDegenerate,
    /// The blur of the shadow needs a region larger than the renderer makes, or its regions take more than one render
    /// holds, also in the smallest part of the clip, see `GpuPainter::leaf_in_parts()`.
    ShadowTooLarge,
    /// The sigma of the blur is larger than the renderer blurs with.
    ShadowLargeBlur,
    /// The rasterizer of paths refused the path.
    PathRefused,
    /// The coverage of the shape takes more than one render holds, also in the smallest part of the clip, see
    /// `GpuPainter::leaf_in_parts()`.
    CoverageTooLarge,
    /// The draw is not at whole pixels, or not at the size of its source, where Skia rounds or filters otherwise.
    Geometry,
    /// The draw holds a shape that the GPU does not draw, as the outline of a scrollbar thumb.
    Shape,
    /// The surface drawn cannot have a texture.
    SourceTexture,
    /// The surface drawn is the target of a painter that is open.
    SourceIsTarget,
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
    /// Skia filters the image for force dark, and the image blends with an operator that changes the pixels below its
    /// transparent pixels.
    ImageForceDark,
    /// The image blends with a backdrop color first, which is not opaque.
    ImageBackdrop,
    /// The copies of a tiled image are not at whole pixels, where copies drawn apart would leave seams.
    ImageFractionalTiles,
    /// A tiled image has more copies than the GPU draws.
    ImageTileCount,
    /// The frame of the video is in a surface of a hardware decoder, not in memory.
    VideoSurface,
    /// The planes of the frame of the video do not hold it, or the renderer does not take their layout.
    VideoFormat,
    /// The renderer cannot convert from the color space of the frame of the video as Skia does.
    VideoColorSpace,
    /// No raster of a tile was made for the command.
    TileRasterInSkia,
}

impl LeafFallback {
    const ALL: [Self; 33] = [
        Self::ClipNotRect,
        Self::Matrix,
        Self::Perspective,
        Self::ShapePaintStyle,
        Self::GradientDegenerate,
        Self::ShadowTooLarge,
        Self::ShadowLargeBlur,
        Self::PathRefused,
        Self::CoverageTooLarge,
        Self::Geometry,
        Self::Shape,
        Self::SourceTexture,
        Self::SourceIsTarget,
        Self::TextSubpixelSmoothing,
        Self::TextColorGlyphs,
        Self::TextPaths,
        Self::TextFont,
        Self::TextPlacement,
        Self::TextMask,
        Self::TextMaskBudget,
        Self::ImageMissing,
        Self::ImageFormat,
        Self::ImageColorSpace,
        Self::ImageTooLarge,
        Self::ImageTextureCreationFailed,
        Self::ImageForceDark,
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
            Self::ShapePaintStyle => "shape_paint_style",
            Self::GradientDegenerate => "gradient_degenerate",
            Self::ShadowTooLarge => "shadow_too_large",
            Self::ShadowLargeBlur => "shadow_large_blur",
            Self::PathRefused => "path_refused",
            Self::CoverageTooLarge => "coverage_too_large",
            Self::Geometry => "geometry",
            Self::Shape => "shape",
            Self::SourceTexture => "source_texture",
            Self::SourceIsTarget => "source_is_target",
            Self::TextSubpixelSmoothing => "text_subpixel_smoothing",
            Self::TextColorGlyphs => "text_color_glyphs",
            Self::TextPaths => "text_paths",
            Self::TextFont => "text_font",
            Self::TextPlacement => "text_placement",
            Self::TextMask => "text_mask",
            Self::TextMaskBudget => "text_mask_budget",
            Self::ImageMissing => "image_missing",
            Self::ImageFormat => "image_format",
            Self::ImageColorSpace => "image_color_space",
            Self::ImageTooLarge => "image_too_large",
            Self::ImageTextureCreationFailed => "image_texture_creation_failed",
            Self::ImageForceDark => "image_force_dark",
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
            SurfaceFallback::SourceRectOutsideSurface => Self::Geometry,
            SurfaceFallback::SameSurface => Self::SourceIsTarget,
            SurfaceFallback::PixelFormat | SurfaceFallback::TooLarge | SurfaceFallback::TextureCreationFailed => {
                Self::SourceTexture
            }
        }
    }
}

/// Why a layer, a backdrop filter, a mask or a group was not native.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerFallback {
    /// The bytes of a filter hold a graph that the renderer does not draw as Skia does, as one with an image that has
    /// no texture.
    FilterGraph,
    /// A blur of the filter is wider than any that was measured against Skia.
    FilterLargeBlur,
    /// The matrix does more than scale by positive factors and translate, where the parameters of a filter map, and the
    /// filter does more than change each pixel alone.
    FilterMatrix,
    /// No texture can hold what the layer holds, as for the layer of a wide filter.
    LayerTooLarge,
    /// A backdrop filter whose blur mirrors at an edge outside the target.
    BackdropEdge,
    ClipNotRect,
}

impl LayerFallback {
    const ALL: [Self; 6] = [
        Self::FilterGraph,
        Self::FilterLargeBlur,
        Self::FilterMatrix,
        Self::LayerTooLarge,
        Self::BackdropEdge,
        Self::ClipNotRect,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::FilterGraph => "filter_graph",
            Self::FilterLargeBlur => "filter_large_blur",
            Self::FilterMatrix => "filter_matrix",
            Self::LayerTooLarge => "layer_too_large",
            Self::BackdropEdge => "backdrop_edge",
            Self::ClipNotRect => "clip_not_rect",
        }
    }
}

/// Why the first layer that the items of a paint open on the target is not drawn in place, see
/// `GpuPainter::layer_in_place()`.
#[derive(Clone, Copy)]
enum LayerNotInPlace {
    /// It has an opacity, a blend mode, a filter or a backdrop filter.
    Effects,
    /// It is a layer of a part of a split 3D plane.
    Polygon,
    /// It goes into the target through a clip that is not a rect of whole pixels.
    ClipShape,
    /// The target does not start transparent.
    Target,
    /// Its bounds are not known, are empty, reach past the target, or hold pixels where its content is not.
    Bounds,
}

const LAYER_NOT_IN_PLACE_NAMES: [&str; 5] = ["effects", "polygon", "clip_shape", "target", "bounds"];

counters! {
#[derive(Clone, Copy)]
pub struct PainterCounters {
    pub paints: u64,
    pub whole_skia_paints: [u64; WholeSkiaPaint::ALL.len()] => |counters, json| {
        let names = WholeSkiaPaint::ALL.map(WholeSkiaPaint::name);
        write_counts(json, "whole_skia_paints", names, &counters.whole_skia_paints);
    },
    /// Paints that the GPU gave up, after which Skia painted the whole target. By the first item that the GPU could not
    /// draw: by `LeafFallback::ALL`, by `LayerFallback::ALL`, by `GiveUp::OTHER_NAMES`, and by its row, see `row_of()`.
    pub paints_given_up: u64,
    pub leaf_fallbacks: [u64; LeafFallback::ALL.len()] => |counters, json| {
        let names = LeafFallback::ALL.map(LeafFallback::name);
        write_counts(json, "native_capable_fell_back", names, &counters.leaf_fallbacks);
    },
    pub layer_fallbacks: [u64; LayerFallback::ALL.len()] => |counters, json| {
        write_counts(json, "layers_not_native", LayerFallback::ALL.map(LayerFallback::name), &counters.layer_fallbacks);
    },
    pub other_give_ups: [u64; GiveUp::OTHER_NAMES.len()] => |counters, json| {
        write_counts(json, "other_give_ups", GiveUp::OTHER_NAMES, &counters.other_give_ups);
    },
    pub given_up_by_row: [u64; ROW_COUNT] => |counters, json| {
        write_rows(json, "given_up_by_row", &counters.given_up_by_row);
    },
    /// The time of the painters of the paints that the GPU gave up, without the Skia paints after them.
    pub given_up: Duration,
    /// Clip entries that the painter applied, draws, and offscreens. Draws and offscreens by their row, see `row_of()`.
    pub calls_by_class: [u64; 3] => |counters, json| {
        write_counts(json, "calls_by_class", ["state", "native_leaf", "native_layer"], &counters.calls_by_class);
    },
    pub calls_by_row: [u64; ROW_COUNT] => |counters, json| {
        write_rows(json, "calls_by_row", &counters.calls_by_row);
    },
    pub native_layers: u64,
    pub layer_textures_taken: u64,
    pub lists_queued_for_textures: u64,
    /// Backdrop filters that the GPU drew in place.
    pub native_backdrops: u64,
    pub native_filters: u64,
    pub native_masks: u64,
    /// Layers that empty the clip, inside which nothing draws.
    pub empty_layers: u64,
    /// Native layers that held no pixels, or masks of such layers, which got no render and no composite.
    pub layers_without_pixels: u64,
    /// Layers of parts of split 3D planes whose textures the painter kept, and those that it drew from a kept texture.
    pub kept_layers_drawn: u64,
    pub kept_layers_reused: u64,
    /// Layers without effects whose draw went into their parents, see `DrawList::move_into()`.
    pub layers_drawn_in_parent: u64,
    /// First layers of paints whose items the painter drew into the target, and those that it did not, by
    /// `LAYER_NOT_IN_PLACE_NAMES`, see `GpuPainter::layer_in_place()`.
    pub layers_in_place: u64,
    pub layers_not_in_place: [u64; LAYER_NOT_IN_PLACE_NAMES.len()] => |counters, json| {
        write_counts(json, "layers_not_in_place", LAYER_NOT_IN_PLACE_NAMES, &counters.layers_not_in_place);
    },
    /// Native draws and layers whose clip the renderer did not take, by `ClipFallback::ALL`.
    pub clip_fallbacks: [u64; ClipFallback::ALL.len()] => |counters, json| {
        write_counts(json, "clips_not_taken", ClipFallback::ALL.map(ClipFallback::name), &counters.clip_fallbacks);
    },
    /// Native draws by their clip: only a scissor rect where the clip is a rect that Skia knows, only a scissor rect
    /// made of the clips, and a clip of the renderer. Then the native layers composited through a clip of the renderer.
    pub draws_by_clip: [u64; 3],
    pub layers_through_clips: u64,
    /// Box and text shadows that the renderer draws, one for each layer of a text shadow.
    pub shadow_draws: u64,
    /// Lists of a painter that went into the queue early, as a list held what one render can hold.
    pub early_renders: u64,
    /// Rasters of tiles that the GPU painted, and those that came from the cache instead.
    pub tile_rasters: u64,
    pub tile_raster_hits: u64,
    /// Planes under perspective drawn flat, see `GpuPainter::flat_plane()`, and the textures of such planes that have a
    /// lower scale than the near end of what they hold asks.
    pub flat_planes: u64,
    pub flat_planes_lowered: u64,
    /// Bands of planes drawn flat whose texture could not hold them at the scale of their near end, see
    /// `flat_planes::Plane::bands()`.
    pub flat_plane_bands: u64,
    pub paint_texture_limit: u64,
    pub paint_texture_waits: u64,
    pub layers_over_memory_limit: u64,
    pub layers_omitted_under_pressure: u64,
}
}

impl PainterCounters {
    pub fn count_give_up(&mut self, give_up: GiveUp, row: usize, time: Duration) {
        self.paints_given_up += 1;
        match give_up {
            GiveUp::Leaf(reason) => self.leaf_fallbacks[reason as usize] += 1,
            GiveUp::Layer(reason) => self.layer_fallbacks[reason as usize] += 1,
            GiveUp::NotNative => self.other_give_ups[0] += 1,
        }
        self.given_up_by_row[row] += 1;
        self.given_up += time;
    }
}

/// Writes the counts of the rows of `row_of()` that are not 0, by the names of the rows.
fn write_rows(json: &mut String, key: &str, counts: &[u64]) {
    let rows = counts.iter().enumerate().filter(|(_, count)| **count != 0);
    let (names, counts): (Vec<String>, Vec<u64>) = rows.map(|(row, count)| (row_name(row), *count)).unzip();
    write_counts(json, key, names, &counts);
}

pub struct GpuPainter<'a> {
    composition: &'a Rc<GpuComposition>,
    target: Rc<PaintingSurface>,
    /// The list of the target, and that of each native layer that is open, innermost last.
    lists: Vec<DrawList>,
    /// The lists that render when the paint ends, in their order.
    renders: Vec<DrawList>,
    staged_target: Option<Texture>,
    paints_tile: bool,
    /// The rasters of tiles that the queue paints, which go into the cache once they are rendered.
    rastered_tiles: Vec<(TileRasterKey, Rc<PaintingSurface>)>,
    /// The matrix and the clip of the canvas of the target, which the paint starts from.
    target_state: FfiCanvasState,
    size: IntSize,
    context_id: u64,
    resources: PaintingResources,
    allows_lcd_text: bool,
    /// The pixels of the target that the items of the target draw into.
    base: Level,
    /// The matrix and the clip of the item or the offscreen that is drawn now, and the map into the space of the
    /// offscreen that it is in, see `Level`.
    matrix: FloatMatrix4x4,
    clip: ChainClip,
    to_space: Option<FloatMatrix4x4>,
    /// Whether the item that is drawn now is in the target, outside every clip and offscreen.
    at_base: bool,
    /// The clips of the items of the paint, by their innermost entry and the serial of their level.
    chain_clips: HashMap<(u32, u64), ChainClip>,
    serials: u64,
    /// The count of offscreens whose items draw into the offscreen around them, as a layer with a backdrop filter and
    /// no other effect does.
    plain_levels: u32,
    /// The native layers that are open, innermost last.
    layers: Vec<NativeLayer>,
    /// The pixels where Skia knows the target to be opaque below text, see the docs at the top. Empty where none are.
    opaque_text_background: IntRect,
    /// Whether every pixel of the target is transparent when the paint begins.
    target_is_transparent: bool,
    /// The pixels of the layer whose items draw into the target now, see `layer_in_place()`.
    layer_in_place: Option<IntRect>,
    /// The masks of the glyph run that is drawn now.
    glyph_masks: Vec<PlacedMask>,
    /// The draws of the image command that is drawn now.
    image_draws: Vec<ImageDraw>,
    /// The draws of the shape command that is drawn now.
    shapes: Shapes,
    /// The box or text shadows of the shadow command that is drawn now.
    shadow_draws: Vec<ShadowDraw>,
    /// The raster of a tile that the GPU painted, which the command that is drawn now draws.
    next_tile: Option<NativeTile>,
    /// Whether the command that is drawn now draws the raster of a tile that Skia makes none of, as one larger than any
    /// bitmap.
    next_tile_skipped: bool,
    /// Set once the paint is given up, with the row of the first item that the GPU could not draw.
    given_up: Option<(GiveUp, usize)>,
    /// Set where the item that is drawn now asks to be drawn in a flat plane, see `flat_plane()`, with why the GPU
    /// could not draw it, and its row.
    flat_request: Option<(GiveUp, usize)>,
    /// The flat planes that are open, one inside the other.
    flat_planes_open: u32,
    lowest_stack_address: Option<usize>,
    /// Where the stack bounds are unknown, the open levels of this painter and the painters that opened it.
    levels_open: u32,
    /// The layers that earlier parts of split 3D planes kept.
    kept_layers: Vec<KeptLayer>,
    pub counters: PainterCounters,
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
        let target_is_transparent = composition.is_cleared_to_transparent(&target_texture);
        composition.painted_targets.borrow_mut().push(target.clone());
        Self {
            composition,
            target: target.clone(),
            lists: vec![DrawList::new(target_texture)],
            renders: Vec::new(),
            staged_target: None,
            paints_tile: false,
            rastered_tiles: Vec::new(),
            target_state,
            size: target.size(),
            context_id,
            resources,
            allows_lcd_text,
            base: Level {
                bounds: Edges {
                    left: 0,
                    top: 0,
                    right: target.size().width,
                    bottom: target.size().height,
                }
                .intersected(Edges::of(target_state.device_clip)),
                to_space: None,
                mask_rect: None,
                serial: 0,
            },
            matrix: FloatMatrix4x4::identity(),
            clip: ChainClip {
                bounds: Edges::EMPTY,
                whole: true,
                placement: Ok(Placement::rect(IntRect::default())),
            },
            to_space: None,
            at_base: false,
            chain_clips: HashMap::new(),
            serials: 0,
            plain_levels: 0,
            layers: Vec::new(),
            opaque_text_background: IntRect::default(),
            target_is_transparent,
            layer_in_place: None,
            glyph_masks: Vec::new(),
            image_draws: Vec::new(),
            shapes: Shapes::default(),
            shadow_draws: Vec::new(),
            next_tile: None,
            next_tile_skipped: false,
            given_up: None,
            flat_request: None,
            flat_planes_open: 0,
            lowest_stack_address: ak::stack::lowest_address_of_this_thread(),
            levels_open: 0,
            kept_layers: Vec::new(),
            counters: PainterCounters {
                paints: 1,
                ..Default::default()
            },
        }
    }

    pub fn canvas_at_start(&self) -> CanvasAtStart {
        CanvasAtStart {
            matrix: canvas_state::matrix_of_target(&self.target_state),
            clip_bounds: self.base.bounds.to_int_rect(),
        }
    }

    /// Closes what the replay left open and runs the GPU draws, or ends a paint that was given up. Answers the counters
    /// of the paint, and why it was given up, with the row of the first call that the GPU could not draw.
    pub fn finish(self) -> (PainterCounters, Option<(GiveUp, usize)>) {
        let composition = self.composition;
        let target = self.target.clone();
        let Closed {
            counters,
            given_up,
            renders,
            rastered_tiles,
            staged_target,
        } = self.close();
        for mut list in renders {
            composition.render_list(&mut list);
        }
        if given_up.is_none()
            && let Some(staged) = staged_target
        {
            let target = GpuComposition::texture_of(&target).expect("the paint has a target");
            composition.copy_paint_texels(&staged, &target);
        }
        let mut tile_rasters = composition.tile_rasters().borrow_mut();
        for (key, surface) in rastered_tiles {
            tile_rasters.add(key, surface);
        }
        (counters, given_up)
    }

    /// Closes what the replay left open, and answers the queue without running it. The queue is empty where the paint
    /// was given up.
    fn close(mut self) -> Closed {
        if self.given_up.is_none() {
            self.queue_open_lists();
        }
        for kept in std::mem::take(&mut self.kept_layers) {
            self.composition.spare_texture(kept.texture);
        }
        let mut targets = self.composition.painted_targets.borrow_mut();
        let target = targets.pop().expect("the painter has a target");
        assert!(
            Rc::ptr_eq(&target, &self.target),
            "painters close in the order they opened"
        );
        drop(targets);
        Closed {
            counters: self.counters,
            given_up: self.given_up,
            renders: std::mem::take(&mut self.renders),
            staged_target: self.staged_target,
            rastered_tiles: std::mem::take(&mut self.rastered_tiles),
        }
    }

    /// Puts the lists that are open into the queue, outermost first, and leaves empty lists in their place.
    fn queue_open_lists(&mut self) -> bool {
        for index in 0..self.lists.len() {
            let list = self.lists[index].take_for_render();
            let Some(texture) = self.queue_layer(list) else {
                return false;
            };
            self.lists[index].target = ListTarget::Texture(texture);
        }
        true
    }

    /// Holds the textures that the current list reads. Queues a part when too many textures wait.
    fn release_after_current(&mut self, textures: impl IntoIterator<Item = Texture>, reads: bool) -> bool {
        if !reads {
            for texture in textures {
                self.composition.spare_texture(texture);
            }
            return true;
        }
        let list = current(&mut self.lists);
        list.textures_to_release.extend(textures);
        let (count, bytes) = WAITING_TEXTURE_LIMITS;
        if list.textures_to_release.len() < count
            && list.textures_to_release.iter().map(Texture::memory_bytes).sum::<u64>() < bytes
        {
            return true;
        }
        // A single draw can still move into the parent. Rendering it here can round its pixels again.
        if !list.rendered
            && self.layers.last().is_some_and(NativeLayer::allows_draw_to_move)
            && list
                .draws
                .iter()
                .filter(|draw| !matches!(draw, ListedDraw::Clear | ListedDraw::Scissor(_) | ListedDraw::Clip(_)))
                .nth(1)
                .is_none()
        {
            return true;
        }
        let part = list.take_for_render();
        // Keep the budget and recent clips so the limit on draws stays the same.
        list.used = part.used;
        let recent = part.clips.len().saturating_sub(DrawList::RECENT_CLIPS);
        list.clips.extend_from_slice(&part.clips[recent..]);
        let Some(texture) = self.queue_layer(part) else {
            return false;
        };
        current(&mut self.lists).target = ListTarget::Texture(texture);
        self.counters.lists_queued_for_textures += 1;
        true
    }

    /// Takes the target before the textures that the list reads go back to the spares.
    fn queue_layer(&mut self, mut list: DrawList) -> Option<Texture> {
        match self.take_target(list.target.clone()) {
            Ok(texture) => {
                list.target = ListTarget::Texture(texture.clone());
                self.queue(list);
                Some(texture)
            }
            Err(row) => {
                self.give_up(GiveUp::Layer(LayerFallback::LayerTooLarge), row);
                for texture in list.did_render() {
                    self.composition.spare_texture(texture);
                }
                None
            }
        }
    }

    fn take_target(&mut self, target: ListTarget) -> Result<Texture, usize> {
        match target {
            ListTarget::Texture(texture) => Ok(texture),
            ListTarget::Layer { part, row } => {
                let texture = self.take_layer_part_texture(part).ok_or(row)?;
                self.counters.layer_textures_taken += 1;
                Ok(texture)
            }
        }
    }

    fn take_layer_part(&mut self, bounds: IntRect) -> Option<(Texture, TargetPart)> {
        let part = self.composition.layer_part(bounds, self.size)?;
        Some((self.take_layer_part_texture(part)?, part.part))
    }

    fn take_layer_part_texture(&mut self, part: LayerPart) -> Option<Texture> {
        if let Some(texture) = self.composition.take_layer_part_texture(part) {
            return Some(texture);
        }
        if self.composition.paint_layer_fits(part) {
            return None;
        }
        if self.retire_lists() {
            if let Some(texture) = self.composition.take_layer_part_texture(part) {
                return Some(texture);
            }
            if self.composition.paint_layer_fits(part) {
                return None;
            }
        }
        self.counters.layers_omitted_under_pressure += 1;
        Some(self.composition.omitted_layer())
    }

    /// Runs work whose inputs are ready. If its prefix writes the root, run it into a copy until the paint succeeds.
    fn retire_lists(&mut self) -> bool {
        if self.staged_target.is_none()
            && !self.paints_tile
            && let Some(target) = GpuComposition::texture_of(&self.target)
            && self
                .renders
                .iter()
                .any(|list| !list.is_empty() && list.target_texture().is_some_and(|texture| texture.ptr_eq(&target)))
        {
            let Some(copy) = self.composition.copy_paint_target(&target) else {
                return false;
            };
            for list in self.renders.iter_mut().chain(&mut self.lists) {
                list.replace_target(&target, &copy);
            }
            self.staged_target = Some(copy);
        }
        for mut list in self.renders.drain(..) {
            self.composition.render_list(&mut list);
        }
        self.counters.paint_texture_waits += 1;
        self.composition.retire_paint_memory()
    }

    /// Queues a list that has its target texture. The textures that it reads go back to the spares at once: a list
    /// that takes one of them later goes into the queue later, and so renders after this one.
    fn queue(&mut self, mut list: DrawList) {
        if let Some(copy) = &self.staged_target
            && let Some(target) = GpuComposition::texture_of(&self.target)
        {
            list.replace_target(&target, copy);
        }
        for texture in std::mem::take(&mut list.textures_to_release) {
            self.composition.spare_texture(texture);
        }
        self.renders.push(list);
    }

    /// Gives the paint up at a call that the GPU cannot draw, see the docs at the top. Drops the queue, the draws, the
    /// layers and the raster of a tile of the paint. The original target keeps its pixels.
    fn give_up(&mut self, give_up: GiveUp, row: usize) {
        if self.given_up.is_some() {
            return;
        }
        self.given_up = Some((give_up, row));
        let mut textures = Vec::new();
        self.next_tile = None;
        self.rastered_tiles.clear();
        for layer in self.layers.drain(..) {
            textures.extend(layer.mask.map(|mask| mask.texture));
        }
        textures.extend(self.lists.iter().skip(1).filter_map(DrawList::target_texture).cloned());
        for list in self.lists.iter_mut().chain(&mut self.renders) {
            textures.extend(list.did_render());
        }
        self.lists.clear();
        self.renders.clear();
        textures.extend(self.kept_layers.drain(..).map(|kept| kept.texture));
        for texture in textures {
            self.composition.spare_texture(texture);
        }
    }

    /// The matrix and the clip of the item or the offscreen that is drawn now, as the host reads them from a Skia canvas,
    /// with the bounds of the clip.
    fn canvas_state(&self) -> FfiCanvasState {
        let matrix = self.matrix;
        let m = &matrix.elements;
        FfiCanvasState {
            is_scale_translate: canvas_state::is_scale_translate(&matrix),
            scale_x: m[0][0],
            scale_y: m[1][1],
            translate_x: m[0][3],
            translate_y: m[1][3],
            clip_is_rect: self.clip.whole,
            device_clip: self.clip.bounds.to_int_rect(),
            draws_lcd_text: self.target_state.draws_lcd_text,
        }
    }

    /// Draws the items of the paint, or gives the paint up.
    pub fn paint(&mut self, data: &PaintData<'_>) {
        let mut work = Vec::new();
        let base = self.base;
        self.items(data, &data.items, 0, &base, &mut work);
        if !work.is_empty() {
            self.resume_paint(work);
        }
    }

    /// The innermost suspended call adds its work first. Reverse each new group so its first task runs next.
    #[cold]
    fn resume_paint(&mut self, mut work: PaintWork<'a, '_>) {
        let mut tiles = Vec::new();
        work.reverse();
        while let Some(task) = work.pop() {
            let start = work.len();
            match task {
                PaintTask::EnterTile(mut tile) => {
                    tile.painter.levels_open = 0;
                    tiles.push(tile);
                }
                PaintTask::Resume(resume) => {
                    let painter = tiles.last_mut().map_or_else(|| &mut *self, |tile| &mut tile.painter);
                    if painter.given_up.is_none() {
                        resume(painter, &mut work);
                    }
                }
                PaintTask::CloseTile => {
                    let tile = tiles.pop().expect("the tile painter is open");
                    let parent = tiles.last_mut().map_or_else(|| &mut *self, |tile| &mut tile.painter);
                    let PaintTile { painter, native, key } = *tile;
                    parent.finish_tile(painter, native, key);
                }
            }
            work[start..].reverse();
        }
    }

    fn next_serial(&mut self) -> u64 {
        self.serials += 1;
        self.serials
    }

    /// Draws items whose clips go up to `base`. Where the stack is low, the walk continues after unwinding.
    fn items<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        items: &'p [Item<'p>],
        base: u32,
        level: &Level,
        work: &mut PaintWork<'a, 'p>,
    ) {
        let level = *level;
        let too_deep = match self.lowest_stack_address {
            Some(lowest_address) => {
                let marker = 0u8;
                (&raw const marker as usize).saturating_sub(lowest_address) < STACK_HEADROOM_FOR_LEVEL
            }
            None => self.levels_open >= MOST_NESTED_LEVELS_WITHOUT_STACK_BOUNDS,
        };
        let run = ItemRun { items, base, level };
        if too_deep {
            work.push(PaintTask::Resume(Box::new(move |painter, work| {
                painter.items_from(data, run, 0, work);
            })));
            return;
        }
        if self.lowest_stack_address.is_none() {
            self.levels_open += 1;
        }
        self.items_from(data, run, 0, work);
        if self.lowest_stack_address.is_none() {
            self.levels_open -= 1;
        }
    }

    fn items_from<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        run: ItemRun<'p>,
        mut index: usize,
        work: &mut PaintWork<'a, 'p>,
    ) {
        let start = work.len();
        while index < run.items.len() && self.given_up.is_none() {
            let item = &run.items[index];
            let clips_not_taken = self.counters.clip_fallbacks;
            match item.draw {
                ItemDraw::Offscreen(offscreen) => self.offscreen(data, item, offscreen, run.base, &run.level, work),
                _ => self.leaf(data, item, run.base, &run.level, work),
            }
            if work.len() != start {
                work.push(PaintTask::Resume(Box::new(move |painter, work| {
                    if let Some(next) = painter.after_item(data, run, index, clips_not_taken, work) {
                        painter.items_from(data, run, next, work);
                    }
                })));
                return;
            }
            let Some(next) = self.after_item(data, run, index, clips_not_taken, work) else {
                return;
            };
            index = next;
        }
    }

    fn after_item<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        run: ItemRun<'p>,
        index: usize,
        clips_not_taken: [u64; ClipFallback::ALL.len()],
        work: &mut PaintWork<'a, 'p>,
    ) -> Option<usize> {
        let Some(reason) = self.flat_request.take() else {
            return Some(index + 1);
        };
        // The plane takes the clips of the item that asked for it.
        self.counters.clip_fallbacks = clips_not_taken;
        let start = work.len();
        let next = self.flat_plane(data, run.items, index, (run.base, &run.level), reason, work);
        if work.len() != start {
            work.push(PaintTask::Resume(Box::new(move |painter, work| {
                painter.items_from(data, run, next, work);
            })));
            return None;
        }
        Some(next)
    }

    /// Whether the draws go into pixels in a space of their own: those of a layer in a space of its own, see
    /// `LayerSpace`, or of a plane drawn flat.
    fn in_space_of_layer(&self) -> bool {
        self.layers.iter().any(|native| native.space.is_some() || native.flat)
    }

    /// Whether a draw or an offscreen that the GPU cannot draw under the matrix that is set now asks for a flat plane
    /// instead of giving the paint up: the matrix has perspective, and fewer than `MOST_FLAT_PLANES_OPEN` flat planes are
    /// open, as for planes flattened into planes.
    fn draws_flat(&self) -> bool {
        MatrixClass::of(&self.matrix) == MatrixClass::Perspective && self.flat_planes_open < MOST_FLAT_PLANES_OPEN
    }

    /// The clips of the chain from the entry up to `base`, outermost first, under the matrices of the level.
    fn chain_elements<'d>(
        &self,
        data: &'d PaintData<'_>,
        entry: u32,
        base: u32,
        level: &Level,
    ) -> Vec<ClipElement<'d>> {
        let mut chain = Vec::new();
        let mut at = entry;
        while at != base && at != 0 {
            chain.push(at);
            at = data.clips[at as usize].parent;
        }
        let mut elements = Vec::with_capacity(chain.len() + 1);
        if let Some((clip, matrix)) = level.mask_rect {
            elements.push(ClipElement::Rect { clip, matrix });
        }
        for entry in chain.iter().rev() {
            let clip = &data.clips[*entry as usize];
            let matrix = canvas_state::mapped(level.to_space.as_ref(), &data.transforms[clip.transform as usize]);
            elements.push(match clip.shape {
                ClipShape::Nothing => continue,
                ClipShape::Rect(rect) => ClipElement::Rect { clip: rect, matrix },
                ClipShape::Path {
                    path,
                    winding_rule,
                    shape,
                } => ClipElement::Path {
                    path: ClipPath::Tree(path),
                    winding_rule,
                    mode: ClipMode::Intersect,
                    matrix,
                    shape,
                },
                ClipShape::PathBytes {
                    bytes,
                    winding_rule,
                    mode,
                    shape,
                } => ClipElement::Path {
                    path: ClipPath::Serialized(libgfx_rust::path::Path::from_serialized_bytes(bytes)),
                    winding_rule,
                    mode,
                    matrix,
                    shape,
                },
                ClipShape::Polygon { first, count } => {
                    let vertices = &data.vertices[first as usize..(first + count) as usize];
                    ClipElement::Polygon(match &level.to_space {
                        Some(to_space) => {
                            let m = &to_space.elements;
                            vertices
                                .iter()
                                .map(|vertex| {
                                    let w = m[3][0] * vertex.x + m[3][1] * vertex.y + m[3][3];
                                    libgfx_rust::FloatVector3 {
                                        x: (m[0][0] * vertex.x + m[0][1] * vertex.y + m[0][3]) / w,
                                        y: (m[1][0] * vertex.x + m[1][1] * vertex.y + m[1][3]) / w,
                                        z: vertex.z,
                                    }
                                })
                                .collect()
                        }
                        None => vertices.to_vec(),
                    })
                }
            });
        }
        elements
    }

    /// The clip of the chain from the entry up to `base`, in the pixels of the level.
    fn chain_clip(&mut self, data: &PaintData<'_>, entry: u32, base: u32, level: &Level) -> ChainClip {
        if let Some(clip) = self.chain_clips.get(&(entry, level.serial)) {
            return clip.clone();
        }
        let elements = self.chain_elements(data, entry, base, level);
        self.counters.calls_by_class[0] += elements.len() as u64;
        let max_texture_side = self.composition.max_texture_side();
        let clip = native_clips::chain_clip(
            level.bounds,
            &elements,
            &mut self.composition.coverages().borrow_mut(),
            max_texture_side,
        );
        self.chain_clips.insert((entry, level.serial), clip.clone());
        clip
    }

    /// Draws one item that is not an offscreen.
    fn leaf<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        item: &'p Item<'p>,
        base: u32,
        level: &Level,
        work: &mut PaintWork<'a, 'p>,
    ) {
        self.matrix = canvas_state::mapped(level.to_space.as_ref(), &data.transforms[item.transform as usize]);
        self.clip = self.chain_clip(data, item.clip, base, level);
        self.at_base =
            level.serial == self.base.serial && item.clip == base && self.layers.is_empty() && self.plain_levels == 0;
        let row = row_of(&item.draw);
        if let ItemDraw::Command {
            command_type,
            tile_raster,
            ..
        } = item.draw
        {
            if !draws_natively(command_type) {
                self.give_up(GiveUp::NotNative, row);
                return;
            }
            if let Some(tile_raster) = tile_raster {
                let start = work.len();
                self.raster_tile(data, tile_raster, work);
                if self.given_up.is_some() {
                    return;
                }
                if work.len() != start {
                    let level = *level;
                    work.push(PaintTask::Resume(Box::new(move |painter, _| {
                        painter.finish_leaf(data, item, base, &level, row);
                    })));
                    return;
                }
            }
        }
        self.finish_leaf(data, item, base, level, row);
    }

    fn finish_leaf(&mut self, data: &PaintData<'_>, item: &Item<'_>, base: u32, level: &Level, row: usize) {
        if let ItemDraw::FillRect(fill) = &item.draw {
            self.note_opaque_text_background(fill);
        }
        let drawn = if matches!(self.clip.placement, Err(ClipFallback::MaskTooLarge)) {
            Err(LeafFallback::ClipNotRect)
        } else {
            self.native_draw(&item.draw, None)
        };
        if self.given_up.is_some() {
            return;
        }
        match drawn {
            Ok(Some((placement, draw))) => {
                self.count_native(row, 1);
                self.push_native(&placement, draw);
            }
            Ok(None) => self.count_native(row, 1),
            Err(reason) if self.draws_flat() => self.flat_request = Some((GiveUp::Leaf(reason), row)),
            Err(reason) if self.draws_in_parts(reason) => self.leaf_in_parts(data, item, base, level, row),
            Err(reason) => self.give_up(GiveUp::Leaf(reason), row),
        }
        self.next_tile = None;
        self.next_tile_skipped = false;
    }

    /// Whether a smaller clip can bring the leaf within a render's limits.
    fn draws_in_parts(&self, reason: LeafFallback) -> bool {
        match reason {
            LeafFallback::ShadowTooLarge | LeafFallback::CoverageTooLarge | LeafFallback::ImageTileCount => true,
            LeafFallback::ClipNotRect => matches!(self.clip.placement, Err(ClipFallback::MaskTooLarge)),
            _ => false,
        }
    }

    /// Draws a leaf in parts of its clip. A part that does not fit is split in two along its longer side. The parts do
    /// not overlap, so each pixel gets the draw once.
    fn leaf_in_parts(&mut self, data: &PaintData<'_>, item: &Item<'_>, base: u32, level: &Level, row: usize) {
        let elements = self.chain_elements(data, item.clip, base, level);
        let shadow_clip = self.clip.placement.as_ref().ok().map(|placement| placement.scissor);
        let max_texture_side = self.composition.max_texture_side();
        let mut parts = vec![self.clip.bounds];
        while let Some(part) = parts.pop() {
            self.clip = native_clips::chain_clip(
                level.bounds.intersected(part),
                &elements,
                &mut self.composition.coverages().borrow_mut(),
                max_texture_side,
            );
            if self.clip.bounds.is_empty() {
                continue;
            }
            let drawn = if matches!(self.clip.placement, Err(ClipFallback::MaskTooLarge)) {
                Err(LeafFallback::ClipNotRect)
            } else {
                self.native_draw(&item.draw, shadow_clip)
            };
            if self.given_up.is_some() {
                return;
            }
            match drawn {
                Ok(Some((placement, draw))) => {
                    if !self.push_native(&placement, draw) {
                        return;
                    }
                }
                Ok(None) => {}
                Err(reason)
                    if self.draws_in_parts(reason)
                        && (part.right - part.left).max(part.bottom - part.top)
                            > if matches!(reason, LeafFallback::ShadowTooLarge | LeafFallback::ImageTileCount) {
                                1
                            } else {
                                SMALLEST_LEAF_PART_SIDE
                            } =>
                {
                    let (width, height) = (part.right - part.left, part.bottom - part.top);
                    let (first, second) = if width >= height {
                        let middle = part.left + width / 2;
                        (Edges { right: middle, ..part }, Edges { left: middle, ..part })
                    } else {
                        let middle = part.top + height / 2;
                        (Edges { bottom: middle, ..part }, Edges { top: middle, ..part })
                    };
                    parts.extend([second, first]);
                }
                Err(reason) => {
                    if matches!(self.clip.placement, Err(ClipFallback::MaskTooLarge)) {
                        self.counters.clip_fallbacks[ClipFallback::MaskTooLarge as usize] += 1;
                    }
                    self.give_up(GiveUp::Leaf(reason), row);
                    return;
                }
            }
        }
        self.count_native(row, 1);
    }

    /// Draws an offscreen into the items around it: its items into a texture of its own, which then goes into the parent.
    fn offscreen<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        item: &Item<'p>,
        index: u32,
        base: u32,
        level: &Level,
        work: &mut PaintWork<'a, 'p>,
    ) {
        let offscreen = &data.offscreens[index as usize];
        self.matrix = canvas_state::mapped(level.to_space.as_ref(), &data.transforms[item.transform as usize]);
        self.clip = self.chain_clip(data, item.clip, base, level);
        self.to_space = level.to_space;
        let row = row_of_offscreen(&data.offscreens[index as usize].kind);
        match offscreen.kind {
            OffscreenKind::Layer(layer) => self.layer(data, item, index, &layer, (base, level), work),
            OffscreenKind::MaskedContent { mask, backdrop, pixels } => {
                let opened = match backdrop.filter(|backdrop| backdrop.backdrop_filter_bytes_size != 0) {
                    Some(backdrop) => self.open_backdrop_layer(
                        &ReplayLayer {
                            filter_bytes: std::ptr::null(),
                            filter_bytes_size: 0,
                            ..backdrop
                        },
                        row,
                    ),
                    None => self.open_layer(&plain_layer(), None, LayerRole::Content, row),
                };
                let mask_rect = Some(mask.rect.to_float());
                self.in_layer(
                    data,
                    offscreen,
                    opened,
                    (pixels.map(|pixels| (pixels, mask_rect)), None),
                    row,
                    work,
                );
            }
            OffscreenKind::Group { group, mask } => {
                let layer = ReplayLayer {
                    opacity: group.opacity,
                    blend_mode: group.compositing_and_blending_operator,
                    filter_bytes: group.filter_bytes,
                    filter_bytes_size: group.filter_bytes_size,
                    ..plain_layer()
                };
                let opened = self
                    .layer_filter(&layer)
                    .and_then(|filter| self.open_layer(&layer, filter, LayerRole::Content, row));
                self.in_layer(
                    data,
                    offscreen,
                    opened,
                    (mask.map(|mask| (mask, None)), None),
                    row,
                    work,
                );
            }
            OffscreenKind::ForceDarkVectorImage => {
                // The filter changes each pixel by itself alone, so it filters pixels of the target under any matrix.
                let filter = LayerFilter {
                    graph: OwnedGraph::force_dark(),
                    space: None,
                };
                let opened = self.open_layer(&plain_layer(), Some(filter), LayerRole::Content, row);
                self.in_layer(data, offscreen, opened, (None, None), row, work);
            }
            OffscreenKind::MaskPixels { .. } | OffscreenKind::TileRaster(_) => {
                unreachable!("the pixels of a mask and the raster of a tile are not drawn by an item")
            }
        }
    }

    /// Draws the items of an offscreen into a native layer that opened at the level, or none where the layer holds no
    /// pixels, and the items of the pixels of its mask into the layer of its mask. Then closes both. `kept` is the index
    /// of a layer of a part of a split 3D plane, whose texture the painter keeps for later parts where it can.
    fn in_layer<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        offscreen: &'p Offscreen<'p>,
        opened: Result<Option<Level>, LayerFallback>,
        (mask, kept): (Option<(u32, Option<FloatRect>)>, Option<u32>),
        row: usize,
        work: &mut PaintWork<'a, 'p>,
    ) {
        if self.given_up.is_some() {
            return;
        }
        let content = match opened {
            Ok(content) => content,
            // A layer that reads the backdrop reads pixels that a flat plane does not hold.
            Err(reason) if self.draws_flat() && !reads_backdrop(offscreen) => {
                self.flat_request = Some((GiveUp::Layer(reason), row));
                return;
            }
            Err(reason) => {
                self.give_up(GiveUp::Layer(reason), row);
                return;
            }
        };
        self.count_native(row, 2);
        let Some(content) = content else {
            return;
        };
        let state = (self.matrix, self.clip.clone());
        let start = work.len();
        self.items(data, &offscreen.items, offscreen.clip, &content, work);
        if work.len() != start {
            work.push(PaintTask::Resume(Box::new(move |painter, work| {
                painter.after_layer_content(data, content, mask, kept, state, work);
            })));
        } else {
            self.after_layer_content(data, content, mask, kept, state, work);
        }
    }

    fn after_layer_content<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        content: Level,
        mask: Option<(u32, Option<FloatRect>)>,
        kept: Option<u32>,
        state: (FloatMatrix4x4, ChainClip),
        work: &mut PaintWork<'a, 'p>,
    ) {
        if self.given_up.is_some() {
            return;
        }
        if let Some((pixels, rect)) = mask {
            let pixels = &data.offscreens[pixels as usize];
            let OffscreenKind::MaskPixels { kind, .. } = pixels.kind else {
                unreachable!("a mask holds the pixels of a mask");
            };
            let kind = match kind {
                libgfx_rust::MaskKind::Alpha => MaskKind::Alpha,
                libgfx_rust::MaskKind::Luminance => MaskKind::Luminance,
            };
            // The layer of the mask opens within the bounds of the content, with the rect of the mask inside.
            self.matrix = canvas_state::mapped(content.to_space.as_ref(), &data.transforms[pixels.transform as usize]);
            self.clip = ChainClip {
                bounds: content.bounds,
                whole: true,
                placement: Ok(Placement::rect(content.bounds.to_int_rect())),
            };
            let mask_rect = rect.map(|rect| {
                let clip = ReplayClip {
                    rect: self.rect_of_whole_pixels(rect),
                    corner_radii: Default::default(),
                    mode: ClipMode::Intersect,
                };
                (clip, self.matrix)
            });
            self.to_space = content.to_space;
            let mask_row = row_of_offscreen(&pixels.kind);
            let opened = self.open_layer(&plain_layer(), None, LayerRole::Mask(kind), mask_row);
            if let Ok(Some(mask_level)) = opened {
                let mask_level = Level {
                    mask_rect,
                    serial: self.next_serial(),
                    ..mask_level
                };
                let start = work.len();
                self.items(data, &pixels.items, pixels.clip, &mask_level, work);
                if work.len() != start {
                    work.push(PaintTask::Resume(Box::new(move |painter, _| {
                        painter.finish_layer_mask(state, kept);
                    })));
                } else {
                    self.finish_layer_mask(state, kept);
                }
                return;
            }
        }
        self.finish_layer_content(state, kept);
    }

    fn finish_layer_mask(&mut self, state: (FloatMatrix4x4, ChainClip), kept: Option<u32>) {
        if self.given_up.is_none() {
            let layer = self.layers.pop().expect("the layer of the mask is open");
            self.close_layer(layer, None);
        }
        self.finish_layer_content(state, kept);
    }

    fn finish_layer_content(&mut self, state: (FloatMatrix4x4, ChainClip), kept: Option<u32>) {
        if self.given_up.is_none() {
            (self.matrix, self.clip) = state;
            let layer = self.layers.pop().expect("the layer of the content is open");
            self.close_layer(layer, kept);
        }
    }

    /// Draws a layer: in place where only a backdrop filter or the opaque text background makes it, else into a native
    /// layer that goes into its parent.
    fn layer<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        item: &Item<'p>,
        index: u32,
        layer: &ReplayLayer,
        (base, level): (u32, &Level),
        work: &mut PaintWork<'a, 'p>,
    ) {
        let offscreen = &data.offscreens[index as usize];
        let row = row_of_offscreen(&data.offscreens[index as usize].kind);
        // NB: Skia takes an opacity that is not below 1, or that is not a number, as no opacity.
        let has_effects = layer.opacity < 1.0
            || !matches!(
                layer.blend_mode,
                CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver
            )
            || layer.filter_bytes_size != 0;
        // As Skia does, such a layer draws over the opaque text background, so LCD text inside sees opaque pixels.
        let draws_directly = layer.can_draw_directly_for_lcd_text && !self.opaque_text_background.is_empty();
        let backdrop_in_place = layer.backdrop_filter_bytes_size != 0 && !has_effects;
        if draws_directly || backdrop_in_place {
            if backdrop_in_place {
                let chain = self.chain_elements(data, item.clip, base, level);
                if let Err(reason) = self.draw_backdrop(layer, (level.bounds, &chain)) {
                    self.give_up(GiveUp::Layer(reason), row);
                    return;
                }
                self.counters.native_backdrops += 1;
                self.count_native(row, 2);
            } else {
                self.counters.calls_by_class[0] += 1;
            }
            self.plain_levels += 1;
            let start = work.len();
            self.items(data, &offscreen.items, base, level, work);
            if work.len() != start {
                work.push(PaintTask::Resume(Box::new(|painter, _| painter.plain_levels -= 1)));
            } else {
                self.plain_levels -= 1;
            }
            return;
        }
        if let Some(held) = self.layer_in_place(item, offscreen, (layer, has_effects), level) {
            self.count_native(row, 2);
            self.counters.layers_in_place += 1;
            let target = current(&mut self.lists);
            if target.draws.is_empty() {
                target.draws.push(ListedDraw::Clear);
            }
            let inside = Level {
                bounds: Edges::of(held),
                to_space: self.to_space,
                mask_rect: None,
                serial: self.next_serial(),
            };
            self.layer_in_place = Some(held);
            let start = work.len();
            self.items(data, &offscreen.items, offscreen.clip, &inside, work);
            if work.len() != start {
                work.push(PaintTask::Resume(Box::new(|painter, _| painter.layer_in_place = None)));
            } else {
                self.layer_in_place = None;
            }
            return;
        }
        // NB: A layer that the builder made for a part of a split 3D plane is drawn through the polygon of the part, above
        //     the clips of its items, see paint_data.rs.
        let on_polygon = item.clip != offscreen.clip;
        if on_polygon && let Some(kept) = self.kept_layers.iter().find(|kept| kept.offscreen == index) {
            self.counters.kept_layers_reused += 1;
            let (texture, source, bounds) = (
                kept.texture.clone(),
                kept.bounds.translated(-kept.origin.0, -kept.origin.1),
                kept.bounds,
            );
            let placement = match self.clip.placement.clone() {
                Ok(placement) if placement.clip.is_some() => Placement {
                    scissor: placement.scissor.intersected(bounds),
                    clip: placement.clip,
                },
                _ => Placement::rect(bounds),
            };
            if !bounds.is_empty() && layer.opacity > 0.0 && !placement.scissor.is_empty() {
                self.count_native(row, 2);
                current(&mut self.lists).push(
                    &placement,
                    ListedDraw::Texture(Box::new(TextureDraw {
                        texture,
                        source: to_gpu_rect(source.to_float()),
                        destination: to_gpu_rect(bounds.to_float()),
                        transform: Transform::IDENTITY,
                        filter: Filter::Nearest,
                        opacity: layer.opacity,
                        blend_mode: shape_draws::blend_mode_of_operator(layer.blend_mode),
                        opaque: false,
                    })),
                );
            }
            return;
        }
        // A layer right on the polygon of a part has bounds that do not depend on the polygon: its content bounds under
        // the matrix, within the clip below the polygon.
        let kept_bounds = on_polygon
            .then(|| {
                let below = self.chain_clip(data, offscreen.clip, base, level);
                let projected = canvas_state::projected_content_bounds(&self.matrix, layer)?;
                let bounds = below.bounds.intersected(projected);
                (!bounds.is_empty()).then_some(bounds)
            })
            .flatten();
        let opened = if layer.backdrop_filter_bytes_size != 0 {
            self.open_backdrop_layer(layer, row)
        } else if let Some(bounds) = kept_bounds {
            self.open_layer_with_bounds(layer, None, LayerRole::Content, row, Some(bounds))
        } else {
            self.layer_filter(layer)
                .and_then(|filter| self.open_layer(layer, filter, LayerRole::Content, row))
        };
        self.in_layer(data, offscreen, opened, (None, kept_bounds.map(|_| index)), row, work);
    }

    /// The pixels of a layer whose items the painter draws into the target, as if they were drawn into the layer and the
    /// layer then into the target, or None where it opens the layer. Counts the first layer that the items open on the
    /// target, by why it is not drawn in place.
    ///
    /// A layer is drawn in place where nothing drew into the target in this paint, so the layer is the first item that
    /// draws, and:
    /// - it is plain: without `has_effects` (an opacity below 1, a blend mode other than normal, a filter) and without a
    ///   backdrop filter, and not the layer of a part of a split 3D plane. Its texture then goes into the target as a
    ///   source-over draw of whole texels;
    /// - it goes into the target through a rect of whole pixels: a scissor, which holds its bounds;
    /// - every pixel of the target is transparent: a clear of all of it to transparent black waits, or the painter of
    ///   the raster of a tile cleared it. A source-over draw of the layer over transparent pixels gives the texels of
    ///   the layer, so the target gets the bytes that the items give in a transparent layer. A target that starts with
    ///   a color, as the store that the window shows, or with pixels, as the paints that draw over earlier ones, keeps
    ///   the layer: a draw inside that blends with what is below would see them;
    /// - its bounds are known, lie inside the target, and its content fills them, so the texture would hold all of
    ///   its bounds. The items then draw within those bounds, as in the layer.
    ///
    /// The items draw in the same pixels of the target, under the same matrices and clips, in the same order, so draws
    /// that read what is below them, backdrop filters, layers inside and gradients give the same bytes. What reads the
    /// layer around them keeps it: the dither of gradients starts at the corner of the layer, a backdrop filter reads
    /// only the pixels of the layer, and no glyph run inside draws LCD masks.
    fn layer_in_place(
        &mut self,
        item: &Item<'_>,
        offscreen: &Offscreen<'_>,
        (layer, has_effects): (&ReplayLayer, bool),
        level: &Level,
    ) -> Option<IntRect> {
        let first = level.serial == self.base.serial
            && self.layers.is_empty()
            && self.plain_levels == 0
            && self.lists.len() == 1
            && !self.lists[0].drew;
        if !first {
            return None;
        }
        let plain = !has_effects && layer.backdrop_filter_bytes_size == 0;
        let bounds = canvas_state::layer_bounds(layer, self.clip.bounds, &normalized_perspective(&self.matrix), Some);
        let content = canvas_state::layer_content_bounds(&self.matrix, layer);
        let held = Some(bounds.to_int_rect()).filter(|held| {
            !held.is_empty()
                && gpu_composition::rect_of_size(self.size).contains_rect(*held)
                && content.is_none_or(|content| Edges::of(*held).intersected(content).to_int_rect() == *held)
        });
        let reason = if !plain {
            LayerNotInPlace::Effects
        } else if item.clip != offscreen.clip {
            LayerNotInPlace::Polygon
        } else if !self.clip.whole {
            LayerNotInPlace::ClipShape
        } else if !self.target_is_transparent {
            LayerNotInPlace::Target
        } else if let Some(held) = held {
            return Some(held);
        } else {
            LayerNotInPlace::Bounds
        };
        self.counters.layers_not_in_place[reason as usize] += 1;
        None
    }

    /// Paints the raster of a tile that the command that is drawn now draws, or takes it from the cache, see
    /// tile_rasters.rs.
    fn raster_tile<'p>(&mut self, data: &'p PaintData<'p>, index: u32, work: &mut PaintWork<'a, 'p>) {
        let raster_offscreen = &data.offscreens[index as usize];
        let OffscreenKind::TileRaster(tile) = raster_offscreen.kind else {
            unreachable!("a command draws the raster of a tile");
        };
        let row = row_of_offscreen(&data.offscreens[index as usize].kind);
        let scale = tile.raster_scale.max(1);
        let raster = IntSize {
            width: tile.size.width.saturating_mul(scale),
            height: tile.size.height.saturating_mul(scale),
        };
        let native_tile = |surface: Rc<PaintingSurface>| {
            let texture = GpuComposition::texture_of(&surface)?;
            let raster = surface.size();
            Some(NativeTile {
                surface,
                texture,
                part: None,
                raster,
            })
        };
        let key = (tile.cacheable
            && raster.width <= self.composition.max_texture_side() as i32
            && raster.height <= self.composition.max_texture_side() as i32)
            .then_some(TileRasterKey {
                context_id: self.context_id,
                resources: self.resources,
                key: tile.key,
                width: raster.width,
                height: raster.height,
            });
        let rastered_now = |key: &TileRasterKey| {
            self.rastered_tiles
                .iter()
                .find(|(rastered, _)| rastered == key)
                .map(|(_, surface)| surface.clone())
        };
        if let Some(key) = &key
            && let Some(cached) = rastered_now(key).or_else(|| self.composition.tile_rasters().borrow_mut().get(key))
            && let Some(cached) = native_tile(cached)
        {
            self.count_native(row, 2);
            self.counters.tile_raster_hits += 1;
            self.next_tile = Some(cached);
            return;
        }
        // NB: Skia makes no raster where a bitmap cannot hold it, and the command then draws no tile.
        let bitmap_holds = raster.width > 0
            && raster.height > 0
            && raster.width <= i32::from(u16::MAX)
            && raster.height <= i32::from(u16::MAX)
            && i64::from(raster.width) * 4 * i64::from(raster.height) <= i64::from(i32::MAX);
        if !bitmap_holds {
            self.count_native(row, 2);
            self.next_tile_skipped = true;
            return;
        }
        let max_side = self.composition.max_texture_side() as i32;
        let fits = raster.width <= max_side && raster.height <= max_side;
        let native = if fits {
            self.composition
                .create_tile_surface(raster, &self.target)
                .and_then(native_tile)
        } else {
            match self.tile_raster_part(raster, tile.shown) {
                Ok(native) => native,
                // The command shows nothing of the raster.
                Err(()) => {
                    self.count_native(row, 2);
                    self.next_tile_skipped = true;
                    return;
                }
            }
        };
        let Some(native) = native else {
            self.give_up(GiveUp::Leaf(LeafFallback::TileRasterInSkia), row);
            return;
        };
        // A part of a raster lies at its origin in the texture: every matrix of the raster is moved by its corner.
        let (part_x, part_y) = native.part.map_or((0, 0), |part| (part.x, part.y));
        let target_state = FfiCanvasState {
            is_scale_translate: true,
            scale_x: scale as f32,
            scale_y: scale as f32,
            translate_x: -part_x as f32,
            translate_y: -part_y as f32,
            clip_is_rect: true,
            device_clip: IntRect::new(0, 0, native.texture.width() as i32, native.texture.height() as i32),
            draws_lcd_text: false,
        };
        // The painter of the raster starts with a transparent texture, and LCD text is not allowed in it.
        let mut painter = GpuPainter::begin(
            self.composition,
            &native.surface,
            target_state,
            self.context_id,
            self.resources,
            false,
        );
        painter.paints_tile = true;
        current(&mut painter.lists).draws.push(ListedDraw::Clear);
        painter.target_is_transparent = true;
        if painter.lowest_stack_address.is_none() {
            painter.levels_open = self.levels_open;
        }
        self.count_native(row, 2);
        let level = Level {
            to_space: native.part.map(|part| FloatMatrix4x4 {
                elements: [
                    [1.0, 0.0, 0.0, -part.x as f32],
                    [0.0, 1.0, 0.0, -part.y as f32],
                    [0.0, 0.0, 1.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ],
            }),
            ..painter.base
        };
        let start = work.len();
        painter.items(data, &raster_offscreen.items, raster_offscreen.clip, &level, work);
        if work.len() != start {
            let tile = PaintTile { painter, native, key };
            work.insert(start, PaintTask::EnterTile(Box::new(tile)));
            work.push(PaintTask::CloseTile);
        } else {
            self.finish_tile(painter, native, key);
        }
    }

    fn finish_tile(&mut self, painter: GpuPainter<'a>, native: NativeTile, key: Option<TileRasterKey>) {
        let closed = painter.close();
        self.counters.add(&closed.counters);
        if let Some((give_up, row)) = closed.given_up {
            // An item that the painter of the raster cannot draw gives up the paint of the target too.
            self.give_up(give_up, row);
            return;
        }
        self.counters.tile_rasters += 1;
        self.renders.extend(closed.renders);
        self.rastered_tiles.extend(closed.rastered_tiles);
        target_texture_is_current(&native.surface);
        if let Some(key) = key {
            self.rastered_tiles.push((key, native.surface.clone()));
        }
        self.next_tile = Some(native);
    }

    fn push_native(&mut self, placement: &Placement, draw: NativeDraw) -> bool {
        if !self.make_room(placement, &draw) {
            return false;
        }
        let kind = if placement.clip.is_some() {
            2
        } else if self.clip.whole {
            0
        } else {
            1
        };
        self.counters.draws_by_clip[kind] += 1;
        let list = current(&mut self.lists);
        match draw {
            NativeDraw::Draw(draw) => list.push(placement, draw),
            NativeDraw::Glyphs(color) => list.push_glyphs(placement, color, &self.glyph_masks),
            NativeDraw::Images => list.push_images(placement, &self.image_draws),
            NativeDraw::Shapes => list.push_shapes(placement, &self.shapes),
            NativeDraw::Shadows => {
                list.push_shadows(placement, &self.shadow_draws);
                self.counters.shadow_draws += self.shadow_draws.len() as u64;
            }
        }
        true
    }

    /// Counts a draw or an offscreen that the GPU takes, of a class of `PainterCounters::calls_by_class`.
    fn count_native(&mut self, row: usize, class: usize) {
        self.counters.calls_by_class[class] += 1;
        self.counters.calls_by_row[row] += 1;
    }

    /// Renders the lists of the painter before a draw that the current list cannot hold besides its draws.
    fn make_room(&mut self, placement: &Placement, draw: &NativeDraw) -> bool {
        let more = self.budget_of(placement, draw);
        let budget = self.composition.list_budget();
        let list = &self.lists[self.lists.len() - 1];
        if !list.fits(placement, &more, &budget) {
            self.counters.early_renders += 1;
            return self.queue_open_lists();
        }
        true
    }

    /// What the draws of a native draw take of what one render holds, besides their clips.
    fn budget_of(&self, placement: &Placement, draw: &NativeDraw) -> ListBudget {
        let mut budget = ListBudget::default();
        match draw {
            NativeDraw::Shapes => {
                for draw in &self.shapes.draws {
                    budget.coverage_bytes += draw.coverage_bytes();
                    budget.gradient_texels += draw.gradient_texels();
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

    /// Where a native draw lands now: within the clip where it is one rect, else within the bounds of the clip and under
    /// its shapes, as the renderer takes them. Fails where the renderer does not take the clip.
    fn placement(&mut self, state: &FfiCanvasState) -> Result<Placement, LeafFallback> {
        if state.clip_is_rect {
            return Ok(Placement::rect(state.device_clip));
        }
        self.native_placement().map_err(|reason| {
            self.counters.clip_fallbacks[reason as usize] += 1;
            LeafFallback::ClipNotRect
        })
    }

    /// Where a native draw lands under the clip of its chain, as the renderer takes it.
    fn native_placement(&self) -> Result<Placement, ClipFallback> {
        self.clip.placement.clone()
    }

    /// The draw of an item, with where it lands, or None where it draws nothing. Fails where the GPU cannot draw it.
    fn native_draw(
        &mut self,
        draw: &ItemDraw<'_>,
        shadow_clip: Option<IntRect>,
    ) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        let call = draw;
        if let ItemDraw::Command {
            command_type: DisplayListCommandType::BackdropFilterRegion,
            ..
        } = call
        {
            return Ok(None);
        }
        let state = self.canvas_state();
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
        if let &ItemDraw::Command {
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
                .native_image(call, command_type, &state, &placement)?
                .map(|(scissor, draw)| (place(scissor), draw)));
        }
        let clip = state.device_clip;
        if clip.is_empty() {
            return Ok(None);
        }
        match call {
            ItemDraw::FillRect(fill_rect) => {
                let blend_mode = shape_draws::blend_mode_of_operator(fill_rect.compositing_and_blending_operator);
                let rect = fill_rect.rect.to_float();
                let color = fill_rect.color;
                self.native_shapes(&placement, |context, out| {
                    shape_draws::fill_rect(context, rect, &Fill::Color(color), blend_mode, true, out)
                })
            }
            &ItemDraw::Command {
                command_type: DisplayListCommandType::DrawGlyphRun,
                payload,
                ..
            } => {
                let run = command::<DrawGlyphRun>(call).ok_or(LeafFallback::Shape)?;
                if run.stroke_width > 0.0 {
                    return self.native_text_stroke(&run, payload, &placement);
                }
                match self.native_glyph_run(&state, &run, payload) {
                    Err(reason @ (LeafFallback::Perspective | LeafFallback::TextPaths)) => {
                        self.native_text_fill(&run, payload, &placement, reason)
                    }
                    drawn => Ok(drawn?.map(|(scissor, draw)| (place(scissor), draw))),
                }
            }
            &ItemDraw::Command {
                command_type:
                    command_type @ (DisplayListCommandType::PaintOuterBoxShadow
                    | DisplayListCommandType::PaintInnerBoxShadow
                    | DisplayListCommandType::PaintPathBoxShadow
                    | DisplayListCommandType::PaintTextShadow),
                payload,
                ..
            } => self.native_shadows(call, command_type, payload, &placement, &state, shadow_clip),
            &ItemDraw::Command {
                command_type, payload, ..
            } => self.native_shape_command(call, command_type, payload, &placement),
            ItemDraw::FillRectWithRoundedCorners(rounded) => {
                let rect = to_gpu_rect(rounded.rect.to_float());
                let radii = native_clips::radii_of(rounded.corner_radii);
                let color = rounded.color;
                self.native_shapes(&placement, |context, out| {
                    shape_draws::fill_rounded_rect(context, rect, radii, color, out)
                })
            }
            ItemDraw::Scrollbar(scrollbar) => {
                let scrollbar = *scrollbar;
                self.native_shapes(&placement, |context, out| {
                    shape_draws::scrollbar(context, &scrollbar, out)
                })
            }
            ItemDraw::SurfacePixels(draw) => {
                // SAFETY: The surface is a tile of a layer of the frame, which keeps its tiles until the paint ends.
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
                        opaque: draw.opaque,
                    }))),
                )))
            }
            ItemDraw::CompositedContext(draw) => {
                if draw.surface.is_null() {
                    return Ok(None);
                }
                // SAFETY: The build of the paint data resolves each child context once, and the child keeps the surface
                //         that it resolved to until it is resolved again. Nothing resolves it before the paint ends.
                let source = unsafe { PaintingSurface::retained_from_ffi(draw.surface.cast_const().cast()) };
                if self.composition.is_target_of_open_painter(&source) {
                    return Err(LeafFallback::SourceIsTarget);
                }
                Ok(self
                    .native_composited_context(&state, &source, draw)?
                    .map(|(scissor, draw)| (place(scissor), draw)))
            }
            ItemDraw::Offscreen(_) => unreachable!("an offscreen is not a leaf"),
        }
    }

    fn native_shape_command(
        &mut self,
        call: &ItemDraw<'_>,
        command_type: DisplayListCommandType,
        payload: &[u8],
        placement: &Placement,
    ) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        use DisplayListCommandType as T;
        match command_type {
            T::PaintCaret => {
                let caret = command::<PaintCaret>(call).ok_or(LeafFallback::Shape)?;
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
                let ring = command::<FillRoundedRectRing>(call).ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| shape_draws::ring(context, &ring, out))
            }
            T::FillPath => {
                let fill = command::<FillPath>(call).ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    shape_draws::fill_path(context, &fill, payload, out)
                })
            }
            T::StrokePath => {
                let stroke = command::<StrokePath>(call).ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    shape_draws::stroke_path(context, &stroke, payload, out)
                })
            }
            T::DrawLine => {
                let line = command::<DrawLine>(call).ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| shape_draws::line(context, &line, out))
            }
            T::DrawEllipse => {
                let ellipse = command::<DrawEllipse>(call).ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| shape_draws::ellipse(context, &ellipse, out))
            }
            T::PaintLinearGradient => {
                let gradient = command::<PaintLinearGradient>(call).ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    gradient_draws::linear(context, &gradient, payload, out)
                })
            }
            T::PaintRadialGradient => {
                let gradient = command::<PaintRadialGradient>(call).ok_or(LeafFallback::Shape)?;
                self.native_shapes(placement, |context, out| {
                    gradient_draws::radial(context, &gradient, payload, out)
                })
            }
            T::PaintConicGradient => {
                let gradient = command::<PaintConicGradient>(call).ok_or(LeafFallback::Shape)?;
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
        call: &ItemDraw<'_>,
        command_type: DisplayListCommandType,
        payload: &[u8],
        placement: &Placement,
        state: &FfiCanvasState,
        shadow_clip: Option<IntRect>,
    ) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        use DisplayListCommandType as T;
        if placement.scissor.is_empty() {
            return Ok(None);
        }
        self.shadow_draws.clear();
        match command_type {
            T::PaintOuterBoxShadow => {
                let shadow = command::<PaintOuterBoxShadow>(call).ok_or(LeafFallback::Shape)?;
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
                let shadow = command::<PaintInnerBoxShadow>(call).ok_or(LeafFallback::Shape)?;
                self.shapes.clear();
                self.with_shape_context(placement, |context, shapes, out| {
                    shadow_draws::inner_box_shadow(context, &shadow, shapes, out)
                })?;
                if !self.shapes.draws.is_empty() {
                    return self.finish_shapes(placement);
                }
            }
            T::PaintPathBoxShadow => {
                let shadow = command::<PaintPathBoxShadow>(call).ok_or(LeafFallback::Shape)?;
                self.with_shape_context(placement, |context, _, out| {
                    context.scissor = shadow_clip.unwrap_or(context.scissor);
                    shadow_draws::path_box_shadow(context, &shadow, payload, out)
                })?;
            }
            _ => {
                let shadow = command::<PaintTextShadow>(call).ok_or(LeafFallback::Shape)?;
                let state = FfiCanvasState {
                    device_clip: shadow_clip.unwrap_or(state.device_clip),
                    ..*state
                };
                self.native_text_shadow(&shadow, payload, &state)?;
            }
        }
        if self.shadow_draws.is_empty() {
            return Ok(None);
        }
        let budget = self.composition.list_budget();
        let glyphs = self.composition.glyphs();
        let clip = placement.scissor;
        for draw in &mut self.shadow_draws {
            let Some(requirements) = compositor_renderer::shadow_cache_requirements(
                &draw.as_shadow(glyphs.atlas()),
                shape_draws::to_gpu_int_rect(clip),
                self.composition.max_texture_side(),
                budget.coverage_bytes,
            ) else {
                continue;
            };
            if !requirements.fits {
                if requirements.can_split && clip.width.max(clip.height) > 1 {
                    return Err(LeafFallback::ShadowTooLarge);
                }
                continue;
            }
            let area = |rect: compositor_renderer::IntRect| rect.width as u64 * rect.height as u64;
            let (width, height) = requirements.level_size;
            let texels = 2 * u64::from(width) * u64::from(height)
                + requirements.clip.map_or(0, area)
                + requirements
                    .staging
                    .map_or(0, |(width, height)| u64::from(width) * u64::from(height));
            draw.cache_cost = Some((requirements.upload_bytes, texels));
        }
        let texels: u64 = self
            .shadow_draws
            .iter()
            .map(|shadow| shadow.region_texels(placement.scissor))
            .sum();
        let coverage_bytes: usize = self.shadow_draws.iter().map(ShadowDraw::coverage_bytes).sum();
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
        let glyphs = shape_draws::span_bytes(payload, command.glyphs)?;
        if !glyphs.len().is_multiple_of(GLYPH_RECORD_SIZE) {
            return Err(LeafFallback::Shape);
        }
        if glyphs.is_empty() {
            return Ok(());
        }
        // NB: Skia draws nothing of a run with more glyphs, see glyph_masks.rs.
        if glyphs.len() / GLYPH_RECORD_SIZE > MOST_GLYPHS_OF_A_RUN {
            return Ok(());
        }
        let layers: Vec<TextShadowLayer> = shape_draws::span_bytes(payload, command.layers)?
            .as_chunks::<{ size_of::<TextShadowLayer>() }>()
            .0
            .iter()
            .map(|layer| libcompositing_rust::display_list::builder::read_command::<TextShadowLayer>(layer))
            .collect();
        // Under a matrix that does more than scale by positive factors and translate, the masks are made under the
        // whole matrix, as for a glyph run. The blur takes the mean scale of the matrix, see `scale_of()`.
        let canvas = self.run_matrix(None)?;
        let upright = state.is_scale_translate && state.scale_x > 0.0 && state.scale_y > 0.0;
        let matrix_of_layer = |rounded_offset| {
            let turned = matrix_of_shadow_layer(command, &canvas, rounded_offset);
            if upright { turned } else { turned.or(Some(canvas)) }
        };
        let strike = matrix_of_layer(IntPoint { x: 0, y: 0 }).unwrap_or(canvas);
        // NB: Text shadows are gray.
        let request = self
            .glyph_request(command.font_id.0, command.scale, command.font_smoothing)
            .with_matrix(strike.a, strike.d, strike.c, strike.b);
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
                snaps_baseline: true,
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
        let scale = shadow_draws::scale_of(&self.matrix);
        let clip = state.device_clip;
        shadow_draws::text_shadow(command, &layers, scale, clip, &mut place, &mut self.shadow_draws)?;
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
        // NB: The texture of a layer can hold pixels past the target. Those of a layer with a space of its own are pixels
        //     of that space.
        let target = gpu_composition::rect_of_size(self.size);
        let target = match self.layers.last() {
            Some(layer) if self.in_space_of_layer() => layer.bounds,
            Some(layer) => target.united(layer.bounds),
            None => target,
        };
        let mut context = ShapeContext {
            matrix: self.matrix,
            scissor: placement.scissor,
            target,
            coverages: &mut coverages,
            gradients: &mut gradients,
            dither_origin: self
                .layers
                .last()
                .map(|layer| layer.bounds)
                .or(self.layer_in_place)
                .map_or([0, 0], |bounds| [bounds.x, bounds.y]),
            pattern: self
                .next_tile
                .as_ref()
                .filter(|tile| tile.part.is_none())
                .map(|tile| tile.texture.clone()),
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
        self.finish_shapes(placement)
    }

    fn finish_shapes(&self, placement: &Placement) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        if self.shapes.draws.is_empty() {
            return Ok(None);
        }
        // A coverage larger than half of what one render holds is drawn in parts, see `leaf_in_parts()`. The data of a
        // gradient is never larger than one render holds besides the data of the clips of a list, as the renderer makes
        // at most `MAX_KNOTS` knots, see gradient.rs of the renderer. A draw whose gradients do not fit in the list goes
        // into a new list, see `make_room()`.
        let coverage_bytes: usize = self.shapes.draws.iter().map(|draw| draw.coverage_bytes()).sum();
        if coverage_bytes > self.composition.list_budget().coverage_bytes / 2 {
            return Err(LeafFallback::CoverageTooLarge);
        }
        Ok(Some((placement.clone(), NativeDraw::Shapes)))
    }

    /// The draws of an image command into `image_draws`, with their scissor, as Skia draws the command, see
    /// image_draws.rs.
    fn native_image(
        &mut self,
        call: &ItemDraw<'_>,
        command_type: DisplayListCommandType,
        state: &FfiCanvasState,
        placement: &Placement,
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
                elements: self.matrix.elements,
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
        let place_clip = |scissor: IntRect| Placement {
            scissor,
            clip: placement.clip.clone(),
        };
        match command_type {
            DisplayListCommandType::DrawScaledDecodedImageFrame => {
                let command = command::<DrawScaledDecodedImageFrame>(call).ok_or(LeafFallback::Shape)?;
                // An image blends with any operator as a fill of the same pixels blends.
                let blend_mode = shape_draws::blend_mode_of_operator(command.compositing_and_blending_operator);
                if outside_clip(command.dst_rect) {
                    return Ok(None);
                }
                let force_dark = self.image_forces_dark(command.apply_force_dark, command.frame_id.0, blend_mode)?;
                // A frame with a side longer than a texture can be is drawn in parts, each from the part of the source
                // that it holds to where that part lands.
                let (texture, parts) = match self.image_frame_texture(command.frame_id.0) {
                    Ok(texture) => (Some(texture), Vec::new()),
                    Err(LeafFallback::ImageTooLarge) if !force_dark => {
                        let parts = self.composition.image_frame_parts(self.context_id, command.frame_id.0);
                        if parts.is_empty() {
                            return Err(LeafFallback::ImageTooLarge);
                        }
                        (None, parts)
                    }
                    Err(reason) => return Err(reason),
                };
                // The image blends with an opaque backdrop color inside its rect, and the result goes over the target:
                // the image blends with a fill of the color that it draws over.
                if command.isolated_backdrop_color.has_value {
                    let color = command.isolated_backdrop_color.value;
                    if color.alpha() != 255 {
                        return Err(LeafFallback::ImageBackdrop);
                    }
                    let rect = command.dst_rect;
                    let drawn = self.native_shapes(placement, |context, out| {
                        shape_draws::fill_rect(context, rect, &Fill::Color(color), BlendMode::SourceOver, true, out)
                    })?;
                    if let Some((placement, draw)) = drawn
                        && !self.push_native(&placement, draw)
                    {
                        return Ok(None);
                    }
                }
                let Some(texture) = texture else {
                    let whole = parts.iter().fold(Rect::new(0.0, 0.0, 0.0, 0.0), |whole, part| {
                        let rect = part.rect;
                        let right = whole.width.max((rect.x + rect.width) as f32);
                        let bottom = whole.height.max((rect.y + rect.height) as f32);
                        Rect::new(0.0, 0.0, right, bottom)
                    });
                    let source = command.src_rect.get().map_or(whole, to_gpu_rect);
                    let destination = place(command.dst_rect);
                    if !(source.width > 0.0 && source.height > 0.0) {
                        return Ok(None);
                    }
                    let (scale_x, scale_y) = (destination.width / source.width, destination.height / source.height);
                    // Where the image lies on whole pixels, the parts cover each pixel once without antialiasing, and
                    // two antialiased edges do not meet in the pixels of a seam.
                    let on_whole_pixels = in_pixels
                        && [
                            destination.x,
                            destination.y,
                            destination.x + destination.width,
                            destination.y + destination.height,
                        ]
                        .iter()
                        .all(|edge| edge.fract() == 0.0);
                    for part in parts {
                        let rect = part.rect;
                        let left = source.x.max(rect.x as f32);
                        let top = source.y.max(rect.y as f32);
                        let right = (source.x + source.width).min((rect.x + rect.width) as f32);
                        let bottom = (source.y + source.height).min((rect.y + rect.height) as f32);
                        if right <= left || bottom <= top {
                            continue;
                        }
                        self.image_draws.push(ImageDraw {
                            texture: part.texture,
                            shape: ImageShape::Rect {
                                source: Rect::new(
                                    left - rect.x as f32,
                                    top - rect.y as f32,
                                    right - left,
                                    bottom - top,
                                ),
                                destination: Rect::new(
                                    destination.x + (left - source.x) * scale_x,
                                    destination.y + (top - source.y) * scale_y,
                                    (right - left) * scale_x,
                                    (bottom - top) * scale_y,
                                ),
                                constraint: SourceConstraint::Strict,
                            },
                            transform,
                            filter: image_draws::filter_of(command.scaling_mode),
                            antialias: !on_whole_pixels,
                            blend_mode,
                        });
                    }
                    return Ok(Some((clip, NativeDraw::Images)));
                };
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
                if force_dark {
                    self.draw_images_forced_dark(placement, blend_mode)?;
                    return Ok(None);
                }
            }
            DisplayListCommandType::DrawRepeatedDecodedImageFrame => {
                let command = command::<DrawRepeatedDecodedImageFrame>(call).ok_or(LeafFallback::Shape)?;
                let blend_mode = shape_draws::blend_mode_of_operator(command.compositing_and_blending_operator);
                let force_dark = self.image_forces_dark(command.apply_force_dark, command.frame_id.0, blend_mode)?;
                // The draw fills the clip, which is a rect in pixels of the target. A pixel of margin keeps every pixel
                // of the clip inside the area. This fails before any draw goes into the list.
                let area = if in_pixels {
                    Rect::new(
                        (clip.x - 1) as f32,
                        (clip.y - 1) as f32,
                        (clip.width + 2) as f32,
                        (clip.height + 2) as f32,
                    )
                } else {
                    image_draws::local_area_of_clip(&self.matrix, clip).ok_or(LeafFallback::Perspective)?
                };
                // As for a scaled image, over a fill of the clip with the opaque backdrop color.
                if command.isolated_backdrop_color.has_value {
                    let color = command.isolated_backdrop_color.value;
                    if color.alpha() != 255 {
                        return Err(LeafFallback::ImageBackdrop);
                    }
                    // The clip is one rect of whole pixels, which is filled whole.
                    self.shapes.clear();
                    self.shapes.draws.push(ShapeDraw::FillRect {
                        rect: to_gpu_rect(clip.to_float()),
                        transform: Transform::IDENTITY,
                        paint: shape_draws::ShapePaint::Color(GpuColor::from_argb(color.0)),
                        blend_mode: BlendMode::SourceOver,
                        antialias: false,
                    });
                    if !self.push_native(&place_clip(clip), NativeDraw::Shapes) {
                        return Ok(None);
                    }
                }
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
                    // The clip is one rect of whole pixels, which is filled whole.
                    antialias: false,
                    blend_mode,
                });
                if force_dark {
                    self.draw_images_forced_dark(&place_clip(clip), blend_mode)?;
                    return Ok(None);
                }
            }
            DisplayListCommandType::DrawTiledDecodedImageFrame => {
                let command = command::<DrawTiledDecodedImageFrame>(call).ok_or(LeafFallback::Shape)?;
                if !state.is_scale_translate {
                    return Err(LeafFallback::Matrix);
                }
                let Some(copies) = image_draws::tile_copies(&command, state, clip)? else {
                    return Ok(None);
                };
                let blend_mode = BlendMode::SourceOver;
                let force_dark = self.image_forces_dark(command.apply_force_dark, command.frame_id.0, blend_mode)?;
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
                        blend_mode,
                    });
                }
                if force_dark {
                    self.draw_images_forced_dark(&place_clip(copies.scissor), blend_mode)?;
                    return Ok(None);
                }
                return Ok(Some((copies.scissor, NativeDraw::Images)));
            }
            DisplayListCommandType::DrawRepeatedTile => {
                let command = command::<DrawRepeatedTile>(call).ok_or(LeafFallback::Shape)?;
                if self.next_tile_skipped {
                    return Ok(None);
                }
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
                    image_draws::local_area_of_clip(&self.matrix, clip).ok_or(LeafFallback::Perspective)?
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
                // No mip levels are read where the copies have gaps between them. The part of a raster has gaps where
                // the rest of the raster is.
                let filter = match image_draws::filter_of(command.scaling_mode) {
                    Filter::BilinearMipmap
                        if step.width != destination.width
                            || step.height != destination.height
                            || tile.part.is_some() =>
                    {
                        Filter::Bilinear
                    }
                    filter => filter,
                };
                // A part lands where its pixels lie in the copy of the whole raster, and repeats with it.
                let tiling = match tile.part {
                    Some(part) => {
                        let (width, height) = (tile.raster.width as f32, tile.raster.height as f32);
                        let copy = tiling.tile;
                        Tiling {
                            tile: Rect::new(
                                copy.x + part.x as f32 / width * copy.width,
                                copy.y + part.y as f32 / height * copy.height,
                                part.width as f32 / width * copy.width,
                                part.height as f32 / height * copy.height,
                            ),
                            ..tiling
                        }
                    }
                    None => tiling,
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
                    // The clip is one rect of whole pixels, which is filled whole.
                    antialias: false,
                    blend_mode,
                });
            }
            DisplayListCommandType::DrawVideoFrame => {
                let command = command::<DrawVideoFrame>(call).ok_or(LeafFallback::Shape)?;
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
                let command = command::<DrawCanvas>(call).ok_or(LeafFallback::Shape)?;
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
            elements: self.matrix.elements,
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

    /// The draw of the frame of another context, as an image rect, as DrawCanvas draws.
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
            let elements = self.matrix.elements;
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

    /// Whether force dark filters an image frame that a command draws with the blend mode, as the Skia player asks the
    /// frame. Fails where the blend mode changes the pixels below transparent pixels, which the filter does not keep
    /// within the rect of the image.
    fn image_forces_dark(&self, applies: bool, frame_id: u64, blend_mode: BlendMode) -> Result<bool, LeafFallback> {
        if !applies || self.resources != PaintingResources::Page {
            return Ok(false);
        }
        let host = self.composition.host();
        // SAFETY: The host outlives the composition.
        let forces_dark = unsafe { (host.image_frame_should_force_dark)(host.host, self.context_id, frame_id) };
        if forces_dark && !keeps_destination_under_transparent(blend_mode) {
            return Err(LeafFallback::ImageForceDark);
        }
        Ok(forces_dark)
    }

    /// Draws the image draws of the command through the color filter of force dark, which Skia applies to the color of
    /// the image before it blends: into a texture of their own, which goes through a filter of that color filter into
    /// the target with the blend mode.
    fn draw_images_forced_dark(&mut self, placement: &Placement, blend_mode: BlendMode) -> Result<(), LeafFallback> {
        let mut bounds = placement.scissor;
        if let [
            ImageDraw {
                shape: ImageShape::Rect { destination, .. },
                transform,
                ..
            },
        ] = self.image_draws.as_slice()
            && let Some(affine) = native_clips::affine_of(&FloatMatrix4x4 {
                elements: transform.elements,
            })
        {
            let (a, b, c, d, e, f) = (affine.a, affine.b, affine.c, affine.d, affine.e, affine.f);
            let corners = [
                (destination.x, destination.y),
                (destination.x + destination.width, destination.y),
                (destination.x, destination.y + destination.height),
                (destination.x + destination.width, destination.y + destination.height),
            ]
            .map(|(x, y)| (a * x + c * y + e, b * x + d * y + f));
            let left = corners.iter().map(|corner| corner.0).fold(f32::INFINITY, f32::min);
            let top = corners.iter().map(|corner| corner.1).fold(f32::INFINITY, f32::min);
            let right = corners.iter().map(|corner| corner.0).fold(f32::NEG_INFINITY, f32::max);
            let bottom = corners.iter().map(|corner| corner.1).fold(f32::NEG_INFINITY, f32::max);
            let limit = (i32::MAX / 4) as f32;
            let mapped = canvas_state::round_out([left, top, right, bottom].map(|edge| edge.clamp(-limit, limit)));
            bounds = Edges::of(bounds).intersected(mapped).to_int_rect();
        }
        if bounds.is_empty() {
            return Ok(());
        }
        let (texture, part) = self.take_layer_part(bounds).ok_or(LeafFallback::ImageTooLarge)?;
        for draw in &mut self.image_draws {
            draw.blend_mode = BlendMode::SourceOver;
        }
        let mut list = DrawList::of_part(texture.clone(), part);
        list.draws.push(ListedDraw::Clear);
        list.push_images(&Placement::rect(bounds), &self.image_draws);
        self.queue(list);
        if !self.make_room(placement, &NativeDraw::Images) {
            self.composition.spare_texture(texture);
            return Ok(());
        }
        let parent = current(&mut self.lists);
        parent.push_filter(
            placement,
            FilterDraw {
                graph: OwnedGraph::force_dark(),
                kind: FilterDrawKind::Filtered {
                    texture: texture.clone(),
                    source: to_gpu_int_rect(bounds.translated(-part.x, -part.y)),
                    x: bounds.x,
                    y: bounds.y,
                    opacity: 1.0,
                    blend_mode,
                },
            },
        );
        self.release_after_current([texture], true);
        Ok(())
    }

    fn image_frame_texture(&self, frame_id: u64) -> Result<Texture, LeafFallback> {
        if self.resources != PaintingResources::Page {
            return Err(LeafFallback::ImageMissing);
        }
        self.composition
            .image_frame_texture(self.context_id, frame_id)
            .map_err(LeafFallback::from_image_fallback)
    }

    /// Notes the pixels of an opaque fill as the opaque text background, by the rule in the docs at the top.
    fn note_opaque_text_background(&mut self, fill: &ResolvedFillRect) {
        let matrix = self.matrix;
        let fills_opaque_pixels = self.allows_lcd_text
            && self.target_state.draws_lcd_text
            && fill.color.alpha() == 255
            && fill.compositing_and_blending_operator == CompositingAndBlendingOperator::Normal
            && self.at_base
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
        let matrix = self.matrix;
        if background.is_empty()
            || !self.layers.is_empty()
            || self.layer_in_place.is_some()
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
        // NB: Skia draws nothing of a run with more glyphs, see glyph_masks.rs.
        if glyphs.len() / GLYPH_RECORD_SIZE > MOST_GLYPHS_OF_A_RUN {
            return Ok(None);
        }
        let request = FfiGlyphRun {
            lcd,
            ..self
                .glyph_request(run.font_id.0, run.scale, run.font_smoothing)
                .with_matrix(scale_x, scale_y, skew_x, skew_y)
        };
        let to_place = RunToPlace {
            glyphs,
            scale: run.scale,
            translation: run.translation,
            color: run.color,
            state,
            matrix,
            alpha_of_color: false,
            snaps_baseline: true,
        };
        self.glyph_masks.clear();
        let placed = self
            .composition
            .place_glyph_run(&request, &to_place, &mut self.glyph_masks);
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
            lcd: false,
            ..request.with_matrix(scale_x, scale_y, 0.0, 0.0)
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
        let Some(outlines) = self.glyph_outlines(run, payload, placement)? else {
            return Ok(None);
        };
        // Skia strokes the outlines of a synthetic bold with a stroke that is wider by how much the bold grows them.
        let thickness = if outlines.facts.has_synthetic_bold {
            run.stroke_width + synthetic_bold_growth(outlines.facts.pixel_size * run.scale)
        } else {
            run.stroke_width
        };
        let color = run.color;
        let GlyphOutlines { path, key, .. } = outlines;
        self.native_shapes(placement, |context, out| {
            shape_draws::stroke_glyphs(context, path, thickness, color, &key, out)
        })
    }

    /// The glyphs of a run filled as their outlines, as Skia fills glyphs that are too large for masks, and glyphs under
    /// a matrix with perspective. A font with glyphs in color, or with a synthetic bold, which Skia grows, keeps
    /// `reason`.
    fn native_text_fill(
        &mut self,
        run: &DrawGlyphRun,
        payload: &[u8],
        placement: &Placement,
        reason: LeafFallback,
    ) -> Result<Option<(Placement, NativeDraw)>, LeafFallback> {
        let request = self.glyph_request(run.font_id.0, run.scale, run.font_smoothing);
        if self.composition.has_color_glyphs(&request) {
            return Err(reason);
        }
        let Some(outlines) = self.glyph_outlines(run, payload, placement)? else {
            return Ok(None);
        };
        if outlines.facts.has_synthetic_bold {
            return Err(reason);
        }
        let color = run.color;
        let GlyphOutlines { path, key, .. } = outlines;
        self.native_shapes(placement, |context, out| {
            shape_draws::fill_glyphs(context, path, color, &key, out)
        })
    }

    /// The outlines of the glyphs of a run in the local space of the run, placed as the player places the glyphs, and
    /// the key of their coverage. None where the run draws nothing.
    fn glyph_outlines(
        &self,
        run: &DrawGlyphRun,
        payload: &[u8],
        placement: &Placement,
    ) -> Result<Option<GlyphOutlines>, LeafFallback> {
        let start = run.glyphs.offset as usize;
        let glyphs = payload
            .get(start..start + run.glyphs.size as usize)
            .filter(|glyphs| glyphs.len().is_multiple_of(GLYPH_RECORD_SIZE))
            .ok_or(LeafFallback::Shape)?;
        if glyphs.is_empty() || run.color.alpha() == 0 || placement.scissor.is_empty() {
            return Ok(None);
        }
        // NB: Skia draws nothing of a run with more glyphs, see glyph_masks.rs.
        if glyphs.len() / GLYPH_RECORD_SIZE > MOST_GLYPHS_OF_A_RUN {
            return Ok(None);
        }
        let request = self.glyph_request(run.font_id.0, run.scale, run.font_smoothing);
        let scale = run.scale;
        let turn = RunMatrix::of_orientation(run.rect, run.orientation);
        let outlines = self.composition.glyph_outlines(&request, glyphs, b'g', |x, y, ascent| {
            let glyph = RunMatrix {
                a: scale,
                b: 0.0,
                c: 0.0,
                d: scale,
                e: x * scale + run.translation.x,
                f: (y + ascent) * scale + run.translation.y,
            };
            let m = turn.map_or(glyph, |turn| turn.after(&glyph));
            AffineTransform {
                values: [m.a, m.b, m.c, m.d, m.e, m.f],
            }
        });
        outlines.map(Some).ok_or(LeafFallback::TextFont)
    }

    fn glyph_request(&self, font_id: u64, scale: f32, font_smoothing: u8) -> FfiGlyphRun {
        FfiGlyphRun::new(self.context_id, self.resources, font_id, scale, font_smoothing, false)
    }

    /// The matrix of the canvas as the matrix of a run, after the quarter turn of a vertical run.
    fn run_matrix(&self, turn: Option<RunMatrix>) -> Result<RunMatrix, LeafFallback> {
        let device = normalized_perspective(&self.matrix);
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

    /// Takes the raster of a tile, see tile_rasters.rs: from the cache, or through a painter of the GPU on a surface of
    /// its own, which takes the records of the tile up to `end_tile_raster`. A tile that no texture can hold gives up
    /// the paint.
    /// The part of a raster larger than a texture that the next command shows, see `TileRaster::shown`, with a new
    /// surface. Answers None where that part is larger than a texture, takes too much memory, goes on from the near
    /// edge of the raster, or cannot be made, and fails where the command shows nothing.
    fn tile_raster_part(&self, raster: IntSize, shown: IntRect) -> Result<Option<NativeTile>, ()> {
        if shown.is_empty() {
            return Err(());
        }
        let max_side = self.composition.max_texture_side() as i32;
        let in_raster = shown.x >= 0
            && shown.y >= 0
            && shown.x + shown.width <= raster.width
            && shown.y + shown.height <= raster.height;
        let bytes = shown.width as u64 * shown.height as u64 * 4;
        if !in_raster || shown.width > max_side || shown.height > max_side || bytes > MOST_TILE_PART_BYTES {
            return Ok(None);
        }
        let size = IntSize {
            width: shown.width,
            height: shown.height,
        };
        let Some(surface) = self.composition.create_tile_surface(size, &self.target) else {
            return Ok(None);
        };
        let Some(texture) = GpuComposition::texture_of(&surface) else {
            return Ok(None);
        };
        Ok(Some(NativeTile {
            surface,
            texture,
            part: Some(shown),
            raster,
        }))
    }

    /// Opens a native layer of the role under the current matrix and clip, where the painter knows its bounds and the
    /// renderer takes the clip that it is drawn through. Answers the level that its items draw into, or None
    /// where it holds no pixels, so that nothing inside draws. Changes nothing where it fails.
    fn open_layer(
        &mut self,
        layer: &ReplayLayer,
        filter: Option<LayerFilter>,
        role: LayerRole,
        row: usize,
    ) -> Result<Option<Level>, LayerFallback> {
        self.open_layer_with_bounds(layer, filter, role, row, None)
    }

    /// As `open_layer()`, with the bounds of a layer without a filter where they are known already.
    fn open_layer_with_bounds(
        &mut self,
        layer: &ReplayLayer,
        filter: Option<LayerFilter>,
        role: LayerRole,
        row: usize,
        known_bounds: Option<Edges>,
    ) -> Result<Option<Level>, LayerFallback> {
        let filter = match filter {
            Some(LayerFilter {
                graph,
                space: Some(space),
            }) => return self.open_layer_in_space(layer, graph, space, role, row),
            Some(LayerFilter { graph, space: None }) => Some(graph),
            None => None,
        };
        // The GPU draws the layer into its parent within the bounds of the layer, which only stands for the clip that
        // the layer is drawn through where that clip is one rect. The layer of a filter holds what the filter reads to
        // give its result within the clip.
        // NB: Skia clips the layer of a filter to what the filter reads, within the content bounds.
        let bounds = match &filter {
            None if known_bounds.is_some() => known_bounds.unwrap_or(Edges::EMPTY),
            Some(graph) => {
                canvas_state::layer_bounds(layer, self.clip.bounds, &normalized_perspective(&self.matrix), |clip| {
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
                })
            }
            None => canvas_state::layer_bounds(layer, self.clip.bounds, &normalized_perspective(&self.matrix), Some),
        };
        // Under a clip that is not one rect, the layer is composited through the clip, which the renderer must take.
        let mut through_clip = false;
        if !bounds.is_empty() && !self.clip.whole {
            match self.native_placement() {
                Ok(placement) => through_clip = placement.clip.is_some(),
                Err(reason) => {
                    self.counters.clip_fallbacks[reason as usize] += 1;
                    return Err(LayerFallback::ClipNotRect);
                }
            }
        }
        // The texture of the layer holds its bounds, which can reach past the target, as those of a filter do.
        let content = canvas_state::layer_content_bounds(&self.matrix, layer);
        // A filter that reads no source, as a flood alone, draws within the clip whatever the layer holds. Skia makes
        // such a layer empty, and the texture of the layer is then one transparent pixel that the filter goes through.
        let without_source = filter.as_ref().is_some_and(|graph| {
            graph.draws_without_source() && graph.skia_source_rect([0, 0, 1, 1]).is_none() && layer.opacity > 0.0
        });
        let clip = self.clip.bounds;
        let texture_bounds = if bounds.is_empty() && without_source && !clip.is_empty() {
            IntRect::new(clip.left, clip.top, 1, 1)
        } else {
            bounds.to_int_rect()
        };
        let part = if texture_bounds.is_empty() {
            None
        } else {
            let part = self.layer_part(texture_bounds, content, layer);
            if filter.is_some() && Self::layer_exceeds_memory(part, self.composition.largest_paint_layer()) {
                self.counters.layers_over_memory_limit += 1;
                return self.open_layer_with_bounds(layer, None, role, row, known_bounds);
            }
            Some(part.ok_or(LayerFallback::LayerTooLarge)?)
        };
        let Some(part) = part else {
            // Skia makes no layer, and empties the clip, so nothing inside draws.
            self.counters.empty_layers += 1;
            return Ok(None);
        };
        self.open_native_layer(texture_bounds, part, layer, through_clip, filter, None, role, row);
        Ok(Some(Level {
            bounds: bounds.intersected(Edges::of(part.0)),
            to_space: self.to_space,
            mask_rect: None,
            serial: self.next_serial(),
        }))
    }

    /// As `open_layer()`, for a layer with a filter whose pixels are in a space of their own, see `LayerSpace`.
    fn open_layer_in_space(
        &mut self,
        layer: &ReplayLayer,
        graph: OwnedGraph,
        space: LayerSpace,
        role: LayerRole,
        row: usize,
    ) -> Result<Option<Level>, LayerFallback> {
        let matrix = space.matrix();
        let clip = space.edges_in_space(self.clip.bounds);
        let reads = |clip: Edges| {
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
        };
        let bounds = if self.clip.bounds.is_empty() {
            Edges::EMPTY
        } else {
            canvas_state::layer_bounds(layer, clip, &matrix, reads)
        };
        let mut through_clip = false;
        if !bounds.is_empty() && !self.clip.whole {
            match self.native_placement() {
                Ok(placement) => through_clip = placement.clip.is_some(),
                Err(reason) => {
                    self.counters.clip_fallbacks[reason as usize] += 1;
                    return Err(LayerFallback::ClipNotRect);
                }
            }
        }
        let content = layer
            .content_bounds
            .has_value
            .then(|| canvas_state::content_bounds_under(&matrix, layer))
            .flatten();
        // As in `open_layer()`, a filter that reads no source filters one transparent pixel.
        let without_source = graph.draws_without_source();
        let reads_no_source = without_source && graph.skia_source_rect([0, 0, 1, 1]).is_none() && layer.opacity > 0.0;
        let texture_bounds = if bounds.is_empty() && reads_no_source && !clip.is_empty() {
            IntRect::new(clip.left, clip.top, 1, 1)
        } else {
            bounds.to_int_rect()
        };
        // The result of the filter can reach as far from the pixels of the layer as the filter moves or spreads them,
        // and only matters within the clip.
        let output = if without_source {
            clip
        } else {
            let (reach_x, reach_y) = graph.largest_reach();
            let reach = |edge: i32, by: i64| {
                (i64::from(edge) + by).clamp(i64::from(i32::MIN / 4), i64::from(i32::MAX / 4)) as i32
            };
            let held = Edges::of(texture_bounds);
            Edges {
                left: reach(held.left, -reach_x),
                top: reach(held.top, -reach_y),
                right: reach(held.right, reach_x),
                bottom: reach(held.bottom, reach_y),
            }
            .intersected(clip)
        };
        let part = if texture_bounds.is_empty() || output.is_empty() {
            None
        } else {
            let part = self.layer_part(texture_bounds, content, layer);
            let limit = self.composition.largest_paint_layer();
            if Self::layer_exceeds_memory(part, limit) || !self.filter_part_fits(output.to_int_rect(), limit) {
                self.counters.layers_over_memory_limit += 1;
                return self.open_layer(layer, None, role, row);
            }
            Some(part.ok_or(LayerFallback::LayerTooLarge)?)
        };
        let Some(part) = part else {
            self.counters.empty_layers += 1;
            return Ok(None);
        };
        self.open_native_layer(
            texture_bounds,
            part,
            layer,
            through_clip,
            Some(graph),
            Some((space, output.to_int_rect())),
            role,
            row,
        );
        Ok(Some(Level {
            bounds: bounds.intersected(Edges::of(part.0)),
            to_space: Some(canvas_state::space_inside(
                &LayerSpace::as_matrix(space.to_space),
                self.to_space.as_ref(),
            )),
            mask_rect: None,
            serial: self.next_serial(),
        }))
    }

    /// Takes a layer with a backdrop filter and an opacity, a blend mode or a filter. Skia starts the pixels of such a
    /// layer with the filtered backdrop inside the region, and draws the layer into its parent with its effects. The
    /// GPU opens a native layer, whose texture starts with the backdrop filter of the texture of the parent, see
    /// `BackdropFilter::source`.
    fn open_backdrop_layer(&mut self, layer: &ReplayLayer, row: usize) -> Result<Option<Level>, LayerFallback> {
        let projected = MatrixClass::of(&self.matrix) == MatrixClass::Perspective;
        let graph = if projected {
            self.projected_backdrop_graph(layer)?
        } else {
            self.backdrop_graph(layer)?
        };
        let filter = self.layer_filter(layer)?;
        // The texture of the layer starts with the backdrop in pixels of the target.
        if filter.as_ref().is_some_and(|filter| filter.space.is_some()) {
            return Err(LayerFallback::FilterMatrix);
        }
        let (rect, radii, _) = native_clips::mapped_rounded_rect(
            &self.matrix,
            to_gpu_rect(layer.backdrop_region.to_float()),
            native_clips::radii_of(layer.backdrop_corner_radii),
        );
        // Under perspective, the region clips the filtered backdrop as it projects.
        let projected_region = if projected {
            let region = ClipElement::Rect {
                clip: ReplayClip {
                    rect: layer.backdrop_region.to_float(),
                    corner_radii: layer.backdrop_corner_radii,
                    mode: ClipMode::Intersect,
                },
                matrix: self.matrix,
            };
            let max_texture_side = self.composition.max_texture_side();
            let placement = native_clips::chain_clip(
                self.clip.bounds,
                std::slice::from_ref(&region),
                &mut self.composition.coverages().borrow_mut(),
                max_texture_side,
            )
            .placement;
            Some(placement.map_err(|reason| {
                self.counters.clip_fallbacks[reason as usize] += 1;
                LayerFallback::ClipNotRect
            })?)
        } else {
            None
        };
        // Inside a native layer, Skia reads the backdrop from the pixels of the layer alone.
        let backdrop = self.backdrop_bounds();
        // NB: Skia sizes such a layer by the clip, without content bounds.
        let plain = ReplayLayer {
            backdrop_filter_bytes: std::ptr::null(),
            backdrop_filter_bytes_size: 0,
            content_bounds: Default::default(),
            ..*layer
        };
        // The backdrop is what the parent holds up to here.
        if !self.queue_open_lists() {
            return Err(LayerFallback::LayerTooLarge);
        }
        let (parent, parent_rect) = self.current_target_texture().ok_or(LayerFallback::LayerTooLarge)?;
        let Some(level) = self.open_layer(&plain, filter, LayerRole::Content, row)? else {
            // The layer empties the clip, and nothing inside draws.
            return Ok(None);
        };
        let held = self.layers.last().expect("the layer is open").bounds;
        let (placement, region) = match projected_region {
            Some(placement) => {
                let scissor = placement.scissor.intersected(held);
                let region = RoundedRect {
                    rect: to_gpu_rect(scissor.to_float()),
                    radii: Default::default(),
                };
                (
                    Placement {
                        scissor,
                        clip: placement.clip,
                    },
                    region,
                )
            }
            None => (Placement::rect(held), RoundedRect { rect, radii }),
        };
        current(&mut self.lists).push_filter(
            &placement,
            FilterDraw {
                graph,
                kind: FilterDrawKind::Backdrop {
                    region,
                    base_color: GpuColor::from_argb(layer.backdrop_base_color.0),
                    backdrop,
                    source: Some((parent, parent_rect.x, parent_rect.y)),
                },
            },
        );
        self.counters.native_backdrops += 1;
        Ok(Some(level))
    }

    /// The pixels that a backdrop filter reads: those of the innermost layer, also of one drawn in place, or None for
    /// all of the target.
    fn backdrop_bounds(&self) -> Option<IntRect> {
        self.layers
            .last()
            .map(|native| native.layer_bounds)
            .or(self.layer_in_place)
    }

    /// The graph of the backdrop filter of a layer, in pixels of the target.
    fn backdrop_graph(&self, layer: &ReplayLayer) -> Result<OwnedGraph, LayerFallback> {
        // Inside a layer with a space of its own, the edge of the blur is not in pixels of the target.
        if self.in_space_of_layer() {
            return Err(LayerFallback::FilterMatrix);
        }
        let space = self.filter_space().ok_or(LayerFallback::FilterMatrix)?;
        // A blur() mirrors at the edge that the replay gives, mapped and rounded out to the pixels it touches, and cut to
        // the target, as the player gives it to Skia. Where no pixel of the target is left, the player gives Skia an
        // empty edge, and Skia was measured to blur nothing then: the filtered backdrop is transparent, and the backdrop
        // stays as it is. An empty crop gives the same result in the renderer.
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
                Some(Rect::new(0.0, 0.0, 0.0, 0.0))
            } else {
                Some(to_gpu_rect(rounded.to_int_rect().to_float()))
            }
        } else {
            None
        };
        self.backdrop_graph_in(layer, space, edge)
    }

    /// The graph of the backdrop filter of a layer in the space, whose blurs mirror at the edge, in pixels of the space.
    fn backdrop_graph_in(
        &self,
        layer: &ReplayLayer,
        space: FilterSpace,
        edge: Option<Rect>,
    ) -> Result<OwnedGraph, LayerFallback> {
        // SAFETY: The bytes are in what the paint source borrows, as its tree or its records, until the paint ends.
        let bytes = unsafe { ak::slice_from_raw_parts(layer.backdrop_filter_bytes, layer.backdrop_filter_bytes_size) };
        let filter = GfxFilter::deserialize(bytes).ok_or(LayerFallback::FilterGraph)?;
        let image = |frame_id| self.image_frame_texture(frame_id).ok();
        let graph = filter_graphs::graph_of(&filter, space, edge, &image).ok_or(LayerFallback::FilterGraph)?;
        if graph.largest_sigma().is_nan() || graph.largest_sigma() > filter_graphs::LARGEST_MEASURED_SIGMA {
            return Err(LayerFallback::FilterLargeBlur);
        }
        Ok(graph)
    }

    /// Draws the backdrop filter of a layer without other effects in place: Skia draws the filtered backdrop over the
    /// backdrop inside the region, through the clip, and the content of the layer draws over that as without a layer.
    /// `chain` is the base of the clip of the layer and its clips, outermost first.
    fn draw_backdrop(&mut self, layer: &ReplayLayer, chain: (Edges, &[ClipElement<'_>])) -> Result<(), LayerFallback> {
        if self.filter_space().is_none() {
            return self.draw_turned_backdrop(layer, chain);
        }
        let graph = self.backdrop_graph(layer)?;
        // Inside a native layer, Skia reads the backdrop from the pixels of the layer alone.
        let backdrop = self.backdrop_bounds();
        let state = self.canvas_state();
        let placement = self.placement(&state).map_err(|_| LayerFallback::ClipNotRect)?;
        if placement.scissor.is_empty() {
            return Ok(());
        }
        let region = layer.backdrop_region;
        let (rect, radii, _) = native_clips::mapped_rounded_rect(
            &self.matrix,
            to_gpu_rect(region.to_float()),
            native_clips::radii_of(layer.backdrop_corner_radii),
        );
        if !self.make_room(&placement, &NativeDraw::Images) {
            return Err(LayerFallback::LayerTooLarge);
        }
        current(&mut self.lists).push_filter(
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
        Ok(())
    }

    /// Draws the backdrop filter of a layer in place under a matrix that does more than scale by positive factors and
    /// translate. As the player, the region clips the filtered backdrop in pixels of the target. A graph that changes
    /// each pixel alone filters the backdrop in pixels of the target. Other graphs filter it in a space of its own, see
    /// `LayerSpace`, as Skia was measured to: the backdrop is drawn into that space with bilinear filtering, filtered
    /// there, and drawn back.
    fn draw_turned_backdrop(
        &mut self,
        layer: &ReplayLayer,
        (base, chain): (Edges, &[ClipElement<'_>]),
    ) -> Result<(), LayerFallback> {
        if self.in_space_of_layer() {
            return Err(LayerFallback::FilterMatrix);
        }
        let region = ClipElement::Rect {
            clip: ReplayClip {
                rect: layer.backdrop_region.to_float(),
                corner_radii: layer.backdrop_corner_radii,
                mode: ClipMode::Intersect,
            },
            matrix: self.matrix,
        };
        let mut elements: Vec<ClipElement<'_>> = chain.iter().map(ClipElement::copy).collect();
        elements.push(region);
        let max_texture_side = self.composition.max_texture_side();
        let placement = native_clips::chain_clip(
            base,
            &elements,
            &mut self.composition.coverages().borrow_mut(),
            max_texture_side,
        )
        .placement;
        let placement = placement.map_err(|reason| {
            self.counters.clip_fallbacks[reason as usize] += 1;
            LayerFallback::ClipNotRect
        })?;
        if placement.scissor.is_empty() {
            return Ok(());
        }
        // Inside a native layer, Skia reads the backdrop from the pixels of the layer alone.
        let backdrop = self.backdrop_bounds();
        let base_color = GpuColor::from_argb(layer.backdrop_base_color.0);
        let matrix = normalized_perspective(&self.matrix);
        let pointwise = self
            .backdrop_graph_in(layer, FilterSpace::PIXELS, None)
            .ok()
            .filter(OwnedGraph::is_pointwise);
        // Under perspective, other graphs filter the backdrop in pixels of the target too, see
        // `projected_backdrop_graph()`.
        let graph = match pointwise {
            Some(graph) => Some(graph),
            None if MatrixClass::of(&matrix) == MatrixClass::Perspective => Some(self.projected_backdrop_graph(layer)?),
            None => None,
        };
        if let Some(graph) = graph {
            if !self.make_room(&placement, &NativeDraw::Images) {
                return Err(LayerFallback::LayerTooLarge);
            }
            current(&mut self.lists).push_filter(
                &placement,
                FilterDraw {
                    graph,
                    kind: FilterDrawKind::Backdrop {
                        region: RoundedRect {
                            rect: to_gpu_rect(placement.scissor.to_float()),
                            radii: Default::default(),
                        },
                        base_color,
                        backdrop,
                        source: None,
                    },
                },
            );
            return Ok(());
        }
        let space = LayerSpace::of(&matrix).ok_or(LayerFallback::FilterMatrix)?;
        let edge = if layer.backdrop_blur_edge.has_value {
            Some(self.turned_blur_edge(&matrix, layer.backdrop_blur_edge.value, &space)?)
        } else {
            None
        };
        let graph = self.backdrop_graph_in(layer, space.filter_space(), edge)?;
        // The region in pixels of the space, with a margin, so that every pixel that the clip of the region touches in
        // the target reads filtered pixels.
        let region = layer.backdrop_region.to_float();
        let region = canvas_state::round_out([
            region.x * space.scale_x,
            region.y * space.scale_y,
            (region.x + region.width) * space.scale_x,
            (region.y + region.height) * space.scale_y,
        ]);
        let clip = space.edges_in_space(Edges::of(placement.scissor));
        let output = region.intersected(clip);
        if output.is_empty() {
            return Ok(());
        }
        let output = output.to_int_rect().inflated(4, 4);
        let edges = Edges::of(output);
        let needed = graph
            .skia_source_rect([edges.left, edges.top, edges.right, edges.bottom].map(i64::from))
            .map(|rect| {
                let [left, top, right, bottom] =
                    rect.map(|edge| edge.clamp(i64::from(i32::MIN / 4), i64::from(i32::MAX / 4)) as i32);
                Edges {
                    left,
                    top,
                    right,
                    bottom,
                }
            })
            .unwrap_or(Edges::EMPTY);
        // The backdrop is what the parent holds up to here.
        if !self.queue_open_lists() {
            return Err(LayerFallback::LayerTooLarge);
        }
        let (parent, parent_rect) = self.current_target_texture().ok_or(LayerFallback::LayerTooLarge)?;
        let held = backdrop.unwrap_or(parent_rect).intersected(parent_rect);
        let source = needed.intersected(space.edges_in_space(Edges::of(held)));
        let source = if source.is_empty() {
            IntRect::new(output.x, output.y, 1, 1)
        } else {
            source.to_int_rect()
        };
        let limit = self.composition.largest_paint_layer();
        if !self.filter_part_fits(source, limit) || !self.filter_part_fits(output, limit) {
            self.counters.layers_over_memory_limit += 1;
            return Ok(());
        }
        let (backdrop_texture, backdrop_part) = self.take_layer_part(source).ok_or(LayerFallback::LayerTooLarge)?;
        let Some((filtered, filtered_part)) = self.take_layer_part(output) else {
            self.composition.spare_texture(backdrop_texture);
            return Err(LayerFallback::LayerTooLarge);
        };
        let mut list = DrawList::of_part(backdrop_texture.clone(), backdrop_part);
        list.draws.push(ListedDraw::Clear);
        if !held.is_empty() {
            list.push(
                &Placement::rect(source),
                ListedDraw::Texture(Box::new(TextureDraw {
                    texture: parent,
                    source: to_gpu_rect(held.translated(-parent_rect.x, -parent_rect.y).to_float()),
                    destination: to_gpu_rect(held.to_float()),
                    transform: Transform {
                        elements: LayerSpace::as_matrix(space.to_space).elements,
                    },
                    filter: Filter::Bilinear,
                    opacity: 1.0,
                    blend_mode: BlendMode::SourceOver,
                    opaque: false,
                })),
            );
        }
        self.queue(list);
        let mut list = DrawList::of_part(filtered.clone(), filtered_part);
        list.draws.push(ListedDraw::Clear);
        list.push_filter(
            &Placement::rect(output),
            FilterDraw {
                graph,
                kind: FilterDrawKind::Backdrop {
                    region: RoundedRect {
                        rect: to_gpu_rect(output.to_float()),
                        radii: Default::default(),
                    },
                    base_color,
                    backdrop: None,
                    source: Some((backdrop_texture.clone(), backdrop_part.x, backdrop_part.y)),
                },
            },
        );
        list.textures_to_release.push(backdrop_texture);
        self.queue(list);
        if !self.make_room(&placement, &NativeDraw::Images) {
            self.composition.spare_texture(filtered);
            return Err(LayerFallback::LayerTooLarge);
        }
        let parent = current(&mut self.lists);
        parent.push(
            &placement,
            ListedDraw::Texture(Box::new(TextureDraw {
                texture: filtered.clone(),
                source: to_gpu_rect(output.translated(-filtered_part.x, -filtered_part.y).to_float()),
                destination: to_gpu_rect(output.to_float()),
                transform: Transform {
                    elements: LayerSpace::as_matrix(space.to_parent).elements,
                },
                filter: Filter::Bilinear,
                opacity: 1.0,
                blend_mode: BlendMode::SourceOver,
                opaque: false,
            })),
        );
        if self.release_after_current([filtered], true) {
            Ok(())
        } else {
            Err(LayerFallback::LayerTooLarge)
        }
    }

    /// The graph of the backdrop filter of a layer under perspective, in pixels of the target: its parameters scale as the
    /// projection scales a unit at the middle of the region, see `projected_filter_space()`, and its blurs mirror at the
    /// edge of the replay as it projects, cut to the target. The perspective of a blur of the backdrop is not kept.
    fn projected_backdrop_graph(&self, layer: &ReplayLayer) -> Result<OwnedGraph, LayerFallback> {
        let space = self
            .projected_filter_space(layer.backdrop_region.to_float())
            .ok_or(LayerFallback::FilterMatrix)?;
        let edge = layer.backdrop_blur_edge.has_value.then(|| {
            let edge = layer.backdrop_blur_edge.value;
            let mapped = canvas_state::map_rect_4x4(
                &self.matrix,
                [edge.x, edge.y, edge.x + edge.width, edge.y + edge.height],
            );
            let target = Edges::of(gpu_composition::rect_of_size(self.size));
            let rounded = if mapped[0] < mapped[2] && mapped[1] < mapped[3] {
                canvas_state::round_out(mapped).intersected(target)
            } else {
                Edges::EMPTY
            };
            if rounded.is_empty() {
                Rect::new(0.0, 0.0, 0.0, 0.0)
            } else {
                to_gpu_rect(rounded.to_int_rect().to_float())
            }
        });
        self.backdrop_graph_in(layer, space, edge)
    }

    /// How the parameters of a filter map into pixels of the target near the middle of a rect, under a matrix with
    /// perspective: by the mean of the lengths that the projection gives to the units there, without a turn, as the
    /// renderer scales the blur of a shadow under perspective. None where the middle is not in front of the viewer.
    fn projected_filter_space(&self, rect: FloatRect) -> Option<FilterSpace> {
        let m = self.matrix.elements.map(|row| row.map(f64::from));
        let (x, y) = (
            f64::from(rect.x) + f64::from(rect.width) / 2.0,
            f64::from(rect.y) + f64::from(rect.height) / 2.0,
        );
        let w = m[3][0] * x + m[3][1] * y + m[3][3];
        if w.is_nan() || w <= 0.0 {
            return None;
        }
        let target_x = (m[0][0] * x + m[0][1] * y + m[0][3]) / w;
        let target_y = (m[1][0] * x + m[1][1] * y + m[1][3]) / w;
        // The Jacobian of the projection at the middle.
        let a = (m[0][0] - target_x * m[3][0]) / w;
        let b = (m[0][1] - target_x * m[3][1]) / w;
        let c = (m[1][0] - target_y * m[3][0]) / w;
        let d = (m[1][1] - target_y * m[3][1]) / w;
        let scale = (a * d - b * c).abs().sqrt();
        (scale > 0.0 && scale.is_finite()).then_some(FilterSpace {
            scale_x: scale as f32,
            scale_y: scale as f32,
            axes: [1.0, 0.0, 0.0, 1.0],
            translate_x: (target_x - scale * x) as f32,
            translate_y: (target_y - scale * y) as f32,
        })
    }

    /// The edge where a blur of the backdrop filter of a turned or skewed box mirrors, in pixels of its space, as the
    /// player gives it to Skia: the edge of the replay cut to the bounds of the target mapped back to the box, made a
    /// pixel larger on each side where it is thinner than two pixels. Empty where it leaves nothing.
    fn turned_blur_edge(
        &self,
        matrix: &FloatMatrix4x4,
        edge: FloatRect,
        space: &LayerSpace,
    ) -> Result<Rect, LayerFallback> {
        let m = &matrix.elements;
        let (a, b, c, d, e, f) = (m[0][0], m[1][0], m[0][1], m[1][1], m[0][3], m[1][3]);
        let determinant = a * d - b * c;
        let finite = [edge.x, edge.y, edge.width, edge.height]
            .iter()
            .all(|value| value.is_finite());
        if !(finite && determinant.is_finite() && determinant != 0.0) {
            return Err(LayerFallback::BackdropEdge);
        }
        let inverse = |x: f32, y: f32| {
            let (x, y) = (x - e, y - f);
            ((d * x - c * y) / determinant, (a * y - b * x) / determinant)
        };
        let (width, height) = (self.size.width as f32, self.size.height as f32);
        let corners = [(0.0, 0.0), (width, 0.0), (0.0, height), (width, height)].map(|(x, y)| inverse(x, y));
        let surface_left = corners.iter().map(|corner| corner.0).fold(f32::INFINITY, f32::min);
        let surface_top = corners.iter().map(|corner| corner.1).fold(f32::INFINITY, f32::min);
        let surface_right = corners.iter().map(|corner| corner.0).fold(f32::NEG_INFINITY, f32::max);
        let surface_bottom = corners.iter().map(|corner| corner.1).fold(f32::NEG_INFINITY, f32::max);
        let mut left = edge.x.max(surface_left);
        let mut top = edge.y.max(surface_top);
        let mut right = (edge.x + edge.width).min(surface_right);
        let mut bottom = (edge.y + edge.height).min(surface_bottom);
        if !(left < right && top < bottom) {
            return Ok(Rect::new(0.0, 0.0, 0.0, 0.0));
        }
        // The smallest length that the matrix gives to a unit vector.
        let sum = a * a + b * b + c * c + d * d;
        let smallest = ((sum - (sum * sum - 4.0 * determinant * determinant).max(0.0).sqrt()) / 2.0)
            .max(0.0)
            .sqrt();
        if smallest > 0.0 {
            let pixel = 1.0 / smallest;
            if right - left < 2.0 * pixel {
                (left, right) = (left - pixel, right + pixel);
            }
            if bottom - top < 2.0 * pixel {
                (top, bottom) = (top - pixel, bottom + pixel);
            }
        }
        Ok(Rect::new(
            left * space.scale_x,
            top * space.scale_y,
            (right - left) * space.scale_x,
            (bottom - top) * space.scale_y,
        ))
    }

    /// The filter of a layer, where the layer has one. Fails where the renderer does not draw it as Skia does.
    fn layer_filter(&self, layer: &ReplayLayer) -> Result<Option<LayerFilter>, LayerFallback> {
        if layer.filter_bytes_size == 0 {
            return Ok(None);
        }
        let filter = filter_of_layer(layer).ok_or(LayerFallback::FilterGraph)?;
        let image = |frame_id| self.image_frame_texture(frame_id).ok();
        let checked = |graph: OwnedGraph, space: Option<LayerSpace>| {
            if graph.largest_sigma().is_nan() || graph.largest_sigma() > filter_graphs::LARGEST_MEASURED_SIGMA {
                return Err(LayerFallback::FilterLargeBlur);
            }
            Ok(Some(LayerFilter { graph, space }))
        };
        if let Some(space) = self.filter_space() {
            let graph = filter_graphs::graph_of(&filter, space, None, &image).ok_or(LayerFallback::FilterGraph)?;
            return checked(graph, None);
        }
        if let Some(graph) = self
            .turned_filter_space()
            .and_then(|space| filter_graphs::graph_of(&filter, space, None, &image))
        {
            return checked(graph, None);
        }
        // A graph that changes each pixel by itself alone gives the same pixels in any space, so it filters the pixels of
        // the target under any matrix.
        if let Some(graph) =
            filter_graphs::graph_of(&filter, FilterSpace::PIXELS, None, &image).filter(OwnedGraph::is_pointwise)
        {
            return Ok(Some(LayerFilter { graph, space: None }));
        }
        // Other graphs filter the pixels of the layer in a space of its own.
        let matrix = normalized_perspective(&self.matrix);
        if MatrixClass::of(&matrix) == MatrixClass::Perspective {
            return Err(LayerFallback::FilterMatrix);
        }
        let space = LayerSpace::of(&matrix).ok_or(LayerFallback::FilterMatrix)?;
        let graph =
            filter_graphs::graph_of(&filter, space.filter_space(), None, &image).ok_or(LayerFallback::FilterMatrix)?;
        checked(graph, Some(space))
    }

    /// How the parameters of a filter map into pixels of the target now, where the matrix only scales by positive
    /// factors and translates.
    fn filter_space(&self) -> Option<FilterSpace> {
        let matrix = normalized_perspective(&self.matrix);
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
        let matrix = normalized_perspective(&self.matrix);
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

    /// Decides the part and the pixels of the layer that it holds, or None where a texture cannot hold them.
    /// Where the layer draws nothing outside its content bounds, the part holds only those pixels.
    fn layer_part(&self, bounds: IntRect, content: Option<Edges>, layer: &ReplayLayer) -> Option<(IntRect, LayerPart)> {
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
        Some((held, self.composition.layer_part(held, self.size)?))
    }

    fn layer_exceeds_memory(part: Option<(IntRect, LayerPart)>, limit: u64) -> bool {
        part.is_none_or(|(_, part)| part.memory_bytes() > limit)
    }

    fn filter_part_fits(&self, bounds: IntRect, limit: u64) -> bool {
        self.composition
            .layer_part(bounds, self.size)
            .is_some_and(|part| part.memory_bytes() <= limit)
    }

    /// Opens a layer and its draw list for the part decided by `layer_part()`. The list takes its texture at first use.
    #[allow(clippy::too_many_arguments)]
    fn open_native_layer(
        &mut self,
        bounds: IntRect,
        (held, part): (IntRect, LayerPart),
        layer: &ReplayLayer,
        through_clip: bool,
        filter: Option<OwnedGraph>,
        space: Option<(LayerSpace, IntRect)>,
        role: LayerRole,
        row: usize,
    ) {
        self.counters.native_layers += 1;
        self.counters.layers_through_clips += u64::from(through_clip);
        let blend_mode = shape_draws::blend_mode_of_operator(layer.blend_mode);
        let mut list = DrawList::of_layer(part, row);
        list.draws.push(ListedDraw::Clear);
        self.lists.push(list);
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
            bounds: held,
            layer_bounds,
            opacity,
            blend_mode,
            filter,
            role,
            mask: None,
            masked_out: false,
            through_clip,
            space,
            flat: false,
        });
    }

    /// Closes a native layer as its role and effects say. A layer without effects can move its draw into its parent
    /// unless the painter keeps the texture, see `DrawList::move_into()`.
    fn close_layer(&mut self, mut layer: NativeLayer, kept: Option<u32>) {
        let mut list = self.lists.pop().expect("a native layer has a list of its own");
        // A layer that holds no pixels, or whose mask leaves none, changes nothing in its parent where its effects
        // keep the pixels below transparent ones. So it gets no render and no composite. The same holds for the mask of
        // a layer that holds no pixels.
        let holds_nothing = !list.drew || layer.masked_out;
        let below_holds_nothing =
            matches!(layer.role, LayerRole::Mask(_)) && self.lists.last().is_some_and(|below| !below.drew);
        let changes_nothing = match layer.role {
            LayerRole::Mask(_) => below_holds_nothing,
            LayerRole::Content => {
                holds_nothing
                    && keeps_destination_under_transparent(layer.blend_mode)
                    && !layer.filter.as_ref().is_some_and(OwnedGraph::draws_without_source)
            }
        };
        if changes_nothing || (holds_nothing && matches!(layer.role, LayerRole::Mask(_))) {
            self.counters.layers_without_pixels += 1;
            let mut textures = list.did_render();
            textures.extend(list.target_texture().cloned());
            textures.extend(layer.mask.map(|mask| mask.texture));
            if let (LayerRole::Mask(_), Some(below)) = (layer.role, self.layers.last_mut()) {
                below.masked_out = true;
            }
            for texture in textures {
                self.composition.spare_texture(texture);
            }
            return;
        }
        if layer.masked_out {
            // The mask leaves no pixel, so the layer goes into its parent transparent.
            list.draws.clear();
            list.draws.push(ListedDraw::Clear);
        }
        let kept = kept.filter(|_| {
            if layer.filter.is_some() || layer.mask.is_some() || layer.space.is_some() || layer.masked_out {
                return false;
            }
            let kept_bytes: u64 = self.kept_layers.iter().map(|kept| kept.texture.memory_bytes()).sum();
            kept_bytes + list.target_bytes() <= MOST_KEPT_LAYER_BYTES
        });
        // A layer that goes into its parent with source-over and an opacity of 1 changes nothing where its one draw
        // blends with source-over: the draw goes into the parent.
        if kept.is_none() && layer.allows_draw_to_move() {
            let placement = self.layer_placement(&layer);
            let budget = self.composition.list_budget();
            let parent = current(&mut self.lists);
            if !placement.scissor.is_empty() && list.move_into(parent, &placement, &budget) {
                if let Some(texture) = list.target_texture() {
                    self.composition.spare_texture(texture.clone());
                }
                self.counters.layers_drawn_in_parent += 1;
                self.release_after_current([], true);
                return;
            }
        }
        let mut origin = (list.part.x, list.part.y);
        let Some(mut texture) = self.queue_layer(list) else {
            if let Some(mask) = layer.mask {
                self.composition.spare_texture(mask.texture);
            }
            return;
        };
        if let LayerRole::Mask(kind) = layer.role {
            // The layer below takes the mask, and multiplies its pixels by it when it closes.
            let mask = LayerMask { texture, origin, kind };
            match self.layers.last_mut() {
                Some(below) => below.mask = Some(mask),
                None => self.composition.spare_texture(mask.texture),
            }
            return;
        }
        let (x, y) = origin;
        let source = layer.bounds.translated(-x, -y);
        if let Some(mask) = layer.mask.take() {
            let masked = MaskedTextureDraw {
                texture: texture.clone(),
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
                let parent = current(&mut self.lists);
                let reads = !placement.scissor.is_empty() && layer.opacity > 0.0;
                if reads {
                    let draw = MaskedTextureDraw {
                        opacity: layer.opacity,
                        ..masked
                    };
                    parent.push(&placement, ListedDraw::MaskedTexture(Box::new(draw)));
                }
                self.release_after_current([texture, mask.texture], reads);
                return;
            }
            // The masked pixels go into a texture of their own, which goes into the parent with the effects.
            let Some((masked_texture, part)) = self.take_layer_part(layer.bounds) else {
                self.release_after_current([texture, mask.texture], false);
                return;
            };
            let mut list = DrawList::of_part(masked_texture.clone(), part);
            list.draws.push(ListedDraw::Clear);
            list.push(
                &Placement::rect(layer.bounds),
                ListedDraw::MaskedTexture(Box::new(masked)),
            );
            list.textures_to_release
                .push(std::mem::replace(&mut texture, masked_texture));
            list.textures_to_release.push(mask.texture);
            self.queue(list);
            origin = (part.x, part.y);
        }
        let (x, y) = origin;
        let source = layer.bounds.translated(-x, -y);
        if let Some((space, output)) = layer.space
            && let Some(graph) = layer.filter.take()
        {
            self.close_layer_in_space(layer, texture, graph, space, output, source);
            return;
        }
        // The layer goes through the clip that it was pushed under, which the save stack holds again.
        if let Some(graph) = layer.filter {
            // What the filter draws can reach past the layer, within the clip.
            let placement = self
                .native_placement()
                .unwrap_or_else(|_| Placement::rect(layer.bounds));
            let parent = current(&mut self.lists);
            let reads = !placement.scissor.is_empty() && layer.opacity > 0.0;
            if reads {
                parent.push_filter(
                    &placement,
                    FilterDraw {
                        graph,
                        kind: FilterDrawKind::Filtered {
                            texture: texture.clone(),
                            source: to_gpu_int_rect(source),
                            x: layer.bounds.x,
                            y: layer.bounds.y,
                            opacity: layer.opacity,
                            blend_mode: layer.blend_mode,
                        },
                    },
                );
            }
            self.counters.native_filters += 1;
            self.release_after_current([texture], reads);
            return;
        }
        let placement = self.layer_placement(&layer);
        let parent = current(&mut self.lists);
        let reads = !layer.bounds.is_empty() && layer.opacity > 0.0;
        if reads {
            parent.push(
                &placement,
                ListedDraw::Texture(Box::new(TextureDraw {
                    texture: texture.clone(),
                    source: to_gpu_rect(source.to_float()),
                    destination: to_gpu_rect(layer.bounds.to_float()),
                    transform: Transform::IDENTITY,
                    filter: Filter::Nearest,
                    opacity: layer.opacity,
                    blend_mode: layer.blend_mode,
                    opaque: false,
                })),
            );
        }
        if let Some(offscreen) = kept {
            self.counters.kept_layers_drawn += 1;
            self.kept_layers.push(KeptLayer {
                offscreen,
                texture,
                bounds: layer.bounds,
                origin,
            });
        } else {
            self.release_after_current([texture], reads);
        }
    }

    /// Draws a layer whose pixels are in a space of their own into its parent: the filter runs in pixels of the space,
    /// into a texture of its own, which goes into the parent under the rest of the matrix, see `LayerSpace`, through the
    /// clip that the layer was pushed under.
    fn close_layer_in_space(
        &mut self,
        layer: NativeLayer,
        texture: Texture,
        graph: OwnedGraph,
        space: LayerSpace,
        output: IntRect,
        source: IntRect,
    ) {
        self.counters.native_filters += 1;
        if layer.opacity <= 0.0 {
            self.composition.spare_texture(texture);
            return;
        }
        let Some((filtered, part)) = self.take_layer_part(output) else {
            self.composition.spare_texture(texture);
            return;
        };
        let mut list = DrawList::of_part(filtered.clone(), part);
        list.draws.push(ListedDraw::Clear);
        list.push_filter(
            &Placement::rect(output),
            FilterDraw {
                graph,
                kind: FilterDrawKind::Filtered {
                    texture: texture.clone(),
                    source: to_gpu_int_rect(source),
                    x: layer.bounds.x,
                    y: layer.bounds.y,
                    opacity: 1.0,
                    blend_mode: BlendMode::SourceOver,
                },
            },
        );
        list.textures_to_release.push(texture);
        self.queue(list);
        let placement = self
            .native_placement()
            .unwrap_or_else(|_| Placement::rect(self.clip.bounds.to_int_rect()));
        let parent = current(&mut self.lists);
        let reads = !placement.scissor.is_empty();
        if reads {
            parent.push(
                &placement,
                ListedDraw::Texture(Box::new(TextureDraw {
                    texture: filtered.clone(),
                    source: to_gpu_rect(output.translated(-part.x, -part.y).to_float()),
                    destination: to_gpu_rect(output.to_float()),
                    transform: Transform {
                        elements: LayerSpace::as_matrix(space.to_parent).elements,
                    },
                    filter: Filter::Bilinear,
                    opacity: layer.opacity,
                    blend_mode: layer.blend_mode,
                    opaque: false,
                })),
            );
        }
        self.release_after_current([filtered], reads);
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
        let matrix = normalized_perspective(&self.matrix);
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

    /// The texture that the draws go to now, and the pixels of the target of the painter that it holds.
    fn current_target_texture(&mut self) -> Option<(Texture, IntRect)> {
        let target = self.lists.last()?.target.clone();
        match self.take_target(target) {
            Ok(texture) => {
                let list = self.lists.last_mut().expect("there is a target list");
                list.target = ListTarget::Texture(texture.clone());
                let part = list.part;
                let rect = IntRect::new(part.x, part.y, texture.width() as i32, texture.height() as i32);
                Some((texture, rect))
            }
            Err(row) => {
                self.give_up(GiveUp::Layer(LayerFallback::LayerTooLarge), row);
                None
            }
        }
    }
}

/// Planes under perspective that the painter draws flat, see flat_planes.rs.
impl<'a> GpuPainter<'a> {
    /// Draws flat the plane of `items[start]`, an item under perspective that the GPU could not draw through its matrix,
    /// for `reason`. The items after it that join the plane, see `joins_plane()`, are drawn with it, in order: their
    /// draws go into a texture in the space of the plane, which goes into the level as one image under the perspective,
    /// through the clip above the plane. The items before it in the plane keep their draws through the perspective,
    /// which are drawn before the image, so the order of all draws stays. Answers the index of the first item after the
    /// plane.
    fn flat_plane<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        items: &'p [Item<'p>],
        start: usize,
        (base, level): (u32, &Level),
        (reason, row): (GiveUp, usize),
        work: &mut PaintWork<'a, 'p>,
    ) -> usize {
        let first = &items[start];
        // NB: A layer of a part of a split 3D plane goes into its parent through the polygon of the part, which lies
        //     above its clips, see paint_data.rs.
        if is_on_polygon(data, first) {
            self.give_up(reason, row);
            return start + 1;
        }
        let matrix = canvas_state::mapped(level.to_space.as_ref(), &data.transforms[first.transform as usize]);
        let Some(plane) = Plane::of(&matrix) else {
            // A plane that is seen edge-on shows nothing.
            self.count_native(row, 1);
            return start + 1;
        };
        let into_plane = canvas_state::space_inside(&plane.to_plane(), level.to_space.as_ref());
        let above = clip_above_plane(data, first.clip, base, &into_plane);
        let mut end = start + 1;
        while end < items.len() && joins_plane(data, &items[end], base, &into_plane, above) {
            end += 1;
        }
        let run = &items[start..end];
        let clip = self.chain_clip(data, above, base, level);
        // The pixels around the clip too, so that the filters of the image at the edges of the clip read the plane.
        let edges = clip.bounds;
        let shown = [edges.left, edges.top, edges.right, edges.bottom].map(f64::from);
        let shown = [shown[0] - 2.0, shown[1] - 2.0, shown[2] + 2.0, shown[3] + 2.0];
        let part = if edges.is_empty() {
            Vec::new()
        } else {
            plane.visible_part(shown, self.plane_content_bounds(data, run, &into_plane))
        };
        let most_side = flat_planes::MOST_SIDE.min(self.composition.max_texture_side() as i32);
        let Some(raster) = plane.raster(&part, most_side, flat_planes::MOST_TEXELS) else {
            // No part of the plane is in front of the viewer within the clip.
            for item in run {
                self.count_native(row_of(&item.draw), 1);
            }
            return end;
        };
        self.counters.flat_planes += 1;
        // A part that a texture cannot hold at the scale of its near end, as one that comes near the viewer, goes in
        // bands of its distance, each at the scale of its own near end, see `Plane::bands()`.
        let bands = if raster.lowered { plane.bands(&part) } else { Vec::new() };
        let run = FlatRun {
            run: ItemRun {
                items: run,
                base,
                level: *level,
            },
            above,
            row,
        };
        if bands.is_empty() {
            self.draw_flat_part(data, run, raster, None, work);
        } else {
            self.draw_flat_bands(data, run, plane, bands.into_iter(), shown, work);
        }
        end
    }

    fn draw_flat_bands<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        run: FlatRun<'p>,
        plane: Plane,
        mut bands: std::vec::IntoIter<Band>,
        shown: [f64; 4],
        work: &mut PaintWork<'a, 'p>,
    ) {
        let most_side = flat_planes::MOST_SIDE.min(self.composition.max_texture_side() as i32);
        while let Some(band) = bands.next() {
            let Some(raster) = plane.raster(&band.part, most_side, flat_planes::MOST_TEXELS) else {
                continue;
            };
            self.counters.flat_plane_bands += 1;
            let region = plane.band_region(&band, shown);
            let start = work.len();
            self.draw_flat_part(data, run, raster, Some(region), work);
            if self.given_up.is_some() {
                return;
            }
            if work.len() != start {
                work.push(PaintTask::Resume(Box::new(move |painter, work| {
                    painter.draw_flat_bands(data, run, plane, bands, shown, work);
                })));
                return;
            }
        }
    }

    /// Draws the items of a flat plane into a texture of the raster, which goes into the level as one image under the
    /// perspective, through the clip above the plane, and only within `region` where it is given: a convex polygon in
    /// pixels of the level.
    fn draw_flat_part<'p>(
        &mut self,
        data: &'p PaintData<'p>,
        context: FlatRun<'p>,
        raster: FlatRaster,
        region: Option<Vec<[f64; 2]>>,
        work: &mut PaintWork<'a, 'p>,
    ) {
        let FlatRun { run, above, row } = context;
        let level = run.level;
        self.counters.flat_planes_lowered += u64::from(raster.lowered);
        let bounds = IntRect::new(0, 0, raster.width, raster.height);
        // Room around the texture, so that planes of sizes near this one take the same spare textures.
        let max_side = self.composition.max_texture_side() as i32;
        let room = |side: i32| (side.saturating_add(255) / 256 * 256).min(max_side);
        let room = IntSize {
            width: room(raster.width),
            height: room(raster.height),
        };
        let Some(part) = self.composition.layer_part(bounds, room) else {
            self.give_up(GiveUp::Layer(LayerFallback::LayerTooLarge), row);
            return;
        };
        let mut list = DrawList::of_layer(part, row);
        list.draws.push(ListedDraw::Clear);
        self.lists.push(list);
        self.layers.push(NativeLayer {
            bounds,
            layer_bounds: bounds,
            opacity: 1.0,
            blend_mode: BlendMode::SourceOver,
            filter: None,
            role: LayerRole::Content,
            mask: None,
            masked_out: false,
            through_clip: false,
            space: None,
            flat: true,
        });
        let inside = Level {
            bounds: Edges::of(bounds),
            to_space: Some(canvas_state::space_inside(&raster.to_space, level.to_space.as_ref())),
            mask_rect: None,
            serial: self.next_serial(),
        };
        self.flat_planes_open += 1;
        let start = work.len();
        self.items(data, run.items, above, &inside, work);
        if work.len() != start {
            work.push(PaintTask::Resume(Box::new(move |painter, _| {
                painter.finish_flat_part(data, context, raster, region);
            })));
        } else {
            self.finish_flat_part(data, context, raster, region);
        }
    }

    fn finish_flat_part(
        &mut self,
        data: &PaintData<'_>,
        context: FlatRun<'_>,
        raster: FlatRaster,
        region: Option<Vec<[f64; 2]>>,
    ) {
        self.flat_planes_open -= 1;
        if self.given_up.is_some() {
            return;
        }
        self.layers.pop();
        let mut list = self.lists.pop().expect("the plane has a list of its own");
        if !list.drew {
            self.counters.layers_without_pixels += 1;
            let mut textures = list.did_render();
            textures.extend(list.target_texture().cloned());
            for texture in textures {
                self.composition.spare_texture(texture);
            }
            return;
        }
        let origin = (list.part.x, list.part.y);
        let Some(texture) = self.queue_layer(list) else {
            return;
        };
        let FlatRun { run, above, row } = context;
        let bounds = IntRect::new(0, 0, raster.width, raster.height);
        let mut elements = self.chain_elements(data, above, run.base, &run.level);
        if let Some(region) = region {
            let vertices = region.iter().map(|&[x, y]| libgfx_rust::FloatVector3 {
                x: x as f32,
                y: y as f32,
                z: 0.0,
            });
            elements.push(ClipElement::Polygon(vertices.collect()));
        }
        let max_texture_side = self.composition.max_texture_side();
        let clip = native_clips::chain_clip(
            run.level.bounds,
            &elements,
            &mut self.composition.coverages().borrow_mut(),
            max_texture_side,
        );
        let placement = match clip.placement {
            Ok(placement) => placement,
            Err(fallback) => {
                self.counters.clip_fallbacks[fallback as usize] += 1;
                self.give_up(GiveUp::Leaf(LeafFallback::ClipNotRect), row);
                self.composition.spare_texture(texture);
                return;
            }
        };
        self.clip = ChainClip {
            placement: Ok(placement.clone()),
            ..clip
        };
        let reads = !placement.scissor.is_empty();
        if reads {
            let (x, y) = origin;
            self.image_draws.clear();
            self.image_draws.push(ImageDraw {
                texture: texture.clone(),
                shape: ImageShape::Rect {
                    source: to_gpu_rect(bounds.translated(-x, -y).to_float()),
                    destination: to_gpu_rect(bounds.to_float()),
                    constraint: SourceConstraint::Fast,
                },
                transform: Transform {
                    elements: raster.to_parent.elements,
                },
                // The far end of the plane is minified, where mip levels keep it from aliasing.
                filter: Filter::BilinearMipmap,
                antialias: false,
                blend_mode: BlendMode::SourceOver,
            });
            if !self.push_native(&placement, NativeDraw::Images) {
                self.composition.spare_texture(texture);
                return;
            }
        }
        self.release_after_current([texture], reads);
    }

    /// The bounds of what the items draw, in units of the plane that `into_plane` maps into, with a unit around them,
    /// or None where an item draws where no bounds tell.
    fn plane_content_bounds(
        &self,
        data: &PaintData<'_>,
        items: &[Item<'_>],
        into_plane: &FloatMatrix4x4,
    ) -> Option<[f64; 4]> {
        let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        for item in items {
            let rect = self.local_bounds_of_item(data, item)?;
            let m = canvas_state::mapped(Some(into_plane), &data.transforms[item.transform as usize]).elements;
            let w = f64::from(m[3][3]);
            if m[3][0] != 0.0 || m[3][1] != 0.0 || w.is_nan() || w <= 0.0 {
                return None;
            }
            for (x, y) in [
                (rect.x, rect.y),
                (rect.x + rect.width, rect.y),
                (rect.x, rect.y + rect.height),
                (rect.x + rect.width, rect.y + rect.height),
            ] {
                let (x, y) = (f64::from(x), f64::from(y));
                let plane_x = (f64::from(m[0][0]) * x + f64::from(m[0][1]) * y + f64::from(m[0][3])) / w;
                let plane_y = (f64::from(m[1][0]) * x + f64::from(m[1][1]) * y + f64::from(m[1][3])) / w;
                bounds = [
                    bounds[0].min(plane_x),
                    bounds[1].min(plane_y),
                    bounds[2].max(plane_x),
                    bounds[3].max(plane_y),
                ];
            }
        }
        let [left, top, right, bottom] = bounds;
        bounds
            .iter()
            .all(|edge| edge.is_finite())
            .then_some([left - 1.0, top - 1.0, right + 1.0, bottom + 1.0])
    }

    /// The bounds of what an item draws in its local space, where they are known. Those of an offscreen with a filter
    /// reach as far as the filter moves or spreads pixels.
    fn local_bounds_of_item(&self, data: &PaintData<'_>, item: &Item<'_>) -> Option<FloatRect> {
        let (content, layer) = match item.draw {
            ItemDraw::Command {
                command_type, payload, ..
            } => return command_bounding_rect_computed_from_payload(command_type, payload).map(|rect| rect.to_float()),
            ItemDraw::FillRect(fill) => return Some(fill.rect.to_float()),
            ItemDraw::FillRectWithRoundedCorners(fill) => return Some(fill.rect.to_float()),
            ItemDraw::Scrollbar(scrollbar) => return Some(united(scrollbar.gutter_rect, scrollbar.thumb_rect)),
            ItemDraw::CompositedContext(draw) => return Some(draw.dst_rect),
            ItemDraw::SurfacePixels(draw) => return Some(draw.target_rect.to_float()),
            ItemDraw::Offscreen(index) => match data.offscreens[index as usize].kind {
                OffscreenKind::Layer(layer) if layer.content_bounds.has_value => (layer.content_bounds.value, layer),
                OffscreenKind::MaskedContent { mask, .. } => return Some(mask.rect.to_float()),
                OffscreenKind::Group { group, .. } => (
                    group.clip_rect,
                    ReplayLayer {
                        filter_bytes: group.filter_bytes,
                        filter_bytes_size: group.filter_bytes_size,
                        ..plain_layer()
                    },
                ),
                _ => return None,
            },
        };
        if layer.filter_bytes_size == 0 {
            return Some(content);
        }
        let filter = filter_of_layer(&layer)?;
        let image = |frame_id| self.image_frame_texture(frame_id).ok();
        let graph = filter_graphs::graph_of(&filter, FilterSpace::PIXELS, None, &image)?;
        if graph.draws_without_source() {
            return None;
        }
        let (reach_x, reach_y) = graph.largest_reach();
        let (reach_x, reach_y) = (reach_x as f32, reach_y as f32);
        Some(FloatRect::new(
            content.x - reach_x,
            content.y - reach_y,
            content.width + 2.0 * reach_x,
            content.height + 2.0 * reach_y,
        ))
    }
}

/// Whether the item draws a layer of a part of a split 3D plane through the polygon of the part.
fn is_on_polygon(data: &PaintData<'_>, item: &Item<'_>) -> bool {
    matches!(item.draw, ItemDraw::Offscreen(index) if data.offscreens[index as usize].clip != item.clip)
}

/// Whether the offscreen reads the pixels below it, as a backdrop filter does.
fn reads_backdrop(offscreen: &Offscreen<'_>) -> bool {
    match offscreen.kind {
        OffscreenKind::Layer(layer) => layer.backdrop_filter_bytes_size != 0,
        OffscreenKind::MaskedContent { backdrop, .. } => {
            backdrop.is_some_and(|backdrop| backdrop.backdrop_filter_bytes_size != 0)
        }
        _ => false,
    }
}

/// Whether the matrix maps into the plane that `into_plane` maps into without perspective.
fn is_in_plane(into_plane: &FloatMatrix4x4, matrix: &FloatMatrix4x4) -> bool {
    MatrixClass::of(&canvas_state::mapped(Some(into_plane), matrix)) != MatrixClass::Perspective
}

/// The innermost clip of the chain from `entry` up to `base` that is not in the plane that `into_plane` maps into: the
/// clips below it are drawn in the plane with the draws, and it and those above it apply where the plane goes into its
/// level. A polygon of a part of a split 3D plane is in pixels of the target, not in a plane.
fn clip_above_plane(data: &PaintData<'_>, entry: u32, base: u32, into_plane: &FloatMatrix4x4) -> u32 {
    let mut at = entry;
    while at != base && at != 0 {
        let clip = &data.clips[at as usize];
        let in_plane = match clip.shape {
            ClipShape::Nothing => true,
            ClipShape::Polygon { .. } => false,
            _ => is_in_plane(into_plane, &data.transforms[clip.transform as usize]),
        };
        if !in_plane {
            break;
        }
        at = clip.parent;
    }
    at
}

/// Whether an item joins the plane of a flat plane, see `GpuPainter::flat_plane()`: its matrix maps into the plane
/// without perspective, the clips of its chain above the plane start at `above`, and it does not read the pixels below
/// it, which the texture of the plane does not hold.
fn joins_plane(data: &PaintData<'_>, item: &Item<'_>, base: u32, into_plane: &FloatMatrix4x4, above: u32) -> bool {
    if is_on_polygon(data, item) {
        return false;
    }
    if let ItemDraw::Offscreen(index) = item.draw
        && reads_backdrop(&data.offscreens[index as usize])
    {
        return false;
    }
    is_in_plane(into_plane, &data.transforms[item.transform as usize])
        && clip_above_plane(data, item.clip, base, into_plane) == above
}

/// The filter of a layer, where the bytes of its filter hold one.
fn filter_of_layer(layer: &ReplayLayer) -> Option<GfxFilter> {
    // SAFETY: The bytes are in what the paint source borrows, as its tree or its records, until the paint ends.
    let bytes = unsafe { ak::slice_from_raw_parts(layer.filter_bytes, layer.filter_bytes_size) };
    GfxFilter::deserialize(bytes)
}

fn united(a: FloatRect, b: FloatRect) -> FloatRect {
    let left = a.x.min(b.x);
    let top = a.y.min(b.y);
    let right = (a.x + a.width).max(b.x + b.width);
    let bottom = (a.y + a.height).max(b.y + b.height);
    FloatRect::new(left, top, right - left, bottom - top)
}

fn intersect_int_rects(a: IntRect, b: IntRect) -> IntRect {
    Edges::of(a).intersected(Edges::of(b)).to_int_rect()
}

/// Maps a rect through a matrix that only scales and translates, as Skia does, and answers its edges in order.
fn map_scale_translate(state: &FfiCanvasState, rect: FloatRect) -> [f32; 4] {
    let x0 = rect.x * state.scale_x + state.translate_x;
    let x1 = (rect.x + rect.width) * state.scale_x + state.translate_x;
    let y0 = rect.y * state.scale_y + state.translate_y;
    let y1 = (rect.y + rect.height) * state.scale_y + state.translate_y;
    [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)]
}

/// Whether the 3x3 matrix that Skia makes of the 4x4 one only translates, see SkMatrix::isTranslate().
fn is_translate(matrix: &FloatMatrix4x4) -> bool {
    canvas_state::is_scale_translate(matrix) && matrix.elements[0][0] == 1.0 && matrix.elements[1][1] == 1.0
}

/// The matrix of a layer of a text shadow as the matrix of a run under the canvas matrix: a vertical run turns about the
/// corner of its rect, which the layer moves by its offset in whole pixels.
fn matrix_of_shadow_layer(
    command: &PaintTextShadow,
    canvas: &RunMatrix,
    rounded_offset: IntPoint,
) -> Option<RunMatrix> {
    RunMatrix::of_orientation(
        command.rect.translated(rounded_offset.x, rounded_offset.y),
        command.orientation,
    )
    .map(|turn| canvas.after(&turn))
}

fn to_gpu_rect(rect: FloatRect) -> Rect {
    Rect::new(rect.x, rect.y, rect.width, rect.height)
}

fn texture_rect(texture: &Texture) -> Rect {
    Rect::new(0.0, 0.0, texture.width() as f32, texture.height() as f32)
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

pub fn target_texture_is_current(target: &PaintingSurface) {
    gpu_composition::texture_alone_is_current(target);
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

/// The command struct of the draw of a record, where it is of type `C`.
fn command<C: DisplayListCommand>(draw: &ItemDraw<'_>) -> Option<C> {
    match *draw {
        ItemDraw::Command {
            command_type, payload, ..
        } if command_type == C::COMMAND_TYPE && payload.len() >= size_of::<C>() => Some(read_command::<C>(payload)),
        _ => None,
    }
}

/// The rows that tell items apart in the counters: one for each command type, then one for each other kind of draw
/// and of offscreen.
const OTHER_ROWS: [&str; 9] = [
    "fill_rect",
    "fill_rect_with_rounded_corners",
    "paint_scrollbar",
    "draw_composited_context",
    "draw_surface",
    "push_layer",
    "push_mask",
    "begin_isolated_group",
    "begin_tile_raster",
];
const ROW_COUNT: usize =
    libcompositing_rust::display_list::commands::DISPLAY_LIST_COMMAND_TYPE_COUNT + OTHER_ROWS.len();

fn row_of(draw: &ItemDraw<'_>) -> usize {
    let other = |index: usize| libcompositing_rust::display_list::commands::DISPLAY_LIST_COMMAND_TYPE_COUNT + index;
    match draw {
        ItemDraw::Command { command_type, .. } => *command_type as usize,
        ItemDraw::FillRect(_) => other(0),
        ItemDraw::FillRectWithRoundedCorners(_) => other(1),
        ItemDraw::Scrollbar(_) => other(2),
        ItemDraw::CompositedContext(_) => other(3),
        ItemDraw::SurfacePixels(_) => other(4),
        ItemDraw::Offscreen(_) => other(5),
    }
}

fn row_of_offscreen(kind: &OffscreenKind) -> usize {
    let other = |index: usize| libcompositing_rust::display_list::commands::DISPLAY_LIST_COMMAND_TYPE_COUNT + index;
    match kind {
        OffscreenKind::Layer(_) => other(5),
        OffscreenKind::MaskedContent { .. } | OffscreenKind::MaskPixels { .. } => other(6),
        OffscreenKind::Group { .. } => other(7),
        OffscreenKind::TileRaster(_) => other(8),
        OffscreenKind::ForceDarkVectorImage => DisplayListCommandType::PaintVectorImage as usize,
    }
}

pub fn row_name(row: usize) -> String {
    let commands = libcompositing_rust::display_list::commands::DISPLAY_LIST_COMMAND_TYPE_COUNT;
    if row >= commands {
        return OTHER_ROWS[row - commands].to_string();
    }
    DisplayListCommandType::from_u8(row as u8).map_or_else(
        || "unknown_command".to_string(),
        |command_type| format!("{command_type:?}"),
    )
}

/// Whether the GPU draws records of the type.
fn draws_natively(command_type: DisplayListCommandType) -> bool {
    use DisplayListCommandType as T;
    matches!(
        command_type,
        T::PaintCaret
            | T::DrawGlyphRun
            | T::DrawCanvas
            | T::DrawTiledDecodedImageFrame
            | T::FillRoundedRectRing
            | T::StrokePath
            | T::DrawEllipse
            | T::DrawLine
            | T::PaintOuterBoxShadow
            | T::PaintInnerBoxShadow
            | T::PaintPathBoxShadow
            | T::PaintTextShadow
            | T::DrawVideoFrame
            | T::FillPath
            | T::PaintLinearGradient
            | T::PaintRadialGradient
            | T::PaintConicGradient
            | T::DrawRepeatedTile
            | T::DrawScaledDecodedImageFrame
            | T::DrawRepeatedDecodedImageFrame
            // The layer of the effect draws the backdrop filter. The record draws nothing.
            | T::BackdropFilterRegion
    )
}
