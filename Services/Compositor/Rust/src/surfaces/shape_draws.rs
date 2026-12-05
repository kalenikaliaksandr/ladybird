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
//!   Otherwise the outer shape is drawn under a clip that takes the inner shape away, the cutout. The renderer draws an
//!   antialiased fill with a color under a cutout as one ring of its own, see `ShapeDraw::as_ring()`, whose coverage is
//!   the outer coverage less the inner one: the exact area of the ring, also where both edges cross a pixel, and
//!   nothing where an edge without width puts the inner outline on the outer one.
//! - FillPath with a color: the coverage of the path, with its winding rule and compositing operator. A path of rounded
//!   rects that lie apart, see rounded_rect_paths.rs, is a fill of each rounded rect. With a gradient paint style, it
//!   is the same coverage with the gradient, see gradient_draws.rs.
//! - StrokePath with a color or a gradient: the coverage of the outline that `stroke_to_fill_for_rasterizer()` makes of
//!   the stroke, in pieces that only touch where the stroker can cut them so. The rasterizer adds the coverage of the
//!   pieces, so where the strokes of two subpaths can overlap, or pieces of one stroke still overlap, as where the path
//!   turns back on itself or its lines are shorter than the stroke is wide, the coverage takes 4 by 4 samples of each
//!   pixel instead, which gives the area of the union of the pieces. Skia draws a stroke without width as a hairline,
//!   which is not drawn here.
//! - DrawLine: a stroke of the line with butt caps; dotted lines are dashes of no length with round caps, and dashed lines
//!   dashes as long as their gaps, with the ends moved as the player moves them.
//! - DrawRect: a stroke of one pixel, which is the rect grown by half a pixel without the rect shrunk by half a pixel.
//! - DrawEllipse: the coverage of the stroke of the ellipse.
//! - paint_scrollbar: the gutter rect, the thumb as a rounded rect, and its outline as a ring of one pixel. Skia does not
//!   antialias a rect or a thumb on whole local units: their pixels are those whose centers are inside.
//!
//! Rects and rounded rects under a matrix that scales by positive factors and translates are mapped to pixels as Skia
//! maps them, as the clips of native_clips.rs are, so that a fill, a ring and a clip of the same shape cover the same
//! pixels. A shape with a part behind the viewer is left to Skia, which cuts it at the plane of the viewer, except a
//! rect of a color, which is cut there as Skia cuts it, see `fill_rect_behind_viewer()`.

use crate::surfaces::canvas_state::{
    is_scale_translate, map_rect_4x4, map_rect_scale_translate, normalized_perspective, round_to_int,
};
use crate::surfaces::gpu_painter::LeafFallback;
use crate::surfaces::gradient_draws::{self, Fill, GradientCache};
use crate::surfaces::native_clips::{NativeElement, NativeShape, affine_of, mapped_rounded_rect, radii_of};
use crate::surfaces::path_coverage::{
    CoverageFailure, Fills, PathCoverages, PathFill, Sampling, fill_rule_of, path_elements, projected_path,
    push_floats_key,
};
use crate::surfaces::rounded_rect_paths::rounded_rects_of_contours;
use compositor_renderer::{
    AffineTransform, BlendMode, ClipMode, Color as GpuColor, CornerRadii, CornerRadius, Coverage, Draw, FillRule,
    Filter, Gradient, IntRect as GpuIntRect, Paint, PathElement, Pattern, Point, Rect, RoundedRect, RoundedRectRing,
    Texture, Transform,
};
use libcompositing_rust::display_list::commands::{
    DisplayListDataSpan, DisplayListPaintStyle, DisplayListPaintStyleType, DrawEllipse, DrawLine, DrawRect, FillPath,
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
    /// The raster of the tile of a pattern, repeated.
    Pattern(Rc<PatternPaint>),
}

