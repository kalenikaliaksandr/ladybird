/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The shadows of the GPU painter, as the Skia player draws them, see DisplayListPlayerSkia.cpp. Each shadow is one
//! `Draw::Shadow` of the renderer. Its sigma is half its blur radius, divided as whole numbers, as the player divides
//! it.
//!
//! - PaintOuterBoxShadow: the shadow rect with its radii, blurred, outside the rounded rect of the box.
//! - PaintInnerBoxShadow: the outer shadow rect without the inner shadow rect, blurred, inside the rounded rect of the
//!   box. The outer shadow rect reaches past the blur around the inner one, so the coverage of the ring is exact.
//! - PaintPathBoxShadow: the shape of the shadow moved by the offset, blurred, outside the shape of the box. For an
//!   inner shadow: a rect that reaches past the blur around the shape, without the moved shape of the shadow, blurred,
//!   inside the shape of the box. A path that outlines a rounded rect is that rounded rect, as for a fill of the path,
//!   so that the shadow of a box shaped as a rounded rect is the one of a box with border-radius. Where the command
//!   gives a spread but no path for it, the player grows or shrinks the shape by the outline of a stroke along it with
//!   path operations; here, the coverages of the shape and of that outline are joined, see `spread_fills()`.
//! - PaintTextShadow: for each layer, from the bottom one up, the masks of the glyphs of the run at the offset of the
//!   layer, made in the color of the layer without its alpha, blurred as Skia's blur image filter blurs them, in the
//!   color of the layer. A glyph in color casts the shadow of its alpha, as the player tints the shadow. Several layers
//!   that the player draws in one Skia layer give the same pixels this way, as each is the same raster at a shift by
//!   whole pixels. Under a matrix that scales x and y apart, turns or skews, the painter draws each layer through a
//!   filter, as the player does, see `GpuPainter::text_shadow_through_filters()`.
//!
//! A box shadow without a blur is a fill of its shape without the clipped part, as a ring is drawn, see
//! `shape_draws::ring()`, so that it costs no passes and meets fills of the same shapes exactly. A text shadow without
//! a blur is drawn as the masks of its glyphs, as a glyph run is.
//!
//! Rects and rounded rects under a matrix that scales by positive factors and translates are mapped to pixels as the
//! fills of shape_draws.rs are, so that the edge where a shadow stops is the edge of the fill of the box, and the
//! sigma is scaled as the renderer scales it under such a matrix. Paths are coverage in pixels, as path fills are.
//!
//! The renderer blurs the shapes of all shadows of a draw list in a few passes before the list, and shapes that are
//! alike share one region, see `Draw::Shadow`. A rect without radii that is large enough for its blur needs no region.
//! A blur wider than the renderer draws is drawn by Skia, see `LARGEST_SIGMA`.

use crate::raster_host::FfiCanvasState;
use crate::surfaces::gpu_painter::LeafFallback;
use crate::surfaces::native_clips::{affine_of, mapped_rounded_rect, radii_of};
use crate::surfaces::path_coverage::{CoverageFailure, Fills, Sampling, fill_rule_of};
use crate::surfaces::rounded_rect_paths::rounded_rect_of_path;
use crate::surfaces::shape_draws::{
    Placing, ShapeContext, Shapes, made_path_coverage, outline_scale, outlined, path_bounds, path_coverage, placing,
    sampled_outline_of_stroke,
};
use compositor_renderer::{
    Atlas, BlendMode, Color as GpuColor, CornerRadii, Coverage, CoverageOp, Draw, FillRule, MaskPlacement, PathElement,
    Point, Rect, RoundedRect, Shadow, ShadowClip, ShadowShape, Transform,
};
use libcompositing_rust::display_list::commands::{
    DisplayListDataSpan, PaintInnerBoxShadow, PaintOuterBoxShadow, PaintPathBoxShadow, PaintTextShadow, TextShadowLayer,
};
use libgfx_rust::path::{Path, StrokeStyle};
use libgfx_rust::{CapStyle, Color, FloatMatrix4x4, FloatPoint, IntPoint, IntRect, JoinStyle, WindingRule};
use std::rc::Rc;

/// The longest side of a region of a blur that the renderer makes, see `MAX_POOL_SIDE` in blur.rs of the renderer. A
/// shadow that needs a larger one is drawn by Skia.
const LONGEST_REGION_SIDE: i64 = 4096;

