/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The matrix and clip arithmetic of the GPU painter.
//!
//! - The matrix of a draw or a clip is the one that the paint gives, in pixels of the target, which a layer with pixels
//!   in a space of its own maps into that space, see `mapped()`.
//! - A clip has bounds: the pixels outside of which it leaves nothing. A shape that intersects cuts them to the shape
//!   rounded out to whole pixels. A shape that subtracts changes nothing.
//! - A clip is whole where it leaves every pixel of its bounds, so that a scissor rect of them is the clip. A rect on
//!   whole pixels under a matrix that only scales and translates keeps the clip whole, as does a rect or a rounded rect
//!   that holds all of the bounds. A rect within 1/8 of a pixel of whole pixels counts as one, with its edges rounded,
//!   halves up. Once a clip is not whole, every rect is antialiased.
//! - A layer starts with a whole clip of its own bounds: the bounds of the clip around it, cut to its content bounds
//!   mapped and rounded out. Under perspective, the layer takes the bounds that its content projects to, see
//!   `projected_content_bounds()`.

use crate::raster_host::FfiCanvasState;
use libcompositing_rust::display_list::commands::{ClipMode, ReplayClip, ReplayLayer};
use libgfx_rust::path::Path;
use libgfx_rust::{CompositingAndBlendingOperator, FloatMatrix4x4, FloatPoint, FloatVector3, IntRect};

/// A rect of whole pixels by its edges, as Skia keeps one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edges {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Edges {
    pub const EMPTY: Self = Self {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };

    pub fn of(rect: IntRect) -> Self {
        Self {
            left: rect.x,
            top: rect.y,
            right: rect.x.wrapping_add(rect.width),
            bottom: rect.y.wrapping_add(rect.height),
        }
    }

    pub fn to_int_rect(self) -> IntRect {
        IntRect::new(
            self.left,
            self.top,
            self.right.wrapping_sub(self.left),
            self.bottom.wrapping_sub(self.top),
        )
    }

    /// As Skia: empty without width or height, or where these do not fit in 32 bits.
    pub fn is_empty(self) -> bool {
        let width = i64::from(self.right) - i64::from(self.left);
        let height = i64::from(self.bottom) - i64::from(self.top);
        width <= 0 || height <= 0 || i32::try_from(width | height).is_err()
    }

    /// The intersection, which is `EMPTY` where it is empty.
    pub fn intersected(self, other: Self) -> Self {
        let edges = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        if edges.is_empty() { Self::EMPTY } else { edges }
    }
}

/// A clip of a chain, as plain data: the shape, how it combines, and the matrix it clips under, in pixels of the
/// offscreen that it clips.
pub enum ClipElement<'p> {
    /// A rect, with rounded corners where `clip.corner_radii` has any.
    Rect { clip: ReplayClip, matrix: FloatMatrix4x4 },
    Path {
        path: ClipPath<'p>,
        winding_rule: libgfx_rust::WindingRule,
        mode: ClipMode,
        matrix: FloatMatrix4x4,
    },
    /// In pixels of the offscreen, without antialiasing.
    Polygon(Vec<FloatVector3>),
}

impl ClipElement<'_> {
    /// The same clip, with the path borrowed from this one.
    pub fn copy(&self) -> ClipElement<'_> {
        match self {
            Self::Rect { clip, matrix } => ClipElement::Rect {
                clip: *clip,
                matrix: *matrix,
            },
            Self::Path {
                path,
                winding_rule,
                mode,
                matrix,
            } => ClipElement::Path {
                path: ClipPath::Tree(path.path()),
                winding_rule: *winding_rule,
                mode: *mode,
                matrix: *matrix,
            },
            Self::Polygon(vertices) => ClipElement::Polygon(vertices.clone()),
        }
    }
}

/// The path of a clip: one that the tree holds, or one that a record holds as bytes.
pub enum ClipPath<'p> {
    Tree(&'p Path),
    Serialized(Path),
}

