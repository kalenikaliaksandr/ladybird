/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The shape draws of the GPU painter, and the geometry of each shape command as the Skia player draws it, see
//! DisplayListPlayerSkia.cpp:
//!
//! - fill_rect and PaintCaret: an antialiased rect. Under a matrix that only scales and translates, where its edges land
//!   on whole pixels, it is a fill of those pixels.
//! - fill_rect_with_rounded_corners: an antialiased rounded rect, or a rect without radii.
//! - FillRoundedRectRing: the outer rounded rect without the inner one, whose radii are the outer radii less the widths
//!   of the edges beside them. A ring without radii under a translation by whole pixels is four bands of whole pixels.
//!   Otherwise the outer shape is drawn under a clip that takes the inner shape away, the cutout. So a ring covers the
//!   same pixels at its outer edge as a fill of the outer shape, and at its inner edge, the pixels that a fill of the
//!   inner shape does not cover. Where an edge has no width, the two outlines lie on each other, and both coverages
//!   would leave a faint line there, so the ring is the coverage of a path with both outlines instead. The renderer
//!   draws an antialiased fill with a color under a cutout as one ring of its own, see `ShapeDraw::as_ring()`, which
//!   gives the same pixels without a clip for each ring.
//! - FillPath with a color: the coverage of the path, with its winding rule and compositing operator. A path of rounded
//!   rects that lie apart, see rounded_rect_paths.rs, is a fill of each rounded rect. With a gradient paint style, it
//!   is the same coverage with the gradient, see gradient_draws.rs.
//! - StrokePath with a color or a gradient: the coverage of the outline that `stroke_to_fill_for_rasterizer()` makes of
//!   the stroke, in pieces that only touch. The rasterizer adds the coverage of the pieces, so where the strokes of two
//!   subpaths can overlap, or pieces of one stroke still overlap, as where the path turns back on itself or its lines
//!   are shorter than the stroke is wide, Skia draws it. Skia draws a stroke without width as a hairline, which is not
//!   drawn here either.
//! - DrawLine: a stroke of the line with butt caps; dotted lines are dashes of no length with round caps, and dashed lines
//!   dashes as long as their gaps, with the ends moved as the player moves them.
//! - DrawRect: a stroke of one pixel, which is the rect grown by half a pixel without the rect shrunk by half a pixel.
//! - DrawEllipse: the coverage of the stroke of the ellipse.
//! - paint_scrollbar: the gutter rect, the thumb as a rounded rect, and its outline as a ring of one pixel. Skia does not
//!   antialias a rect or a thumb on whole local units: their pixels are those whose centers are inside.
//!
//! Rects and rounded rects under a matrix that scales by positive factors and translates are mapped to pixels as Skia
//! maps them, as the clips of native_clips.rs are, so that a fill, a ring and a clip of the same shape cover the same
//! pixels. A shape with a part behind the viewer is left to Skia, which cuts it at the plane of the viewer.

use crate::surfaces::canvas_state::{
    is_scale_translate, map_rect_4x4, map_rect_scale_translate, normalized_perspective, round_to_int,
};
use crate::surfaces::gpu_painter::LeafFallback;
use crate::surfaces::gradient_draws::{self, Fill, GradientCache};
use crate::surfaces::native_clips::{NativeElement, NativeShape, affine_of, mapped_rounded_rect, radii_of};
use crate::surfaces::path_coverage::{
    CoverageFailure, PathCoverages, PathFill, fill_rule_of, path_elements, projected_path, push_floats_key,
};
use crate::surfaces::rounded_rect_paths::rounded_rects_of_contours;
use compositor_renderer::{
    AffineTransform, BlendMode, ClipMode, Color as GpuColor, CornerRadii, CornerRadius, Coverage, Draw, FillRule,
    Gradient, IntRect as GpuIntRect, Paint, PathElement, Point, Rect, RoundedRect, RoundedRectRing, Transform,
};
use libcompositing_rust::display_list::commands::{
    DisplayListCommandType, DisplayListDataSpan, DisplayListPaintStyle, DrawEllipse, DrawLine, DrawRect, FillPath,
    FillRoundedRectRing, PathPaintKind, StrokePath,
};
use libcompositing_rust::host::PresentedScrollbar;
use libgfx_rust::path::{Path, StrokeStyle};
use libgfx_rust::{
    CapStyle, Color, CompositingAndBlendingOperator, FloatMatrix4x4, FloatPoint, FloatRect, IntRect, JoinStyle,
    LineStyle, ShouldAntiAlias,
};
use std::rc::Rc;

/// The most pixels of the coverage of a path that is made over its whole bounds, so that it serves other clips too.
/// The coverage of a larger path is made within the scissor rect only.
const MOST_PIXELS_OF_WHOLE_COVERAGE: i64 = 2048 * 2048;

/// What a shape draw paints its pixels with.
#[derive(Clone, Debug)]
pub enum ShapePaint {
    Color(GpuColor),
    /// A gradient whose space maps to the local space of the draw.
    Gradient(Rc<Gradient>),
}

impl ShapePaint {
    fn as_paint(&self) -> Paint<'_> {
        match self {
            Self::Color(color) => Paint::Color(*color),
            Self::Gradient(gradient) => Paint::Gradient(gradient),
        }
    }
}

/// One draw of the renderer for a shape, which holds the coverage and the gradient that it reads.
#[derive(Clone, Debug)]
pub enum ShapeDraw {
    FillRect {
        rect: Rect,
        transform: Transform,
        paint: ShapePaint,
        blend_mode: BlendMode,
        antialias: bool,
    },
    FillRoundedRect {
        rect: Rect,
        radii: CornerRadii,
        transform: Transform,
        paint: ShapePaint,
        blend_mode: BlendMode,
    },
    FillCoverage {
        coverage: Rc<Coverage>,
        paint: ShapePaint,
        opacity: f32,
        blend_mode: BlendMode,
    },
}