/// The shape of a shadow, holding what it reads.
#[derive(Clone, Debug)]
pub enum ShadowDrawShape {
    RoundedRect(RoundedRect),
    Ring {
        outer: RoundedRect,
        inner: RoundedRect,
    },
    Coverage(Rc<Coverage>),
    /// Masks of the atlas of glyphs.
    Masks(Vec<MaskPlacement>),
}

/// Where a shadow is drawn, holding what it reads.
#[derive(Clone, Debug)]
pub enum ShadowDrawClip {
    InsideRoundedRect(RoundedRect),
    OutsideRoundedRect(RoundedRect),
    InsideCoverage(Rc<Coverage>),
    OutsideCoverage(Rc<Coverage>),
    None,
}

/// One `Draw::Shadow` of the renderer.
#[derive(Clone, Debug)]
pub struct ShadowDraw {
    pub shape: ShadowDrawShape,
    pub transform: Transform,
    pub sigma: f32,
    pub color: GpuColor,
    pub clip: ShadowDrawClip,
    /// The sigma in pixels of the target, which tells how far the blur reaches.
    pub device_sigma: f32,
}

impl ShadowDraw {
    /// The draws of the shadow for the renderer: its masks where it has masks and no blur, else the shadow.
    pub fn push_draws<'a>(&'a self, shadow: &'a Shadow<'a>, atlas: &'a Atlas, draws: &mut Vec<Draw<'a>>) {
        match &self.shape {
            ShadowDrawShape::Masks(masks) if self.sigma <= 0.0 => {
                draws.extend(masks.iter().map(|mask| Draw::DrawMask {
                    atlas,
                    location: mask.location,
                    x: mask.x,
                    y: mask.y,
                    color: self.color,
                    opacity: 1.0,
                    blend_mode: BlendMode::SourceOver,
                }));
            }
            _ => draws.push(Draw::Shadow(shadow)),
        }
    }

    /// The shadow for the renderer, which reads masks from the atlas of glyphs.
    pub fn as_shadow<'a>(&'a self, atlas: &'a Atlas) -> Shadow<'a> {
        let shape = match &self.shape {
            ShadowDrawShape::RoundedRect(rounded) => ShadowShape::RoundedRect(*rounded),
            ShadowDrawShape::Ring { outer, inner } => ShadowShape::Ring {
                outer: *outer,
                inner: *inner,
            },
            ShadowDrawShape::Coverage(coverage) => ShadowShape::Coverage(coverage),
            ShadowDrawShape::Masks(masks) => ShadowShape::Masks { atlas, masks },
        };
        let clip = match &self.clip {
            ShadowDrawClip::InsideRoundedRect(rounded) => ShadowClip::InsideRoundedRect(*rounded),
            ShadowDrawClip::OutsideRoundedRect(rounded) => ShadowClip::OutsideRoundedRect(*rounded),
            ShadowDrawClip::InsideCoverage(coverage) => ShadowClip::InsideCoverage(coverage),
            ShadowDrawClip::OutsideCoverage(coverage) => ShadowClip::OutsideCoverage(coverage),
            ShadowDrawClip::None => ShadowClip::None,
        };
        Shadow {
            shape,
            transform: self.transform,
            sigma: self.sigma,
            color: self.color,
            clip,
        }
    }

    /// The bytes of coverage that the shadow reads.
    pub fn coverage_bytes(&self) -> usize {
        let shape = match &self.shape {
            ShadowDrawShape::Coverage(coverage) => coverage.alphas().len(),
            _ => 0,
        };
        let clip = match &self.clip {
            ShadowDrawClip::InsideCoverage(coverage) | ShadowDrawClip::OutsideCoverage(coverage) => {
                coverage.alphas().len()
            }
            _ => 0,
        };
        shape + clip
    }

    /// About how many texels of regions the shadow takes in the passes before a list, at most, see `bounds()`.
    pub fn region_texels(&self, scissor: IntRect) -> u64 {
        self.region(scissor).map_or(0, |(width, height, scale)| {
            let staging = matches!(self.shape, ShadowDrawShape::Coverage(_) | ShadowDrawShape::Masks(_)) && scale > 1;
            let level = (width / scale + 1) * (height / scale + 1);
            (2 * level + if staging { width * height } else { 0 }) as u64
        })
    }

    /// Whether the regions of the shadow fit the renderer.
    fn fits(&self, scissor: IntRect) -> bool {
        self.region(scissor).is_none_or(|(width, height, scale)| {
            let staging = matches!(self.shape, ShadowDrawShape::Coverage(_) | ShadowDrawShape::Masks(_));
            let longest = if staging {
                width.max(height)
            } else {
                width.max(height) / scale
            };
            longest < LONGEST_REGION_SIDE
        })
    }

    /// About the size of the region that the renderer blurs for the shadow, and the scale of its level: the bounds of
    /// the shape in pixels, grown by the reach of the blur, within the scissor rect grown by twice that reach. The
    /// renderer blurs at a level coarser by a power of two where the sigma is at least 12 pixels, see blur.rs of the
    /// renderer. None where the shadow needs no region.
    fn region(&self, scissor: IntRect) -> Option<(i64, i64, i64)> {
        let sigma = f64::from(self.device_sigma);
        // Masks without a blur are drawn as they are.
        if matches!(self.shape, ShadowDrawShape::Masks(_)) && self.sigma <= 0.0 {
            return None;
        }
        let mut scale = 1i64;
        while sigma / (2 * scale) as f64 >= 6.0 {
            scale *= 2;
        }
        let reach = (3.0 * sigma).ceil() as i64 + 2 * scale + 2;
        let [left, top, right, bottom] = self.device_bounds()?;
        let grown = |edges: [i64; 4], by: i64| [edges[0] - by, edges[1] - by, edges[2] + by, edges[3] + by];
        let within = grown(
            [
                i64::from(scissor.x),
                i64::from(scissor.y),
                i64::from(scissor.right()),
                i64::from(scissor.bottom()),
            ],
            2 * reach,
        );
        let [left, top, right, bottom] = grown([left, top, right, bottom], reach);
        let width = right.min(within[2]) - left.max(within[0]);
        let height = bottom.min(within[3]) - top.max(within[1]);
        (width > 0 && height > 0).then_some((width, height, scale))
    }

    /// The pixels that the shape touches.
    fn device_bounds(&self) -> Option<[i64; 4]> {
        let of_rect = |rect: Rect| -> Option<[i64; 4]> {
            let m = self.transform.elements.map(|row| row.map(f64::from));
            let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
            let (left, top) = (f64::from(rect.x), f64::from(rect.y));
            let (right, bottom) = (left + f64::from(rect.width), top + f64::from(rect.height));
            for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
                let w = m[3][0] * x + m[3][1] * y + m[3][3];
                if w.is_nan() || w <= 1e-6 {
                    return None;
                }
                let (x, y) = (
                    (m[0][0] * x + m[0][1] * y + m[0][3]) / w,
                    (m[1][0] * x + m[1][1] * y + m[1][3]) / w,
                );
                bounds = [bounds[0].min(x), bounds[1].min(y), bounds[2].max(x), bounds[3].max(y)];
            }
            let clamp = |value: f64| value.clamp(-1e9, 1e9) as i64;
            bounds.iter().all(|value| value.is_finite()).then(|| {
                [
                    clamp(bounds[0].floor()) - 1,
                    clamp(bounds[1].floor()) - 1,
                    clamp(bounds[2].ceil()) + 1,
                    clamp(bounds[3].ceil()) + 1,
                ]
            })
        };
        match &self.shape {
            ShadowDrawShape::RoundedRect(rounded) | ShadowDrawShape::Ring { outer: rounded, .. } => {
                of_rect(rounded.rect)
            }
            ShadowDrawShape::Coverage(coverage) => {
                let clip = coverage.clip();
                let (x, y) = (i64::from(clip.x), i64::from(clip.y));
                Some([x, y, x + i64::from(clip.width), y + i64::from(clip.height)])
            }
            ShadowDrawShape::Masks(masks) => masks
                .iter()
                .map(|mask| {
                    let (x, y) = (i64::from(mask.x), i64::from(mask.y));
                    let size = mask.location.rect;
                    [x, y, x + i64::from(size.width), y + i64::from(size.height)]
                })
                .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]),
        }
    }
}