impl ClipPath<'_> {
    pub fn path(&self) -> &Path {
        match self {
            Self::Tree(path) => path,
            Self::Serialized(path) => path,
        }
    }

    /// The bounds of the points of the path, as (left, top, right, bottom). None for a path without points.
    pub fn local_bounds(&self) -> Option<[f32; 4]> {
        let points = self.path().points();
        let first = points.first()?;
        Some(
            points
                .iter()
                .fold([first.x, first.y, first.x, first.y], |rect, point: &FloatPoint| {
                    [
                        rect[0].min(point.x),
                        rect[1].min(point.y),
                        rect[2].max(point.x),
                        rect[3].max(point.y),
                    ]
                }),
        )
    }
}

/// The bounds of a clip after the element, and whether it stays whole, from those of the clip around it.
pub fn clip_after(bounds: Edges, whole: bool, element: &ClipElement<'_>) -> (Edges, bool) {
    let (bounds, whole) = match element {
        ClipElement::Rect { clip, matrix } => clip_rect_or_rounded_rect(bounds, whole, matrix, clip),
        ClipElement::Path { path, mode, matrix, .. } => match mode {
            ClipMode::Intersect => (
                shape_bounds(bounds, path.local_bounds().map(|rect| map_rect_4x4(matrix, rect))),
                false,
            ),
            ClipMode::Difference => (bounds, false),
        },
        ClipElement::Polygon(vertices) => {
            let mut rect = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
            for vertex in vertices {
                rect = [
                    rect[0].min(vertex.x),
                    rect[1].min(vertex.y),
                    rect[2].max(vertex.x),
                    rect[3].max(vertex.y),
                ];
            }
            (shape_bounds(bounds, Some(rect)), false)
        }
    };
    let bounds = if bounds.is_empty() { Edges::EMPTY } else { bounds };
    (bounds, whole || bounds.is_empty())
}

/// The bounds of the clip after the replay pushes a rect or a rounded rect, and whether it stays whole.
fn clip_rect_or_rounded_rect(bounds: Edges, whole: bool, matrix: &FloatMatrix4x4, clip: &ReplayClip) -> (Edges, bool) {
    let rect = sorted(make_xywh(clip.rect.x, clip.rect.y, clip.rect.width, clip.rect.height));
    // NB: Skia ignores a rect that is not finite.
    if bounds.is_empty() || !is_finite(&rect) {
        return (bounds, whole);
    }
    let device = normalized_perspective(matrix);
    if whole && is_scale_translate(&device) {
        let mapped = map_rect_scale_translate(&device, rect);
        let holds_bounds = mapped[0] <= bounds.left as f32
            && mapped[1] <= bounds.top as f32
            && mapped[2] >= bounds.right as f32
            && mapped[3] >= bounds.bottom as f32;
        let corners_miss_bounds = || corners_miss(&device, rect, clip, bounds);
        match clip.mode {
            ClipMode::Intersect if holds_bounds && corners_miss_bounds() => return (bounds, true),
            ClipMode::Difference if bounds.intersected(round_out(mapped)).is_empty() => return (bounds, true),
            ClipMode::Intersect
                if !clip.corner_radii.has_any_radius() && mapped.iter().all(|edge| is_nearly_whole(*edge)) =>
            {
                let rounded = Edges {
                    left: round_to_int(mapped[0]),
                    top: round_to_int(mapped[1]),
                    right: round_to_int(mapped[2]),
                    bottom: round_to_int(mapped[3]),
                };
                return (bounds.intersected(rounded), true);
            }
            _ => {}
        }
    }
    match clip.mode {
        ClipMode::Intersect => (shape_bounds(bounds, Some(map_rect_4x4(matrix, rect))), false),
        ClipMode::Difference => (bounds, false),
    }
}

/// What Skia does with a layer that only has an opacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerBounds {
    /// It makes a layer with these bounds, or empties the clip where they are empty.
    Known(Edges),
    /// Only Skia knows.
    Unknown,
}

