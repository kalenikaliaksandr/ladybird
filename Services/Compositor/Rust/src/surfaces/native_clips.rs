/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The clip of a native draw, as the renderer takes it, made from the clips of the save stack, see canvas_state.rs.
//!
//! A draw is clipped to the clips of the levels above the innermost layer, and to the bounds of that layer. Each clip
//! becomes one of these, as the Skia player pushes it:
//! - A rect on whole pixels, under a matrix that only scales and translates, is part of the scissor rect. A rect within
//!   1/8 of a pixel of whole pixels counts as one, with its edges rounded, as Skia clips it.
//!   Once the clip holds coverage values, as below a rounded clip, Skia antialiases every rect, and so does this.
//! - Any other rect, and a rounded rect, is a rounded rect of the renderer, antialiased, under the matrix of its push.
//!   Under a matrix that scales by positive factors and translates, it is mapped to pixels first, as the fills of
//!   shape_draws.rs are, so that a fill and a clip of the same shape cover the same pixels.
//! - A path that outlines a rounded rect is that rounded rect, see rounded_rect_paths.rs. Any other path is the coverage
//!   that the rasterizer computes for it, as for a path fill, so that a fill and a clip of one path cover the same
//!   pixels. It is made when a draw first needs it, and kept while the clip is on the stack.
//! - A polygon in pixels of the target is a polygon of the renderer, without antialiasing.
//!
//! The renderer computes up to two rounded rects in its shaders, and draws any other clip into a mask first. A clip that
//! the renderer cannot take leaves the draws under it to Skia, with a reason, see `ClipFallback`.

use crate::surfaces::canvas_state::{
    CanvasState, ClipElement, ClipPath, Coverage, Edges, Level, Opener, is_finite, is_nearly_whole, is_scale_translate,
    make_xywh, map_rect_4x4, map_rect_scale_translate, normalized_perspective, round_out, round_to_int, sorted,
};
use crate::surfaces::path_coverage::{
    PathCoverages, PathFill, fill_rule_of, path_elements, projected_path, push_floats_key, push_path_key,
};
use crate::surfaces::rounded_rect_paths::rounded_rect_of_path;
use compositor_renderer::{
    AffineTransform, ClipElement as RendererClipElement, ClipMode, ClipShape, CornerRadii, CornerRadius,
    Coverage as PathCoverage, IntRect as RendererIntRect, Point, Rect, Transform,
};
use libcompositing_rust::display_list::commands::ClipMode as ReplayClipMode;
use libgfx_rust::path::PathVerb;
use libgfx_rust::{FloatMatrix4x4, IntRect, WindingRule};
use std::rc::Rc;

/// The most texels that the mask of one clip can have, and the longest side. A draw list holds masks of 16 Mi texels.
const MOST_MASK_TEXELS: i64 = 8 << 20;
const LONGEST_MASK_SIDE: i64 = 4096;

/// Why the renderer does not take a clip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipFallback {
    /// A path with a part behind the viewer.
    PathPerspective,
    /// The rasterizer refused the path.
    PathRefused,
    /// A rounded rect on a surface where Skia does not antialias clips.
    NotAntialiased,
    /// A polygon that is not convex.
    PolygonNotConvex,
    /// The mask of the clip would be too large.
    MaskTooLarge,
    /// The bounds of the clip are not known, as for a shape behind the viewer.
    BoundsUnknown,
}

impl ClipFallback {
    pub const ALL: [Self; 6] = [
        Self::PathPerspective,
        Self::PathRefused,
        Self::NotAntialiased,
        Self::PolygonNotConvex,
        Self::MaskTooLarge,
        Self::BoundsUnknown,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::PathPerspective => "path_perspective",
            Self::PathRefused => "path_refused",
            Self::NotAntialiased => "not_antialiased",
            Self::PolygonNotConvex => "polygon_not_convex",
            Self::MaskTooLarge => "mask_too_large",
            Self::BoundsUnknown => "bounds_unknown",
        }
    }
}

/// The shape of a clip as the renderer takes it, holding what it borrows.
#[derive(Clone, Debug)]
pub enum NativeShape {
    RoundedRect {
        rect: Rect,
        radii: CornerRadii,
        transform: Transform,
    },
    Coverage(Rc<PathCoverage>),
    Polygon(Rc<[Point]>),
}