/// How far a blur of the sigma in pixels reaches, with a margin.
pub fn blur_reach(device_sigma: f32) -> i32 {
    let sigma = f64::from(device_sigma.max(0.0)).min(500.0);
    (3.0 * sigma).ceil() as i32 + 8
}

/// The sigma of a blur radius, as the player computes it.
pub(super) fn sigma_of(blur_radius: i32) -> f32 {
    (blur_radius / 2) as f32
}

fn gpu_color(color: Color) -> GpuColor {
    GpuColor::from_argb(color.0)
}

/// Where the rounded rects of a box shadow are drawn: in pixels of the target, or under the matrix.
struct BoxPlacing {
    matrix: FloatMatrix4x4,
    /// The scale of the sigma where the rects are in pixels.
    scale: Option<f32>,
}

impl BoxPlacing {
    fn new(context: &ShapeContext<'_>, shape: Rect) -> Result<Self, LeafFallback> {
        let scale = match placing(&context.matrix, shape)? {
            Placing::Pixels { matrix } => Some((matrix.elements[0][0] * matrix.elements[1][1]).sqrt()),
            Placing::Transformed(_) => None,
        };
        Ok(Self {
            matrix: context.matrix,
            scale,
        })
    }

    fn rounded(&self, rect: IntRect, radii: libgfx_rust::CornerRadii) -> RoundedRect {
        self.rounded_rect(to_rect(rect), radii_of(radii))
    }