impl ShapeDraw {
    pub fn as_draw(&self) -> Draw<'_> {
        match self {
            Self::FillRect {
                rect,
                transform,
                paint,
                blend_mode,
                antialias,
            } => Draw::FillRect {
                rect: *rect,
                transform: *transform,
                paint: paint.as_paint(),
                blend_mode: *blend_mode,
                antialias: *antialias,
            },
            Self::FillRoundedRect {
                rect,
                radii,
                transform,
                paint,
                blend_mode,
            } => Draw::FillRoundedRect {
                rect: *rect,
                radii: *radii,
                transform: *transform,
                paint: paint.as_paint(),
                blend_mode: *blend_mode,
            },
            Self::FillCoverage {
                coverage,
                paint,
                opacity,
                blend_mode,
            } => Draw::FillCoverage {
                coverage,
                paint: paint.as_paint(),
                opacity: *opacity,
                blend_mode: *blend_mode,
            },
        }
    }

    pub fn paint(&self) -> &ShapePaint {
        match self {
            Self::FillRect { paint, .. } | Self::FillRoundedRect { paint, .. } | Self::FillCoverage { paint, .. } => {
                paint
            }
        }
    }

    /// The bytes of coverage that the draw reads.
    pub fn coverage_bytes(&self) -> usize {
        match self {
            Self::FillCoverage { coverage, .. } => coverage.alphas().len(),
            _ => 0,
        }
    }

    /// The texels of the data of its gradient that the draw puts into the data texture of a list.
    pub fn gradient_texels(&self) -> usize {
        match self.paint() {
            ShapePaint::Color(_) => 0,
            ShapePaint::Gradient(gradient) => gradient_draws::data_texels(gradient),
        }
    }

    /// The ring of the renderer that gives the pixels of this draw under a clip that takes the cutout away too. The
    /// renderer has one for an antialiased rect or rounded rect with a color, where the cutout is a rounded rect under
    /// the same transform.
    pub fn as_ring(&self, cutout: &NativeElement) -> Option<RoundedRectRing<'static>> {
        let (rect, radii, transform, paint, blend_mode) = match self {
            Self::FillRect {
                rect,
                transform,
                paint,
                blend_mode,
                antialias: true,
            } => (rect, CornerRadii::default(), transform, paint, blend_mode),
            Self::FillRoundedRect {
                rect,
                radii,
                transform,
                paint,
                blend_mode,
            } => (rect, *radii, transform, paint, blend_mode),
            _ => return None,
        };
        let ShapePaint::Color(color) = paint else {
            return None;
        };
        let NativeElement {
            shape:
                NativeShape::RoundedRect {
                    rect: inner,
                    radii: inner_radii,
                    transform: inner_transform,
                },
            mode: ClipMode::Difference,
        } = cutout
        else {
            return None;
        };
        (transform == inner_transform).then_some(RoundedRectRing {
            outer: RoundedRect { rect: *rect, radii },
            inner: RoundedRect {
                rect: *inner,
                radii: *inner_radii,
            },
            transform: *transform,
            paint: Paint::Color(*color),
            blend_mode: *blend_mode,
        })
    }
}

/// The texels that a ring of the renderer puts into the data texture of a list.
pub const RING_DATA_TEXELS: usize = 3;

/// The draws of one shape command.
#[derive(Default)]
pub struct Shapes {
    /// Each draw, and whether it is drawn under the cutout too.
    pub draws: Vec<(ShapeDraw, bool)>,
    /// A clip element that takes the inside of a ring away, besides the clip of the save stack.
    pub cutout: Option<NativeElement>,
}

impl Shapes {
    pub fn clear(&mut self) {
        self.draws.clear();
        self.cutout = None;
    }

    fn push(&mut self, draw: ShapeDraw) {
        self.draws.push((draw, false));
    }

    /// Whether a draw paints with a gradient.
    pub fn has_gradient(&self) -> bool {
        self.draws
            .iter()
            .any(|(draw, _)| matches!(draw.paint(), ShapePaint::Gradient(_)))
    }
}

/// What the shape draws of a command take from the painter.
pub struct ShapeContext<'a> {
    pub matrix: FloatMatrix4x4,
    /// The pixels that the draws can touch.
    pub scissor: IntRect,
    /// All pixels of the target.
    pub target: IntRect,
    pub coverages: &'a mut PathCoverages,
    pub gradients: &'a mut GradientCache,
    /// The corner of the innermost layer, where Skia starts the pattern of the dither of gradients.
    pub dither_origin: [i32; 2],
}

/// The blend mode of the renderer that composites as the operator does in Skia, see `to_skia_blender()`.
pub fn blend_mode_of_operator(operator: CompositingAndBlendingOperator) -> BlendMode {
    use CompositingAndBlendingOperator as Operator;
    match operator {
        Operator::Normal | Operator::SourceOver => BlendMode::SourceOver,
        Operator::Multiply => BlendMode::Multiply,
        Operator::Screen => BlendMode::Screen,
        Operator::Overlay => BlendMode::Overlay,
        Operator::Darken => BlendMode::Darken,
        Operator::Lighten => BlendMode::Lighten,
        Operator::ColorDodge => BlendMode::ColorDodge,
        Operator::ColorBurn => BlendMode::ColorBurn,
        Operator::HardLight => BlendMode::HardLight,
        Operator::SoftLight => BlendMode::SoftLight,
        Operator::Difference => BlendMode::Difference,
        Operator::Exclusion => BlendMode::Exclusion,
        Operator::Hue => BlendMode::Hue,
        Operator::Saturation => BlendMode::Saturation,
        Operator::Color => BlendMode::Color,
        Operator::Luminosity => BlendMode::Luminosity,
        Operator::Clear => BlendMode::Clear,
        Operator::Copy => BlendMode::Source,
        Operator::DestinationOver => BlendMode::DestinationOver,
        Operator::SourceIn => BlendMode::SourceIn,
        Operator::DestinationIn => BlendMode::DestinationIn,
        Operator::SourceOut => BlendMode::SourceOut,
        Operator::DestinationOut => BlendMode::DestinationOut,
        Operator::SourceATop => BlendMode::SourceAtop,
        Operator::DestinationATop => BlendMode::DestinationAtop,
        Operator::Xor => BlendMode::Xor,
        Operator::Lighter => BlendMode::Plus,
        Operator::PlusDarker => BlendMode::PlusDarker,
        Operator::PlusLighter => BlendMode::PlusLighter,
    }
}

fn gpu_color(color: Color) -> GpuColor {
    GpuColor::from_argb(color.0)
}

/// How a matrix places shapes.
pub(super) enum Placing {
    /// It scales by positive factors and translates: shapes are mapped to pixels.
    Pixels { matrix: FloatMatrix4x4 },
    /// Any other matrix that keeps every corner of the shape in front of the viewer.
    Transformed(Transform),
}

pub(super) fn placing(matrix: &FloatMatrix4x4, rect: Rect) -> Result<Placing, LeafFallback> {
    let device = normalized_perspective(matrix);
    let m = &device.elements;
    if is_scale_translate(&device) && m[0][0] > 0.0 && m[1][1] > 0.0 {
        return Ok(Placing::Pixels { matrix: device });
    }
    // A shape with a part behind the viewer is drawn by Skia, which cuts it at the plane of the viewer.
    let [left, top, right, bottom] = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height];
    for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
        let w = matrix.map_vector4([x, y, 0.0, 1.0])[3];
        if w.is_nan() || w <= 1e-4 {
            return Err(LeafFallback::Perspective);
        }
    }
    Ok(Placing::Transformed(Transform {
        elements: matrix.elements,
    }))
}