#[derive(Clone, Debug)]
pub struct NativeElement {
    pub shape: NativeShape,
    pub mode: ClipMode,
}

impl NativeElement {
    pub fn as_element(&self) -> RendererClipElement<'_> {
        let shape = match &self.shape {
            NativeShape::RoundedRect { rect, radii, transform } => ClipShape::RoundedRect {
                rect: *rect,
                radii: *radii,
                transform: *transform,
            },
            NativeShape::Coverage(coverage) => ClipShape::Coverage(coverage),
            NativeShape::Polygon(points) => ClipShape::Polygon(points),
        };
        RendererClipElement { shape, mode: self.mode }
    }
}

/// The shapes of a clip of a native draw.
#[derive(Debug)]
pub struct NativeClip {
    pub elements: Vec<NativeElement>,
    /// The pixels that the draws under the clip can touch.
    pub bounds: IntRect,
}

impl NativeClip {
    /// Whether the renderer draws the clip into a mask, see clip.rs of the renderer.
    pub fn needs_mask(&self) -> bool {
        let rounded_rects = self
            .elements
            .iter()
            .filter(|element| matches!(element.shape, NativeShape::RoundedRect { .. }))
            .count();
        rounded_rects != self.elements.len() || rounded_rects > 2
    }

    /// The texels that the mask of the clip can take.
    pub fn mask_texels(&self) -> u64 {
        if self.needs_mask() {
            self.bounds.width.max(0) as u64 * self.bounds.height.max(0) as u64
        } else {
            0
        }
    }

    /// The texels of the data of the clip in the data texture of a list, see clip.rs of the renderer.
    pub fn data_texels(&self) -> usize {
        3 + self
            .elements
            .iter()
            .map(|element| match &element.shape {
                NativeShape::RoundedRect { .. } => 7,
                NativeShape::Coverage(_) => 0,
                NativeShape::Polygon(points) => 1 + points.len(),
            })
            .sum::<usize>()
    }

    /// The bytes of coverage that the mask of the clip can read.
    pub fn coverage_bytes(&self) -> usize {
        self.elements
            .iter()
            .map(|element| match &element.shape {
                NativeShape::Coverage(coverage) => coverage.alphas().len(),
                _ => 0,
            })
            .sum()
    }

    /// The clip with another element after its own.
    pub fn with(&self, element: NativeElement) -> Self {
        let mut elements = self.elements.clone();
        elements.push(element);
        Self {
            elements,
            bounds: self.bounds,
        }
    }
}

/// Where a native draw lands: the scissor rect, and the clip where it is not only that rect.
#[derive(Clone, Debug)]
pub struct Placement {
    pub scissor: IntRect,
    pub clip: Option<Rc<NativeClip>>,
}

impl Placement {
    pub fn rect(scissor: IntRect) -> Self {
        Self { scissor, clip: None }
    }
}

/// What the clip of a level adds for the renderer.
#[derive(Clone, Debug)]
enum LevelClip {
    /// Nothing, as for a rect that is not finite, or a level that does not clip.
    Nothing,
    /// A rect of whole pixels that the scissor rect takes.
    Scissor(Edges),
    Element(NativeElement),
}

/// The clips of the levels of a save stack as the renderer takes them, made when a draw first needs them.
#[derive(Default)]
pub struct NativeClips {
    /// By the index of the level, with its serial.
    levels: Vec<Option<(u64, Result<LevelClip, ClipFallback>)>>,
    /// The placement for the version of the save stack that it was made for.
    current: Option<(u64, Result<Placement, ClipFallback>)>,
}

impl NativeClips {
    /// Where a native draw lands now, or why the renderer cannot take the clip. Draws under the same save stack get the
    /// same clip, which a draw list sets once for all of them.
    pub fn placement(
        &mut self,
        state: &CanvasState,
        coverages: &mut PathCoverages,
        max_texture_side: u32,
    ) -> Result<Placement, ClipFallback> {
        if let Some((version, placement)) = &self.current
            && *version == state.version()
        {
            return placement.clone();
        }
        let placement = self.make_placement(state, coverages, max_texture_side);
        self.current = Some((state.version(), placement.clone()));
        placement
    }