    fn rounded_rect(&self, rect: Rect, radii: CornerRadii) -> RoundedRect {
        let (rect, radii, _) = mapped_rounded_rect(&self.matrix, rect, radii);
        RoundedRect { rect, radii }
    }

    fn transform(&self) -> Transform {
        match self.scale {
            Some(_) => Transform::IDENTITY,
            None => Transform {
                elements: self.matrix.elements,
            },
        }
    }

    fn draw(&self, shape: ShadowDrawShape, sigma: f32, color: Color, clip: ShadowDrawClip) -> ShadowDraw {
        let device_sigma = match self.scale {
            Some(scale) => sigma * scale,
            None => sigma * scale_of(&self.matrix),
        };
        ShadowDraw {
            shape,
            transform: self.transform(),
            sigma: self.scale.map_or(sigma, |scale| sigma * scale),
            color: gpu_color(color),
            clip,
            device_sigma,
        }
    }
}

/// About how much the matrix scales lengths around the origin: the geometric mean of the lengths of its unit vectors.
fn scale_of(matrix: &FloatMatrix4x4) -> f32 {
    let m = &matrix.elements;
    (ak::math::hypot(m[0][0], m[1][0]) * ak::math::hypot(m[0][1], m[1][1])).sqrt()
}

fn to_rect(rect: IntRect) -> Rect {
    Rect::new(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32)
}

/// The most texels that a shadow puts into the data texture of a list where the renderer draws it from its cache of
/// shadows.
pub const CACHED_SHADOW_DATA_TEXELS: usize = 6;

/// The largest sigma in pixels that the renderer blurs with, see `MAX_SIGMA` in blur.rs of the renderer, which takes a
/// larger one as this one. A blurred rounded rect stays within 2 levels of Skia away from the edges of its clip from a
/// sigma of 2 up to 100, and the blurred inside of a ring up to 50. Above that, Skia's ring leaves the exact blur, by up
/// to 45 levels at a sigma of 100, and the renderer's does not.
pub(super) const LARGEST_SIGMA: f32 = 500.0;

fn checked(draw: ShadowDraw, context: &ShapeContext<'_>, out: &mut Vec<ShadowDraw>) -> Result<(), LeafFallback> {
    renderer_draws(&draw, context.scissor)?;
    out.push(draw);
    Ok(())
}

/// Why the renderer cannot draw the shadow within the scissor rect, if it cannot.
pub(super) fn renderer_draws(draw: &ShadowDraw, scissor: IntRect) -> Result<(), LeafFallback> {
    if draw.device_sigma.is_nan() || draw.device_sigma > LARGEST_SIGMA {
        return Err(LeafFallback::ShadowLargeBlur);
    }
    if !draw.fits(scissor) {
        return Err(LeafFallback::ShadowTooLarge);
    }
    Ok(())
}