/// A rect in pixels, mapped as Skia maps it, and its pixels where all its edges are whole.
fn pixels_of(matrix: &FloatMatrix4x4, rect: Rect) -> (Rect, Option<IntRect>) {
    let [left, top, right, bottom] =
        map_rect_scale_translate(matrix, [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height]);
    let fits = |value: f32| value.is_finite() && value == value.floor() && value.abs() < 1e9;
    let whole = [left, top, right, bottom]
        .iter()
        .all(|edge| fits(*edge))
        .then(|| IntRect::new(left as i32, top as i32, (right - left) as i32, (bottom - top) as i32));
    (Rect::new(left, top, right - left, bottom - top), whole)
}

/// An antialiased rect, or one whose pixels are those whose centers are inside, as Skia fills it. Under a matrix that
/// scales by positive factors and translates, those are the pixels between its edges rounded to whole pixels, halves
/// up.
pub(super) fn fill_rect(
    context: &mut ShapeContext<'_>,
    rect: FloatRect,
    fill: &Fill,
    blend_mode: BlendMode,
    antialias: bool,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    if fill.draws_nothing(blend_mode) {
        return Ok(());
    }
    let rect = Rect::new(rect.x, rect.y, rect.width, rect.height);
    let draw = match placing(&context.matrix, rect)? {
        Placing::Pixels { matrix } => {
            let (pixels, whole) = pixels_of(&matrix, rect);
            let paint = fill.paint(context.gradients, context.dither_origin, Some(&matrix))?;
            let rounded = || {
                let [left, top, right, bottom] =
                    map_rect_scale_translate(&matrix, [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height])
                        .map(round_to_int);
                IntRect::new(left, top, right - left, bottom - top)
            };
            match whole.or_else(|| (!antialias).then(rounded)) {
                Some(whole) => {
                    let whole = whole.intersected(context.scissor);
                    if whole.is_empty() {
                        return Ok(());
                    }
                    ShapeDraw::FillRect {
                        rect: to_gpu_rect(whole),
                        transform: Transform::IDENTITY,
                        paint,
                        blend_mode,
                        antialias: false,
                    }
                }
                None => ShapeDraw::FillRect {
                    rect: pixels,
                    transform: Transform::IDENTITY,
                    paint,
                    blend_mode,
                    antialias,
                },
            }
        }
        Placing::Transformed(transform) => ShapeDraw::FillRect {
            rect,
            transform,
            paint: fill.paint(context.gradients, context.dither_origin, None)?,
            blend_mode,
            antialias,
        },
    };
    out.push(draw);
    Ok(())
}

/// An antialiased rounded rect, as Skia's drawRRect() fills it. Without radii, it is an antialiased rect.
pub(super) fn fill_rounded_rect(
    context: &mut ShapeContext<'_>,
    rect: Rect,
    radii: CornerRadii,
    color: Color,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    fill_shape(context, rect, radii, &Fill::Color(color), BlendMode::SourceOver, out)
}

/// An antialiased rounded rect with the blend mode, or an antialiased rect without radii.
fn fill_shape(
    context: &mut ShapeContext<'_>,
    rect: Rect,
    radii: CornerRadii,
    fill: &Fill,
    blend_mode: BlendMode,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    if !has_radii(radii) {
        let rect = FloatRect {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        };
        return fill_rect(context, rect, fill, blend_mode, true, out);
    }
    if fill.draws_nothing(blend_mode) {
        return Ok(());
    }
    let in_pixels = match placing(&context.matrix, rect)? {
        Placing::Pixels { matrix } => Some(matrix),
        Placing::Transformed(_) => None,
    };
    let paint = fill.paint(context.gradients, context.dither_origin, in_pixels.as_ref())?;
    let (rect, radii, transform) = mapped_rounded_rect(&context.matrix, rect, radii);
    out.push(ShapeDraw::FillRoundedRect {
        rect,
        radii,
        transform,
        paint,
        blend_mode,
    });
    Ok(())
}

fn has_radii(radii: CornerRadii) -> bool {
    [radii.top_left, radii.top_right, radii.bottom_right, radii.bottom_left]
        .iter()
        .any(|corner| corner.horizontal > 0.0 && corner.vertical > 0.0)
}

/// See the module comment.
pub(super) fn ring(
    context: &mut ShapeContext<'_>,
    command: &FillRoundedRectRing,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    if command.color.alpha() == 0 {
        return Ok(());
    }
    let [top, right, bottom, left] = command.widths_within_rect();
    let rect = command.rect;
    let inner = IntRect::new(
        rect.x + left,
        rect.y + top,
        rect.width - left - right,
        rect.height - top - bottom,
    );
    let outer = to_gpu_rect(rect);
    let radii = radii_of(command.corner_radii);
    let m = &context.matrix.elements;
    let translates_by_whole_pixels = is_scale_translate(&context.matrix)
        && m[0][0] == 1.0
        && m[1][1] == 1.0
        && m[0][3] == m[0][3].floor()
        && m[1][3] == m[1][3].floor();
    if !command.corner_radii.has_any_radius() && translates_by_whole_pixels {
        let bands = [
            (rect.x, rect.y, rect.width, top),
            (rect.x, inner.y + inner.height, rect.width, bottom),
            (rect.x, inner.y, left, inner.height),
            (inner.x + inner.width, inner.y, right, inner.height),
        ];
        for (x, y, width, height) in bands {
            if width > 0 && height > 0 {
                let band = FloatRect {
                    x: x as f32,
                    y: y as f32,
                    width: width as f32,
                    height: height as f32,
                };
                fill_rect(
                    context,
                    band,
                    &Fill::Color(command.color),
                    BlendMode::SourceOver,
                    true,
                    out,
                )?;
            }
        }
        return Ok(());
    }
    if inner.is_empty() {
        return fill_rounded_rect(context, outer, radii, command.color, out);
    }
    let inner_corner = |corner: libgfx_rust::CornerRadius, horizontal_width: i32, vertical_width: i32| {
        CornerRadius::new(
            (corner.horizontal_radius - horizontal_width).max(0) as f32,
            (corner.vertical_radius - vertical_width).max(0) as f32,
        )
    };
    let corners = command.corner_radii;
    let inner_radii = CornerRadii {
        top_left: inner_corner(corners.top_left, left, top),
        top_right: inner_corner(corners.top_right, right, top),
        bottom_right: inner_corner(corners.bottom_right, right, bottom),
        bottom_left: inner_corner(corners.bottom_left, left, bottom),
    };
    let inner = to_gpu_rect(inner);
    // An edge without width has the inner outline on the outer one, where a fill under a cutout would leave pixels
    // that both cover partly. The coverage of the path with both outlines has none there.
    if [top, right, bottom, left].contains(&0) {
        return ring_as_path(context, outer, radii, inner, inner_radii, command.color, out);
    }
    let start = out.draws.len();
    fill_rounded_rect(context, outer, radii, command.color, out)?;
    for (_, cut) in &mut out.draws[start..] {
        *cut = true;
    }
    placing(&context.matrix, inner)?;
    let (rect, radii, transform) = mapped_rounded_rect(&context.matrix, inner, inner_radii);
    out.cutout = Some(NativeElement {
        shape: NativeShape::RoundedRect { rect, radii, transform },
        mode: ClipMode::Difference,
    });
    Ok(())
}