    fn make_placement(
        &mut self,
        state: &CanvasState,
        coverages: &mut PathCoverages,
        max_texture_side: u32,
    ) -> Result<Placement, ClipFallback> {
        if let Coverage::Rect(edges) = state.coverage() {
            return Ok(Placement::rect(edges.to_int_rect()));
        }
        let bounds = state.bounds().ok_or(ClipFallback::BoundsUnknown)?;
        let levels = state.levels();
        self.levels.resize(levels.len(), None);
        let mut scissor = bounds;
        let mut elements = Vec::new();
        for index in state.innermost_layer() + 1..levels.len() {
            let level = &levels[index];
            let Opener::Clip(element) = &level.opener else {
                continue;
            };
            let known = self.levels[index]
                .as_ref()
                .filter(|(serial, _)| *serial == level.serial)
                .map(|(_, clip)| clip.clone());
            let clip = match known {
                Some(clip) => clip,
                None => {
                    let below = &levels[index - 1];
                    let clip = level_clip(element, below, state.antialiases(), coverages);
                    self.levels[index] = Some((level.serial, clip.clone()));
                    clip
                }
            };
            match clip? {
                LevelClip::Nothing => {}
                LevelClip::Scissor(edges) => scissor = scissor.intersected(edges),
                LevelClip::Element(element) => elements.push(element),
            }
        }
        if elements.is_empty() {
            return Ok(Placement::rect(scissor.to_int_rect()));
        }
        let clip = NativeClip {
            elements,
            bounds: scissor.to_int_rect(),
        };
        let longest_side = LONGEST_MASK_SIDE.min(i64::from(max_texture_side));
        let (width, height) = (i64::from(clip.bounds.width), i64::from(clip.bounds.height));
        if clip.needs_mask() && (width > longest_side || height > longest_side || width * height > MOST_MASK_TEXELS) {
            return Err(ClipFallback::MaskTooLarge);
        }
        Ok(Placement {
            scissor: clip.bounds,
            clip: Some(Rc::new(clip)),
        })
    }
}