/// A box shadow without a blur, see the module comment.
pub(super) fn unblurred_outer_box_shadow(
    context: &mut ShapeContext<'_>,
    command: &PaintOuterBoxShadow,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    outlined(
        context,
        to_rect(command.shadow_rect),
        to_rect(command.device_content_rect),
        radii_of(command.shadow_corner_radii),
        radii_of(command.content_corner_radii),
        command.color,
        out,
    )
}

/// An inner box shadow without a blur: the box without the inner shadow rect.
pub(super) fn unblurred_inner_box_shadow(
    context: &mut ShapeContext<'_>,
    command: &PaintInnerBoxShadow,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    outlined(
        context,
        to_rect(command.device_content_rect),
        to_rect(command.inner_shadow_rect),
        radii_of(command.content_corner_radii),
        radii_of(command.inner_shadow_corner_radii),
        command.color,
        out,
    )
}

/// Whether the player draws a shadow of the blur radius without a blur.
pub(super) fn is_unblurred(blur_radius: i32) -> bool {
    sigma_of(blur_radius) <= 0.0
}

pub(super) fn outer_box_shadow(
    context: &mut ShapeContext<'_>,
    command: &PaintOuterBoxShadow,
    out: &mut Vec<ShadowDraw>,
) -> Result<(), LeafFallback> {
    if command.color.alpha() == 0 {
        return Ok(());
    }
    let placing = BoxPlacing::new(context, to_rect(command.shadow_rect))?;
    let draw = placing.draw(
        ShadowDrawShape::RoundedRect(placing.rounded(command.shadow_rect, command.shadow_corner_radii)),
        sigma_of(command.blur_radius),
        command.color,
        ShadowDrawClip::OutsideRoundedRect(placing.rounded(command.device_content_rect, command.content_corner_radii)),
    );
    checked(draw, context, out)
}

pub(super) fn inner_box_shadow(
    context: &mut ShapeContext<'_>,
    command: &PaintInnerBoxShadow,
    out: &mut Vec<ShadowDraw>,
) -> Result<(), LeafFallback> {
    if command.color.alpha() == 0 {
        return Ok(());
    }
    let placing = BoxPlacing::new(context, to_rect(command.outer_shadow_rect))?;
    let draw = placing.draw(
        ShadowDrawShape::Ring {
            outer: placing.rounded(command.outer_shadow_rect, command.content_corner_radii),
            inner: placing.rounded(command.inner_shadow_rect, command.inner_shadow_corner_radii),
        },
        sigma_of(command.blur_radius),
        command.color,
        ShadowDrawClip::InsideRoundedRect(placing.rounded(command.device_content_rect, command.content_corner_radii)),
    );
    checked(draw, context, out)
}

/// The bytes of a span of the payload of a command.
fn span_bytes(payload: &[u8], span: DisplayListDataSpan) -> Result<&[u8], LeafFallback> {
    let start = span.offset as usize;
    payload
        .get(start..start + span.size as usize)
        .ok_or(LeafFallback::Shape)
}

/// The elements of a path, moved by an offset.
fn moved_elements(path: &Path, dx: f32, dy: f32) -> Vec<PathElement> {
    let moved = |point: Point| Point::new(point.x + dx, point.y + dy);
    crate::surfaces::path_coverage::path_elements(path.verbs().iter().copied(), path.points(), path.conic_weights())
        .map(|element| match element {
            PathElement::MoveTo(point) => PathElement::MoveTo(moved(point)),
            PathElement::LineTo(point) => PathElement::LineTo(moved(point)),
            PathElement::QuadTo(control, point) => PathElement::QuadTo(moved(control), moved(point)),
            PathElement::ConicTo(control, point, weight) => PathElement::ConicTo(moved(control), moved(point), weight),
            PathElement::CubicTo(first, second, point) => {
                PathElement::CubicTo(moved(first), moved(second), moved(point))
            }
            PathElement::Close => PathElement::Close,
        })
        .collect()
}

/// The miter limit of the outline that grows or shrinks the shape of a shadow by its spread, which is that of Skia's
/// strokes, as the player does not set one.
const SPREAD_MITER_LIMIT: f32 = 4.0;

