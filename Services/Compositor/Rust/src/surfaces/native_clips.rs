/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The clip of a native draw, as the renderer takes it, made from the clips of its chain, see canvas_state.rs.
//!
//! A draw is clipped to the clips of its chain inside the offscreen that it draws into, and to the bounds of that
//! offscreen. Each clip becomes one of these:
//! - A rect on whole pixels, under a matrix that only scales and translates, is part of the scissor rect. A rect within
//!   1/8 of a pixel of whole pixels counts as one, with its edges rounded.
//! - Any other rect, and a rounded rect, is a rounded rect of the renderer, antialiased, under the matrix of its push.
//!   Under a matrix that scales by positive factors and translates, it is mapped to pixels first, as the fills of
//!   shape_draws.rs are, so that a fill and a clip of the same shape cover the same pixels.
//! - A path whose record names a rect, a rounded rect or an ellipse as its shape is that rounded rect. Any other path is
//!   the coverage that the rasterizer computes for it, as for a path fill, so that a fill and a clip of one path cover
//!   the same pixels.
//! - A polygon in pixels of the target is a polygon of the renderer, without antialiasing.
//!
//! The renderer computes up to two rounded rects in its shaders, and draws any other clip into a mask first. A clip that
//! the renderer cannot take leaves the draws under it to Skia, with a reason, see `ClipFallback`.

use crate::surfaces::canvas_state::{
    ClipElement, Edges, clip_after, is_finite, is_nearly_whole, is_scale_translate, make_xywh, map_rect_4x4,
    map_rect_scale_translate, normalized_perspective, round_out, round_to_int, sorted,
};
use crate::surfaces::path_coverage::{
    PathCoverages, PathFill, fill_rule_of, path_elements, projected_path, push_floats_key, push_path_key,
};
use crate::surfaces::shape_draws;
use compositor_renderer::{
    AffineTransform, ClipElement as RendererClipElement, ClipMode, ClipShape, CornerRadii, CornerRadius,
    Coverage as PathCoverage, Point, Rect, Transform,
};
use libcompositing_rust::display_list::commands::ClipMode as ReplayClipMode;
use libcompositing_rust::display_list::path_shape::Shape;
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
    PathRefused,
    PolygonNotConvex,
    MaskTooLarge,
}