/// What Skia does with a layer that only has an opacity, see SkCanvas::saveLayer(), under a clip of `clip` and the
/// matrix: its clip holds the pixels that `reads` answers for the clip, where it has a filter, in pixels of the target,
/// or None where the filter reads none. Under a clip that is not whole, the bounds of the clip take the place of the
/// clip, which can be larger than Skia's by a pixel.
pub fn layer_bounds(
    layer: &ReplayLayer,
    clip: Edges,
    device: &FloatMatrix4x4,
    reads: impl FnOnce(Edges) -> Option<Edges>,
) -> LayerBounds {
    // The paint has nothing to draw where its alpha rounds to 0.
    if layer.opacity < 1.0 && round_to_int(layer.opacity.clamp(0.0, 1.0) * 255.0) == 0 {
        return LayerBounds::Known(Edges::EMPTY);
    }
    if clip.is_empty() {
        return LayerBounds::Known(Edges::EMPTY);
    }
    if !device.elements.iter().flatten().all(|value| value.is_finite()) || !is_invertible(device) {
        return LayerBounds::Known(Edges::EMPTY);
    }
    let Some(mut bounds) = reads(clip).filter(|read| !read.is_empty()) else {
        return LayerBounds::Known(Edges::EMPTY);
    };
    // NB: Skia takes the content bounds of a layer as no bounds where a runtime blender blends it, as for the
    //     plus-lighter and plus-darker operators.
    if layer.content_bounds.has_value && !has_runtime_blender(layer.blend_mode) {
        match content_bounds_under(device, layer) {
            Some(known) => {
                bounds = bounds.intersected(known);
                if bounds.is_empty() {
                    return LayerBounds::Known(Edges::EMPTY);
                }
            }
            // Under perspective, the content draws nothing outside the bounds without the content bounds either,
            // so these bounds give the same pixels where the blend mode leaves the pixels below transparent pixels
            // of the layer as they are.
            None if keeps_destination_under_transparent(layer.blend_mode) => {}
            None => return LayerBounds::Unknown,
        }
    }
    LayerBounds::Known(bounds)
}

/// The content bounds of a layer opened under the matrix, mapped and rounded out as Skia rounds the bounds of a layer, in
/// pixels of the target, or under perspective the pixels that they project to, see `projected_content_bounds()`. None
/// where they are not known. Every pixel that the layer draws inside lies within them.
pub fn layer_content_bounds(matrix: &FloatMatrix4x4, layer: &ReplayLayer) -> Option<Edges> {
    let device = normalized_perspective(matrix);
    if !layer.content_bounds.has_value {
        return None;
    }
    content_bounds_under(&device, layer).or_else(|| projected_content_bounds(matrix, layer))
}

/// The matrix of the target, which scales, then translates.
pub fn matrix_of_target(target: &FfiCanvasState) -> FloatMatrix4x4 {
    FloatMatrix4x4 {
        elements: [
            [target.scale_x, 0.0, 0.0, target.translate_x],
            [0.0, target.scale_y, 0.0, target.translate_y],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ],
    }
}

/// A matrix of the paint as a draw takes it inside an offscreen whose pixels are in a space of their own, which
/// `to_space` maps pixels of the target into, see `in_space()` and `without_common_w()`.
pub fn mapped(to_space: Option<&FloatMatrix4x4>, matrix: &FloatMatrix4x4) -> FloatMatrix4x4 {
    without_common_w(&match to_space {
        Some(to_space) => in_space(to_space, matrix),
        None => *matrix,
    })
}

/// The map into the space of a layer inside an offscreen whose own map is `below`.
pub fn space_inside(to_space: &FloatMatrix4x4, below: Option<&FloatMatrix4x4>) -> FloatMatrix4x4 {
    match below {
        Some(below) => concat(to_space, below),
        None => *to_space,
    }
}

