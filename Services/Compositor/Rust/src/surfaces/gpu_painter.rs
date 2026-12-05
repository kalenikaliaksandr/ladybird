/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A painter that draws a paint through wgpu, or gives the paint up so that Skia paints all of the target.
//!
//! The painter keeps the matrix, the clips and the layers of the save stack itself, see canvas_state.rs, and takes the
//! matrix and the clip of each GPU draw from them. The replay asks it nothing of them. paint_classes.rs gives each call
//! one of these classes:
//!
//! 1. A call of the state changes the save stack of the painter.
//! 2. A native leaf goes to the list of GPU draws of the target, with the matrix and the clip of the painter. A clip
//!    that is not one rect goes to the renderer as its shapes, see native_clips.rs.
//! 3. A native layer gets a texture of its own that holds the pixels of its bounds, see `Renderer::render_part()`. The
//!    GPU draws inside go to it, and it is drawn into its parent when the layer closes, through the clip that it was
//!    pushed under: with the opacity and the blend mode, through the filter graph of its filter, see filter_graphs.rs,
//!    or multiplied by the texture of a mask layer that closed over it first. A mask and an isolated group open the
//!    same levels as Skia: a clip, the layer of the content, and later the layer of the mask. A backdrop filter on a
//!    layer without other effects is drawn in place, and a plain level stands for the layer; with other effects, the
//!    texture of the layer starts with the backdrop filter of the texture of its parent. The texture of the layer of a
//!    filter holds what the filter reads, also past the edges of the target. A layer whose filter moves or spreads
//!    pixels under a matrix that skews, or turns and scales the axes apart, has its pixels in a space of its own, see
//!    `LayerSpace`, and so does a backdrop filter that does so under a matrix that turns or skews, see
//!    `draw_turned_backdrop()`.
//! 4. A call that goes on with a mask, a group or the raster of a tile that an earlier call opened.
//! 5. A call that the GPU does not draw.
//!
//! At the first call that the GPU cannot draw, the painter gives the paint up, see `GpuPainter::give_up()`. It drops the
//! draws and the layers of the paint, and takes no tile raster or vector image after it. The target keeps the pixels
//! that it had before the paint: a render into the target before the paint ends first copies them, and the copy goes
//! back into the target. The composition then has Skia paint the whole target, see `GpuComposition::paint()`.
//!
//! The records of a tile go into a raster of their own, which a painter of the GPU on a surface of its own paints, see
//! tile_rasters.rs. Where that painter gives its paint up, the painter of the target gives up its paint too.
//!
//! Where the painting allows LCD text, the painter follows the rule of the Skia player: an opaque fill of normal blend
//! at the base of the save stack under a matrix that only translates makes its pixels, rounded inwards, the opaque text
//! background, and a later such fill replaces it where it contains it. A glyph run under such a matrix, horizontal,
//! without a stroke and with no layer open, whose bounds grown by 2 pixels lie inside that background, draws LCD masks,
//! see `run_draws_lcd_text()`; other runs draw gray masks. A layer that can draw directly for LCD text is a plain level
//! where there is such a background.

use crate::raster_host::{FfiCanvasState, FfiGlyphRun, GlyphMaskFormat, GlyphRunDrawing, PaintingResources};
use crate::surfaces::canvas_state::{
    self, CanvasState, ClipElement, Edges, LayerBounds, MatrixClass, Opener, normalized_perspective,
};
use crate::surfaces::filter_graphs::{self, FilterSpace, OwnedGraph};
use crate::surfaces::glyph_masks::{
    GLYPH_RECORD_SIZE, GlyphCache, MOST_GLYPHS_OF_A_RUN, PlacedMask, RunFallback, RunMatrix, RunToPlace,
};
use crate::surfaces::gpu_composition::{self, Fallback as SurfaceFallback, GpuComposition, GpuSide, ListBudget};
use crate::surfaces::gradient_draws::{self, Fill};
use crate::surfaces::image_draws::{self, ImageDraw, ImageShape};
use crate::surfaces::image_textures::ImageFallback;
use crate::surfaces::kept_layers::CallHasher;
use crate::surfaces::native_clips::{self, ClipFallback, NativeClip, NativeClips, NativeElement, Placement};
use crate::surfaces::paint_classes::{Class, class_of};
use crate::surfaces::painter_calls::{Answer, CALL_ROW_COUNT, Call, CallHandler, row_name};
use crate::surfaces::painting_surface::PaintingSurface;
use crate::surfaces::shadow_draws::{self, ShadowDraw};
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
    CanvasAtStart, CompositedContextDraw, ResolvedFillRect, SurfaceDraw, TileRaster, VectorImagePlacement,
    VectorImageReplay,
};
use libgfx_rust::filter::Filter as GfxFilter;
use libgfx_rust::{
    AffineTransform, CompositingAndBlendingOperator, FloatMatrix4x4, FloatPoint, FloatRect, GlyphRunOrientation,
    IntPoint, IntRect, IntSize,
};
use std::fmt::Write;
use std::rc::Rc;
use std::time::Duration;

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
    /// Whether the list took a draw other than a clear since it was made, also one that a render already ran.
    drew: bool,
    /// Whether a render ran draws of the list.
    rendered: bool,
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
            glyph_masks: Vec::new(),
            images: Vec::new(),
            shapes: Vec::new(),
            rings: Vec::new(),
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
            ..Self::of_part(self.target.clone(), self.part)
        }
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
            }),
            ListedDraw::Glyphs { .. } | ListedDraw::Rings(_) | ListedDraw::Filter(_) => false,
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
                ListedDraw::Glyphs { .. } | ListedDraw::Rings(_) | ListedDraw::Filter(_) => {
                    unreachable!("a list with these draws does not move")
                }
            }
        }
        parent.textures_to_release.append(&mut self.textures_to_release);
        true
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

/// A layer of a part of a split shape that the painter hashes while it is open, see kept_layers.rs.
struct KeptLayerRecording {
    /// The serial of the level of the layer.
    serial: u64,
    hasher: CallHasher,
}

/// The texture of a layer that a part of a split shape drew, which later parts of the paint draw again.
struct KeptLayer {
    hash: u128,
    texture: Texture,
    /// The pixels that the texture holds, and the pixel of the target that its top-left texel holds.
    bounds: IntRect,
    origin: (i32, i32),
}

/// The most bytes of the textures that a painter keeps for later parts of split shapes, see kept_layers.rs.
const MOST_KEPT_LAYER_BYTES: u64 = 32 << 20;

/// The draws of a painter that is open: in the list of its target, and in that of each native layer that is open,
/// innermost last.
pub struct PainterLists {
    pub target: Rc<PaintingSurface>,
    pub lists: Vec<DrawList>,
    /// Whether the target keeps the pixels that it had before the paint, as long as the paint can be given up. A render
    /// into the target before the paint ends then first copies those pixels into `backup`, see
    /// `GpuComposition::flush_painter()`.
    pub keeps_target_pixels: bool,
    pub backup: Option<Texture>,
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
    /// Whether a mask layer that drew nothing closed over it, which leaves none of its pixels.
    masked_out: bool,
    texture: Texture,
    /// The pixel of the target of the painter that the top-left texel of the texture holds.
    origin: (i32, i32),
    /// Whether it is composited through the clip that it was pushed under, which is not one rect.
    through_clip: bool,
    /// Where its pixels are in a space of their own, see `LayerSpace`: the space, and the pixels of the space where the
    /// result of the filter is drawn.
    space: Option<(LayerSpace, IntRect)>,
}

/// The outlines of the glyphs of a run, see `GpuPainter::glyph_outlines()`.
struct GlyphOutlines {
    path: libgfx_rust::path::Path,
    key: Vec<u8>,
    facts: libgfx_rust::font::FontFacts,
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
    /// For a raster larger than a texture, the part of it that the next command shows, see `TileRaster::shown`, in
    /// pixels of the raster, which the texture holds. None where the texture holds the whole raster.
    part: Option<IntRect>,
    /// The size of the whole raster, in pixels.
    raster: IntSize,
}

/// The most bytes that the part of a raster of a tile larger than a texture takes.
const MOST_TILE_PART_BYTES: u64 = 64 << 20;

/// The raster of a tile that a painter of the GPU paints now.
struct TilePaint<'a> {
    painter: GpuPainter<'a>,
    tile: NativeTile,
    /// The key in the cache, for a raster that can be kept.
    key: Option<TileRasterKey>,
}

/// Why a paint went to Skia whole, without a painter of the GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WholeSkiaPaint {
    /// The matrix of the target does more than scale and translate, or its clip is not one rect.
    TargetState,
    /// The target cannot have a texture.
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

/// Why the painter gave a paint up: the first call that the GPU could not draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GiveUp {
    Leaf(LeafFallback),
    Layer(LayerFallback),
    /// The GPU does not draw such a call.
    NotNative,
    /// The call goes on with a mask, a group or the raster of a tile that no earlier call opened.
    Unexpected,
}

impl GiveUp {
    const OTHER_NAMES: [&str; 2] = ["not_native", "unexpected"];
}