impl ClipFallback {
    pub const ALL: [Self; 4] = [
        Self::PathPerspective,
        Self::PathRefused,
        Self::PolygonNotConvex,
        Self::MaskTooLarge,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::PathPerspective => "path_perspective",
            Self::PathRefused => "path_refused",
            Self::PolygonNotConvex => "polygon_not_convex",
            Self::MaskTooLarge => "mask_too_large",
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

/// What a clip of a chain adds for the renderer.
#[derive(Clone, Debug)]
enum LevelClip {
    /// Nothing, as for a rect that is not finite, or a clip that does not clip.
    Nothing,
    /// A rect of whole pixels that the scissor rect takes.
    Scissor(Edges),
    Element(NativeElement),
}

/// The clip of a draw inside an offscreen: the bounds of the clip in pixels of the offscreen, whether the clip leaves
/// every pixel of them, and where a draw lands under it, or why the renderer cannot take it.
#[derive(Clone, Debug)]
pub struct ChainClip {
    pub bounds: Edges,
    pub whole: bool,
    pub placement: Result<Placement, ClipFallback>,
}

/// The clip of the elements, outermost first, inside an offscreen whose pixels are within `base`.
pub fn chain_clip(
    base: Edges,
    elements: &[ClipElement<'_>],
    coverages: &mut PathCoverages,
    max_texture_side: u32,
) -> ChainClip {
    let mut levels = Vec::with_capacity(elements.len() + 1);
    levels.push((base, true));
    for element in elements {
        let (bounds, whole) = *levels.last().expect("the base is a level");
        levels.push(clip_after(bounds, whole, element));
    }
    let (bounds, whole) = *levels.last().expect("the base is a level");
    ChainClip {
        bounds,
        whole,
        placement: placement_of(&levels, elements, coverages, max_texture_side),
    }
}

fn placement_of(
    levels: &[(Edges, bool)],
    elements: &[ClipElement<'_>],
    coverages: &mut PathCoverages,
    max_texture_side: u32,
) -> Result<Placement, ClipFallback> {
    let (bounds, whole) = *levels.last().expect("the base is a level");
    if whole {
        return Ok(Placement::rect(bounds.to_int_rect()));
    }
    let mut scissor = bounds;
    let mut native = Vec::new();
    for (index, element) in elements.iter().enumerate() {
        let (below, (level_bounds, level_whole)) = (levels[index], levels[index + 1]);
        let clip = if level_whole {
            LevelClip::Scissor(level_bounds)
        } else {
            level_clip(element, below.0, coverages)?
        };
        match clip {
            LevelClip::Nothing => {}
            LevelClip::Scissor(edges) => scissor = scissor.intersected(edges),
            LevelClip::Element(element) => native.push(element),
        }
    }
    if native.is_empty() {
        return Ok(Placement::rect(scissor.to_int_rect()));
    }
    let clip = NativeClip {
        elements: native,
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

/// What a clip adds for the renderer, inside the bounds of the clip around it and whether that one is whole.
fn level_clip(
    element: &ClipElement<'_>,
    before: Edges,
    coverages: &mut PathCoverages,
) -> Result<LevelClip, ClipFallback> {
    match element {
        ClipElement::Rect { clip, matrix } => {
            let mode = clip_mode(clip.mode);
            let rect = sorted(make_xywh(clip.rect.x, clip.rect.y, clip.rect.width, clip.rect.height));
            if !is_finite(&rect) {
                return Ok(LevelClip::Nothing);
            }
            let device = normalized_perspective(matrix);
            if !clip.corner_radii.has_any_radius() && is_scale_translate(&device) {
                let mapped = map_rect_scale_translate(&device, rect);
                if mapped.iter().all(|edge| is_nearly_whole(*edge)) {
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
            let radii = radii_of(clip.corner_radii);
            let local = Rect::new(rect[0], rect[1], rect[2] - rect[0], rect[3] - rect[1]);
            Ok(LevelClip::Element(NativeElement {
                shape: rounded_rect_shape(&device, local, radii),
                mode,
            }))
        }
        ClipElement::Path {
            path,
            winding_rule,
            mode,
            matrix,
            shape,
        } => {
            let mode = clip_mode(*mode);
            let geometry = path.path();
            if let Some((rect, radii)) = shape.as_ref().and_then(rounded_rect_of_shape) {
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
            let region = before.intersected(shape);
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
            push_path_key(&mut key, geometry.verbs(), geometry.points(), geometry.conic_weights());
            let coverage = clip_path_coverage(coverages, &key, mapping, *winding_rule, region, || {
                path_elements(
                    geometry.verbs().iter().copied(),
                    geometry.points(),
                    geometry.conic_weights(),
                )
            })?;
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
        region: shape_draws::to_gpu_int_rect(region),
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
/// only scales by positive factors and translates, else under the matrix.
/// The rect and the radii of a shape that is a rect, a rounded rect, a circle, or an ellipse that is not turned. None
/// for any other shape, and for one with a number that is not finite, a negative radius or a rounded rect whose
/// corners are out of order.
pub fn rounded_rect_of_shape(shape: &Shape) -> Option<(Rect, CornerRadii)> {
    let (x0, y0, x1, y1, radii) = match *shape {
        Shape::Rect { x0, y0, x1, y1 } => (x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1), [Default::default(); 4]),
        Shape::RoundRect { x0, y0, x1, y1, radii } => (x0, y0, x1, y1, radii),
        Shape::Ellipse {
            center,
            radii,
            rotation,
            ..
        } if rotation == 0.0 || radii.width == radii.height => {
            let (x, y, width, height) = (center.x, center.y, radii.width, radii.height);
            (x - width, y - height, x + width, y + height, [radii; 4])
        }
        Shape::Ellipse { .. } | Shape::Line { .. } => return None,
    };
    let numbers = [x0, y0, x1, y1]
        .into_iter()
        .chain(radii.iter().flat_map(|radius| [radius.width, radius.height]));
    if !numbers.clone().all(f32::is_finite) || radii.iter().any(|radius| radius.width < 0.0 || radius.height < 0.0) {
        return None;
    }
    let [top_left, top_right, bottom_right, bottom_left] =
        radii.map(|radius| CornerRadius::new(radius.width, radius.height));
    let radii = CornerRadii {
        top_left,
        top_right,
        bottom_right,
        bottom_left,
    };
    (x0 <= x1 && y0 <= y1).then(|| (Rect::new(x0, y0, x1 - x0, y1 - y0), radii))
}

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