/// The pixels that the content bounds of a layer project to under the matrix, which can have perspective, with a margin
/// for content that the replay moves in z within the layer, a little apart from the plane of the layer. None where a
/// corner lies behind the viewer or near the horizon, where the bounds would hold far more than the content draws.
pub fn projected_content_bounds(matrix: &FloatMatrix4x4, layer: &ReplayLayer) -> Option<Edges> {
    let m = &matrix.elements;
    let rect = layer.content_bounds.value;
    let (mut left, mut top, mut right, mut bottom) =
        (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (x, y) in [
        (rect.x, rect.y),
        (rect.x + rect.width, rect.y),
        (rect.x, rect.y + rect.height),
        (rect.x + rect.width, rect.y + rect.height),
    ] {
        let w = m[3][0] * x + m[3][1] * y + m[3][3];
        if w.is_nan() || w <= 1.0 / 16.0 {
            return None;
        }
        let (device_x, device_y) = (
            (m[0][0] * x + m[0][1] * y + m[0][3]) / w,
            (m[1][0] * x + m[1][1] * y + m[1][3]) / w,
        );
        left = left.min(device_x);
        top = top.min(device_y);
        right = right.max(device_x);
        bottom = bottom.max(device_y);
    }
    const MARGIN: f32 = 2.0;
    let edge = |value: f32| value.clamp(-(1 << 24) as f32, (1 << 24) as f32) as i32;
    Some(Edges {
        left: edge((left - MARGIN).floor()),
        top: edge((top - MARGIN).floor()),
        right: edge((right + MARGIN).ceil()),
        bottom: edge((bottom + MARGIN).ceil()),
    })
}

/// The content bounds of a layer under the matrix, mapped and rounded out as Skia rounds the bounds of a layer. None
/// where they are not known, as under perspective.
pub fn content_bounds_under(device: &FloatMatrix4x4, layer: &ReplayLayer) -> Option<Edges> {
    let content = layer.content_bounds.value;
    let content = make_xywh(content.x, content.y, content.width, content.height);
    let mapped = if !(content[0] < content[2] && content[1] < content[3]) {
        [0.0; 4]
    } else if is_scale_translate(device) {
        map_rect_scale_translate(device, content)
    } else if MatrixClass::of(device) == MatrixClass::Affine {
        map_rect_4x4(device, content)
    } else {
        // Under perspective, Skia's bounds were measured a pixel narrower than the rect mapped and rounded out.
        return None;
    };
    // Skia rounds out with a tolerance of 1/1000 of a pixel.
    const TOLERANCE: f32 = 1e-3;
    Some(Edges {
        left: floor_to_int(mapped[0] + TOLERANCE),
        top: floor_to_int(mapped[1] + TOLERANCE),
        right: ceil_to_int(mapped[2] - TOLERANCE),
        bottom: ceil_to_int(mapped[3] - TOLERANCE),
    })
}

/// Whether a layer that is drawn with the operator leaves the pixels below its transparent pixels as they are.
fn keeps_destination_under_transparent(operator: CompositingAndBlendingOperator) -> bool {
    use CompositingAndBlendingOperator as Operator;
    !matches!(
        operator,
        Operator::Copy
            | Operator::Clear
            | Operator::SourceIn
            | Operator::DestinationIn
            | Operator::SourceOut
            | Operator::DestinationATop
    )
}

/// Whether the player gives Skia a blender of its own for the operator, see to_skia_blender().
fn has_runtime_blender(operator: CompositingAndBlendingOperator) -> bool {
    matches!(
        operator,
        CompositingAndBlendingOperator::PlusLighter | CompositingAndBlendingOperator::PlusDarker
    )
}

/// Whether no rounded corner of the clip can reach the pixels of `bounds`, under a matrix that only scales and
/// translates.
fn corners_miss(device: &FloatMatrix4x4, rect: [f32; 4], clip: &ReplayClip, bounds: Edges) -> bool {
    // The radii that Skia draws are at most those given, and at most the sides of the rect.
    let (width, height) = (rect[2] - rect[0], rect[3] - rect[1]);
    let radii = clip.corner_radii;
    [
        (radii.top_left, rect[0], rect[1], 1.0, 1.0),
        (radii.top_right, rect[2], rect[1], -1.0, 1.0),
        (radii.bottom_right, rect[2], rect[3], -1.0, -1.0),
        (radii.bottom_left, rect[0], rect[3], 1.0, -1.0),
    ]
    .into_iter()
    .filter(|(radius, ..)| radius.horizontal_radius > 0 && radius.vertical_radius > 0)
    .all(|(radius, x, y, towards_x, towards_y)| {
        let inner_x = x + towards_x * (radius.horizontal_radius as f32).min(width);
        let inner_y = y + towards_y * (radius.vertical_radius as f32).min(height);
        let reach = round_out(map_rect_scale_translate(device, sorted([x, y, inner_x, inner_y])));
        let reach = Edges {
            left: reach.left.saturating_sub(1),
            top: reach.top.saturating_sub(1),
            right: reach.right.saturating_add(1),
            bottom: reach.bottom.saturating_add(1),
        };
        bounds.intersected(reach).is_empty()
    })
}

/// The bounds `before` cut to a shape mapped to pixels, as (left, top, right, bottom). None for no shape.
fn shape_bounds(before: Edges, shape: Option<[f32; 4]>) -> Edges {
    match shape {
        None => before,
        // NaN edges, as from a rect that maps to nothing in front of the viewer, leave nothing.
        Some(shape) if shape.iter().any(|edge| edge.is_nan()) => Edges::EMPTY,
        Some(shape) => before.intersected(round_out(shape)),
    }
}

// Skia's arithmetic. A FloatMatrix4x4 holds rows, and Skia's 4x4 matrix holds columns, so element (row, column) here
// is fMat[column * 4 + row] there.

/// `a * b`, see SkM44::setConcat().
fn concat(a: &FloatMatrix4x4, b: &FloatMatrix4x4) -> FloatMatrix4x4 {
    let (a, b) = (&a.elements, &b.elements);
    let mut result = [[0.0; 4]; 4];
    for (row, result_row) in result.iter_mut().enumerate() {
        for (column, value) in result_row.iter_mut().enumerate() {
            *value = a[row][0] * b[0][column]
                + (a[row][1] * b[1][column] + (a[row][2] * b[2][column] + a[row][3] * b[3][column]));
        }
    }
    FloatMatrix4x4 { elements: result }
}

/// A matrix in pixels of the target mapped into a space of a layer: `to_space * matrix`. The space only scales where the
/// matrix of the layer did, so terms that come out within float error of 0 are 0, which keeps such a matrix one that
/// only scales and translates.
fn in_space(to_space: &FloatMatrix4x4, matrix: &FloatMatrix4x4) -> FloatMatrix4x4 {
    let mut result = concat(to_space, matrix);
    let m = &mut result.elements;
    let largest = m[0][0].abs().max(m[1][1].abs()).max(m[0][1].abs()).max(m[1][0].abs());
    for (row, column) in [(0, 1), (1, 0), (0, 0), (1, 1)] {
        if m[row][column].abs() <= largest * 1e-6 {
            m[row][column] = 0.0;
        }
    }
    result
}

/// The matrix divided by its w, where w is the same for every point with z = 0: the last row is (0, 0, k, w) with w > 0.
/// The two map every point to the same place, as homogeneous coordinates that differ by a factor do. A matrix that
/// moves its content in z under a perspective has such a row, and so does content in a plane that faces the viewer in a
/// 3D context: the result only scales and translates those points, and draws take the paths of such matrices.
///
/// Turns by half or quarter turns in 3D leave terms of the order of 1e-16 where the math gives 0, as the sine of a half
/// turn is not 0 in floats. Terms that move no point of a page by more than a thousandth of a pixel are 0 first.
fn without_common_w(matrix: &FloatMatrix4x4) -> FloatMatrix4x4 {
    let mut snapped = *matrix;
    let m = &mut snapped.elements;
    // A point at up to 1e6 pixels moves by less than 1e-7 of its distance, which is 0.1 pixels there and less than a
    // thousandth of a pixel within 1e4 pixels.
    if (m[3][0].abs() + m[3][1].abs()) * 1e6 <= m[3][3].abs() * 1e-7 {
        m[3][0] = 0.0;
        m[3][1] = 0.0;
    }
    let largest = m[0][0].abs().max(m[1][1].abs());
    if m[0][1].abs() <= largest * 1e-7 && m[1][0].abs() <= largest * 1e-7 {
        m[0][1] = 0.0;
        m[1][0] = 0.0;
    }
    let matrix = &snapped;
    let m = &matrix.elements;
    let w = m[3][3];
    if m[3][0] != 0.0 || m[3][1] != 0.0 || w == 1.0 || !(w > 0.0 && w.is_finite()) {
        return *matrix;
    }
    let mut result = *matrix;
    result.elements.iter_mut().flatten().for_each(|value| *value /= w);
    result.elements[3][3] = 1.0;
    if result.elements.iter().flatten().all(|value| value.is_finite()) {
        result
    } else {
        *matrix
    }
}

/// See SkM44::normalizePerspective().
pub fn normalized_perspective(matrix: &FloatMatrix4x4) -> FloatMatrix4x4 {
    let mut result = *matrix;
    let m = &mut result.elements;
    let w = m[3][3];
    if w != 1.0 && w != 0.0 && m[3][0] == 0.0 && m[3][1] == 0.0 && m[3][2] == 0.0 {
        // NB: Skia's vectors of floats take the double as a float.
        let inverse = (1.0 / f64::from(w)) as f32;
        m.iter_mut().flatten().for_each(|value| *value *= inverse);
        m[3][3] = 1.0;
    }
    result
}

/// What a matrix does to points with z = 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatrixClass {
    ScaleTranslate,
    /// Rotation, skew and the rest of 2D maps.
    Affine,
    Perspective,
}