/// A ring as the coverage of the path with the outer shape and the inner shape the other way around, filled with the
/// nonzero rule. Where the two outlines lie on each other, their edges go opposite ways and cancel, so the rasterizer
/// leaves those pixels as the outer shape alone leaves them.
fn ring_as_path(
    context: &mut ShapeContext<'_>,
    outer: Rect,
    radii: CornerRadii,
    inner: Rect,
    inner_radii: CornerRadii,
    color: Color,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let mut key = vec![b'r'];
    push_floats_key(&mut key, &rect_and_radii_floats(outer, radii));
    push_floats_key(&mut key, &rect_and_radii_floats(inner, inner_radii));
    let local = [outer.x, outer.y, outer.x + outer.width, outer.y + outer.height];
    let Some(coverage) = path_coverage(context, &key, FillRule::NonZero, local, 0, || {
        let mut elements = rounded_rect_path(outer, radii);
        elements.extend(reversed_contour(&rounded_rect_path(inner, inner_radii)));
        Some(elements)
    })?
    else {
        return Ok(());
    };
    out.push(ShapeDraw::FillCoverage {
        coverage,
        paint: ShapePaint::Color(gpu_color(color)),
        opacity: 1.0,
        blend_mode: BlendMode::SourceOver,
    });
    Ok(())
}

fn rect_and_radii_floats(rect: Rect, radii: CornerRadii) -> [f32; 12] {
    [
        rect.x,
        rect.y,
        rect.width,
        rect.height,
        radii.top_left.horizontal,
        radii.top_left.vertical,
        radii.top_right.horizontal,
        radii.top_right.vertical,
        radii.bottom_right.horizontal,
        radii.bottom_right.vertical,
        radii.bottom_left.horizontal,
        radii.bottom_left.vertical,
    ]
}

/// The same closed contour, the other way around.
fn reversed_contour(contour: &[PathElement]) -> Vec<PathElement> {
    let mut starts = Vec::with_capacity(contour.len());
    let mut current = Point::default();
    for element in contour {
        starts.push(current);
        current = match *element {
            PathElement::MoveTo(point) | PathElement::LineTo(point) => point,
            PathElement::QuadTo(_, point) | PathElement::ConicTo(_, point, _) | PathElement::CubicTo(_, _, point) => {
                point
            }
            PathElement::Close => current,
        };
    }
    let mut reversed = vec![PathElement::MoveTo(current)];
    for (element, start) in contour.iter().zip(starts).rev() {
        match *element {
            PathElement::LineTo(_) => reversed.push(PathElement::LineTo(start)),
            PathElement::QuadTo(control, _) => reversed.push(PathElement::QuadTo(control, start)),
            PathElement::ConicTo(control, _, weight) => reversed.push(PathElement::ConicTo(control, start, weight)),
            PathElement::CubicTo(first, second, _) => reversed.push(PathElement::CubicTo(second, first, start)),
            PathElement::MoveTo(_) | PathElement::Close => {}
        }
    }
    reversed.push(PathElement::Close);
    reversed
}

/// The path of a rounded rect, clockwise from the end of the top-left corner, with radii that a side cannot hold
/// scaled down as CSS says. A corner with a radius of zero is square.
pub fn rounded_rect_path(rect: Rect, radii: CornerRadii) -> Vec<compositor_renderer::PathElement> {
    let square = |corner: CornerRadius| {
        if corner.horizontal > 0.0 && corner.vertical > 0.0 {
            corner
        } else {
            CornerRadius::default()
        }
    };
    let radii = clamped_radii(
        CornerRadii {
            top_left: square(radii.top_left),
            top_right: square(radii.top_right),
            bottom_right: square(radii.bottom_right),
            bottom_left: square(radii.bottom_left),
        },
        rect,
    );
    let r = [radii.top_left, radii.top_right, radii.bottom_right, radii.bottom_left]
        .map(|corner| (corner.horizontal, corner.vertical));
    let (left, top, right, bottom) = (rect.x, rect.y, rect.x + rect.width, rect.y + rect.height);
    let weight = std::f32::consts::FRAC_1_SQRT_2;
    let p = Point::new;
    vec![
        PathElement::MoveTo(p(left + r[0].0, top)),
        PathElement::LineTo(p(right - r[1].0, top)),
        PathElement::ConicTo(p(right, top), p(right, top + r[1].1), weight),
        PathElement::LineTo(p(right, bottom - r[2].1)),
        PathElement::ConicTo(p(right, bottom), p(right - r[2].0, bottom), weight),
        PathElement::LineTo(p(left + r[3].0, bottom)),
        PathElement::ConicTo(p(left, bottom), p(left, bottom - r[3].1), weight),
        PathElement::LineTo(p(left, top + r[0].1)),
        PathElement::ConicTo(p(left, top), p(left + r[0].0, top), weight),
        PathElement::Close,
    ]
}

/// The coverage of a path in its own space, within the local bounds, under the matrix of the context. Under an affine
/// matrix, the rasterizer maps the path, and the cache reuses the coverage at other whole pixels. Under perspective,
/// the path is mapped to pixels first, see `projected_path()`. None where the coverage holds no pixel of the target.
/// `margin` is how many pixels around the target a blur of the coverage can bring into it.
pub(super) fn path_coverage<I: IntoIterator<Item = PathElement>>(
    context: &mut ShapeContext<'_>,
    key: &[u8],
    fill_rule: FillRule,
    local: [f32; 4],
    margin: i32,
    elements: impl FnOnce() -> Option<I>,
) -> Result<Option<Rc<Coverage>>, LeafFallback> {
    let Some(region) = coverage_region(context, local, margin) else {
        return Ok(None);
    };
    let coverage = match affine_of(&context.matrix) {
        Some(transform) => {
            let fill = PathFill {
                key,
                transform,
                fill_rule,
                region,
            };
            context.coverages.coverage(&fill, elements)
        }
        None => {
            // Every point of the path lies within the local bounds, so where their corners are in front of the
            // viewer, so is every point.
            let [left, top, right, bottom] = local;
            for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
                let w = context.matrix.map_vector4([x, y, 0.0, 1.0])[3];
                if w.is_nan() || w <= 1e-4 {
                    return Err(LeafFallback::Perspective);
                }
            }
            let mut key = key.to_vec();
            push_floats_key(&mut key, context.matrix.elements.as_flattened());
            let fill = PathFill {
                key: &key,
                transform: AffineTransform::IDENTITY,
                fill_rule,
                region,
            };
            let matrix = context.matrix;
            context
                .coverages
                .coverage(&fill, || projected_path(elements()?, &matrix))
        }
    };
    coverage.map(Some).map_err(|failure| match failure {
        CoverageFailure::Refused => LeafFallback::PathRefused,
        CoverageFailure::NoPath => LeafFallback::StrokePiecesOverlap,
    })
}