/// Why the GPU could not draw a call that it can draw in other states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafFallback {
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
    /// No raster of a tile was made for the command.
    TileRasterInSkia,
}

impl LeafFallback {
    const ALL: [Self; 38] = [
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
            Self::Hairline => "hairline",
            Self::ShapePaintStyle => "shape_paint_style",
            Self::GradientColorSpace => "gradient_color_space",
            Self::GradientDegenerate => "gradient_degenerate",
            Self::GradientPerspective => "gradient_perspective",
            Self::GradientTooLarge => "gradient_too_large",
            Self::ShadowPerspective => "shadow_perspective",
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
pub enum LayerFallback {
    /// The bytes of a filter hold a graph that the renderer does not draw as Skia does, as one with an image that has
    /// no texture.
    FilterGraph,
    /// A blur of the filter is wider than any that was measured against Skia.
    FilterLargeBlur,
    /// The matrix does more than scale by positive factors and translate, where the parameters of a filter map, and the
    /// filter does more than change each pixel alone.
    FilterMatrix,
    /// Only Skia knows the bounds of the layer or the clip around it, as under perspective.
    LayerBounds,
    /// No texture can hold what the layer holds, as for the layer of a wide filter.
    LayerTooLarge,
    /// A backdrop filter whose blur mirrors at an edge outside the target.
    BackdropEdge,
    ClipNotRect,
}

impl LayerFallback {
    const ALL: [Self; 7] = [
        Self::FilterGraph,
        Self::FilterLargeBlur,
        Self::FilterMatrix,
        Self::LayerBounds,
        Self::LayerTooLarge,
        Self::BackdropEdge,
        Self::ClipNotRect,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::FilterGraph => "filter_graph",
            Self::FilterLargeBlur => "filter_large_blur",
            Self::FilterMatrix => "filter_matrix",
            Self::LayerBounds => "layer_bounds",
            Self::LayerTooLarge => "layer_too_large",
            Self::BackdropEdge => "backdrop_edge",
            Self::ClipNotRect => "clip_not_rect",
        }
    }
}

/// What GPU painters did.
#[derive(Clone, Copy)]
pub struct PainterCounters {
    pub paints: u64,
    /// By `WholeSkiaPaint::ALL`.
    pub whole_skia_paints: [u64; WholeSkiaPaint::ALL.len()],
    /// Paints that the GPU gave up, after which Skia painted the whole target. By the first call that the GPU could not
    /// draw: by `LeafFallback::ALL`, by `LayerFallback::ALL`, by `GiveUp::OTHER_NAMES`, and by its row of `Call::row()`.
    pub paints_given_up: u64,
    pub leaf_fallbacks: [u64; LeafFallback::ALL.len()],
    pub layer_fallbacks: [u64; LayerFallback::ALL.len()],
    pub other_give_ups: [u64; GiveUp::OTHER_NAMES.len()],
    pub given_up_by_row: [u64; CALL_ROW_COUNT],
    /// The time of the painters of the paints that the GPU gave up, without the Skia paints after them.
    pub given_up_time: Duration,
    /// Copies of the pixels of a target, made where a paint that can still be given up renders into it.
    pub target_backups: u64,
    /// Calls by class: state, native leaf, native layer. Native calls by their row of `Call::row()`.
    pub calls_by_class: [u64; 3],
    pub calls_by_row: [u64; CALL_ROW_COUNT],
    pub native_layers: u64,
    /// Backdrop filters that the GPU drew in place.
    pub native_backdrops: u64,
    /// Native layers that went through a filter.
    pub native_filters: u64,
    /// Native layers that a mask multiplied.
    pub native_masks: u64,
    /// Layers that empty the clip, inside which nothing draws.
    pub empty_layers: u64,
    /// Native layers that held no pixels, or masks of such layers, which got no render and no composite.
    pub layers_without_pixels: u64,
    /// Layers of parts of split shapes whose textures the painter kept, and those that it drew from a kept texture.
    pub kept_layers_drawn: u64,
    pub kept_layers_reused: u64,
    /// Layers without effects whose draw went into their parents, see `DrawList::move_into()`.
    pub layers_drawn_in_parent: u64,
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
    /// Rasters of tiles that the GPU painted, and those that came from the cache instead.
    pub tile_rasters: u64,
    pub tile_raster_hits: u64,
}

impl Default for PainterCounters {
    fn default() -> Self {
        Self {
            paints: 0,
            whole_skia_paints: [0; WholeSkiaPaint::ALL.len()],
            paints_given_up: 0,
            leaf_fallbacks: [0; LeafFallback::ALL.len()],
            layer_fallbacks: [0; LayerFallback::ALL.len()],
            other_give_ups: [0; GiveUp::OTHER_NAMES.len()],
            given_up_by_row: [0; CALL_ROW_COUNT],
            given_up_time: Duration::ZERO,
            target_backups: 0,
            calls_by_class: [0; 3],
            calls_by_row: [0; CALL_ROW_COUNT],
            native_layers: 0,
            native_backdrops: 0,
            native_filters: 0,
            native_masks: 0,
            empty_layers: 0,
            layers_without_pixels: 0,
            kept_layers_drawn: 0,
            kept_layers_reused: 0,
            layers_drawn_in_parent: 0,
            clip_fallbacks: [0; ClipFallback::ALL.len()],
            draws_by_clip: [0; 3],
            layers_through_clips: 0,
            cutouts: 0,
            rings: 0,
            shadow_draws: 0,
            early_renders: 0,
            tile_rasters: 0,
            tile_raster_hits: 0,
        }
    }
}

impl PainterCounters {
    pub fn add(&mut self, other: &Self) {
        let add = |a: &mut [u64], b: &[u64]| a.iter_mut().zip(b).for_each(|(a, b)| *a += b);
        self.paints += other.paints;
        add(&mut self.whole_skia_paints, &other.whole_skia_paints);
        self.paints_given_up += other.paints_given_up;
        add(&mut self.leaf_fallbacks, &other.leaf_fallbacks);
        add(&mut self.layer_fallbacks, &other.layer_fallbacks);
        add(&mut self.other_give_ups, &other.other_give_ups);
        add(&mut self.given_up_by_row, &other.given_up_by_row);
        self.given_up_time += other.given_up_time;
        self.target_backups += other.target_backups;
        add(&mut self.calls_by_class, &other.calls_by_class);
        add(&mut self.calls_by_row, &other.calls_by_row);
        self.native_layers += other.native_layers;
        self.native_backdrops += other.native_backdrops;
        self.native_filters += other.native_filters;
        self.native_masks += other.native_masks;
        self.empty_layers += other.empty_layers;
        self.layers_without_pixels += other.layers_without_pixels;
        self.kept_layers_drawn += other.kept_layers_drawn;
        self.kept_layers_reused += other.kept_layers_reused;
        self.layers_drawn_in_parent += other.layers_drawn_in_parent;
        add(&mut self.clip_fallbacks, &other.clip_fallbacks);
        add(&mut self.draws_by_clip, &other.draws_by_clip);
        self.layers_through_clips += other.layers_through_clips;
        self.cutouts += other.cutouts;
        self.rings += other.rings;
        self.shadow_draws += other.shadow_draws;
        self.early_renders += other.early_renders;
        self.tile_rasters += other.tile_rasters;
        self.tile_raster_hits += other.tile_raster_hits;
    }

    /// Counts a paint that the GPU gave up, and why.
    pub fn count_give_up(&mut self, give_up: GiveUp, row: usize, time: Duration) {
        self.paints_given_up += 1;
        match give_up {
            GiveUp::Leaf(reason) => self.leaf_fallbacks[reason as usize] += 1,
            GiveUp::Layer(reason) => self.layer_fallbacks[reason as usize] += 1,
            GiveUp::NotNative => self.other_give_ups[0] += 1,
            GiveUp::Unexpected => self.other_give_ups[1] += 1,
        }
        self.given_up_by_row[row] += 1;
        self.given_up_time += time;
    }