/// The raster of the tile of a pattern, and the map from its texels to the local space of the draw. Skia filters it
/// bilinearly, and repeats it on the axes that say so.
#[derive(Debug)]
pub struct PatternPaint {
    pub texture: Texture,
    pub transform: AffineTransform,
    pub repeat_x: bool,
    pub repeat_y: bool,
}

impl ShapePaint {
    /// The paint of the renderer, with the pattern that `ShapeDraw::pattern()` gave for a pattern.
    fn as_paint<'a>(&'a self, pattern: Option<&'a Pattern<'a>>) -> Paint<'a> {
        match (self, pattern) {
            (Self::Color(color), _) => Paint::Color(*color),
            (Self::Gradient(gradient), _) => Paint::Gradient(gradient),
            (Self::Pattern(_), Some(pattern)) => Paint::Pattern(pattern),
            (Self::Pattern(_), None) => Paint::Color(GpuColor::default()),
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
    /// The draw of the renderer, with the pattern that `pattern()` gave where it paints with one.
    pub fn as_draw<'a>(&'a self, pattern: Option<&'a Pattern<'a>>) -> Draw<'a> {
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
                paint: paint.as_paint(pattern),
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
                paint: paint.as_paint(pattern),
                blend_mode: *blend_mode,
            },
            Self::FillCoverage {
                coverage,
                paint,
                opacity,
                blend_mode,
            } => Draw::FillCoverage {
                coverage,
                paint: paint.as_paint(pattern),
                opacity: *opacity,
                blend_mode: *blend_mode,
            },
        }
    }

    /// The pattern of the renderer that the draw paints with, which `as_draw()` takes.
    pub fn pattern(&self) -> Option<Pattern<'_>> {
        let ShapePaint::Pattern(pattern) = self.paint() else {
            return None;
        };
        Some(Pattern {
            texture: &pattern.texture,
            transform: pattern.transform,
            repeat_x: pattern.repeat_x,
            repeat_y: pattern.repeat_y,
            filter: Filter::Bilinear,
        })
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
            ShapePaint::Color(_) | ShapePaint::Pattern(_) => 0,
            ShapePaint::Gradient(gradient) => gradient_draws::data_texels(gradient),
        }
    }

    /// The ring of the renderer that stands for this draw under a clip that takes the cutout away too. Where one edge
    /// crosses a pixel, it gives the same pixels as the clip; where both do, it gives the exact area of the ring. The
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
    /// The raster of the tile of the pattern that the command paints with, where the GPU painted it.
    pub pattern: Option<Texture>,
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