/// The pixels that the coverage of a path within the local bounds holds: its bounds in pixels and a pixel around them,
/// within the target where that is not too large, else within the scissor rect, each grown by the margin. None where
/// it holds none.
fn coverage_region(context: &ShapeContext<'_>, local: [f32; 4], margin: i32) -> Option<GpuIntRect> {
    let mapped = map_rect_4x4(&context.matrix, local);
    let edges = mapped.map(f64::from);
    if !edges.iter().all(|edge| edge.is_finite()) {
        return None;
    }
    let clamp = |value: f64| value.clamp(-1e9, 1e9) as i64;
    let bounds = [
        clamp(edges[0].floor()) - 1,
        clamp(edges[1].floor()) - 1,
        clamp(edges[2].ceil()) + 1,
        clamp(edges[3].ceil()) + 1,
    ];
    let within = |rect: IntRect| {
        let left = bounds[0].max(i64::from(rect.x));
        let top = bounds[1].max(i64::from(rect.y));
        let right = bounds[2].min(i64::from(rect.x) + i64::from(rect.width));
        let bottom = bounds[3].min(i64::from(rect.y) + i64::from(rect.height));
        (left < right && top < bottom).then_some([left, top, right, bottom])
    };
    let whole = within(context.target.inflated(margin, margin))?;
    let pixels = (whole[2] - whole[0]) * (whole[3] - whole[1]);
    let [left, top, right, bottom] = if pixels <= MOST_PIXELS_OF_WHOLE_COVERAGE {
        whole
    } else {
        within(context.scissor.inflated(margin, margin))?
    };
    Some(GpuIntRect::new(
        left as i32,
        top as i32,
        (right - left) as i32,
        (bottom - top) as i32,
    ))
}

/// The bytes of a span of the payload of a command.
fn span_bytes(payload: &[u8], span: DisplayListDataSpan) -> Result<&[u8], LeafFallback> {
    let start = span.offset as usize;
    payload
        .get(start..start + span.size as usize)
        .ok_or(LeafFallback::Shape)
}

/// The bounds of the points of a path, as (left, top, right, bottom).
pub(super) fn path_bounds(path: &Path) -> Option<[f32; 4]> {
    let first = path.points().first()?;
    Some(
        path.points()
            .iter()
            .fold([first.x, first.y, first.x, first.y], |rect, point| {
                [
                    rect[0].min(point.x),
                    rect[1].min(point.y),
                    rect[2].max(point.x),
                    rect[3].max(point.y),
                ]
            }),
    )
}

/// What a path command fills or strokes with.
fn fill_of_path(
    context: &mut ShapeContext<'_>,
    paint_kind: PathPaintKind,
    color: Color,
    style: &DisplayListPaintStyle,
    bounds: FloatRect,
    opacity: f32,
    payload: &[u8],
) -> Result<Fill, LeafFallback> {
    if paint_kind == PathPaintKind::Color {
        return Ok(Fill::Color(color));
    }
    let fill = gradient_draws::fill_of_paint_style(context.gradients, style, bounds, opacity, payload)?;
    // The coverage is in pixels of the target, where a gradient takes no perspective.
    if affine_of(&context.matrix).is_none() {
        return Err(LeafFallback::GradientPerspective);
    }
    Ok(fill)
}

pub(super) fn fill_path(
    context: &mut ShapeContext<'_>,
    command: &FillPath,
    payload: &[u8],
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    if command.should_anti_alias == ShouldAntiAlias::No {
        return Err(LeafFallback::ShapeNotAntialiased);
    }
    let fill = fill_of_path(
        context,
        command.paint_kind,
        command.color,
        &command.paint_style,
        command.path_bounding_rect,
        command.opacity,
        payload,
    )?;
    let blend_mode = blend_mode_of_operator(command.compositing_and_blending_operator);
    if fill.draws_nothing(blend_mode) {
        return Ok(());
    }
    let bytes = span_bytes(payload, command.path_data)?;
    let path = Path::from_serialized_bytes(bytes);
    // A path of rounded rects that lie apart in pixels fills each of them alone, with the same pixels. A fill with an
    // opacity takes the coverage, which takes the opacity.
    if fill.opacity() == 1.0
        && let Some(rects) = rounded_rects_of_contours(path.verbs(), path.points(), path.conic_weights())
        && lie_apart(&context.matrix, &rects)
    {
        for (rect, radii) in rects {
            fill_shape(context, rect, radii, &fill, blend_mode, out)?;
        }
        return Ok(());
    }
    let Some(local) = path_bounds(&path) else {
        return Ok(());
    };
    let mut key = vec![b'f'];
    key.extend_from_slice(bytes);
    let Some(coverage) = path_coverage(context, &key, fill_rule_of(command.winding_rule), local, 0, || {
        Some(path_elements(
            path.verbs().iter().copied(),
            path.points(),
            path.conic_weights(),
        ))
    })?
    else {
        return Ok(());
    };
    let paint = fill.paint(context.gradients, context.dither_origin, Some(&context.matrix))?;
    out.push(ShapeDraw::FillCoverage {
        coverage,
        paint,
        opacity: fill.opacity(),
        blend_mode,
    });
    Ok(())
}

/// Whether no pixel touches two of the rects under the matrix: the pixels that their bounds touch, and one pixel around
/// them, do not meet.
fn lie_apart(matrix: &FloatMatrix4x4, rects: &[(Rect, CornerRadii)]) -> bool {
    if rects.len() == 1 {
        return true;
    }
    let pixels: Vec<Option<[f32; 4]>> = rects
        .iter()
        .map(|(rect, _)| {
            let mapped = crate::surfaces::canvas_state::map_rect_4x4(
                matrix,
                [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height],
            );
            mapped.iter().all(|edge| edge.is_finite()).then(|| {
                [
                    mapped[0].floor() - 1.0,
                    mapped[1].floor() - 1.0,
                    mapped[2].ceil() + 1.0,
                    mapped[3].ceil() + 1.0,
                ]
            })
        })
        .collect();
    for (index, a) in pixels.iter().enumerate() {
        let Some(a) = a else {
            return false;
        };
        for b in &pixels[index + 1..] {
            let Some(b) = b else {
                return false;
            };
            if a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3] {
                return false;
            }
        }
    }
    true
}