/// The key of the coverage of the shape of a shadow with a spread that the command does not give as a path.
fn spread_key(kind: u8, bounds: &[f32], dx: f32, dy: f32, spread: Option<(f32, CoverageOp)>, path: &[u8]) -> Vec<u8> {
    let mut key = vec![kind];
    let (width, op) = spread.unwrap_or((0.0, CoverageOp::Union));
    for value in bounds.iter().chain(&[dx, dy, width]) {
        key.extend_from_slice(&value.to_bits().to_le_bytes());
    }
    key.push(u8::from(op == CoverageOp::Union));
    key.extend_from_slice(path);
    key
}

/// The coverage of the shape moved by the offset, grown or shrunk by the spread as the player does it: joined with the
/// outline of a stroke along the shape with miter joins, twice as wide as the spread. `scale` is that of the matrix,
/// see `outline_scale()`.
fn spread_fills(
    fills: &mut Fills<'_>,
    shape: &Path,
    rule: FillRule,
    dx: f32,
    dy: f32,
    spread: Option<(f32, CoverageOp)>,
    scale: f32,
) -> Result<Coverage, CoverageFailure> {
    let fill = fills.fill(moved_elements(shape, dx, dy), rule, Sampling::Area)?;
    let Some((spread, op)) = spread else {
        return Ok(fill);
    };
    let style = StrokeStyle {
        thickness: 2.0 * spread,
        cap_style: CapStyle::Butt,
        join_style: JoinStyle::Miter,
        miter_limit: SPREAD_MITER_LIMIT,
        dash_array: Vec::new(),
        dash_offset: 0.0,
    };
    let (outline, sampling) = sampled_outline_of_stroke(shape, &style, scale, spread * SPREAD_MITER_LIMIT);
    let outline = fills.fill(moved_elements(&outline, dx, dy), FillRule::NonZero, sampling)?;
    fills.combine(&fill, &outline, op)
}

fn winding_of(path: &Path) -> WindingRule {
    if path.geometry_data().fill_rule == WindingRule::EvenOdd as u8 {
        WindingRule::EvenOdd
    } else {
        WindingRule::Nonzero
    }
}