    /// A JSON object. The reasons of the paints that were given up are in `native_capable_fell_back`,
    /// `layers_not_native` and `other_give_ups`, and their first calls in `given_up_by_row`.
    pub fn to_json(&self) -> String {
        let mut json = format!(
            "{{\"paints\":{},\"paints_given_up\":{},\"given_up_us\":{},\"target_backups\":{},\"native_layers\":{},\
             \"native_backdrops\":{},\"native_filters\":{},\"native_masks\":{},\"empty_layers\":{},\
             \"layers_without_pixels\":{},\"kept_layers_drawn\":{},\"kept_layers_reused\":{},\
             \"layers_drawn_in_parent\":{},\"draws_by_clip\":{:?},\"layers_through_clips\":{},\"cutouts\":{},\"rings\":{},\"shadow_draws\":{},\
             \"early_renders\":{},\"tile_rasters\":{},\"tile_raster_hits\":{}",
            self.paints,
            self.paints_given_up,
            self.given_up_time.as_micros(),
            self.target_backups,
            self.native_layers,
            self.native_backdrops,
            self.native_filters,
            self.native_masks,
            self.empty_layers,
            self.layers_without_pixels,
            self.kept_layers_drawn,
            self.kept_layers_reused,
            self.layers_drawn_in_parent,
            self.draws_by_clip,
            self.layers_through_clips,
            self.cutouts,
            self.rings,
            self.shadow_draws,
            self.early_renders,
            self.tile_rasters,
            self.tile_raster_hits,
        );
        let mut object = |name: &str, fields: &mut dyn Iterator<Item = (String, u64)>| {
            let _ = write!(json, ",\"{name}\":{{");
            for (index, (key, value)) in fields.enumerate() {
                let _ = write!(json, "{}\"{key}\":{value}", if index == 0 { "" } else { "," });
            }
            json.push('}');
        };
        let named = |names: &[&str], counts: &[u64]| -> Vec<(String, u64)> {
            names
                .iter()
                .map(|name| name.to_string())
                .zip(counts.iter().copied())
                .collect()
        };
        let by_row = |counts: &[u64]| -> Vec<(String, u64)> {
            counts
                .iter()
                .enumerate()
                .filter(|(_, count)| **count != 0)
                .map(|(row, count)| (row_name(row), *count))
                .collect()
        };
        let whole_skia_names = WholeSkiaPaint::ALL.map(WholeSkiaPaint::name);
        object(
            "whole_skia_paints",
            &mut named(&whole_skia_names, &self.whole_skia_paints).into_iter(),
        );
        let class_names = ["state", "native_leaf", "native_layer"];
        object(
            "calls_by_class",
            &mut named(&class_names, &self.calls_by_class).into_iter(),
        );
        let leaf_names = LeafFallback::ALL.map(LeafFallback::name);
        object(
            "native_capable_fell_back",
            &mut named(&leaf_names, &self.leaf_fallbacks).into_iter(),
        );
        let layer_names = LayerFallback::ALL.map(LayerFallback::name);
        object(
            "layers_not_native",
            &mut named(&layer_names, &self.layer_fallbacks).into_iter(),
        );
        object(
            "other_give_ups",
            &mut named(&GiveUp::OTHER_NAMES, &self.other_give_ups).into_iter(),
        );
        object("given_up_by_row", &mut by_row(&self.given_up_by_row).into_iter());
        let clip_names = ClipFallback::ALL.map(ClipFallback::name);
        object(
            "clips_not_taken",
            &mut named(&clip_names, &self.clip_fallbacks).into_iter(),
        );
        object("calls_by_row", &mut by_row(&self.calls_by_row).into_iter());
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
    /// The native layers that are open, innermost last.
    layers: Vec<NativeLayer>,
    /// The masks and groups that the GPU draws that are open, innermost last.
    masks: Vec<OpenMask>,
    /// For each vector image that is replayed in place, the count of levels of the save stack before it began.
    vector_images: Vec<usize>,
    /// The pixels where Skia knows the target to be opaque below text, see the docs at the top. Empty where none are.
    opaque_text_background: IntRect,
    /// The masks of the glyph run that is drawn now.
    glyph_masks: Vec<PlacedMask>,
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
    /// Whether the replay asked for the raster of a tile for the next command that Skia makes none of, as one larger
    /// than any bitmap.
    next_tile_skipped: bool,
    /// Set once the paint is given up, with the row of the first call that the GPU could not draw.
    given_up: Option<(GiveUp, usize)>,
    /// The layer of a part of a split shape that is open, and the layers that earlier parts kept, see kept_layers.rs.
    kept_recording: Option<KeptLayerRecording>,
    kept_layers: Vec<KeptLayer>,
    pub counters: PainterCounters,
}

impl<'a> GpuPainter<'a> {
    /// Opens a painter on the target, whose texture holds its current pixels, and whose canvas has `target_state`: a
    /// matrix that only scales and translates, and a clip of one rect. With `keeps_target_pixels`, the target keeps
    /// the pixels that it has now where the paint is given up.
    pub fn begin(
        composition: &'a Rc<GpuComposition>,
        target: &Rc<PaintingSurface>,
        target_state: FfiCanvasState,
        context_id: u64,
        resources: PaintingResources,
        allows_lcd_text: bool,
        keeps_target_pixels: bool,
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
            keeps_target_pixels,
            backup: None,
        });
        drop(painters);
        Self {
            composition,
            depth,
            target: target.clone(),
            target_state,
            size: target.size(),
            context_id,
            resources,
            allows_lcd_text,
            state: CanvasState::new(&target_state, target.size()),
            layers: Vec::new(),
            masks: Vec::new(),
            vector_images: Vec::new(),
            opaque_text_background: IntRect::default(),
            glyph_masks: Vec::new(),
            image_draws: Vec::new(),
            shapes: Shapes::default(),
            shadow_draws: Vec::new(),
            native_clips: NativeClips::default(),
            tile: None,
            next_tile: None,
            next_tile_skipped: false,
            given_up: None,
            kept_recording: None,
            kept_layers: Vec::new(),
            counters: PainterCounters {
                paints: 1,
                ..Default::default()
            },
        }
    }

    /// The canvas of the target as the paint begins.
    pub fn canvas_at_start(&self) -> CanvasAtStart {
        CanvasAtStart {
            matrix: self.state.matrix(),
            clip_bounds: self.state.bounds().to_int_rect(),
        }
    }

    /// Closes what the replay left open and runs the GPU draws, or ends a paint that was given up. Answers the counters
    /// of the paint, and why it was given up, with the row of the first call that the GPU could not draw.
    pub fn finish(mut self) -> (PainterCounters, Option<(GiveUp, usize)>) {
        if self.given_up.is_none() {
            if self.tile.is_some() {
                self.end_tile_raster();
            }
            while let Some(layer) = self.layers.pop() {
                while self.state.top_serial() != layer.serial && self.state.pop().is_some() {}
                self.close_native_layer(layer);
            }
            // The paint is done, so the target need not keep its pixels.
            self.composition.painters.borrow_mut()[self.depth].keeps_target_pixels = false;
            self.composition.flush_painter(self.depth);
        }
        for kept in std::mem::take(&mut self.kept_layers) {
            self.composition.spare_texture(kept.texture);
        }
        let mut painters = self.composition.painters.borrow_mut();
        assert_eq!(
            painters.len(),
            self.depth + 1,
            "painters close in the order they opened"
        );
        let lists = painters.pop().expect("the painter has lists");
        drop(painters);
        if let Some(backup) = lists.backup {
            self.composition.spare_texture(backup);
        }
        (self.counters, self.given_up)
    }

    /// Gives the paint up at a call that the GPU cannot draw, see the docs at the top. Drops the draws, the layers and
    /// the raster of a tile of the paint, and puts the pixels that the target had before the paint back.
    fn give_up(&mut self, give_up: GiveUp, row: usize) {
        if self.given_up.is_some() {
            return;
        }
        self.given_up = Some((give_up, row));
        if self.kept_recording.take().is_some() {
            self.composition.end_deferral(false);
        }
        if let Some(tile) = self.tile.take() {
            tile.painter.finish();
        }
        self.next_tile = None;
        self.masks.clear();
        let mut textures = Vec::new();
        for layer in self.layers.drain(..) {
            textures.push(layer.texture);
            textures.extend(layer.mask.map(|mask| mask.texture));
        }
        let mut painters = self.composition.painters.borrow_mut();
        let lists = &mut painters[self.depth];
        for list in &mut lists.lists {
            textures.extend(list.did_render());
        }
        lists.lists.clear();
        textures.extend(self.kept_layers.drain(..).map(|kept| kept.texture));
        let backup = lists.backup.take();
        drop(painters);
        if let Some(backup) = backup {
            let target = GpuComposition::texture_of(&self.target).expect("a painter of the GPU paints into a texture");
            self.composition.restore_target(&target, &backup);
            textures.push(backup);
        }
        for texture in textures {
            self.composition.spare_texture(texture);
        }
    }

    /// What the painter answers after the paint was given up: it takes no tile raster and no vector image.
    fn answer_after_giving_up(&self, call: Call<'_>) -> Answer {
        match call {
            Call::BeginTileRaster(_) => Answer::Bool(false),
            Call::BeginVectorImage { .. } => Answer::VectorImage(VectorImageReplay::Skipped),
            _ => Answer::Nothing,
        }
    }

    /// The matrix and the clip that a draw has now.
    fn canvas_state(&self) -> FfiCanvasState {
        self.state.draw_state(self.target_state.draws_lcd_text)
    }