/// What the check against Skia logs of a path command: its path, and how it is stroked.
pub(super) fn describe_path_command(
    command_type: DisplayListCommandType,
    command: *const u8,
    payload: &[u8],
) -> String {
    let call = crate::surfaces::painter_calls::Call::PlayCommand {
        command_type,
        command,
        payload,
    };
    let path_text = |span: DisplayListDataSpan| {
        span_bytes(payload, span)
            .map(|bytes| Path::from_serialized_bytes(bytes).to_svg_string())
            .unwrap_or_default()
            .chars()
            .take(400)
            .collect::<String>()
    };
    if let Some(stroke) = call.command::<StrokePath>() {
        let dashes = span_bytes(payload, stroke.dash_array).map(<[u8]>::len).unwrap_or(0) / 4;
        return format!(
            "stroke {} cap {:?} join {:?} miter {} dashes {} offset {} path {}",
            stroke.thickness,
            stroke.cap_style,
            stroke.join_style,
            stroke.miter_limit,
            dashes,
            stroke.dash_offset,
            path_text(stroke.path_data)
        );
    }
    if let Some(fill) = call.command::<FillPath>() {
        return format!("fill {:?} path {}", fill.winding_rule, path_text(fill.path_data));
    }
    String::new()
}

/// The most subpaths of a stroke whose bounds are compared.
const MOST_SUBPATHS_TO_COMPARE: usize = 256;

/// Whether the strokes of two subpaths can cover the same pixels: the bounds of their points, grown by how far the
/// stroke reaches, meet. The rasterizer adds the coverage of the pieces of the outline, so where the strokes of
/// two subpaths overlap, it covers the pixels at their edges twice.
fn subpaths_overlap(path: &Path, reach: f32) -> bool {
    use libgfx_rust::path::PathVerb;
    let points = path.points();
    // The bounds of each subpath with a segment, and those of the subpath that is being followed.
    let mut boxes: Vec<[f32; 4]> = Vec::new();
    let mut current: Option<([f32; 4], bool)> = None;
    let mut index = 0;
    for verb in path.verbs() {
        let count = verb.stored_point_count();
        if *verb == PathVerb::Move {
            if let Some((rect, true)) = current.take() {
                boxes.push(rect);
            }
            current = Some((
                [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY],
                false,
            ));
        }
        if let Some((rect, has_segment)) = current.as_mut() {
            *has_segment |= !matches!(verb, PathVerb::Move | PathVerb::Close);
            for point in points.iter().skip(index).take(count) {
                *rect = [
                    rect[0].min(point.x),
                    rect[1].min(point.y),
                    rect[2].max(point.x),
                    rect[3].max(point.y),
                ];
            }
        }
        index += count;
        if boxes.len() > MOST_SUBPATHS_TO_COMPARE {
            return true;
        }
    }
    // A subpath of only a move draws nothing.
    if let Some((rect, true)) = current {
        boxes.push(rect);
    }
    for (index, a) in boxes.iter().enumerate() {
        for b in &boxes[index + 1..] {
            if a[0] - reach <= b[2] + reach
                && b[0] - reach <= a[2] + reach
                && a[1] - reach <= b[3] + reach
                && b[1] - reach <= a[3] + reach
            {
                return true;
            }
        }
    }
    false
}

/// How much the matrix scales the path at most, about, and at least 1.
fn outline_scale(matrix: &FloatMatrix4x4) -> f32 {
    let [[a, c, ..], [b, d, ..], ..] = matrix.elements;
    let scale = ((a * a + b * b + c * c + d * d) / 2.0).sqrt();
    if scale.is_finite() {
        scale.clamp(1.0, 256.0)
    } else {
        1.0
    }
}

/// The outline of the stroke, see `stroke_to_fill_for_rasterizer()`. The stroker follows curves with lines as close as
/// it measures in units of the path. Where the matrix makes the path larger, the stroke of the path made larger by the
/// same scale, made smaller again, follows them as closely in pixels instead.
fn outline_of_stroke(path: &Path, style: &StrokeStyle, scale: f32) -> Option<Path> {
    if scale == 1.0 {
        return path.stroke_to_fill_for_rasterizer(style);
    }
    let scaled_style = StrokeStyle {
        thickness: style.thickness * scale,
        dash_array: style.dash_array.iter().map(|length| length * scale).collect(),
        dash_offset: style.dash_offset * scale,
        ..style.clone()
    };
    let outline = path
        .copy_transformed([scale, 0.0, 0.0, scale, 0.0, 0.0])
        .stroke_to_fill_for_rasterizer(&scaled_style)?;
    Some(outline.copy_transformed([1.0 / scale, 0.0, 0.0, 1.0 / scale, 0.0, 0.0]))
}

/// A stroke of a path, through `stroke_to_fill_for_rasterizer()`.
struct Stroke<'a> {
    path: Path,
    style: StrokeStyle,
    fill: Fill,
    /// What the key of the coverage starts with, which tells the stroke from others.
    key: &'a [u8],
}

fn stroke(context: &mut ShapeContext<'_>, stroke: Stroke<'_>, out: &mut Shapes) -> Result<(), LeafFallback> {
    let style = &stroke.style;
    // Skia draws a stroke without a width as a hairline.
    if !style.thickness.is_finite() || style.thickness <= 0.0 {
        return Err(LeafFallback::Hairline);
    }
    if stroke.fill.draws_nothing(BlendMode::SourceOver) {
        return Ok(());
    }
    let Some(bounds) = path_bounds(&stroke.path) else {
        return Ok(());
    };
    // How far the stroke reaches past the path, as in StrokePath::bounding_rect().
    let mut reach = 1.0f32;
    if style.join_style == JoinStyle::Miter {
        reach = reach.max(style.miter_limit);
    }
    if style.cap_style == CapStyle::Square {
        reach = reach.max(std::f32::consts::SQRT_2);
    }
    let reach = style.thickness / 2.0 * reach;
    if !reach.is_finite() {
        return Err(LeafFallback::Shape);
    }
    if subpaths_overlap(&stroke.path, reach) {
        return Err(LeafFallback::StrokeOverlap);
    }
    let local = [
        bounds[0] - reach,
        bounds[1] - reach,
        bounds[2] + reach,
        bounds[3] + reach,
    ];
    let mut key = stroke.key.to_vec();
    push_floats_key(
        &mut key,
        &[
            style.thickness,
            style.miter_limit,
            style.dash_offset,
            style.dash_array.len() as f32,
        ],
    );
    key.extend_from_slice(&[style.cap_style as u8, style.join_style as u8]);
    push_floats_key(&mut key, &style.dash_array);
    let scale = outline_scale(&context.matrix);
    let Some(coverage) = path_coverage(context, &key, FillRule::NonZero, local, 0, || {
        let outline = outline_of_stroke(&stroke.path, &stroke.style, scale)?;
        Some(path_elements(outline.verbs().to_vec(), outline.points(), outline.conic_weights()).collect::<Vec<_>>())
    })?
    else {
        return Ok(());
    };
    let paint = stroke
        .fill
        .paint(context.gradients, context.dither_origin, Some(&context.matrix))?;
    out.push(ShapeDraw::FillCoverage {
        coverage,
        paint,
        opacity: stroke.fill.opacity(),
        blend_mode: BlendMode::SourceOver,
    });
    Ok(())
}