pub(super) fn path_box_shadow(
    context: &mut ShapeContext<'_>,
    command: &PaintPathBoxShadow,
    payload: &[u8],
    out: &mut Vec<ShadowDraw>,
) -> Result<(), LeafFallback> {
    if command.color.alpha() == 0 {
        return Ok(());
    }
    // The coverage of the paths is in pixels of the target, where the blur takes no perspective.
    if affine_of(&context.matrix).is_none() {
        return Err(LeafFallback::ShadowPerspective);
    }
    let shape_bytes = span_bytes(payload, command.shape_path_data)?;
    let (shadow_bytes, spread) = if !command.spread_shadow_shape_path_data.is_empty() {
        (span_bytes(payload, command.spread_shadow_shape_path_data)?, None)
    } else if command.spread_distance != 0.0 {
        if !command.spread_distance.is_finite() {
            return Err(LeafFallback::Shape);
        }
        let grows = (command.spread_distance > 0.0) != command.inner;
        let op = if grows {
            CoverageOp::Union
        } else {
            CoverageOp::Difference
        };
        (shape_bytes, Some((command.spread_distance.abs(), op)))
    } else {
        (shape_bytes, None)
    };
    let shape = Path::from_serialized_bytes(shape_bytes);
    let shadow = Path::from_serialized_bytes(shadow_bytes);
    let (Some(shape_bounds), Some(mut shadow_bounds)) = (path_bounds(&shape), path_bounds(&shadow)) else {
        return Ok(());
    };
    // A spread that grows the shape grows its bounds by as far as the miters of the outline reach.
    if let Some((spread, CoverageOp::Union)) = spread {
        let reach = spread * SPREAD_MITER_LIMIT;
        shadow_bounds = [
            shadow_bounds[0] - reach,
            shadow_bounds[1] - reach,
            shadow_bounds[2] + reach,
            shadow_bounds[3] + reach,
        ];
    }
    let sigma = if command.blur_radius > 0 {
        sigma_of(command.blur_radius)
    } else {
        0.0
    };
    let device_sigma = sigma * scale_of(&context.matrix);
    let margin = 2 * blur_reach(device_sigma);
    let (dx, dy) = (command.offset.x, command.offset.y);
    // A path that outlines a rounded rect is that rounded rect, as for a fill of the path, see rounded_rect_paths.rs.
    // So a box with the shape of a rounded rect casts the shadow that a box with border-radius casts.
    let rounded = |path: &Path| rounded_rect_of_path(path.verbs(), path.points(), path.conic_weights());
    let shape_rect = rounded(&shape);
    let shadow_rect = rounded(&shadow)
        .filter(|_| spread.is_none())
        .map(|(rect, radii)| (Rect::new(rect.x + dx, rect.y + dy, rect.width, rect.height), radii));
    let placing = match (shape_rect, shadow_rect) {
        (None, None) => None,
        (Some((rect, _)), _) | (None, Some((rect, _))) => Some(BoxPlacing::new(context, rect)?),
    };

    // The clip of the shape of the box, as a fill of its path makes it.
    let clip = match (shape_rect, &placing) {
        (Some((rect, radii)), Some(placing)) => {
            let rounded = placing.rounded_rect(rect, radii);
            Some(if command.inner {
                ShadowDrawClip::InsideRoundedRect(rounded)
            } else {
                ShadowDrawClip::OutsideRoundedRect(rounded)
            })
        }
        _ => {
            let mut key = vec![b'f'];
            key.extend_from_slice(shape_bytes);
            let rule = fill_rule_of(winding_of(&shape));
            let coverage = path_coverage(context, &key, rule, shape_bounds, 0, || {
                Some(crate::surfaces::path_coverage::path_elements(
                    shape.verbs().iter().copied(),
                    shape.points(),
                    shape.conic_weights(),
                ))
            })?;
            coverage.map(|coverage| {
                if command.inner {
                    ShadowDrawClip::InsideCoverage(coverage)
                } else {
                    ShadowDrawClip::OutsideCoverage(coverage)
                }
            })
        }
    };
    let clip = match clip {
        Some(clip) => clip,
        // Nothing of the shape is in the target: an inner shadow is not either, and an outer one is not clipped.
        None if command.inner => return Ok(()),
        None => ShadowDrawClip::None,
    };

    let shape = if command.inner {
        // As the player: a rect around the shape that reaches past the blur, without the moved shape of the shadow.
        let reach = command.spread_distance.abs() + dx.abs() + dy.abs() + (command.blur_radius * 2) as f32 + 1.0;
        let [left, top, right, bottom] = [
            shape_bounds[0] - reach,
            shape_bounds[1] - reach,
            shape_bounds[2] + reach,
            shape_bounds[3] + reach,
        ];
        match (shadow_rect, &placing) {
            (Some((rect, radii)), Some(placing)) => Some(ShadowDrawShape::Ring {
                outer: placing.rounded_rect(Rect::new(left, top, right - left, bottom - top), CornerRadii::default()),
                inner: placing.rounded_rect(rect, radii),
            }),
            _ if spread.is_some() => {
                let bounds = [left, top, right, bottom];
                let key = spread_key(b'I', &bounds, dx, dy, spread, shadow_bytes);
                let rule = fill_rule_of(winding_of(&shadow));
                let scale = outline_scale(&context.matrix);
                made_path_coverage(context, &key, bounds, margin, |fills| {
                    let rect = vec![
                        PathElement::MoveTo(Point::new(left, top)),
                        PathElement::LineTo(Point::new(right, top)),
                        PathElement::LineTo(Point::new(right, bottom)),
                        PathElement::LineTo(Point::new(left, bottom)),
                        PathElement::Close,
                    ];
                    let rect = fills.fill(rect, FillRule::NonZero, Sampling::Area)?;
                    let spread_shape = spread_fills(fills, &shadow, rule, dx, dy, spread, scale)?;
                    fills.combine(&rect, &spread_shape, CoverageOp::Difference)
                })?
                .map(ShadowDrawShape::Coverage)
            }
            _ => {
                let mut key = vec![b'i'];
                for value in [left, top, right, bottom, dx, dy] {
                    key.extend_from_slice(&value.to_bits().to_le_bytes());
                }
                key.extend_from_slice(shadow_bytes);
                let elements = || {
                    let mut elements = vec![
                        PathElement::MoveTo(Point::new(left, top)),
                        PathElement::LineTo(Point::new(right, top)),
                        PathElement::LineTo(Point::new(right, bottom)),
                        PathElement::LineTo(Point::new(left, bottom)),
                        PathElement::Close,
                    ];
                    elements.extend(moved_elements(&shadow, dx, dy));
                    Some(elements)
                };
                let bounds = [left, top, right, bottom];
                path_coverage(context, &key, FillRule::EvenOdd, bounds, margin, elements)?
                    .map(ShadowDrawShape::Coverage)
            }
        }
    } else {
        match (shadow_rect, &placing) {
            (Some((rect, radii)), Some(placing)) => {
                Some(ShadowDrawShape::RoundedRect(placing.rounded_rect(rect, radii)))
            }
            _ if spread.is_some() => {
                let bounds = [
                    shadow_bounds[0] + dx,
                    shadow_bounds[1] + dy,
                    shadow_bounds[2] + dx,
                    shadow_bounds[3] + dy,
                ];
                let key = spread_key(b'O', &[], dx, dy, spread, shadow_bytes);
                let rule = fill_rule_of(winding_of(&shadow));
                let scale = outline_scale(&context.matrix);
                made_path_coverage(context, &key, bounds, margin, |fills| {
                    spread_fills(fills, &shadow, rule, dx, dy, spread, scale)
                })?
                .map(ShadowDrawShape::Coverage)
            }
            _ => {
                let mut key = vec![b'o'];
                for value in [dx, dy] {
                    key.extend_from_slice(&value.to_bits().to_le_bytes());
                }
                key.extend_from_slice(shadow_bytes);
                let bounds = [
                    shadow_bounds[0] + dx,
                    shadow_bounds[1] + dy,
                    shadow_bounds[2] + dx,
                    shadow_bounds[3] + dy,
                ];
                let rule = fill_rule_of(winding_of(&shadow));
                path_coverage(context, &key, rule, bounds, margin, || {
                    Some(moved_elements(&shadow, dx, dy))
                })?
                .map(ShadowDrawShape::Coverage)
            }
        }
    };
    let Some(shape) = shape else {
        return Ok(());
    };
    let draw = match &placing {
        Some(placing) => placing.draw(shape, sigma, command.color, clip),
        // The coverage is in pixels; the matrix scales the sigma.
        None => ShadowDraw {
            shape,
            transform: Transform {
                elements: context.matrix.elements,
            },
            sigma,
            color: gpu_color(command.color),
            clip,
            device_sigma,
        },
    };
    checked(draw, context, out)
}