    fn handle_state(&mut self, call: Call<'_>) -> Answer {
        self.counters.calls_by_class[0] += 1;
        match call {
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
    /// are those of the save stack, so a call inside that the GPU cannot draw gives up the paint of the target.
    fn begin_vector_image(&mut self, placement: &VectorImagePlacement) -> Answer {
        let rect = placement.rect;
        let (recorded_width, recorded_height) = (
            placement.recorded_size.width as f32,
            placement.recorded_size.height as f32,
        );
        if rect.is_empty() {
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
            self.state.set_matrix_in_space(snapped);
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

    fn draw_leaf(&mut self, call: Call<'_>) -> Answer {
        let (placement, draw) = match self.native_draw(call) {
            Ok(Some(draw)) => draw,
            Ok(None) => {
                self.count_native(&call, 1);
                return Answer::Nothing;
            }
            Err(reason) => {
                self.give_up(GiveUp::Leaf(reason), call.row());
                return Answer::Nothing;
            }
        };
        self.count_native(&call, 1);
        self.push_native(&placement, draw);
        Answer::Nothing
    }

    /// Adds the draws of a native leaf to the current list.
    fn push_native(&mut self, placement: &Placement, draw: NativeDraw) {
        let cut = match (&draw, &self.shapes.cutout) {
            (NativeDraw::Shapes, Some(cutout)) => Some(cut_placement(placement, cutout)),
            _ => None,
        };
        self.make_room(placement, cut.as_ref(), &draw);
        let kind = if placement.clip.is_some() {
            2
        } else if self.state.is_whole() {
            0
        } else {
            1
        };
        self.counters.draws_by_clip[kind] += 1;
        let mut painters = self.composition.painters.borrow_mut();
        let list = painters[self.depth].current();
        match draw {
            NativeDraw::Draw(draw) => list.push(placement, draw),
            NativeDraw::Glyphs(color) => list.push_glyphs(placement, color, &self.glyph_masks),
            NativeDraw::Images => list.push_images(placement, &self.image_draws),
            NativeDraw::Shapes => {
                let has_rings = list.push_shapes(placement, cut.as_ref(), &self.shapes);
                self.counters.rings += u64::from(has_rings);
                self.counters.cutouts += u64::from(cut.is_some() && !has_rings);
            }
            NativeDraw::Shadows => {
                list.push_shadows(placement, &self.shadow_draws);
                self.counters.shadow_draws += self.shadow_draws.len() as u64;
            }
        }
    }

    /// Counts a call that the GPU takes, of a class of `PainterCounters::calls_by_class`.
    fn count_native(&mut self, call: &Call<'_>, class: usize) {
        self.counters.calls_by_class[class] += 1;
        self.counters.calls_by_row[call.row()] += 1;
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
                .native_image(call, command_type, &state, &placement)?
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
                match self.native_glyph_run(&state, &run, payload) {
                    Err(reason @ (LeafFallback::Perspective | LeafFallback::TextPaths)) => {
                        self.native_text_fill(&run, payload, &placement, reason)
                    }
                    drawn => Ok(drawn?.map(|(scissor, draw)| (place(scissor), draw))),
                }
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
                self.native_text_shadow(&shadow, payload, state, placement)?;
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
        placement: &Placement,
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
        // NB: Skia draws nothing of a run with more glyphs, see glyph_masks.rs.
        if glyphs.len() / GLYPH_RECORD_SIZE > MOST_GLYPHS_OF_A_RUN {
            return Ok(());
        }
        let layers: Vec<TextShadowLayer> = span(command.layers)?
            .as_chunks::<{ size_of::<TextShadowLayer>() }>()
            .0
            .iter()
            .map(|layer| libcompositing_rust::display_list::builder::read_command::<TextShadowLayer>(layer))
            .collect();
        let uniform =
            state.is_scale_translate && state.scale_x > 0.0 && state.scale_y > 0.0 && state.scale_x == state.scale_y;
        if !uniform {
            return self.text_shadow_through_filters(command, &layers, glyphs, placement);
        }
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
        // NB: Text shadows are gray.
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
            canvas_text: false,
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
        shadow_draws::text_shadow(command, &layers, state, &mut place, &mut self.shadow_draws)?;
        // The masks of the layers placed before the masks were dropped are gone.
        if composition.glyphs().evictions() != evictions {
            self.shadow_draws.clear();
            return Err(LeafFallback::TextMask);
        }
        Ok(())
    }

    /// The layers of a text shadow under a matrix that scales x and y apart, turns or skews, as the Skia player draws
    /// each: the glyphs of the run at the offset of the layer, in the color of the layer without its alpha, in a layer
    /// whose filter gives their shadow alone. Skia blurs each axis by its own scale. Under a matrix that does more than
    /// scale and translate, the glyphs and their shadow are in a space of their own, see `LayerSpace`. The draws go to
    /// the list at once.
    fn text_shadow_through_filters(
        &mut self,
        command: &PaintTextShadow,
        layers: &[TextShadowLayer],
        glyphs: &[u8],
        placement: &Placement,
    ) -> Result<(), LeafFallback> {
        let matrix = normalized_perspective(&self.state.matrix());
        let space = match MatrixClass::of(&matrix) {
            MatrixClass::Perspective => return Err(LeafFallback::Perspective),
            MatrixClass::ScaleTranslate if matrix.elements[0][0] > 0.0 && matrix.elements[1][1] > 0.0 => None,
            _ => Some(LayerSpace::of(&matrix).ok_or(LeafFallback::Matrix)?),
        };
        let m = &matrix.elements;
        let canvas = match &space {
            None => RunMatrix {
                a: m[0][0],
                b: 0.0,
                c: 0.0,
                d: m[1][1],
                e: m[0][3],
                f: m[1][3],
            },
            Some(space) => RunMatrix {
                a: space.scale_x,
                b: 0.0,
                c: 0.0,
                d: space.scale_y,
                e: 0.0,
                f: 0.0,
            },
        };
        let clip = match &space {
            None => Edges::of(placement.scissor),
            Some(space) => space.edges_in_space(Edges::of(placement.scissor)),
        };
        if clip.is_empty() {
            return Ok(());
        }
        let matrix_of_layer = |rounded_offset: IntPoint| {
            RunMatrix::of_orientation(
                command.rect.translated(rounded_offset.x, rounded_offset.y),
                command.orientation,
            )
            .map(|turn| canvas.after(&turn))
        };
        let strike = matrix_of_layer(IntPoint { x: 0, y: 0 }).unwrap_or(canvas);
        // NB: Text shadows are gray.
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
            canvas_text: false,
        };
        for layer in layers {
            if layer.color.alpha() == 0 {
                continue;
            }
            let sigma = shadow_draws::sigma_of(layer.blur_radius);
            let (sigma_x, sigma_y) = (sigma * canvas.a, sigma * canvas.d);
            let largest = sigma_x.max(sigma_y);
            if largest.is_nan() || largest > shadow_draws::LARGEST_SIGMA {
                return Err(LeafFallback::ShadowLargeBlur);
            }
            let (reach_x, reach_y) = (shadow_draws::blur_reach(sigma_x), shadow_draws::blur_reach(sigma_y));
            let state = FfiCanvasState {
                is_scale_translate: true,
                scale_x: canvas.a,
                scale_y: canvas.d,
                translate_x: canvas.e,
                translate_y: canvas.f,
                clip_is_rect: true,
                device_clip: clip.to_int_rect().inflated(reach_x, reach_y),
                draws_lcd_text: false,
            };
            let run = RunToPlace {
                glyphs,
                scale: command.scale,
                translation: FloatPoint {
                    x: command.translation.x + layer.offset.x,
                    y: command.translation.y + layer.offset.y,
                },
                color: layer.color.with_alpha(255),
                state: &state,
                matrix: matrix_of_layer(layer.rounded_offset),
                alpha_of_color: true,
                snaps_baseline: true,
            };
            let mut masks = Vec::new();
            let draws = self
                .composition
                .place_glyph_run(&request, &run, &mut masks)
                .map_err(LeafFallback::from_run_fallback)?;
            let Some(held) = masks
                .iter()
                .filter(|_| draws)
                .map(|mask| IntRect::new(mask.x, mask.y, mask.location.rect.width, mask.location.rect.height))
                .filter(|rect| !rect.is_empty())
                .reduce(|a, b| a.united(b))
            else {
                continue;
            };
            let output = Edges::of(held.inflated(reach_x, reach_y))
                .intersected(clip)
                .to_int_rect();
            if output.is_empty() {
                continue;
            }
            let (texture, part) = self
                .composition
                .take_layer_part(held, self.size)
                .ok_or(LeafFallback::ShadowTooLarge)?;
            let mut list = DrawList::of_part(texture.clone(), part);
            list.draws.push(ListedDraw::Clear);
            list.push_glyphs(&Placement::rect(held), GpuColor::from_argb(run.color.0), &masks);
            self.composition.render_list(&mut list);
            let graph = OwnedGraph::shadow_only(sigma_x, sigma_y, GpuColor::from_argb(layer.color.0));
            let filtered = FilterDrawKind::Filtered {
                texture: texture.clone(),
                source: to_gpu_int_rect(held.translated(-part.x, -part.y)),
                x: held.x,
                y: held.y,
                opacity: 1.0,
                blend_mode: BlendMode::SourceOver,
            };
            self.make_room(placement, None, &NativeDraw::Images);
            let Some(space) = &space else {
                let mut painters = self.composition.painters.borrow_mut();
                let parent = painters[self.depth].current();
                parent.push_filter(placement, FilterDraw { graph, kind: filtered });
                parent.textures_to_release.push(texture);
                continue;
            };
            let (result, result_part) = self
                .composition
                .take_layer_part(output, self.size)
                .ok_or(LeafFallback::ShadowTooLarge)?;
            let mut list = DrawList::of_part(result.clone(), result_part);
            list.draws.push(ListedDraw::Clear);
            list.push_filter(&Placement::rect(output), FilterDraw { graph, kind: filtered });
            list.textures_to_release.push(texture);
            self.composition.render_list(&mut list);
            let mut painters = self.composition.painters.borrow_mut();
            let parent = painters[self.depth].current();
            parent.push(
                placement,
                ListedDraw::Texture(Box::new(TextureDraw {
                    texture: result.clone(),
                    source: to_gpu_rect(output.translated(-result_part.x, -result_part.y).to_float()),
                    destination: to_gpu_rect(output.to_float()),
                    transform: Transform {
                        elements: LayerSpace::as_matrix(space.to_parent).elements,
                    },
                    filter: Filter::Bilinear,
                    opacity: 1.0,
                    blend_mode: BlendMode::SourceOver,
                })),
            );
            parent.textures_to_release.push(result);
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
            Some(layer) if self.layers.iter().any(|native| native.space.is_some()) => layer.bounds,
            Some(layer) => target.united(layer.bounds),
            None => target,
        };
        let mut context = ShapeContext {
            matrix: self.state.matrix(),
            scissor: placement.scissor,
            target,
            coverages: &mut coverages,
            gradients: &mut gradients,
            dither_origin: self
                .layers
                .last()
                .map_or([0, 0], |layer| [layer.bounds.x, layer.bounds.y]),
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
        let place_clip = |scissor: IntRect| Placement {
            scissor,
            clip: placement.clip.clone(),
        };
        match command_type {
            DisplayListCommandType::DrawScaledDecodedImageFrame => {
                let command = call
                    .command::<DrawScaledDecodedImageFrame>()
                    .ok_or(LeafFallback::Shape)?;
                // Skia was measured to blend an image with any operator as a fill of the same pixels blends.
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
                    if let Some((placement, draw)) = drawn {
                        self.push_native(&placement, draw);
                    }
                }
                let Some(texture) = texture else {
                    let whole = parts.iter().fold(Rect::new(0.0, 0.0, 0.0, 0.0), |whole, (_, rect)| {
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
                    for (texture, rect) in parts {
                        let left = source.x.max(rect.x as f32);
                        let top = source.y.max(rect.y as f32);
                        let right = (source.x + source.width).min((rect.x + rect.width) as f32);
                        let bottom = (source.y + source.height).min((rect.y + rect.height) as f32);
                        if right <= left || bottom <= top {
                            continue;
                        }
                        self.image_draws.push(ImageDraw {
                            texture,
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
                let command = call
                    .command::<DrawRepeatedDecodedImageFrame>()
                    .ok_or(LeafFallback::Shape)?;
                let blend_mode = shape_draws::blend_mode_of_operator(command.compositing_and_blending_operator);
                let force_dark = self.image_forces_dark(command.apply_force_dark, command.frame_id.0, blend_mode)?;
                // As for a scaled image, over a fill of the clip with the opaque backdrop color.
                if command.isolated_backdrop_color.has_value {
                    let color = command.isolated_backdrop_color.value;
                    if color.alpha() != 255 {
                        return Err(LeafFallback::ImageBackdrop);
                    }
                    // The clip is one rect of whole pixels, which Skia fills whole.
                    self.shapes.clear();
                    self.shapes.draws.push((
                        ShapeDraw::FillRect {
                            rect: to_gpu_rect(clip.to_float()),
                            transform: Transform::IDENTITY,
                            paint: shape_draws::ShapePaint::Color(GpuColor::from_argb(color.0)),
                            blend_mode: BlendMode::SourceOver,
                            antialias: false,
                        },
                        false,
                    ));
                    self.push_native(&place_clip(clip), NativeDraw::Shapes);
                }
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
                if force_dark {
                    self.draw_images_forced_dark(&place_clip(clip), blend_mode)?;
                    return Ok(None);
                }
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
                // Skia reads no mip levels where the copies have gaps between them. The part of a raster has gaps where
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
        if let Some(ImageDraw {
            shape: ImageShape::Rect { destination, .. },
            transform,
            ..
        }) = self.image_draws.first()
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
        let (texture, part) = self
            .composition
            .take_layer_part(bounds, self.size)
            .ok_or(LeafFallback::ImageTooLarge)?;
        for draw in &mut self.image_draws {
            draw.blend_mode = BlendMode::SourceOver;
        }
        let mut list = DrawList::of_part(texture.clone(), part);
        list.draws.push(ListedDraw::Clear);
        list.push_images(&Placement::rect(bounds), &self.image_draws);
        self.composition.render_list(&mut list);
        self.make_room(placement, None, &NativeDraw::Images);
        let mut painters = self.composition.painters.borrow_mut();
        let parent = painters[self.depth].current();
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
        parent.textures_to_release.push(texture);
        Ok(())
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
        // NB: Skia draws nothing of a run with more glyphs, see glyph_masks.rs.
        if glyphs.len() / GLYPH_RECORD_SIZE > MOST_GLYPHS_OF_A_RUN {
            return Ok(None);
        }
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
            canvas_text: false,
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
        // A request under a skew tells a font with glyphs in color apart.
        let probe = FfiGlyphRun {
            context_id: self.context_id,
            resources: self.resources,
            font_id: run.font_id.0,
            scale: run.scale,
            font_smoothing: run.font_smoothing,
            matrix_scale_x: 1.0,
            matrix_scale_y: 1.0,
            matrix_skew_x: 0.5,
            matrix_skew_y: 0.0,
            surface: Rc::as_ptr(&self.target),
            lcd: false,
            canvas_text: false,
        };
        if self.composition.glyph_run_drawing(&probe) == GlyphRunDrawing::ColorGlyphs {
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
            canvas_text: false,
        };
        let font = self
            .composition
            .glyph_run_font(&request)
            .ok_or(LeafFallback::TextFont)?;
        let facts = font.facts();
        let (scale, ascent) = (run.scale, facts.ascent);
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
        let path = libgfx_rust::path::Path::from_mapped_glyphs(&font, &mapped);
        let mut key = vec![b'g'];
        key.extend_from_slice(&run.font_id.0.to_le_bytes());
        for value in mapped.iter().flat_map(|(_, transform)| transform.values) {
            key.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        for (glyph_id, _) in &mapped {
            key.extend_from_slice(&glyph_id.to_le_bytes());
        }
        Ok(Some(GlyphOutlines {
            path,
            key,
            facts: *facts,
        }))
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

    /// Takes the raster of a tile, see tile_rasters.rs: from the cache, or through a painter of the GPU on a surface of
    /// its own, which takes the records of the tile up to `end_tile_raster`. A tile that no texture can hold gives up
    /// the paint.
    fn begin_tile_raster(&mut self, call: Call<'_>, tile: &TileRaster) -> Answer {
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
        if let Some(key) = &key
            && let Some(cached) = self.composition.tile_rasters().borrow_mut().get(key)
            && let Some(cached) = native_tile(cached)
        {
            self.count_native(&call, 2);
            self.counters.tile_raster_hits += 1;
            self.next_tile = Some(cached);
            return Answer::Bool(false);
        }
        // NB: Skia makes no raster where a bitmap cannot hold it, and the next command then draws no tile.
        let bitmap_holds = raster.width > 0
            && raster.height > 0
            && raster.width <= i32::from(u16::MAX)
            && raster.height <= i32::from(u16::MAX)
            && i64::from(raster.width) * 4 * i64::from(raster.height) <= i64::from(i32::MAX);
        if !bitmap_holds {
            self.count_native(&call, 2);
            self.next_tile_skipped = true;
            return Answer::Bool(false);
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
                    self.count_native(&call, 2);
                    self.next_tile_skipped = true;
                    return Answer::Bool(false);
                }
            }
        };
        let Some(native) = native else {
            self.give_up(GiveUp::Leaf(LeafFallback::TileRasterInSkia), call.row());
            return self.answer_after_giving_up(call);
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
            false,
        );
        if native.part.is_some() {
            painter.state.move_base_space(-part_x as f32, -part_y as f32);
        }
        self.composition.painters.borrow_mut()[painter.depth]
            .current()
            .draws
            .push(ListedDraw::Clear);
        self.count_native(&call, 2);
        self.tile = Some(Box::new(TilePaint {
            painter,
            tile: native,
            key,
        }));
        Answer::Bool(true)
    }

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

    /// Finishes the raster of a tile that a painter of the GPU paints, which the next command draws.
    fn end_tile_raster(&mut self) {
        let TilePaint { painter, tile, key } = *self.tile.take().expect("a raster of a tile is open");
        let (counters, _) = painter.finish();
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

    fn push_layer(&mut self, call: Call<'_>) -> Answer {
        let Call::PushLayer(layer) = call else {
            unreachable!("only push_layer opens a native layer");
        };
        // As Skia does, such a layer draws over the opaque text background, so LCD text inside sees opaque pixels.
        if layer.can_draw_directly_for_lcd_text && !self.opaque_text_background.is_empty() {
            self.counters.calls_by_class[0] += 1;
            self.state.apply(Call::PushTransform(&AffineTransform::identity()));
            return Answer::Nothing;
        }
        let kept_bounds = self.kept_layer_bounds(layer);
        let opened = if layer.backdrop_filter_bytes_size != 0 {
            self.push_backdrop(layer)
        } else if let Some(bounds) = kept_bounds {
            self.open_layer_with_bounds(layer, None, LayerRole::Content, Some(bounds))
        } else {
            self.layer_filter(layer)
                .and_then(|filter| self.open_layer(layer, filter, LayerRole::Content))
        };
        if let (Ok(()), Some(bounds)) = (&opened, kept_bounds)
            && self
                .layers
                .last()
                .is_some_and(|open| open.serial == self.state.top_serial())
        {
            let mut hasher = CallHasher::default();
            hasher.write_layer(layer);
            hasher.write_matrix(&self.state.matrix());
            for edge in [bounds.left, bounds.top, bounds.right, bounds.bottom] {
                hasher.write_u32(edge as u32);
            }
            self.kept_recording = Some(KeptLayerRecording {
                serial: self.state.top_serial(),
                hasher,
            });
            self.composition.begin_deferral();
        }
        match opened {
            Ok(()) => self.count_native(&call, 2),
            Err(reason) => self.give_up(GiveUp::Layer(reason), call.row()),
        }
        Answer::Nothing
    }

    /// Opens a native layer of the role on the save stack, where the painter knows its bounds and the renderer takes
    /// the clip that it is drawn through. Changes nothing where it fails.
    fn open_layer(
        &mut self,
        layer: &ReplayLayer,
        filter: Option<LayerFilter>,
        role: LayerRole,
    ) -> Result<(), LayerFallback> {
        self.open_layer_with_bounds(layer, filter, role, None)
    }

    /// As `open_layer()`, with the bounds of a layer without a filter where they are known already.
    fn open_layer_with_bounds(
        &mut self,
        layer: &ReplayLayer,
        filter: Option<LayerFilter>,
        role: LayerRole,
        known_bounds: Option<Edges>,
    ) -> Result<(), LayerFallback> {
        let filter = match filter {
            Some(LayerFilter {
                graph,
                space: Some(space),
            }) => return self.open_layer_in_space(layer, graph, space, role),
            Some(LayerFilter { graph, space: None }) => Some(graph),
            None => None,
        };
        // The GPU draws the layer into its parent within the bounds of the layer, which only stands for the clip that
        // the layer is drawn through where that clip is one rect. The layer of a filter holds what the filter reads to
        // give its result within the clip.
        // NB: Skia clips the layer of a filter to what the filter reads, within the content bounds.
        let bounds = match &filter {
            None if known_bounds.is_some() => LayerBounds::Known(known_bounds.unwrap_or(Edges::EMPTY)),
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
        // Under a clip that is not one rect, the layer is composited through the clip, which the renderer must take.
        let mut through_clip = false;
        if !bounds.is_empty() && !self.state.is_whole() {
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
        let clip = self.state.bounds();
        let texture_bounds = if bounds.is_empty() && without_source && !clip.is_empty() {
            IntRect::new(clip.left, clip.top, 1, 1)
        } else {
            bounds.to_int_rect()
        };
        let part = if texture_bounds.is_empty() {
            None
        } else {
            Some(
                self.layer_part(texture_bounds, content, layer)
                    .ok_or(LayerFallback::LayerTooLarge)?,
            )
        };
        self.state.push_layer(bounds);
        match part {
            Some(part) => self.open_native_layer(texture_bounds, part, layer, through_clip, filter, None, role),
            // Skia makes no layer, and empties the clip, so nothing inside draws.
            None => self.counters.empty_layers += 1,
        }
        Ok(())
    }

    /// As `open_layer()`, for a layer with a filter whose pixels are in a space of their own, see `LayerSpace`.
    fn open_layer_in_space(
        &mut self,
        layer: &ReplayLayer,
        graph: OwnedGraph,
        space: LayerSpace,
        role: LayerRole,
    ) -> Result<(), LayerFallback> {
        let matrix = space.matrix();
        let clip = space.edges_in_space(self.state.bounds());
        let bounds = self.state.layer_bounds_in_space(layer, clip, &matrix, |clip| {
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
        });
        let LayerBounds::Known(bounds) = bounds else {
            return Err(LayerFallback::LayerBounds);
        };
        let mut through_clip = false;
        if !bounds.is_empty() && !self.state.is_whole() {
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
            Some(
                self.layer_part(texture_bounds, content, layer)
                    .ok_or(LayerFallback::LayerTooLarge)?,
            )
        };
        self.state
            .push_layer_in_space(bounds, &LayerSpace::as_matrix(space.to_space), matrix);
        match part {
            Some(part) => self.open_native_layer(
                texture_bounds,
                part,
                layer,
                through_clip,
                Some(graph),
                Some((space, output.to_int_rect())),
                role,
            ),
            None => self.counters.empty_layers += 1,
        }
        Ok(())
    }

    /// Takes a layer with a backdrop filter. Without other effects, Skia draws the filtered backdrop over the backdrop
    /// inside the region, through the clip, and the content of the layer draws over that as without a layer. So the GPU
    /// draws the backdrop filter in place, and a plain level of the save stack stands for the layer. With effects, see
    /// `open_backdrop_layer()`.
    fn push_backdrop(&mut self, layer: &ReplayLayer) -> Result<(), LayerFallback> {
        // NB: Skia takes an opacity that is not below 1, or that is not a number, as no opacity.
        let has_effects = layer.opacity < 1.0
            || !matches!(
                layer.blend_mode,
                CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver
            )
            || layer.filter_bytes_size != 0;
        if has_effects {
            return self.open_backdrop_layer(layer);
        }
        self.draw_backdrop(layer)?;
        self.counters.native_backdrops += 1;
        self.state.apply(Call::PushTransform(&AffineTransform::identity()));
        Ok(())
    }

    /// Takes a layer with a backdrop filter and an opacity, a blend mode or a filter. Skia starts the pixels of such a
    /// layer with the filtered backdrop inside the region, and draws the layer into its parent with its effects. The
    /// GPU opens a native layer, whose texture starts with the backdrop filter of the texture of the parent, see
    /// `BackdropFilter::source`.
    fn open_backdrop_layer(&mut self, layer: &ReplayLayer) -> Result<(), LayerFallback> {
        let graph = self.backdrop_graph(layer)?;
        let filter = self.layer_filter(layer)?;
        // The texture of the layer starts with the backdrop in pixels of the target.
        if filter.as_ref().is_some_and(|filter| filter.space.is_some()) {
            return Err(LayerFallback::FilterMatrix);
        }
        let (rect, radii, _) = native_clips::mapped_rounded_rect(
            &self.state.matrix(),
            to_gpu_rect(layer.backdrop_region.to_float()),
            native_clips::radii_of(layer.backdrop_corner_radii),
        );
        // Inside a native layer, Skia reads the backdrop from the pixels of the layer alone.
        let backdrop = self.layers.last().map(|native| native.layer_bounds);
        // NB: Skia sizes such a layer by the clip, without content bounds.
        let plain = ReplayLayer {
            backdrop_filter_bytes: std::ptr::null(),
            backdrop_filter_bytes_size: 0,
            content_bounds: Default::default(),
            ..*layer
        };
        // The backdrop is what the parent holds up to here.
        self.composition.flush_painter(self.depth);
        let (parent, parent_rect) = self.current_target_texture();
        self.open_layer(&plain, filter, LayerRole::Content)?;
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
        Ok(())
    }

    /// The graph of the backdrop filter of a layer, in pixels of the target.
    fn backdrop_graph(&self, layer: &ReplayLayer) -> Result<OwnedGraph, LayerFallback> {
        // Inside a layer with a space of its own, the edge of the blur is not in pixels of the target.
        if self.layers.iter().any(|native| native.space.is_some()) {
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
        // SAFETY: The replay keeps the bytes of the filter alive during the call.
        let bytes = unsafe { ak::slice_from_raw_parts(layer.backdrop_filter_bytes, layer.backdrop_filter_bytes_size) };
        let filter = GfxFilter::deserialize(bytes).ok_or(LayerFallback::FilterGraph)?;
        let image = |frame_id| self.image_frame_texture(frame_id).ok();
        let graph = filter_graphs::graph_of(&filter, space, edge, &image).ok_or(LayerFallback::FilterGraph)?;
        if graph.largest_sigma().is_nan() || graph.largest_sigma() > filter_graphs::LARGEST_MEASURED_SIGMA {
            return Err(LayerFallback::FilterLargeBlur);
        }
        Ok(graph)
    }

    /// Draws the backdrop filter of a layer in place, see `push_backdrop()`.
    fn draw_backdrop(&mut self, layer: &ReplayLayer) -> Result<(), LayerFallback> {
        if self.filter_space().is_none() {
            return self.draw_turned_backdrop(layer);
        }
        let graph = self.backdrop_graph(layer)?;
        // Inside a native layer, Skia reads the backdrop from the pixels of the layer alone.
        let backdrop = self.layers.last().map(|native| native.layer_bounds);
        let state = self.canvas_state();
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
        Ok(())
    }

    /// Draws the backdrop filter of a layer in place under a matrix that does more than scale by positive factors and
    /// translate. As the player, the region clips the filtered backdrop in pixels of the target. A graph that changes
    /// each pixel alone filters the backdrop in pixels of the target. Other graphs filter it in a space of its own, see
    /// `LayerSpace`, as Skia was measured to: the backdrop is drawn into that space with bilinear filtering, filtered
    /// there, and drawn back.
    fn draw_turned_backdrop(&mut self, layer: &ReplayLayer) -> Result<(), LayerFallback> {
        if self.layers.iter().any(|native| native.space.is_some()) {
            return Err(LayerFallback::FilterMatrix);
        }
        self.state.apply(Call::PushClip(&ReplayClip {
            rect: layer.backdrop_region.to_float(),
            corner_radii: layer.backdrop_corner_radii,
            mode: ClipMode::Intersect,
        }));
        let placement = self.native_placement();
        self.state.pop();
        let placement = placement.map_err(|reason| {
            self.counters.clip_fallbacks[reason as usize] += 1;
            LayerFallback::ClipNotRect
        })?;
        if placement.scissor.is_empty() {
            return Ok(());
        }
        // Inside a native layer, Skia reads the backdrop from the pixels of the layer alone.
        let backdrop = self.layers.last().map(|native| native.layer_bounds);
        let base_color = GpuColor::from_argb(layer.backdrop_base_color.0);
        if let Ok(graph) = self.backdrop_graph_in(layer, FilterSpace::PIXELS, None)
            && graph.is_pointwise()
        {
            self.make_room(&placement, None, &NativeDraw::Images);
            let mut painters = self.composition.painters.borrow_mut();
            painters[self.depth].current().push_filter(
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
        let matrix = normalized_perspective(&self.state.matrix());
        if MatrixClass::of(&matrix) == MatrixClass::Perspective {
            return Err(LayerFallback::FilterMatrix);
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
        self.composition.flush_painter(self.depth);
        let (parent, parent_rect) = self.current_target_texture();
        let held = backdrop.unwrap_or(parent_rect).intersected(parent_rect);
        let source = needed.intersected(space.edges_in_space(Edges::of(held)));
        let source = if source.is_empty() {
            IntRect::new(output.x, output.y, 1, 1)
        } else {
            source.to_int_rect()
        };
        let (backdrop_texture, backdrop_part) = self
            .composition
            .take_layer_part(source, self.size)
            .ok_or(LayerFallback::LayerTooLarge)?;
        let Some((filtered, filtered_part)) = self.composition.take_layer_part(output, self.size) else {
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
                })),
            );
        }
        self.composition.render_list(&mut list);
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
        self.composition.render_list(&mut list);
        self.make_room(&placement, None, &NativeDraw::Images);
        let mut painters = self.composition.painters.borrow_mut();
        let parent = painters[self.depth].current();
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
            })),
        );
        parent.textures_to_release.push(filtered);
        Ok(())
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
        // SAFETY: The replay keeps the bytes of the filter alive during the paint.
        let bytes = unsafe { ak::slice_from_raw_parts(layer.filter_bytes, layer.filter_bytes_size) };
        let filter = GfxFilter::deserialize(bytes).ok_or(LayerFallback::FilterGraph)?;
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
        let matrix = normalized_perspective(&self.state.matrix());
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
    #[allow(clippy::too_many_arguments)]
    fn open_native_layer(
        &mut self,
        bounds: IntRect,
        (held, texture, part): (IntRect, Texture, TargetPart),
        layer: &ReplayLayer,
        through_clip: bool,
        filter: Option<OwnedGraph>,
        space: Option<(LayerSpace, IntRect)>,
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
            masked_out: false,
            texture,
            origin: (part.x, part.y),
            through_clip,
            space,
        });
    }

    /// Closes the native layer of the top level of the save stack.
    fn close_native_layer(&mut self, layer: NativeLayer) {
        if self
            .kept_recording
            .as_ref()
            .is_some_and(|recording| recording.serial == layer.serial)
        {
            self.close_kept_layer(layer);
            return;
        }
        self.close_layer(layer, true);
    }

    /// Closes the layer of a part of a split shape, see kept_layers.rs: draws the texture that an earlier part kept,
    /// or closes the layer as any other and keeps its texture.
    fn close_kept_layer(&mut self, layer: NativeLayer) {
        let recording = self.kept_recording.take().expect("the layer is recorded");
        let hash = recording.hasher.finish();
        let reusable = recording.hasher.knows_all()
            && layer.role == LayerRole::Content
            && layer.filter.is_none()
            && layer.mask.is_none()
            && !layer.masked_out
            && layer.space.is_none();
        let kept_bytes: u64 = self.kept_layers.iter().map(|kept| kept.texture.memory_bytes()).sum();
        let keepable = reusable && kept_bytes + layer.texture.memory_bytes() <= MOST_KEPT_LAYER_BYTES;
        let kept = self
            .kept_layers
            .iter()
            .position(|kept| kept.hash == hash && kept.bounds == layer.bounds);
        if reusable && let Some(kept) = kept {
            if self.composition.end_deferral(false) {
                self.counters.kept_layers_reused += 1;
                self.state.pop();
                let mut painters = self.composition.painters.borrow_mut();
                let mut list = painters[self.depth]
                    .lists
                    .pop()
                    .expect("a native layer has a list of its own");
                drop(painters);
                let mut textures = list.did_render();
                textures.push(layer.texture.clone());
                for texture in textures {
                    self.composition.spare_texture(texture);
                }
                let kept = &self.kept_layers[kept];
                let (texture, source) = (
                    kept.texture.clone(),
                    kept.bounds.translated(-kept.origin.0, -kept.origin.1),
                );
                let placement = self.layer_placement(&layer);
                if !layer.bounds.is_empty() && layer.opacity > 0.0 {
                    let mut painters = self.composition.painters.borrow_mut();
                    painters[self.depth].current().push(
                        &placement,
                        ListedDraw::Texture(Box::new(TextureDraw {
                            texture,
                            source: to_gpu_rect(source.to_float()),
                            destination: to_gpu_rect(layer.bounds.to_float()),
                            transform: Transform::IDENTITY,
                            filter: Filter::Nearest,
                            opacity: layer.opacity,
                            blend_mode: layer.blend_mode,
                        })),
                    );
                }
                return;
            }
            // The renders that waited ran early, so the layer has its own pixels already.
            self.close_layer(layer, true);
            return;
        }
        let ran_in_order = self.composition.end_deferral(true);
        let (texture, bounds, origin) = (layer.texture.clone(), layer.bounds, layer.origin);
        // NB: A layer that the painter keeps does not move its draw into its parent, as its texture then holds nothing.
        self.close_layer(layer, !keepable || !ran_in_order);
        if !(keepable && ran_in_order) {
            return;
        }
        // The parent releases the texture once its draws ran. The painter keeps it for the rest of the paint instead.
        let mut painters = self.composition.painters.borrow_mut();
        let parent = painters[self.depth].current();
        if let Some(index) = parent
            .textures_to_release
            .iter()
            .rposition(|released| released.ptr_eq(&texture))
        {
            parent.textures_to_release.remove(index);
            drop(painters);
            self.counters.kept_layers_drawn += 1;
            self.kept_layers.push(KeptLayer {
                hash,
                texture,
                bounds,
                origin,
            });
        }
    }

    /// The bounds of a layer that the replay pushes right on top of the polygon of a part of a split shape, which do
    /// not depend on the polygon, see kept_layers.rs: its content bounds under the matrix, within the clip below the
    /// polygon. None for another layer, for one with a filter, and where the content bounds are not known, or have a
    /// corner behind the viewer or near the horizon.
    fn kept_layer_bounds(&self, layer: &ReplayLayer) -> Option<Edges> {
        if self.kept_recording.is_some()
            || self.tile.is_some()
            || self.composition.defers_renders()
            || layer.filter_bytes_size != 0
            || layer.backdrop_filter_bytes_size != 0
            || !layer.content_bounds.has_value
            || (layer.can_draw_directly_for_lcd_text && !self.opaque_text_background.is_empty())
        {
            return None;
        }
        let levels = self.state.levels();
        let [.., below, top] = levels else {
            return None;
        };
        if !matches!(top.opener, Opener::Clip(ClipElement::Polygon(_))) {
            return None;
        }
        let m = &self.state.matrix().elements;
        let rect = layer.content_bounds.value;
        let (mut left, mut top_edge, mut right, mut bottom) =
            (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for (x, y) in [
            (rect.x, rect.y),
            (rect.x + rect.width, rect.y),
            (rect.x, rect.y + rect.height),
            (rect.x + rect.width, rect.y + rect.height),
        ] {
            let w = m[3][0] * x + m[3][1] * y + m[3][3];
            // NB: A corner near the horizon maps far away, where the bounds hold more than a part needs.
            if w.is_nan() || w <= 1.0 / 16.0 {
                return None;
            }
            let (device_x, device_y) = (
                (m[0][0] * x + m[0][1] * y + m[0][3]) / w,
                (m[1][0] * x + m[1][1] * y + m[1][3]) / w,
            );
            left = left.min(device_x);
            top_edge = top_edge.min(device_y);
            right = right.max(device_x);
            bottom = bottom.max(device_y);
        }
        // Content that the replay moves in z within the layer lands a little apart from the plane of the layer.
        const MARGIN: f32 = 2.0;
        let edge = |value: f32| value.clamp(-(1 << 24) as f32, (1 << 24) as f32) as i32;
        let projected = Edges {
            left: edge((left - MARGIN).floor()),
            top: edge((top_edge - MARGIN).floor()),
            right: edge((right + MARGIN).ceil()),
            bottom: edge((bottom + MARGIN).ceil()),
        };
        let bounds = below.bounds().intersected(projected);
        (!bounds.is_empty()).then_some(bounds)
    }

    /// Closes a native layer as its role and effects say. With `moves`, the draw of a layer without effects can move
    /// into its parent, see `DrawList::move_into()`.
    fn close_layer(&mut self, mut layer: NativeLayer, moves: bool) {
        self.state.pop();
        let mut painters = self.composition.painters.borrow_mut();
        let mut list = painters[self.depth]
            .lists
            .pop()
            .expect("a native layer has a list of its own");
        // A layer that holds no pixels, or whose mask leaves none, changes nothing in its parent where its effects
        // keep the pixels below transparent ones. So it gets no render and no composite. The same holds for the mask of
        // a layer that holds no pixels.
        let holds_nothing = !list.drew || layer.masked_out;
        let below_holds_nothing = matches!(layer.role, LayerRole::Mask(_))
            && painters[self.depth].lists.last().is_some_and(|below| !below.drew);
        drop(painters);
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
            textures.push(layer.texture);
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
        // A layer that goes into its parent with source-over and an opacity of 1 changes nothing where its one draw
        // blends with source-over: the draw goes into the parent.
        if moves
            && layer.role == LayerRole::Content
            && layer.opacity >= 1.0
            && layer.blend_mode == BlendMode::SourceOver
            && layer.filter.is_none()
            && layer.mask.is_none()
            && layer.space.is_none()
            && !layer.masked_out
        {
            let placement = self.layer_placement(&layer);
            let budget = self.composition.list_budget();
            let mut painters = self.composition.painters.borrow_mut();
            let parent = painters[self.depth].current();
            if !placement.scissor.is_empty() && list.move_into(parent, &placement, &budget) {
                parent.textures_to_release.push(layer.texture);
                drop(painters);
                self.counters.layers_drawn_in_parent += 1;
                return;
            }
        }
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
        if let Some((space, output)) = layer.space
            && let Some(graph) = layer.filter.take()
        {
            self.close_layer_in_space(layer, graph, space, output, source);
            return;
        }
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
    }

    /// Draws a layer whose pixels are in a space of their own into its parent: the filter runs in pixels of the space,
    /// into a texture of its own, which goes into the parent under the rest of the matrix, see `LayerSpace`, through the
    /// clip that the layer was pushed under.
    fn close_layer_in_space(
        &mut self,
        layer: NativeLayer,
        graph: OwnedGraph,
        space: LayerSpace,
        output: IntRect,
        source: IntRect,
    ) {
        self.counters.native_filters += 1;
        let release = |composition: &GpuComposition, texture: Texture| {
            composition.painters.borrow_mut()[self.depth]
                .current()
                .textures_to_release
                .push(texture);
        };
        if layer.opacity <= 0.0 {
            release(self.composition, layer.texture);
            return;
        }
        let Some((filtered, part)) = self.composition.take_layer_part(output, self.size) else {
            release(self.composition, layer.texture);
            return;
        };
        let mut list = DrawList::of_part(filtered.clone(), part);
        list.draws.push(ListedDraw::Clear);
        list.push_filter(
            &Placement::rect(output),
            FilterDraw {
                graph,
                kind: FilterDrawKind::Filtered {
                    texture: layer.texture.clone(),
                    source: to_gpu_int_rect(source),
                    x: layer.bounds.x,
                    y: layer.bounds.y,
                    opacity: 1.0,
                    blend_mode: BlendMode::SourceOver,
                },
            },
        );
        list.textures_to_release.push(layer.texture);
        self.composition.render_list(&mut list);
        let placement = self
            .native_placement()
            .unwrap_or_else(|_| Placement::rect(self.state.bounds().to_int_rect()));
        let mut painters = self.composition.painters.borrow_mut();
        let parent = painters[self.depth].current();
        if !placement.scissor.is_empty() {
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
                })),
            );
        }
        parent.textures_to_release.push(filtered);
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
    fn push_mask(&mut self, call: Call<'_>) -> Answer {
        let Call::PushMask { mask, backdrop } = call else {
            unreachable!("only push_mask opens a mask");
        };
        let opened = match backdrop.filter(|backdrop| backdrop.backdrop_filter_bytes_size != 0) {
            Some(backdrop) => self.open_mask_with_backdrop(mask.rect.to_float(), backdrop),
            None => self.open_mask(mask.rect.to_float(), &plain_layer(), None, MaskOpener::PushMask),
        };
        match opened {
            Ok(()) => self.count_native(&call, 2),
            Err(reason) => self.give_up(GiveUp::Layer(reason), call.row()),
        }
        Answer::Nothing
    }

    /// Takes an isolated group: Skia clips to its rect with antialiasing, and opens a layer with its opacity, its
    /// blend mode and its filter, which a mask layer can multiply before it closes.
    fn begin_group(&mut self, call: Call<'_>) -> Answer {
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
            .and_then(|filter| self.open_mask(group.clip_rect, &layer, filter, MaskOpener::Group));
        match opened {
            Ok(()) => self.count_native(&call, 2),
            Err(reason) => self.give_up(GiveUp::Layer(reason), call.row()),
        }
        Answer::Nothing
    }

    /// Pushes the clip of a mask or a group, and the layer of its content. Changes nothing where it fails.
    fn open_mask(
        &mut self,
        rect: FloatRect,
        layer: &ReplayLayer,
        filter: Option<LayerFilter>,
        kind: MaskOpener,
    ) -> Result<(), LayerFallback> {
        let clip = ReplayClip {
            rect,
            corner_radii: Default::default(),
            mode: ClipMode::Intersect,
        };
        self.state.apply(Call::PushClip(&clip));
        if let Err(reason) = self.open_layer(layer, filter, LayerRole::Content) {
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
    fn open_mask_with_backdrop(&mut self, rect: FloatRect, backdrop: &ReplayLayer) -> Result<(), LayerFallback> {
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
        if let Err(reason) = self.open_backdrop_layer(&layer) {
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
    /// not expected.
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
        self.count_native(&call, 2);
        Some(Answer::Nothing)
    }

    /// Opens the layer of the pixels of a mask over the layer of the content, as Skia opens it: within the bounds of
    /// the content, with the clip of the rect of the mask inside, where it has one.
    fn open_mask_layer(&mut self, open: OpenMask, kind: libgfx_rust::MaskKind, rect: Option<FloatRect>) {
        let kind = match kind {
            libgfx_rust::MaskKind::Alpha => MaskKind::Alpha,
            libgfx_rust::MaskKind::Luminance => MaskKind::Luminance,
        };
        if self.open_layer(&plain_layer(), None, LayerRole::Mask(kind)).is_err() {
            // The bounds of the layer of the content are known, so this does not happen. An empty layer stands for it.
            self.state.push_layer(Edges::EMPTY);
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
        if self.given_up.is_some() {
            return self.answer_after_giving_up(call);
        }
        if let Some(recording) = &mut self.kept_recording {
            recording.hasher.write_call(&call);
        }
        if let Some(tile) = &mut self.tile {
            if matches!(call, Call::EndTileRaster) && tile.painter.tile.is_none() {
                self.end_tile_raster();
                return Answer::Nothing;
            }
            let answer = tile.painter.handle(call);
            // A call that the painter of the raster cannot draw gives up the paint of the target too.
            if let Some((give_up, row)) = tile.painter.given_up {
                self.give_up(give_up, row);
            }
            return answer;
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
            self.next_tile_skipped = false;
        }
        if let Call::FillRect(fill) = call {
            self.note_opaque_text_background(fill);
        }
        let answer = match class_of(&call) {
            Class::State => self.handle_state(call),
            Class::NativeLeaf => self.draw_leaf(call),
            Class::NativeLayer => match call {
                Call::PushMask { .. } => self.push_mask(call),
                Call::BeginIsolatedGroup(_) => self.begin_group(call),
                Call::BeginTileRaster(tile) => self.begin_tile_raster(call, tile),
                _ => self.push_layer(call),
            },
            Class::GoesOn => self.handle_native_mask_call(call).unwrap_or_else(|| {
                self.give_up(GiveUp::Unexpected, call.row());
                self.answer_after_giving_up(call)
            }),
            Class::NotNative => {
                self.give_up(GiveUp::NotNative, call.row());
                self.answer_after_giving_up(call)
            }
        };
        if next_tile_draws {
            self.next_tile = None;
            self.next_tile_skipped = false;
        }
        answer
    }
}

/// The intersection of two rects, which is empty where they do not overlap.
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