pub(super) fn stroke_path(
    context: &mut ShapeContext<'_>,
    command: &StrokePath,
    payload: &[u8],
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    if command.should_anti_alias == ShouldAntiAlias::No {
        return Err(LeafFallback::ShapeNotAntialiased);
    }
    let fill = fill_of_path(
        context,
        command.paint_kind,
        command.color,
        &command.paint_style,
        command.path_bounding_rect,
        command.opacity,
        payload,
    )?;
    let bytes = span_bytes(payload, command.path_data)?;
    let dash_bytes = span_bytes(payload, command.dash_array)?;
    let dash_array: Vec<f32> = dash_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_ne_bytes(*chunk))
        .collect();
    let mut key = vec![b's'];
    key.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    key.extend_from_slice(bytes);
    stroke(
        context,
        Stroke {
            path: Path::from_serialized_bytes(bytes),
            style: StrokeStyle {
                thickness: command.thickness,
                cap_style: command.cap_style,
                join_style: command.join_style,
                miter_limit: command.miter_limit,
                dash_array,
                dash_offset: command.dash_offset,
            },
            fill,
            key: &key,
        },
        out,
    )
}

pub(super) fn line(context: &mut ShapeContext<'_>, command: &DrawLine, out: &mut Shapes) -> Result<(), LeafFallback> {
    let thickness = command.thickness as f32;
    let mut from = FloatPoint {
        x: command.from.x as f32,
        y: command.from.y as f32,
    };
    let mut to = FloatPoint {
        x: command.to.x as f32,
        y: command.to.y as f32,
    };
    let distance = if command.from == command.to {
        0.0
    } else {
        ak::math::hypot(from.x - to.x, from.y - to.y)
    };
    let direction = || {
        let (x, y) = (to.x - from.x, to.y - from.y);
        let length = ak::math::hypot(x, y);
        (x / length, y / length)
    };
    let (cap_style, dash_array) = match command.style {
        LineStyle::Solid => (CapStyle::Butt, Vec::new()),
        LineStyle::Dotted => {
            let dot_count = (distance / (thickness * 2.0)).floor();
            let interval = distance / dot_count;
            if dot_count.is_nan() || dot_count <= 0.0 || !interval.is_finite() {
                return Err(LeafFallback::Shape);
            }
            let (x, y) = direction();
            to.x += x * (interval / 2.0);
            to.y += y * (interval / 2.0);
            (CapStyle::Round, vec![0.0, interval])
        }
        LineStyle::Dashed => {
            if command.from == command.to {
                return Err(LeafFallback::Shape);
            }
            let length = distance + thickness;
            let dash_count = (length / thickness / 4.0).floor() * 2.0 + 1.0;
            let interval = length / dash_count;
            let (x, y) = direction();
            from.x -= x * (thickness / 2.0);
            from.y -= y * (thickness / 2.0);
            to.x += x * (thickness / 2.0);
            to.y += y * (thickness / 2.0);
            (CapStyle::Butt, vec![interval, interval])
        }
    };
    let mut path = Path::new();
    path.move_to(from);
    path.line_to(to);
    let mut key = vec![b'l'];
    push_floats_key(&mut key, &[from.x, from.y, to.x, to.y]);
    stroke(
        context,
        Stroke {
            path,
            style: StrokeStyle {
                thickness,
                cap_style,
                join_style: JoinStyle::Miter,
                miter_limit: 4.0,
                dash_array,
                dash_offset: 0.0,
            },
            fill: Fill::Color(command.color),
            key: &key,
        },
        out,
    )
}

pub(super) fn ellipse(
    context: &mut ShapeContext<'_>,
    command: &DrawEllipse,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let rect = command.rect;
    if rect.width <= 0 || rect.height <= 0 {
        return Err(LeafFallback::Shape);
    }
    let (rx, ry) = (rect.width as f32 / 2.0, rect.height as f32 / 2.0);
    let (cx, cy) = (rect.x as f32 + rx, rect.y as f32 + ry);
    // Two halves, each an arc of conics.
    let mut path = Path::new();
    path.move_to(FloatPoint { x: cx + rx, y: cy });
    let radii = libgfx_rust::FloatSize { width: rx, height: ry };
    path.elliptical_arc_to(FloatPoint { x: cx - rx, y: cy }, radii, 0.0, false, true);
    path.elliptical_arc_to(FloatPoint { x: cx + rx, y: cy }, radii, 0.0, false, true);
    path.close();
    let mut key = vec![b'e'];
    push_floats_key(
        &mut key,
        &[rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32],
    );
    stroke(
        context,
        Stroke {
            path,
            style: StrokeStyle {
                thickness: command.thickness as f32,
                cap_style: CapStyle::Butt,
                join_style: JoinStyle::Miter,
                miter_limit: 4.0,
                dash_array: Vec::new(),
                dash_offset: 0.0,
            },
            fill: Fill::Color(command.color),
            key: &key,
        },
        out,
    )
}

/// A stroke of one pixel around the rect: the rect grown by half a pixel, without the rect shrunk by half a pixel.
pub(super) fn rect_outline(
    context: &mut ShapeContext<'_>,
    command: &DrawRect,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let rect = command.rect;
    if rect.width <= 0 || rect.height <= 0 {
        return Err(LeafFallback::Shape);
    }
    let rect = to_gpu_rect(rect);
    let outer = Rect::new(rect.x - 0.5, rect.y - 0.5, rect.width + 1.0, rect.height + 1.0);
    let inner = Rect::new(rect.x + 0.5, rect.y + 0.5, rect.width - 1.0, rect.height - 1.0);
    outlined(
        context,
        outer,
        inner,
        CornerRadii::default(),
        CornerRadii::default(),
        command.color,
        out,
    )
}

/// A fill of the outer shape without the inner one, which is empty where it has no area.
pub(super) fn outlined(
    context: &mut ShapeContext<'_>,
    outer: Rect,
    inner: Rect,
    radii: CornerRadii,
    inner_radii: CornerRadii,
    color: Color,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    if color.alpha() == 0 {
        return Ok(());
    }
    let start = out.draws.len();
    fill_rounded_rect(context, outer, radii, color, out)?;
    if inner.width <= 0.0 || inner.height <= 0.0 {
        return Ok(());
    }
    for (_, cut) in &mut out.draws[start..] {
        *cut = true;
    }
    placing(&context.matrix, inner)?;
    let (rect, radii, transform) = mapped_rounded_rect(&context.matrix, inner, inner_radii);
    out.cutout = Some(NativeElement {
        shape: NativeShape::RoundedRect { rect, radii, transform },
        mode: ClipMode::Difference,
    });
    Ok(())
}