/// The clip of a level for the renderer, which `below` is the level below of.
fn level_clip(
    element: &ClipElement,
    below: &Level,
    antialiases: bool,
    coverages: &mut PathCoverages,
) -> Result<LevelClip, ClipFallback> {
    let before = below.bounds();
    match element {
        ClipElement::Rect { clip, matrix } => {
            let mode = clip_mode(clip.mode);
            let rect = sorted(make_xywh(clip.rect.x, clip.rect.y, clip.rect.width, clip.rect.height));
            if !is_finite(&rect) {
                return Ok(LevelClip::Nothing);
            }
            let device = normalized_perspective(matrix);
            // Skia keeps a clip of whole pixels as long as each rect that clips it is within 1/8 of a pixel of whole
            // pixels. Once it holds coverage values, it antialiases every rect.
            let below_is_whole = matches!(below.coverage(), Coverage::Rect(_));
            if !clip.corner_radii.has_any_radius() && is_scale_translate(&device) && below_is_whole {
                let mapped = map_rect_scale_translate(&device, rect);
                if !antialiases || mapped.iter().all(|edge| is_nearly_whole(*edge)) {
                    let edges = Edges {
                        left: round_to_int(mapped[0]),
                        top: round_to_int(mapped[1]),
                        right: round_to_int(mapped[2]),
                        bottom: round_to_int(mapped[3]),
                    };
                    return Ok(match mode {
                        ClipMode::Intersect => LevelClip::Scissor(if edges.is_empty() { Edges::EMPTY } else { edges }),
                        ClipMode::Difference if edges.is_empty() => LevelClip::Nothing,
                        ClipMode::Difference => LevelClip::Element(NativeElement {
                            shape: NativeShape::RoundedRect {
                                rect: Rect::new(
                                    edges.left as f32,
                                    edges.top as f32,
                                    (edges.right - edges.left) as f32,
                                    (edges.bottom - edges.top) as f32,
                                ),
                                radii: CornerRadii::default(),
                                transform: Transform::IDENTITY,
                            },
                            mode,
                        }),
                    });
                }
            }
            if !antialiases {
                return Err(ClipFallback::NotAntialiased);
            }
            let radii = radii_of(clip.corner_radii);
            let local = Rect::new(rect[0], rect[1], rect[2] - rect[0], rect[3] - rect[1]);
            Ok(LevelClip::Element(NativeElement {
                shape: rounded_rect_shape(&device, local, radii),
                mode,
            }))
        }
        ClipElement::Path { path, matrix } => {
            let mode = clip_mode(path.mode());
            let rounded_rect = match &**path {
                ClipPath::Geometry {
                    verbs,
                    points,
                    conic_weights,
                    ..
                } => {
                    let verbs: Vec<_> = verbs.iter().map_while(|verb| PathVerb::from_u8(*verb)).collect();
                    rounded_rect_of_path(&verbs, points, conic_weights)
                }
                ClipPath::Serialized { path, .. } => {
                    rounded_rect_of_path(path.verbs(), path.points(), path.conic_weights())
                }
            };
            if let Some((rect, radii)) = rounded_rect {
                return Ok(LevelClip::Element(NativeElement {
                    shape: rounded_rect_shape(&normalized_perspective(matrix), rect, radii),
                    mode,
                }));
            }
            // Under perspective, the path is mapped to pixels first, where every point of it is in front of the viewer.
            let transform = affine_of(matrix);
            if transform.is_none() {
                let [left, top, right, bottom] = path.local_bounds().unwrap_or_default();
                for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
                    let w = matrix.map_vector4([x, y, 0.0, 1.0])[3];
                    if w.is_nan() || w <= 1e-4 {
                        return Err(ClipFallback::PathPerspective);
                    }
                }
            }
            let shape = path
                .local_bounds()
                .map(|rect| round_out(map_rect_4x4(matrix, rect)))
                .unwrap_or(Edges::EMPTY);
            // One pixel of margin keeps the antialiased edges.
            let shape = Edges {
                left: shape.left.saturating_sub(1),
                top: shape.top.saturating_sub(1),
                right: shape.right.saturating_add(1),
                bottom: shape.bottom.saturating_add(1),
            };
            let region = match before {
                Some(before) => before.intersected(shape),
                None => shape,
            };
            if region.is_empty() {
                // A path that intersects leaves nothing there, and one that subtracts takes nothing away.
                return Ok(match mode {
                    ClipMode::Intersect => LevelClip::Scissor(Edges::EMPTY),
                    ClipMode::Difference => LevelClip::Nothing,
                });
            }
            let region = region.to_int_rect();
            let mut key = vec![b'c'];
            if transform.is_none() {
                push_floats_key(&mut key, matrix.elements.as_flattened());
            }
            let mapping = (transform, matrix);
            let coverage = match &**path {
                ClipPath::Geometry {
                    verbs,
                    points,
                    conic_weights,
                    winding_rule,
                    ..
                } => {
                    let verbs: Vec<_> = verbs.iter().map_while(|verb| PathVerb::from_u8(*verb)).collect();
                    push_path_key(&mut key, &verbs, points, conic_weights);
                    clip_path_coverage(coverages, &key, mapping, *winding_rule, region, || {
                        path_elements(verbs.iter().copied(), points, conic_weights)
                    })
                }
                ClipPath::Serialized { path, winding_rule, .. } => {
                    push_path_key(&mut key, path.verbs(), path.points(), path.conic_weights());
                    clip_path_coverage(coverages, &key, mapping, *winding_rule, region, || {
                        path_elements(path.verbs().iter().copied(), path.points(), path.conic_weights())
                    })
                }
            }?;
            Ok(LevelClip::Element(NativeElement {
                shape: NativeShape::Coverage(coverage),
                mode,
            }))
        }
        ClipElement::Polygon(vertices) => {
            let points: Rc<[Point]> = vertices.iter().map(|vertex| Point::new(vertex.x, vertex.y)).collect();
            if !is_convex(&points) {
                return Err(ClipFallback::PolygonNotConvex);
            }
            Ok(LevelClip::Element(NativeElement {
                shape: NativeShape::Polygon(points),
                mode: ClipMode::Intersect,
            }))
        }
    }
}