impl MatrixClass {
    pub fn of(matrix: &FloatMatrix4x4) -> Self {
        let device = normalized_perspective(matrix);
        let m = &device.elements;
        if is_scale_translate(&device) {
            Self::ScaleTranslate
        } else if m[3][0] == 0.0 && m[3][1] == 0.0 && m[3][3] == 1.0 {
            Self::Affine
        } else {
            Self::Perspective
        }
    }
}

/// Whether the 3x3 matrix that Skia makes of the 4x4 one only scales and translates, see SkMatrix::getType().
pub fn is_scale_translate(matrix: &FloatMatrix4x4) -> bool {
    let m = &matrix.elements;
    m[3][0] == 0.0 && m[3][1] == 0.0 && m[3][3] == 1.0 && m[0][1] == 0.0 && m[1][0] == 0.0
}

/// Whether Skia can invert the 4x4 matrix, see SkInvert4x4Matrix(), which reads Skia's columns as rows.
fn is_invertible(matrix: &FloatMatrix4x4) -> bool {
    let a = |i: usize, j: usize| f64::from(matrix.elements[j][i]);
    let (a00, a01, a02, a03) = (a(0, 0), a(0, 1), a(0, 2), a(0, 3));
    let (a10, a11, a12, a13) = (a(1, 0), a(1, 1), a(1, 2), a(1, 3));
    let (a20, a21, a22, a23) = (a(2, 0), a(2, 1), a(2, 2), a(2, 3));
    let (a30, a31, a32, a33) = (a(3, 0), a(3, 1), a(3, 2), a(3, 3));
    let b00 = a00 * a11 - a01 * a10;
    let b01 = a00 * a12 - a02 * a10;
    let b02 = a00 * a13 - a03 * a10;
    let b03 = a01 * a12 - a02 * a11;
    let b04 = a01 * a13 - a03 * a11;
    let b05 = a02 * a13 - a03 * a12;
    let b06 = a20 * a31 - a21 * a30;
    let b07 = a20 * a32 - a22 * a30;
    let b08 = a20 * a33 - a23 * a30;
    let b09 = a21 * a32 - a22 * a31;
    let b10 = a21 * a33 - a23 * a31;
    let b11 = a22 * a33 - a23 * a32;
    let determinant = b00 * b11 - b01 * b10 + b02 * b09 + b03 * b08 - b04 * b07 + b05 * b06;
    let inverse = 1.0 / determinant;
    let [b00, b01, b02, b03, b04, b05, b06, b07, b08, b09, b10, b11] =
        [b00, b01, b02, b03, b04, b05, b06, b07, b08, b09, b10, b11].map(|b| b * inverse);
    let inverted = [
        a11 * b11 - a12 * b10 + a13 * b09,
        a02 * b10 - a01 * b11 - a03 * b09,
        a31 * b05 - a32 * b04 + a33 * b03,
        a22 * b04 - a21 * b05 - a23 * b03,
        a12 * b08 - a10 * b11 - a13 * b07,
        a00 * b11 - a02 * b08 + a03 * b07,
        a32 * b02 - a30 * b05 - a33 * b01,
        a20 * b05 - a22 * b02 + a23 * b01,
        a10 * b10 - a11 * b08 + a13 * b06,
        a01 * b08 - a00 * b10 - a03 * b06,
        a30 * b04 - a31 * b02 + a33 * b00,
        a21 * b02 - a20 * b04 - a23 * b00,
        a11 * b07 - a10 * b09 - a12 * b06,
        a00 * b09 - a01 * b07 + a02 * b06,
        a31 * b01 - a30 * b03 - a32 * b00,
        a20 * b03 - a21 * b01 + a22 * b00,
    ];
    determinant as f32 != 0.0 && inverted.iter().all(|value| (*value as f32).is_finite())
}