pub(super) fn gpu_color(color: Color) -> GpuColor {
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
    let placed = match placing(&context.matrix, rect) {
        Err(LeafFallback::Perspective) if antialias && matches!(fill, Fill::Color(_)) => {
            return fill_rect_behind_viewer(context, rect, fill, blend_mode, out);
        }
        placed => placed?,
    };
    let draw = match placed {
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
                        rect: to_gpu_float_rect(whole),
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

/// Where Skia cuts a shape under perspective in front of the viewer: at w = 1/16384, as SkMatrixPriv::MapRect() cuts.
const NEAREST_W: f64 = 1.0 / 16384.0;

/// An antialiased rect of a color under perspective, with a part behind the viewer. Skia was measured to fill the part
/// in front of the plane where w is `NEAREST_W`, mapped to pixels, which is a convex polygon.
fn fill_rect_behind_viewer(
    context: &mut ShapeContext<'_>,
    rect: Rect,
    fill: &Fill,
    blend_mode: BlendMode,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let m = context.matrix.elements.map(|row| row.map(f64::from));
    let corners = [
        (rect.x, rect.y),
        (rect.x + rect.width, rect.y),
        (rect.x + rect.width, rect.y + rect.height),
        (rect.x, rect.y + rect.height),
    ]
    .map(|(x, y)| {
        let (x, y) = (f64::from(x), f64::from(y));
        [
            m[0][0] * x + m[0][1] * y + m[0][3],
            m[1][0] * x + m[1][1] * y + m[1][3],
            m[3][0] * x + m[3][1] * y + m[3][3],
        ]
    });
    if !corners.iter().flatten().all(|value| value.is_finite()) {
        return Err(LeafFallback::Perspective);
    }
    // The polygon cut at the plane, edge by edge.
    let mut kept: Vec<[f64; 3]> = Vec::with_capacity(8);
    for index in 0..corners.len() {
        let (from, to) = (corners[index], corners[(index + 1) % corners.len()]);
        let (from_in, to_in) = (from[2] >= NEAREST_W, to[2] >= NEAREST_W);
        if from_in {
            kept.push(from);
        }
        if from_in != to_in {
            let t = (NEAREST_W - from[2]) / (to[2] - from[2]);
            kept.push([
                from[0] + t * (to[0] - from[0]),
                from[1] + t * (to[1] - from[1]),
                NEAREST_W,
            ]);
        }
    }
    if kept.len() < 3 {
        return Ok(());
    }
    let points: Vec<Point> = kept
        .iter()
        .map(|point| Point::new((point[0] / point[2]) as f32, (point[1] / point[2]) as f32))
        .collect();
    if !points.iter().all(|point| point.x.is_finite() && point.y.is_finite()) {
        return Err(LeafFallback::Perspective);
    }
    let bounds = points.iter().fold(
        [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY],
        |bounds, point| {
            [
                bounds[0].min(point.x),
                bounds[1].min(point.y),
                bounds[2].max(point.x),
                bounds[3].max(point.y),
            ]
        },
    );
    let mut key = vec![b'w'];
    push_floats_key(&mut key, &[rect.x, rect.y, rect.width, rect.height]);
    push_floats_key(&mut key, context.matrix.elements.as_flattened());
    let elements = || {
        let mut elements = vec![PathElement::MoveTo(points[0])];
        elements.extend(points[1..].iter().map(|point| PathElement::LineTo(*point)));
        elements.push(PathElement::Close);
        Some(elements)
    };
    // The polygon is in pixels already.
    let matrix = std::mem::replace(&mut context.matrix, FloatMatrix4x4::identity());
    let coverage = path_coverage(context, &key, FillRule::NonZero, bounds, 0, elements);
    context.matrix = matrix;
    let Some(coverage) = coverage? else {
        return Ok(());
    };
    let paint = fill.paint(context.gradients, context.dither_origin, None)?;
    out.push(ShapeDraw::FillCoverage {
        coverage,
        paint,
        opacity: fill.opacity(),
        blend_mode,
    });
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
pub(super) fn fill_shape(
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
    let outer = to_gpu_float_rect(rect);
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
    let inner = to_gpu_float_rect(inner);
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
    sampled_path_coverage(context, key, fill_rule, local, margin, || {
        Some((elements()?, Sampling::Area))
    })
}

/// As `path_coverage()`, with 4 by 4 samples of each pixel where edges of the path coincide, see
/// `has_coinciding_edges()`: area coverage adds the areas of edges that lie on each other.
pub(super) fn path_coverage_sampled_where_edges_coincide(
    context: &mut ShapeContext<'_>,
    key: &[u8],
    fill_rule: FillRule,
    local: [f32; 4],
    path: &Path,
) -> Result<Option<Rc<Coverage>>, LeafFallback> {
    sampled_path_coverage(context, key, fill_rule, local, 0, || {
        let elements = path_elements(path.verbs().iter().copied(), path.points(), path.conic_weights());
        let sampling = if has_coinciding_edges(path) {
            Sampling::Supersampled
        } else {
            Sampling::Area
        };
        Some((elements.collect::<Vec<_>>(), sampling))
    })
}

/// The most segments of a path that `has_coinciding_edges()` looks at. A path with more counts as without.
const MOST_SEGMENTS_TO_MATCH: usize = 1 << 16;

/// Whether segments of the path lie on each other for more than a quarter of a unit, as where a path goes over its own
/// lines again: lines on the same line whose extents overlap, or curves with the same points, in either direction.
pub(super) fn has_coinciding_edges(path: &Path) -> bool {
    use libgfx_rust::path::PathVerb;
    use std::collections::HashMap;
    // Lines by their direction, turned to point right, and their distance from the origin, in steps of these sizes.
    const DIRECTION_STEP: f32 = 1e-4;
    const DISTANCE_STEP: f32 = 0.05;
    const LEAST_OVERLAP: f32 = 0.25;
    let mut lines: HashMap<(i64, i64, i64), Vec<(f32, f32)>> = HashMap::new();
    let mut curves: std::collections::HashSet<Vec<u32>> = std::collections::HashSet::new();
    let points = path.points();
    let weights = path.conic_weights();
    let (mut next, mut next_weight, mut segments) = (0, 0, 0);
    let mut current = FloatPoint { x: 0.0, y: 0.0 };
    let mut start = current;
    let mut add_line = |from: FloatPoint, to: FloatPoint| -> bool {
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        let length = ak::math::hypot(dx, dy);
        if !(length > LEAST_OVERLAP && length.is_finite()) {
            return false;
        }
        let (mut ux, mut uy) = (dx / length, dy / length);
        if ux < 0.0 || (ux == 0.0 && uy < 0.0) {
            (ux, uy) = (-ux, -uy);
        }
        let distance = -uy * from.x + ux * from.y;
        let (a, b) = (ux * from.x + uy * from.y, ux * to.x + uy * to.y);
        let extent = (a.min(b), a.max(b));
        let key = (
            (ux / DIRECTION_STEP).round() as i64,
            (uy / DIRECTION_STEP).round() as i64,
            (distance / DISTANCE_STEP).round() as i64,
        );
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dd in -1..=1 {
                    let Some(known) = lines.get(&(key.0 + dx, key.1 + dy, key.2 + dd)) else {
                        continue;
                    };
                    if known
                        .iter()
                        .any(|other| extent.1.min(other.1) - extent.0.max(other.0) > LEAST_OVERLAP)
                    {
                        return true;
                    }
                }
            }
        }
        lines.entry(key).or_default().push(extent);
        false
    };
    for verb in path.verbs() {
        let count = verb.stored_point_count();
        let Some(stored) = points.get(next..next + count) else {
            break;
        };
        next += count;
        segments += 1;
        if segments > MOST_SEGMENTS_TO_MATCH {
            return false;
        }
        match verb {
            PathVerb::Move => {
                current = stored[0];
                start = current;
            }
            PathVerb::Line => {
                if add_line(current, stored[0]) {
                    return true;
                }
                current = stored[0];
            }
            PathVerb::Close => {
                if add_line(current, start) {
                    return true;
                }
                current = start;
            }
            PathVerb::Quad | PathVerb::Conic | PathVerb::Cubic => {
                let mut curve: Vec<FloatPoint> = std::iter::once(current).chain(stored.iter().copied()).collect();
                let end = stored[count - 1];
                // The same curve the other way round has its points in the other order.
                if (curve[0].x, curve[0].y) > (end.x, end.y) {
                    curve.reverse();
                }
                let mut key: Vec<u32> = curve
                    .iter()
                    .flat_map(|point| [point.x.to_bits(), point.y.to_bits()])
                    .collect();
                key.push(*verb as u32);
                if *verb == PathVerb::Conic {
                    key.push(weights.get(next_weight).map_or(0, |weight| weight.to_bits()));
                    next_weight += 1;
                }
                if !curves.insert(key) {
                    return true;
                }
                current = end;
            }
        }
    }
    false
}

/// As `path_coverage()`, where the path also tells how its coverage takes the area of each pixel.
fn sampled_path_coverage<I: IntoIterator<Item = PathElement>>(
    context: &mut ShapeContext<'_>,
    key: &[u8],
    fill_rule: FillRule,
    local: [f32; 4],
    margin: i32,
    path: impl FnOnce() -> Option<(I, Sampling)>,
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
            context.coverages.sampled_coverage(&fill, path)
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
            context.coverages.sampled_coverage(&fill, || {
                let (elements, sampling) = path()?;
                Some((projected_path(elements, &matrix)?, sampling))
            })
        }
    };
    coverage.map(Some).map_err(|failure| match failure {
        CoverageFailure::Refused => LeafFallback::PathRefused,
        CoverageFailure::NoPath => LeafFallback::Perspective,
    })
}