/// See the module comment, and `paint_scrollbar()` of the player.
pub(super) fn scrollbar(
    context: &mut ShapeContext<'_>,
    scrollbar: &PresentedScrollbar,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let opacity = scrollbar.opacity;
    if opacity.is_nan() || opacity <= 0.0 {
        return Ok(());
    }
    let with_opacity = |color: Color| {
        let alpha = f32::from(color.alpha()) / 255.0 * opacity;
        color.with_alpha((alpha * 255.0).round().clamp(0.0, 255.0) as u8)
    };
    let is_on_whole_units = |rect: FloatRect| {
        let edges = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height];
        edges.iter().all(|edge| *edge == edge.round())
    };
    let gutter = with_opacity(scrollbar.track_color);
    if gutter.alpha() > 0 {
        fill_rect(
            context,
            scrollbar.gutter_rect,
            &Fill::Color(gutter),
            BlendMode::SourceOver,
            !is_on_whole_units(scrollbar.gutter_rect),
            out,
        )?;
    }
    let thumb = scrollbar.thumb_rect;
    if thumb.width <= 0.0 || thumb.height <= 0.0 || !thumb.width.is_finite() || !thumb.height.is_finite() {
        return Ok(());
    }
    let radius = thumb.width / 2.0;
    let thumb_rect = Rect::new(thumb.x, thumb.y, thumb.width, thumb.height);
    let radii = CornerRadii::uniform(radius);
    let fill = with_opacity(scrollbar.thumb_color);
    if fill.alpha() > 0 {
        if is_on_whole_units(thumb) {
            thumb_without_antialiasing(context, thumb_rect, radius, fill, out)?;
        } else {
            fill_rounded_rect(context, thumb_rect, radii, fill, out)?;
        }
    }
    // The outline is a stroke of one unit along the rounded rect, so its radii grow and shrink by half a unit.
    let grown = |corner: CornerRadius, by: f32| {
        CornerRadius::new((corner.horizontal + by).max(0.0), (corner.vertical + by).max(0.0))
    };
    let clamped = clamped_radii(radii, thumb_rect);
    let around = |by: f32| CornerRadii {
        top_left: grown(clamped.top_left, by),
        top_right: grown(clamped.top_right, by),
        bottom_right: grown(clamped.bottom_right, by),
        bottom_left: grown(clamped.bottom_left, by),
    };
    let outer = Rect::new(thumb.x - 0.5, thumb.y - 0.5, thumb.width + 1.0, thumb.height + 1.0);
    let inner = Rect::new(thumb.x + 0.5, thumb.y + 0.5, thumb.width - 1.0, thumb.height - 1.0);
    outlined(
        context,
        outer,
        inner,
        around(0.5),
        around(-0.5),
        with_opacity(scrollbar.thumb_outline_color),
        out,
    )
}

/// Radii that a side cannot hold, scaled down as CSS says.
fn clamped_radii(radii: CornerRadii, rect: Rect) -> CornerRadii {
    let corners = [radii.top_left, radii.top_right, radii.bottom_right, radii.bottom_left];
    let sum = |a: f32, b: f32| f64::from(a) + f64::from(b);
    let mut scale = 1.0f64;
    for (length, sum) in [
        (rect.width, sum(corners[0].horizontal, corners[1].horizontal)),
        (rect.width, sum(corners[3].horizontal, corners[2].horizontal)),
        (rect.height, sum(corners[0].vertical, corners[3].vertical)),
        (rect.height, sum(corners[1].vertical, corners[2].vertical)),
    ] {
        if sum > f64::from(length) {
            scale = scale.min(f64::from(length) / sum);
        }
    }
    let scaled = |corner: CornerRadius| {
        CornerRadius::new(
            (f64::from(corner.horizontal) * scale) as f32,
            (f64::from(corner.vertical) * scale) as f32,
        )
    };
    CornerRadii {
        top_left: scaled(corners[0]),
        top_right: scaled(corners[1]),
        bottom_right: scaled(corners[2]),
        bottom_left: scaled(corners[3]),
    }
}

/// A thumb that Skia fills without antialiasing: the pixels whose centers are inside, as rows of whole pixels. The
/// straight edges are rounded to whole pixels, halves up.
fn thumb_without_antialiasing(
    context: &mut ShapeContext<'_>,
    rect: Rect,
    radius: f32,
    color: Color,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let Placing::Pixels { matrix } = placing(&context.matrix, rect)? else {
        return Err(LeafFallback::Matrix);
    };
    let (pixels, _) = pixels_of(&matrix, rect);
    let m = &matrix.elements;
    let radii = clamped_radii(CornerRadii::uniform(radius), rect);
    let (rx, ry) = (radii.top_left.horizontal * m[0][0], radii.top_left.vertical * m[1][1]);
    let (left, top) = (pixels.x, pixels.y);
    let (right, bottom) = (pixels.x + pixels.width, pixels.y + pixels.height);
    let round = |value: f32| round_to_int(value);
    let (first_column, end_column) = (round(left), round(right));
    let (first_row, end_row) = (round(top), round(bottom));
    // Rows whose spans are the same are one rect.
    let mut run: Option<(i32, i32, i32, i32)> = None;
    let push = |rows: (i32, i32, i32, i32), out: &mut Shapes| {
        let (row, end, start_column, stop_column) = rows;
        if stop_column > start_column && end > row {
            let rect =
                IntRect::new(start_column, row, stop_column - start_column, end - row).intersected(context.scissor);
            if !rect.is_empty() {
                out.push(ShapeDraw::FillRect {
                    rect: to_gpu_rect(rect),
                    transform: Transform::IDENTITY,
                    paint: ShapePaint::Color(gpu_color(color)),
                    blend_mode: BlendMode::SourceOver,
                    antialias: false,
                });
            }
        }
    };
    for row in first_row..end_row {
        let center_y = row as f32 + 0.5;
        let (mut start, mut stop) = (first_column, end_column);
        let corner_y = if center_y < top + ry {
            Some(top + ry)
        } else if center_y > bottom - ry {
            Some(bottom - ry)
        } else {
            None
        };
        if let (Some(corner_y), true) = (corner_y, rx > 0.0 && ry > 0.0) {
            let dy = (center_y - corner_y) / ry;
            let half = if dy * dy > 1.0 {
                -1.0
            } else {
                rx * (1.0 - dy * dy).sqrt()
            };
            let (left_center, right_center) = (left + rx, right - rx);
            // The first and the last column whose centers are within the arc.
            while start < stop {
                let x = start as f32 + 0.5;
                if x >= left_center || left_center - x <= half {
                    break;
                }
                start += 1;
            }
            while stop > start {
                let x = (stop - 1) as f32 + 0.5;
                if x <= right_center || x - right_center <= half {
                    break;
                }
                stop -= 1;
            }
        }
        match run {
            Some((run_row, end, run_start, run_stop)) if run_start == start && run_stop == stop && end == row => {
                run = Some((run_row, row + 1, start, stop));
            }
            _ => {
                if let Some(finished) = run {
                    push(finished, out);
                }
                run = Some((row, row + 1, start, stop));
            }
        }
    }
    if let Some(finished) = run {
        push(finished, out);
    }
    Ok(())
}

fn to_gpu_rect(rect: IntRect) -> Rect {
    Rect::new(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32)
}