/// SkRect::MakeXYWH().
pub fn make_xywh(x: f32, y: f32, width: f32, height: f32) -> [f32; 4] {
    [x, y, x + width, y + height]
}

pub fn sorted(rect: [f32; 4]) -> [f32; 4] {
    [
        rect[0].min(rect[2]),
        rect[1].min(rect[3]),
        rect[0].max(rect[2]),
        rect[1].max(rect[3]),
    ]
}

pub fn is_finite(rect: &[f32; 4]) -> bool {
    rect.iter().all(|value| value.is_finite())
}

/// See SkMatrix::mapRect() for a matrix that only scales and translates.
pub fn map_rect_scale_translate(matrix: &FloatMatrix4x4, rect: [f32; 4]) -> [f32; 4] {
    let m = &matrix.elements;
    let (scale_x, scale_y, translate_x, translate_y) = (m[0][0], m[1][1], m[0][3], m[1][3]);
    let (left, top) = (rect[0] * scale_x + translate_x, rect[1] * scale_y + translate_y);
    let (right, bottom) = (rect[2] * scale_x + translate_x, rect[3] * scale_y + translate_y);
    // sort_as_rect(), with Skia's min() and max() of vectors.
    [
        if left < right { left } else { right },
        if top < bottom { top } else { bottom },
        if left < right { right } else { left },
        if top < bottom { bottom } else { top },
    ]
}