/// The coverage of a clip path under its affine map, or under the matrix with perspective where it has no affine map.
fn clip_path_coverage<I: IntoIterator<Item = compositor_renderer::PathElement>>(
    coverages: &mut PathCoverages,
    key: &[u8],
    (transform, matrix): (Option<AffineTransform>, &FloatMatrix4x4),
    winding_rule: WindingRule,
    region: IntRect,
    elements: impl FnOnce() -> I,
) -> Result<Rc<PathCoverage>, ClipFallback> {
    let fill = PathFill {
        key,
        transform: transform.unwrap_or(AffineTransform::IDENTITY),
        fill_rule: fill_rule_of(winding_rule),
        region: RendererIntRect::new(region.x, region.y, region.width, region.height),
    };
    let coverage = match transform {
        Some(_) => coverages.coverage(&fill, || Some(elements())),
        None => coverages.coverage(&fill, || projected_path(elements(), matrix)),
    };
    coverage.map_err(|_| ClipFallback::PathRefused)
}

fn clip_mode(mode: ReplayClipMode) -> ClipMode {
    match mode {
        ReplayClipMode::Intersect => ClipMode::Intersect,
        ReplayClipMode::Difference => ClipMode::Difference,
    }
}

/// The radii of the renderer for those of a clip or a command.
pub fn radii_of(radii: libgfx_rust::CornerRadii) -> CornerRadii {
    let corner = |corner: libgfx_rust::CornerRadius| {
        CornerRadius::new(corner.horizontal_radius as f32, corner.vertical_radius as f32)
    };
    CornerRadii {
        top_left: corner(radii.top_left),
        top_right: corner(radii.top_right),
        bottom_right: corner(radii.bottom_right),
        bottom_left: corner(radii.bottom_left),
    }
}

/// A rounded rect in local space under a matrix, as the renderer takes it: in pixels of the target where the matrix
/// only scales by positive factors and translates, as Skia maps the rect, else under the matrix.
pub fn rounded_rect_shape(matrix: &FloatMatrix4x4, rect: Rect, radii: CornerRadii) -> NativeShape {
    let (rect, radii, transform) = mapped_rounded_rect(matrix, rect, radii);
    NativeShape::RoundedRect { rect, radii, transform }
}

/// See `rounded_rect_shape()`.
pub fn mapped_rounded_rect(matrix: &FloatMatrix4x4, rect: Rect, radii: CornerRadii) -> (Rect, CornerRadii, Transform) {
    let device = normalized_perspective(matrix);
    let m = &device.elements;
    if is_scale_translate(&device) && m[0][0] > 0.0 && m[1][1] > 0.0 {
        let mapped = map_rect_scale_translate(&device, [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height]);
        let scale = |corner: CornerRadius| CornerRadius::new(corner.horizontal * m[0][0], corner.vertical * m[1][1]);
        let radii = CornerRadii {
            top_left: scale(radii.top_left),
            top_right: scale(radii.top_right),
            bottom_right: scale(radii.bottom_right),
            bottom_left: scale(radii.bottom_left),
        };
        return (
            Rect::new(mapped[0], mapped[1], mapped[2] - mapped[0], mapped[3] - mapped[1]),
            radii,
            Transform::IDENTITY,
        );
    }
    (
        rect,
        radii,
        Transform {
            elements: matrix.elements,
        },
    )
}

/// The affine map of a 4x4 matrix without perspective, for points with z = 0. None under perspective.
pub fn affine_of(matrix: &FloatMatrix4x4) -> Option<AffineTransform> {
    let m = normalized_perspective(matrix).elements;
    if m[3][0] != 0.0 || m[3][1] != 0.0 || m[3][3] != 1.0 {
        return None;
    }
    Some(AffineTransform {
        a: m[0][0],
        b: m[1][0],
        c: m[0][1],
        d: m[1][1],
        e: m[0][3],
        f: m[1][3],
    })
}

/// Whether the polygon turns the same way at each corner, leaving out points that repeat and straight corners.
fn is_convex(points: &[Point]) -> bool {
    let count = points.len();
    let (mut left, mut right) = (false, false);
    for index in 0..count {
        let (a, b, c) = (points[index], points[(index + 1) % count], points[(index + 2) % count]);
        let turn = (f64::from(b.x) - f64::from(a.x)) * (f64::from(c.y) - f64::from(b.y))
            - (f64::from(b.y) - f64::from(a.y)) * (f64::from(c.x) - f64::from(b.x));
        left |= turn > 0.0;
        right |= turn < 0.0;
    }
    !(left && right)
}