/// What a text shadow needs of the painter: the masks of the glyphs of the run at a translation, with the rect of a
/// vertical run moved by whole pixels, in a color, that reach into a rect of pixels. None where the run draws nothing.
pub(super) type PlaceGlyphs<'a> =
    dyn FnMut(FloatPoint, IntPoint, Color, IntRect) -> Result<Option<Vec<MaskPlacement>>, LeafFallback> + 'a;

pub(super) fn text_shadow(
    command: &PaintTextShadow,
    layers: &[TextShadowLayer],
    state: &FfiCanvasState,
    place: &mut PlaceGlyphs<'_>,
    out: &mut Vec<ShadowDraw>,
) -> Result<(), LeafFallback> {
    // NB: Skia's blur image filter blurs each axis by its own scale. Under other matrices, the painter draws the text
    //     shadow through filters, see `GpuPainter::text_shadow_through_filters()`.
    if !(state.is_scale_translate && state.scale_x > 0.0 && state.scale_x == state.scale_y) {
        return Err(LeafFallback::Matrix);
    }
    for layer in layers {
        if layer.color.alpha() == 0 {
            continue;
        }
        let sigma = sigma_of(layer.blur_radius);
        let device_sigma = sigma * state.scale_x;
        if device_sigma.is_nan() || device_sigma > LARGEST_SIGMA {
            return Err(LeafFallback::ShadowLargeBlur);
        }
        let reach = blur_reach(device_sigma);
        let translation = FloatPoint {
            x: command.translation.x + layer.offset.x,
            y: command.translation.y + layer.offset.y,
        };
        let Some(masks) = place(
            translation,
            layer.rounded_offset,
            layer.color.with_alpha(255),
            state.device_clip.inflated(reach, reach),
        )?
        else {
            continue;
        };
        if masks.is_empty() {
            continue;
        }
        out.push(ShadowDraw {
            shape: ShadowDrawShape::Masks(masks),
            transform: Transform::IDENTITY,
            sigma: device_sigma,
            color: gpu_color(layer.color),
            clip: ShadowDrawClip::None,
            device_sigma,
        });
    }
    Ok(())
}