/// See SkMatrixPriv::MapRect() for a 4x4 matrix, which clips to w > 0 under perspective.
pub fn map_rect_4x4(matrix: &FloatMatrix4x4, rect: [f32; 4]) -> [f32; 4] {
    let m = &matrix.elements;
    let has_perspective = m[3][0] != 0.0 || m[3][1] != 0.0 || m[3][2] != 0.0 || m[3][3] != 1.0;
    // Skia's min() of vectors, lane by lane.
    let min = |a: [f32; 4], b: [f32; 4]| -> [f32; 4] { std::array::from_fn(|i| if b[i] < a[i] { b[i] } else { a[i] }) };
    const FLIP: [f32; 4] = [1.0, 1.0, -1.0, -1.0];
    let [left, top, right, bottom] = rect;
    if !has_perspective {
        // map_rect_affine()
        let c0: [f32; 4] = std::array::from_fn(|i| [m[0][0], m[1][0]][i % 2] * FLIP[i]);
        let c1: [f32; 4] = std::array::from_fn(|i| [m[0][1], m[1][1]][i % 2] * FLIP[i]);
        let c3: [f32; 4] = std::array::from_fn(|i| [m[0][3], m[1][3]][i % 2]);
        let corner = |x: f32, y: f32| -> [f32; 4] { std::array::from_fn(|i| c0[i] * x + c1[i] * y) };
        let lowest = min(
            min(corner(left, top), corner(right, top)),
            min(corner(left, bottom), corner(right, bottom)),
        );
        return std::array::from_fn(|i| c3[i] + FLIP[i] * lowest[i]);
    }
    // map_rect_perspective()
    let column = |c: usize| -> [f32; 4] { std::array::from_fn(|i| m[i][c]) };
    let (c0, c1, c3) = (column(0), column(1), column(3));
    let corner = |x: f32, y: f32| -> [f32; 4] { std::array::from_fn(|i| c0[i] * x + c1[i] * y + c3[i]) };
    let (top_left, top_right) = (corner(left, top), corner(right, top));
    let (bottom_left, bottom_right) = (corner(left, bottom), corner(right, bottom));
    const W0_PLANE_DISTANCE: f32 = 1.0 / (1 << 14) as f32;
    let project = |p0: [f32; 4], p1: [f32; 4], p2: [f32; 4]| -> [f32; 4] {
        let w0 = p0[3];
        if w0 >= W0_PLANE_DISTANCE {
            return std::array::from_fn(|i| FLIP[i] * p0[i % 2] / w0);
        }
        let clip = |p: [f32; 4]| -> [f32; 4] {
            let w = p[3];
            if w >= W0_PLANE_DISTANCE {
                let t = (W0_PLANE_DISTANCE - w0) / (w - w0);
                let point: [f32; 2] = std::array::from_fn(|i| (t * p[i] + (1.0 - t) * p0[i]) / W0_PLANE_DISTANCE);
                std::array::from_fn(|i| FLIP[i] * point[i % 2])
            } else {
                [f32::INFINITY; 4]
            }
        };
        min(clip(p1), clip(p2))
    };
    let lowest = min(
        min(
            project(top_left, top_right, bottom_left),
            project(top_right, bottom_right, top_left),
        ),
        min(
            project(bottom_right, bottom_left, top_right),
            project(bottom_left, top_left, bottom_right),
        ),
    );
    std::array::from_fn(|i| FLIP[i] * lowest[i])
}

/// Skia's nearly_integral(): within 1/8 of a pixel of a whole pixel, which its antialiasing does not tell apart.
pub fn is_nearly_whole(value: f32) -> bool {
    let value = value + 0.125;
    value - value.floor() < 0.25
}

/// sk_float_saturate2int().
fn saturate_to_int(value: f32) -> i32 {
    const LARGEST: f32 = 2_147_483_520.0;
    let value = if value < LARGEST { value } else { LARGEST };
    let value = if value > -LARGEST { value } else { -LARGEST };
    value as i32
}

/// sk_float_round2int(), which rounds halves up in doubles.
pub fn round_to_int(value: f32) -> i32 {
    saturate_to_int((f64::from(value) + 0.5).floor() as f32)
}

fn floor_to_int(value: f32) -> i32 {
    saturate_to_int(value.floor())
}

fn ceil_to_int(value: f32) -> i32 {
    saturate_to_int(value.ceil())
}

/// SkRect::roundOut().
pub fn round_out(rect: [f32; 4]) -> Edges {
    Edges {
        left: floor_to_int(rect[0]),
        top: floor_to_int(rect[1]),
        right: ceil_to_int(rect[2]),
        bottom: ceil_to_int(rect[3]),
    }
}