/// As `path_coverage()`, where `make` makes the coverage from fills of paths in the local space, see `Fills`. Only
/// under a matrix without perspective.
pub(super) fn made_path_coverage(
    context: &mut ShapeContext<'_>,
    key: &[u8],
    local: [f32; 4],
    margin: i32,
    make: impl FnOnce(&mut Fills<'_>) -> Result<Coverage, CoverageFailure>,
) -> Result<Option<Rc<Coverage>>, LeafFallback> {
    let transform = affine_of(&context.matrix).ok_or(LeafFallback::Perspective)?;
    let Some(region) = coverage_region(context, local, margin) else {
        return Ok(None);
    };
    let fill = PathFill {
        key,
        transform,
        fill_rule: FillRule::NonZero,
        region,
    };
    context
        .coverages
        .made_coverage(&fill, make)
        .map(Some)
        .map_err(|failure| match failure {
            CoverageFailure::Refused => LeafFallback::PathRefused,
            CoverageFailure::NoPath => LeafFallback::Perspective,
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
pub(super) fn span_bytes(payload: &[u8], span: DisplayListDataSpan) -> Result<&[u8], LeafFallback> {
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
    let fill = if style.paint_style_type == DisplayListPaintStyleType::Pattern {
        gradient_draws::fill_of_pattern(style, opacity, context.pattern.as_ref())?
    } else {
        gradient_draws::fill_of_paint_style(context.gradients, style, bounds, opacity, payload)?
    };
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
    let antialias = command.should_anti_alias != ShouldAntiAlias::No;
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
    if antialias
        && fill.opacity() == 1.0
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
    let (kind, sampling) = if antialias {
        (b'f', Sampling::Area)
    } else {
        (b'a', Sampling::Aliased)
    };
    let mut key = vec![kind];
    key.extend_from_slice(bytes);
    let rule = fill_rule_of(command.winding_rule);
    let Some(coverage) = sampled_path_coverage(context, &key, rule, local, 0, || {
        Some((
            path_elements(path.verbs().iter().copied(), path.points(), path.conic_weights()),
            sampling,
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

/// The most subpaths of a stroke whose bounds are compared.
const MOST_SUBPATHS_TO_COMPARE: usize = 256;

/// Whether the strokes of two subpaths can cover the same pixels: the bounds of their points, grown by how far the
/// stroke reaches, meet.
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
pub(super) fn outline_scale(matrix: &FloatMatrix4x4) -> f32 {
    let [[a, c, ..], [b, d, ..], ..] = matrix.elements;
    let scale = ((a * a + b * b + c * c + d * d) / 2.0).sqrt();
    if scale.is_finite() {
        scale.clamp(1.0, 256.0)
    } else {
        1.0
    }
}

/// The outline of the stroke, and whether some of its pieces overlap, see `stroke_to_fill_for_rasterizer()`. The
/// stroker follows curves with lines as close as it measures in units of the path. Where the matrix makes the path
/// larger, the stroke of the path made larger by the same scale, made smaller again, follows them as closely in pixels
/// instead.
fn outline_of_stroke(path: &Path, style: &StrokeStyle, scale: f32) -> (Path, bool) {
    if scale == 1.0 {
        return path.stroke_to_fill_for_rasterizer(style);
    }
    let scaled_style = StrokeStyle {
        thickness: style.thickness * scale,
        dash_array: style.dash_array.iter().map(|length| length * scale).collect(),
        dash_offset: style.dash_offset * scale,
        ..style.clone()
    };
    let (outline, overlaps) = path
        .copy_transformed([scale, 0.0, 0.0, scale, 0.0, 0.0])
        .stroke_to_fill_for_rasterizer(&scaled_style);
    (
        outline.copy_transformed([1.0 / scale, 0.0, 0.0, 1.0 / scale, 0.0, 0.0]),
        overlaps,
    )
}

/// The outline of the stroke, see `outline_of_stroke()`, and how its coverage takes the area of each pixel: from
/// samples where pieces of the outline can overlap, so that pixels where the edges of two pieces lie get the area of
/// their union rather than the sum of their areas. `reach` is how far the stroke reaches past the path.
pub(super) fn sampled_outline_of_stroke(path: &Path, style: &StrokeStyle, scale: f32, reach: f32) -> (Path, Sampling) {
    let (outline, pieces_overlap) = outline_of_stroke(path, style, scale);
    let sampling = if pieces_overlap || subpaths_overlap(path, reach) {
        Sampling::Supersampled
    } else {
        Sampling::Area
    };
    (outline, sampling)
}

/// A stroke of a path, through `stroke_to_fill_for_rasterizer()`.
pub(super) struct Stroke<'a> {
    pub path: Path,
    pub style: StrokeStyle,
    pub fill: Fill,
    /// What the key of the coverage starts with, which tells the stroke from others.
    pub key: &'a [u8],
    pub blend_mode: BlendMode,
    /// Where the coverage takes samples of each pixel, see `OverlapSampling`.
    pub sampling: OverlapSampling,
    /// How many pixels around the target a blur of the coverage can bring into it, see `path_coverage()`.
    pub margin: i32,
}

/// Where the coverage of a stroke takes 4 by 4 samples of each pixel, which give pixels where the edges of two pieces
/// that overlap lie the area of the union of the pieces. Area coverage gives them the sum of the areas, which costs less.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlapSampling {
    /// Wherever pieces can overlap: where the stroker tells that pieces of a subpath overlap, or where the bounds of two
    /// subpaths meet.
    WherePiecesOverlap,
    /// Only where edges of the path coincide, see `has_coinciding_edges()`. Elsewhere, pieces that cross get too much
    /// coverage only in the few pixels where their edges cross, which does not show.
    WhereEdgesCoincide,
}

pub(super) fn stroke(context: &mut ShapeContext<'_>, stroke: Stroke<'_>, out: &mut Shapes) -> Result<(), LeafFallback> {
    stroke_with_antialiasing(context, stroke, true, out)
}

/// As `stroke()`. Without antialiasing, the coverage holds the pixels whose centers the outline of the stroke holds.
fn stroke_with_antialiasing(
    context: &mut ShapeContext<'_>,
    stroke: Stroke<'_>,
    antialias: bool,
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let style = &stroke.style;
    // Skia draws a stroke without a width as a hairline.
    if !style.thickness.is_finite() || style.thickness <= 0.0 {
        return Err(LeafFallback::Hairline);
    }
    if stroke.fill.draws_nothing(stroke.blend_mode) {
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
    key.extend_from_slice(&[style.cap_style as u8, style.join_style as u8, u8::from(antialias)]);
    push_floats_key(&mut key, &style.dash_array);
    let scale = outline_scale(&context.matrix);
    // Where pieces of the outline can overlap, the coverage takes samples, so that pixels where the edges of two pieces
    // lie get the area of their union rather than the sum of their areas.
    let Some(coverage) = sampled_path_coverage(context, &key, FillRule::NonZero, local, stroke.margin, || {
        let (outline, sampling) = match stroke.sampling {
            _ if !antialias => (
                outline_of_stroke(&stroke.path, &stroke.style, scale).0,
                Sampling::Aliased,
            ),
            OverlapSampling::WherePiecesOverlap => sampled_outline_of_stroke(&stroke.path, &stroke.style, scale, reach),
            OverlapSampling::WhereEdgesCoincide => {
                let sampling = if has_coinciding_edges(&stroke.path) {
                    Sampling::Supersampled
                } else {
                    Sampling::Area
                };
                (outline_of_stroke(&stroke.path, &stroke.style, scale).0, sampling)
            }
        };
        let elements = path_elements(outline.verbs().to_vec(), outline.points(), outline.conic_weights());
        Some((elements.collect::<Vec<_>>(), sampling))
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
        blend_mode: stroke.blend_mode,
    });
    Ok(())
}

pub(super) fn stroke_path(
    context: &mut ShapeContext<'_>,
    command: &StrokePath,
    payload: &[u8],
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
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
    stroke_with_antialiasing(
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
            blend_mode: BlendMode::SourceOver,
            sampling: OverlapSampling::WherePiecesOverlap,
            margin: 0,
        },
        command.should_anti_alias != ShouldAntiAlias::No,
        out,
    )
}

/// The stroke of the outlines of the glyphs of a run, as Skia strokes text: with miter joins of limit 4 and butt caps.
/// `key` tells the outlines apart from others.
pub(super) fn stroke_glyphs(
    context: &mut ShapeContext<'_>,
    outlines: Path,
    thickness: f32,
    color: Color,
    key: &[u8],
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    stroke(
        context,
        Stroke {
            path: outlines,
            style: StrokeStyle {
                thickness,
                cap_style: CapStyle::Butt,
                join_style: JoinStyle::Miter,
                miter_limit: 4.0,
                dash_array: Vec::new(),
                dash_offset: 0.0,
            },
            fill: Fill::Color(color),
            key,
            blend_mode: BlendMode::SourceOver,
            sampling: OverlapSampling::WherePiecesOverlap,
            margin: 0,
        },
        out,
    )
}

/// The outlines of glyphs filled with antialiasing and the nonzero rule, as Skia fills glyphs that it draws as paths.
pub(super) fn fill_glyphs(
    context: &mut ShapeContext<'_>,
    outlines: Path,
    color: Color,
    key: &[u8],
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let Some(bounds) = path_bounds(&outlines) else {
        return Ok(());
    };
    let mut key = key.to_vec();
    key.push(b'f');
    let coverage = path_coverage(context, &key, FillRule::NonZero, bounds, 0, || {
        Some(path_elements(
            outlines.verbs().iter().copied(),
            outlines.points(),
            outlines.conic_weights(),
        ))
    })?;
    let Some(coverage) = coverage else {
        return Ok(());
    };
    let fill = Fill::Color(color);
    let paint = fill.paint(context.gradients, context.dither_origin, Some(&context.matrix))?;
    out.push(ShapeDraw::FillCoverage {
        coverage,
        paint,
        opacity: 1.0,
        blend_mode: BlendMode::SourceOver,
    });
    Ok(())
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
            blend_mode: BlendMode::SourceOver,
            sampling: OverlapSampling::WherePiecesOverlap,
            margin: 0,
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
            blend_mode: BlendMode::SourceOver,
            sampling: OverlapSampling::WherePiecesOverlap,
            margin: 0,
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
    let rect = to_gpu_float_rect(rect);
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
                    rect: to_gpu_float_rect(rect),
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

pub(super) fn to_gpu_float_rect(rect: IntRect) -> Rect {
    Rect::new(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32)
}

pub(super) fn to_gpu_int_rect(rect: IntRect) -> GpuIntRect {
    GpuIntRect::new(rect.x, rect.y, rect.width, rect.height)
}

/// The pixels between the edges (left, top, right, bottom), where each edge is a whole pixel. None otherwise.
pub(super) fn whole_pixels(edges: [f32; 4]) -> Option<IntRect> {
    if !edges
        .iter()
        .all(|edge| edge.is_finite() && *edge == edge.floor() && edge.abs() < 1e9)
    {
        return None;
    }
    let [left, top, right, bottom] = edges.map(|edge| edge as i32);
    Some(IntRect::new(left, top, right - left, bottom - top))
}
