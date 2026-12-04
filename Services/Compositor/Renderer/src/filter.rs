/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Filter graphs: the filters of CSS and SVG, as passes from textures into textures of the pool.
//!
//! A graph is a list of nodes. Each node reads the source of the graph or nodes before it, and the last node is the
//! result. Its coordinates are those of filter space, which is the space of target pixels.
//!
//! The renderer plans a graph for a region of filter space. First it walks the nodes from the last to the first, and
//! finds the rect of each node that the region needs. Then it walks them from the first to the last, and finds the
//! rect where each node can be other than transparent. Then it runs the nodes in order:
//! - An offset, and a crop to a rect, give a part of the image of their input at another place, so they cost no pass.
//! - Color operations wait in a chain on the image of their input. A node that reads the image applies the chain in one
//!   pass, in floats, as Skia applies the color filters that follow each other.
//! - Every other node draws into a texture: one pass, or the passes of a blur.
//!
//! Each pass draws into a texture that is no larger than the rect of its node, and a texture is free for later passes
//! after the last pass that reads it. So a graph needs as many textures as it has images in use at once. The passes of
//! a graph are those of its nodes; for the common CSS filters:
//! - one color matrix, such as grayscale() or invert(): 1 pass;
//! - blur(): 4 passes, as `Renderer::blur()` (3 if only one axis blurs);
//! - drop-shadow(): 4 passes, those of the blur of its alpha, the last of which also draws the input over the shadow;
//! - a chain such as grayscale() blur() contrast(): 1 + 4 + 1 = 6 passes, and two color matrices next to each other
//!   cost 1 pass.

use crate::blur::{self, BlurEdge, BlurFormat, BlurInstance, KernelStyle, KernelTable, PooledTexture, TexturePool};
use crate::draw::{AlphaType, BlendMode, Color, Filter, IntRect, Rect};
use crate::mipmap::{self, MipJob};
use crate::path::AffineTransform;
use crate::renderer::{TEXTURE_FORMAT, Texture};
use crate::shadow::{Edges, intersect};
use ak::math::sincos;
use bytemuck::{Pod, Zeroable};
use std::collections::HashMap;

/// What a node of a filter graph reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterInput {
    /// The image that the graph filters: the texture of a layer, or the backdrop.
    Source,
    /// The result of a node that comes before the node that reads it, by its index.
    Node(usize),
}

/// A channel of a color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorChannel {
    Red,
    Green,
    Blue,
    Alpha,
}

/// What a crop gives outside its rect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CropEdge {
    #[default]
    Transparent,
    /// The image inside the rect repeats mirrored, as Skia's mirror tile mode: ... c b a | a b c ... . The blur of a
    /// backdrop filter reads its input so at the edge of the backdrop.
    Mirror,
}

/// One operation of a filter graph. Where the Filter Effects specification defines the operation, the node follows
/// it; where Skia does something of its own, the node does what Skia does, as each node says.
#[derive(Clone, Copy, Debug)]
pub enum FilterNode<'a> {
    /// out = matrix * (r, g, b, a, 1) on the color without premultiplication, each result clamped to 0 to 1, as section
    /// 15.10 (feColorMatrix) gives it. The 4 rows of 5 values come one after another. `css_color_matrix()` gives the
    /// matrices of the CSS filter functions.
    ColorMatrix { input: FilterInput, matrix: [f32; 20] },
    /// Looks each channel of the color without premultiplication up in a table of 256 levels, as feComponentTransfer
    /// with a table, after Skia rounds the channel to 8 bits. A channel without a table keeps its value.
    ColorTable {
        input: FilterInput,
        red: Option<&'a [u8; 256]>,
        green: Option<&'a [u8; 256]>,
        blue: Option<&'a [u8; 256]>,
        alpha: Option<&'a [u8; 256]>,
    },
    /// The transfer function of sRGB on the color without premultiplication: from sRGB to linear light, or back, as
    /// the color-interpolation-filters property asks.
    LinearLight { input: FilterInput, to_linear: bool },
    /// The color filter that Ladybird gives images in forced dark mode.
    ForceDark { input: FilterInput },
    /// The input moved by (dx, dy), which Skia rounds to whole pixels.
    Offset { input: FilterInput, dx: f32, dy: f32 },
    /// The input inside the rect, which Skia rounds out to whole pixels. Outside it, what the edge gives.
    Crop {
        input: FilterInput,
        rect: Rect,
        edge: CropEdge,
    },
    /// The color everywhere.
    Flood { color: Color },
    /// The inputs drawn over each other with source-over, the first at the bottom.
    Merge { inputs: &'a [FilterInput] },
    /// The foreground drawn over the background with the blend mode.
    Blend {
        background: FilterInput,
        foreground: FilterInput,
        mode: BlendMode,
    },
    /// k1 * foreground * background + k2 * foreground + k3 * background + k4 on premultiplied colors, clamped to 0 to 1
    /// and to the alpha, as feComposite with the arithmetic operator.
    Arithmetic {
        background: FilterInput,
        foreground: FilterInput,
        k: [f32; 4],
    },
    /// The blur of Skia's blur image filter, as `Renderer::blur()` applies it. A sigma that is not a positive number
    /// does not blur that axis.
    Blur {
        input: FilterInput,
        sigma_x: f32,
        sigma_y: f32,
    },
    /// The input drawn over its shadow: its alpha in the color, blurred as `Blur`, moved by (dx, dy) rounded to whole
    /// pixels.
    DropShadow {
        input: FilterInput,
        dx: f32,
        dy: f32,
        sigma_x: f32,
        sigma_y: f32,
        color: Color,
    },
    /// The shadow of the input alone, as `DropShadow` makes it, without the input over it. The shadow of a draw of a
    /// 2D canvas is this node on a layer that holds the draw.
    DropShadowOnly {
        input: FilterInput,
        dx: f32,
        dy: f32,
        sigma_x: f32,
        sigma_y: f32,
        color: Color,
    },
    /// The minimum (erode) or the maximum (dilate) of each channel over 2 * radius + 1 texels along each axis, as
    /// feMorphology. Skia rounds each radius to a whole number. Outside the input, the image is transparent.
    Morphology {
        input: FilterInput,
        radius_x: f32,
        radius_y: f32,
        dilate: bool,
    },
    /// Moves each pixel of the color input by the displacement input, as feDisplacementMap: by scale * (C - 0.5), with
    /// C the channel of the displacement without premultiplication. Skia reads the nearest texel.
    DisplacementMap {
        color: FilterInput,
        displacement: FilterInput,
        scale: f32,
        x_channel: ColorChannel,
        y_channel: ColorChannel,
    },
    /// The noise of feTurbulence, from the reference code of section 15.12.21, in the space of the noise: the user
    /// space of the filter, where the base frequencies and the stitch tile are. `to_noise_space` maps a point of filter
    /// space, in target pixels, to that space, so that the noise moves and scales with the element. The noise of the
    /// pixel whose center is p is that of the point `to_noise_space(p) + (0.5, 0.5)`, as Skia evaluates it under the
    /// matrix of a canvas that scales and translates: under the identity map, the pixel (x, y) takes the point
    /// (x + 1, y + 1). The seed is truncated to a whole number, as the specification says. With a tile, the noise
    /// stitches at its edges. A map with a value that is not finite draws nothing.
    Turbulence {
        fractal_noise: bool,
        base_frequency_x: f32,
        base_frequency_y: f32,
        octaves: i32,
        seed: f32,
        stitch_tile: Option<Rect>,
        to_noise_space: AffineTransform,
    },
    /// The texels of `source` drawn into `destination`, both in filter space, as `Draw::DrawImage` draws them with
    /// antialiased edges: the texture filtered as its alpha type says, and the texels of another color space than sRGB
    /// converted to sRGB after the filter. `Filter::BilinearMipmap` reads the mip levels of the texture where `source`
    /// is the whole texture, as an image draw with `SourceConstraint::Fast` does, and filters as `Filter::Bilinear`
    /// otherwise, as one with `SourceConstraint::Strict` does. The filter reads only the texels that `source` touches,
    /// and repeats them past its edges.
    Image {
        texture: &'a Texture,
        source: Rect,
        destination: Rect,
        filter: Filter,
    },
}

/// A filter graph. An empty graph gives its source.
#[derive(Clone, Debug, Default)]
pub struct FilterGraph<'a> {
    pub nodes: Vec<FilterNode<'a>>,
}

/// The CSS filter functions whose result is a color matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CssColorFunction {
    Grayscale,
    Sepia,
    Saturate,
    /// The amount is in degrees.
    HueRotate,
    Invert,
    Brightness,
    Contrast,
    Opacity,
}

/// The matrix of a CSS filter function, as section 13 of the Filter Effects specification gives it.
pub fn css_color_matrix(function: CssColorFunction, amount: f32) -> [f32; 20] {
    let a = amount;
    let rest = 1.0 - a;
    match function {
        CssColorFunction::Grayscale => [
            0.2126 + 0.7874 * rest,
            0.7152 - 0.7152 * rest,
            0.0722 - 0.0722 * rest,
            0.0,
            0.0,
            0.2126 - 0.2126 * rest,
            0.7152 + 0.2848 * rest,
            0.0722 - 0.0722 * rest,
            0.0,
            0.0,
            0.2126 - 0.2126 * rest,
            0.7152 - 0.7152 * rest,
            0.0722 + 0.9278 * rest,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
        ],
        CssColorFunction::Sepia => [
            0.393 + 0.607 * rest,
            0.769 - 0.769 * rest,
            0.189 - 0.189 * rest,
            0.0,
            0.0,
            0.349 - 0.349 * rest,
            0.686 + 0.314 * rest,
            0.168 - 0.168 * rest,
            0.0,
            0.0,
            0.272 - 0.272 * rest,
            0.534 - 0.534 * rest,
            0.131 + 0.869 * rest,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
        ],
        CssColorFunction::Saturate => [
            0.213 + 0.787 * a,
            0.715 - 0.715 * a,
            0.072 - 0.072 * a,
            0.0,
            0.0,
            0.213 - 0.213 * a,
            0.715 + 0.285 * a,
            0.072 - 0.072 * a,
            0.0,
            0.0,
            0.213 - 0.213 * a,
            0.715 - 0.715 * a,
            0.072 + 0.928 * a,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
        ],
        CssColorFunction::HueRotate => {
            let (sin, cos) = sincos(f64::from(a).to_radians());
            let (sin, cos) = (sin as f32, cos as f32);
            [
                0.213 + cos * 0.787 - sin * 0.213,
                0.715 - cos * 0.715 - sin * 0.715,
                0.072 - cos * 0.072 + sin * 0.928,
                0.0,
                0.0,
                0.213 - cos * 0.213 + sin * 0.143,
                0.715 + cos * 0.285 + sin * 0.140,
                0.072 - cos * 0.072 - sin * 0.283,
                0.0,
                0.0,
                0.213 - cos * 0.213 - sin * 0.787,
                0.715 - cos * 0.715 + sin * 0.715,
                0.072 + cos * 0.928 + sin * 0.072,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.0,
            ]
        }
        CssColorFunction::Invert => [
            1.0 - 2.0 * a,
            0.0,
            0.0,
            0.0,
            a,
            0.0,
            1.0 - 2.0 * a,
            0.0,
            0.0,
            a,
            0.0,
            0.0,
            1.0 - 2.0 * a,
            0.0,
            a,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
        ],
        CssColorFunction::Brightness => [
            a, 0.0, 0.0, 0.0, 0.0, 0.0, a, 0.0, 0.0, 0.0, 0.0, 0.0, a, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
        ],
        CssColorFunction::Contrast => {
            let intercept = -(0.5 * a) + 0.5;
            [
                a, 0.0, 0.0, 0.0, intercept, 0.0, a, 0.0, 0.0, intercept, 0.0, 0.0, a, 0.0, intercept, 0.0, 0.0, 0.0,
                1.0, 0.0,
            ]
        }
        CssColorFunction::Opacity => [
            1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, a, 0.0,
        ],
    }
}

impl FilterNode<'_> {
    /// Calls `visit` with each input, with its place among the inputs.
    fn for_each_input(&self, mut visit: impl FnMut(usize, FilterInput)) {
        match *self {
            Self::ColorMatrix { input, .. }
            | Self::ColorTable { input, .. }
            | Self::LinearLight { input, .. }
            | Self::ForceDark { input }
            | Self::Offset { input, .. }
            | Self::Crop { input, .. }
            | Self::Blur { input, .. }
            | Self::DropShadow { input, .. }
            | Self::DropShadowOnly { input, .. }
            | Self::Morphology { input, .. } => visit(0, input),
            Self::Blend {
                background, foreground, ..
            }
            | Self::Arithmetic {
                background, foreground, ..
            } => {
                visit(0, background);
                visit(1, foreground);
            }
            Self::DisplacementMap {
                color, displacement, ..
            } => {
                visit(0, color);
                visit(1, displacement);
            }
            Self::Merge { inputs } => {
                for (index, input) in inputs.iter().enumerate() {
                    visit(index, *input);
                }
            }
            Self::Flood { .. } | Self::Turbulence { .. } | Self::Image { .. } => {}
        }
    }
}

/// The rects of a graph for a region, in filter space, as (left, top, right, bottom).
pub(crate) struct Geometry {
    /// For each node, the rect that the region needs, or None if it needs none.
    required: Vec<Option<Edges>>,
    /// The rect of the source that the region needs, and the rect where the source can be other than transparent.
    pub(crate) source_required: Option<Edges>,
    source_valid: Option<Edges>,
    /// For each node, the rect outside which it is transparent, inside the rect that the region needs.
    valid: Vec<Option<Edges>>,
}

impl Geometry {
    /// The rect where the result can be other than transparent.
    pub(crate) fn output(&self) -> Option<Edges> {
        match self.valid.last() {
            Some(valid) => *valid,
            None => within(self.source_valid, self.source_required),
        }
    }
}

/// Skia rounds offsets as floor(x + 0.5). Values that do not fit become 0.
fn round_offset(value: f32) -> i64 {
    let rounded = (f64::from(value) + 0.5).floor();
    if rounded.is_finite() && rounded.abs() < 1e9 {
        rounded as i64
    } else {
        0
    }
}

/// A rect rounded out to whole pixels, or None if it is empty or not finite.
fn round_out(rect: Rect) -> Option<Edges> {
    if rect.is_empty_or_invalid() {
        return None;
    }
    let [left, top, right, bottom] = rect.edges().map(f64::from);
    let clamp = |value: f64| value.clamp(-1e9, 1e9);
    let edges = [
        clamp(left).floor() as i64,
        clamp(top).floor() as i64,
        clamp(right).ceil() as i64,
        clamp(bottom).ceil() as i64,
    ];
    (edges[0] < edges[2] && edges[1] < edges[3]).then_some(edges)
}

fn shift(edges: Edges, dx: i64, dy: i64) -> Edges {
    [edges[0] + dx, edges[1] + dy, edges[2] + dx, edges[3] + dy]
}

fn outset(edges: Edges, x: i64, y: i64) -> Edges {
    [edges[0] - x, edges[1] - y, edges[2] + x, edges[3] + y]
}

fn union(a: Option<Edges>, b: Option<Edges>) -> Option<Edges> {
    match (a, b) {
        (Some(a), Some(b)) => Some([a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]),
        (a, None) => a,
        (None, b) => b,
    }
}

fn within(a: Option<Edges>, b: Option<Edges>) -> Option<Edges> {
    intersect(a?, b?)
}

/// The texels that a blur of the sigma reads on either side along one axis, as the passes of `blur.rs` read them.
fn blur_reach(sigma: f32, kernels: &mut KernelTable) -> Option<i64> {
    let sigma = blur::applied_sigma(f64::from(sigma), KernelStyle::Image);
    if sigma <= 0.0 {
        return Some(0);
    }
    let scale = blur::filter_level_scale(sigma);
    let kernel = kernels.kernel(sigma, scale)?;
    Some(i64::from(blur::reach(kernel, scale)))
}

/// Skia rounds the radii of morphology to whole numbers, as floor(radius + 0.5). The renderer limits them.
const MAX_MORPHOLOGY_RADIUS: i64 = 256;

fn morphology_radius(radius: f32) -> i64 {
    let rounded = (f64::from(radius) + 0.5).floor();
    if rounded.is_nan() {
        0
    } else {
        rounded.clamp(0.0, MAX_MORPHOLOGY_RADIUS as f64) as i64
    }
}

/// Returns true if the matrix makes a transparent pixel visible: its alpha row has an offset.
fn matrix_shows_transparent(matrix: &[f32; 20]) -> bool {
    matrix[19] > 0.0
}

/// Returns true if the color operation makes a transparent pixel visible.
fn shows_transparent(node: &FilterNode<'_>) -> bool {
    match node {
        FilterNode::ColorMatrix { matrix, .. } => matrix_shows_transparent(matrix),
        FilterNode::ColorTable { alpha, .. } => alpha.is_some_and(|table| table[0] > 0),
        _ => false,
    }
}

/// Plans the rects of a graph for `region`, with the source holding pixels in `source`. Returns None if a blur does
/// not fit its kernel table.
pub(crate) fn geometry(
    graph: &FilterGraph<'_>,
    source: Option<Edges>,
    region: Edges,
    kernels: &mut KernelTable,
) -> Option<Geometry> {
    let count = graph.nodes.len();
    let mut required: Vec<Option<Edges>> = vec![None; count];
    let mut source_required = None;
    if count == 0 {
        source_required = Some(region);
    } else {
        required[count - 1] = Some(region);
    }
    for index in (0..count).rev() {
        let Some(needed) = required[index] else {
            continue;
        };
        let node = &graph.nodes[index];
        let mut wants = |input: FilterInput, rect: Option<Edges>| match input {
            FilterInput::Source => source_required = union(source_required, rect),
            FilterInput::Node(other) if other < index => required[other] = union(required[other], rect),
            FilterInput::Node(_) => {}
        };
        match *node {
            FilterNode::Offset { input, dx, dy } => {
                wants(input, Some(shift(needed, -round_offset(dx), -round_offset(dy))));
            }
            FilterNode::Crop { input, rect, edge } => {
                let rect = round_out(rect);
                match edge {
                    CropEdge::Transparent => wants(input, within(Some(needed), rect)),
                    CropEdge::Mirror => wants(input, rect),
                }
            }
            FilterNode::Blur {
                input,
                sigma_x,
                sigma_y,
            } => {
                let (x, y) = (blur_reach(sigma_x, kernels)?, blur_reach(sigma_y, kernels)?);
                wants(input, Some(outset(needed, x, y)));
            }
            FilterNode::DropShadow {
                input,
                dx,
                dy,
                sigma_x,
                sigma_y,
                ..
            } => {
                let (x, y) = (blur_reach(sigma_x, kernels)?, blur_reach(sigma_y, kernels)?);
                let shadow = outset(shift(needed, -round_offset(dx), -round_offset(dy)), x, y);
                wants(input, union(Some(needed), Some(shadow)));
            }
            FilterNode::DropShadowOnly {
                input,
                dx,
                dy,
                sigma_x,
                sigma_y,
                ..
            } => {
                let (x, y) = (blur_reach(sigma_x, kernels)?, blur_reach(sigma_y, kernels)?);
                wants(
                    input,
                    Some(outset(shift(needed, -round_offset(dx), -round_offset(dy)), x, y)),
                );
            }
            FilterNode::Morphology {
                input,
                radius_x,
                radius_y,
                ..
            } => {
                let (x, y) = (morphology_radius(radius_x), morphology_radius(radius_y));
                wants(input, Some(outset(needed, x, y)));
            }
            FilterNode::DisplacementMap {
                color,
                displacement,
                scale,
                ..
            } => {
                let reach = displacement_reach(scale);
                wants(color, Some(outset(needed, reach, reach)));
                wants(displacement, Some(needed));
            }
            _ => node.for_each_input(|_, input| wants(input, Some(needed))),
        }
    }

    let mut valid: Vec<Option<Edges>> = vec![None; count];
    for index in 0..count {
        let Some(needed) = required[index] else {
            continue;
        };
        let input_valid = |input: FilterInput| match input {
            FilterInput::Source => source,
            FilterInput::Node(other) if other < index => valid[other],
            FilterInput::Node(_) => None,
        };
        let rect = match graph.nodes[index] {
            FilterNode::ColorMatrix { input, matrix } => {
                if matrix_shows_transparent(&matrix) {
                    Some(needed)
                } else {
                    input_valid(input)
                }
            }
            FilterNode::ColorTable { input, alpha, .. } => {
                if alpha.is_some_and(|table| table[0] > 0) {
                    Some(needed)
                } else {
                    input_valid(input)
                }
            }
            FilterNode::LinearLight { input, .. } | FilterNode::ForceDark { input } => input_valid(input),
            FilterNode::Offset { input, dx, dy } => {
                input_valid(input).map(|rect| shift(rect, round_offset(dx), round_offset(dy)))
            }
            FilterNode::Crop { input, rect, edge } => match edge {
                CropEdge::Transparent => within(input_valid(input), round_out(rect)),
                CropEdge::Mirror => within(input_valid(input), round_out(rect)).map(|_| needed),
            },
            FilterNode::Flood { color } => (color.alpha > 0).then_some(needed),
            FilterNode::Merge { inputs } => inputs.iter().fold(None, |rect, input| union(rect, input_valid(*input))),
            FilterNode::Blend {
                background, foreground, ..
            } => union(input_valid(background), input_valid(foreground)),
            FilterNode::Arithmetic {
                background,
                foreground,
                k,
            } => {
                if k[3] > 0.0 {
                    Some(needed)
                } else {
                    union(input_valid(background), input_valid(foreground))
                }
            }
            FilterNode::Blur {
                input,
                sigma_x,
                sigma_y,
            } => {
                let (x, y) = (blur_reach(sigma_x, kernels)?, blur_reach(sigma_y, kernels)?);
                input_valid(input).map(|rect| outset(rect, x, y))
            }
            FilterNode::DropShadow {
                input,
                dx,
                dy,
                sigma_x,
                sigma_y,
                ..
            } => {
                let (x, y) = (blur_reach(sigma_x, kernels)?, blur_reach(sigma_y, kernels)?);
                let input = input_valid(input);
                let shadow = input.map(|rect| outset(shift(rect, round_offset(dx), round_offset(dy)), x, y));
                union(input, shadow)
            }
            FilterNode::DropShadowOnly {
                input,
                dx,
                dy,
                sigma_x,
                sigma_y,
                ..
            } => {
                let (x, y) = (blur_reach(sigma_x, kernels)?, blur_reach(sigma_y, kernels)?);
                input_valid(input).map(|rect| outset(shift(rect, round_offset(dx), round_offset(dy)), x, y))
            }
            FilterNode::Morphology {
                input,
                radius_x,
                radius_y,
                dilate,
            } => {
                let (x, y) = (morphology_radius(radius_x), morphology_radius(radius_y));
                input_valid(input).map(|rect| if dilate { outset(rect, x, y) } else { rect })
            }
            FilterNode::DisplacementMap { color, scale, .. } => {
                let reach = displacement_reach(scale);
                input_valid(color).map(|rect| outset(rect, reach, reach))
            }
            FilterNode::Turbulence { .. } => Some(needed),
            FilterNode::Image { destination, .. } => round_out(destination),
        };
        valid[index] = within(rect, Some(needed));
    }
    Some(Geometry {
        required,
        source_required,
        source_valid: source,
        valid,
    })
}

/// How far a displacement map can move a pixel, in whole pixels.
fn displacement_reach(scale: f32) -> i64 {
    let reach = f64::from(scale).abs() / 2.0;
    if reach.is_finite() {
        (reach.ceil() as i64).min(1 << 20) + 1
    } else {
        0
    }
}

/// The kinds of color operations in the data texture. filter.wgsl has the same values.
const COLOR_MATRIX: f32 = 0.0;
const COLOR_TABLE: f32 = 1.0;
const TO_LINEAR: f32 = 2.0;
const TO_SRGB: f32 = 3.0;
const FORCE_DARK: f32 = 4.0;

/// One color operation that waits to be applied, by the node that it comes from.
#[derive(Clone, Copy, Debug)]
struct ColorOperation(usize);

/// One rect for a pass of filter.wgsl. The shaders read it as a vertex buffer that steps once per instance.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub(crate) struct FilterInstance {
    /// The rect to draw, in clip space, as (left, top, right, bottom).
    clip_rect: [f32; 4],
    /// The target texel at the top-left corner of the rect.
    origin: [i32; 2],
    /// Added to the position of a target texel from the origin, gives the texel of the first input, and of the second.
    offset0: [i32; 2],
    offset1: [i32; 2],
    /// The texels of each input that hold its image, as (left, top, right, bottom).
    rect0: [i32; 4],
    rect1: [i32; 4],
    /// What the pass does, see filter.wgsl.
    params: [u32; 4],
    values: [f32; 4],
    extra: [f32; 4],
}

impl FilterInstance {
    /// The attributes in field order. Their shader locations must match `FilterInput` in filter.wgsl.
    const ATTRIBUTES: [wgpu::VertexAttribute; 9] = wgpu::vertex_attr_array![
        0 => Float32x4,
        1 => Sint32x2,
        2 => Sint32x2,
        3 => Sint32x2,
        4 => Sint32x4,
        5 => Sint32x4,
        6 => Uint32x4,
        7 => Float32x4,
        8 => Float32x4,
    ];

    pub(crate) const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &Self::ATTRIBUTES,
    };
}

// The attributes must cover the struct exactly, and the struct must fit the vertex limits of every device.
const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(FilterInstance::ATTRIBUTES[8].offset == std::mem::offset_of!(FilterInstance, extra) as u64);
    assert!(size_of::<FilterInstance>() == std::mem::offset_of!(FilterInstance, extra) + size_of::<[f32; 4]>());
    assert!(size_of::<FilterInstance>() as u32 <= limits.max_vertex_buffer_array_stride);
    assert!(FilterInstance::ATTRIBUTES.len() as u32 <= limits.max_vertex_attributes);
    // The shader passes 8 values on to the fragment stage.
    assert!(8 <= limits.max_inter_stage_shader_variables);
    // The passes read two inputs and the data texture, from three bind groups.
    assert!(3 <= limits.max_sampled_textures_per_shader_stage);
    assert!(3 <= limits.max_bind_groups);
};

/// The pipelines of the passes of filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FilterPipeline {
    Color,
    Copy,
    /// Copies with source-over blending.
    CopyOver,
    Blend,
    Arithmetic,
    Morphology,
    Displacement,
    Turbulence,
    Image,
}

impl FilterPipeline {
    fn entry(self) -> &'static str {
        match self {
            Self::Color => "color_fragment",
            Self::Copy | Self::CopyOver => "copy_fragment",
            Self::Blend => "blend_fragment",
            Self::Arithmetic => "arithmetic_fragment",
            Self::Morphology => "morphology_fragment",
            Self::Displacement => "displacement_fragment",
            Self::Turbulence => "turbulence_fragment",
            Self::Image => "image_fragment",
        }
    }
}

/// The pipelines of filters, made on first use, as filters are rare.
pub(crate) struct FilterPipelines {
    layout: wgpu::PipelineLayout,
    /// How the pipeline that draws one input over another blends its alpha, which the device tells.
    source_over_alpha: crate::blend::SourceOverAlpha,
    module: Option<wgpu::ShaderModule>,
    pipelines: HashMap<FilterPipeline, wgpu::RenderPipeline>,
}

impl FilterPipelines {
    /// The pipelines that `prepare()` made.
    pub(crate) fn count(&self) -> usize {
        self.pipelines.len()
    }

    /// `texture_layout` is the layout of `Texture::bind_group`, `data_layout` that of the gradient texture.
    pub(crate) fn new(
        device: &wgpu::Device,
        texture_layout: &wgpu::BindGroupLayout,
        data_layout: &wgpu::BindGroupLayout,
        source_over_alpha: crate::blend::SourceOverAlpha,
    ) -> Self {
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer filters"),
            bind_group_layouts: &[Some(texture_layout), Some(texture_layout), Some(data_layout)],
            immediate_size: 0,
        });
        Self {
            layout,
            source_over_alpha,
            module: None,
            pipelines: HashMap::new(),
        }
    }

    /// Makes the pipeline if it does not exist yet. Returns true if it made it.
    pub(crate) fn prepare(&mut self, device: &wgpu::Device, pipeline: FilterPipeline) -> bool {
        if self.pipelines.contains_key(&pipeline) {
            return false;
        }
        let module = self
            .module
            .get_or_insert_with(|| {
                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("compositor_renderer filters"),
                    source: wgpu::ShaderSource::Wgsl(
                        concat!(
                            include_str!("blend.wgsl"),
                            include_str!("source_color.wgsl"),
                            include_str!("nearest.wgsl"),
                            include_str!("filter.wgsl")
                        )
                        .into(),
                    ),
                })
            })
            .clone();
        let blend = (pipeline == FilterPipeline::CopyOver).then(|| crate::blend::source_over(self.source_over_alpha));
        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(pipeline.entry()),
            layout: Some(&self.layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vertex_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(FilterInstance::LAYOUT)],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some(pipeline.entry()),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: TEXTURE_FORMAT,
                    blend,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        self.pipelines.insert(pipeline, render_pipeline);
        true
    }

    pub(crate) fn get(&self, pipeline: FilterPipeline) -> Option<&wgpu::RenderPipeline> {
        self.pipelines.get(&pipeline)
    }
}

/// A texture that a pass of a filter reads.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Input<'a> {
    /// Nothing: the pass binds an empty texture.
    None,
    /// The target of the list, which the backdrop of a backdrop filter comes from.
    Target,
    Texture(&'a Texture),
    /// A texture of the filters of the list, by its index in `FilterTextures`.
    Pooled(usize),
    /// A bind group of `FilterTextures::bind_groups`, by its index.
    Bound(usize),
}

/// One draw of a pass of a filter.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FilterDraw<'a> {
    /// An instance of a filter pipeline, with its two inputs.
    Filter {
        pipeline: FilterPipeline,
        inputs: [Input<'a>; 2],
        instance: u32,
    },
    /// An instance of the prepare pass of blurs, which reads its input with an edge mode.
    BlurPrepare {
        format: BlurFormat,
        input: Input<'a>,
        instance: u32,
    },
    /// An instance of the pass of a blur along one axis.
    Blur {
        format: BlurFormat,
        input: Input<'a>,
        instance: u32,
    },
    /// An instance of the output pass of blurs.
    BlurOutput { input: Input<'a>, instance: u32 },
}

/// One render pass of a filter: into a texture of the filters of the list, cleared to the color first.
#[derive(Debug)]
pub(crate) struct FilterPass<'a> {
    pub(crate) target: usize,
    pub(crate) clear: [f32; 4],
    pub(crate) draws: Vec<FilterDraw<'a>>,
}

/// The textures of the passes of filters of one list. Each holds a count of the images that use it; a texture that no
/// image uses is free for the passes after it. All go back to the pool after the list.
#[derive(Default)]
pub(crate) struct FilterTextures {
    pub(crate) textures: Vec<PooledTexture>,
    uses: Vec<usize>,
    /// Bind groups in the layout of `Texture::bind_group` that passes read, such as the mip levels of the texture of an
    /// image node.
    pub(crate) bind_groups: Vec<wgpu::BindGroup>,
}

impl FilterTextures {
    /// A texture that no image uses, of the format and at least the size, which an image now uses.
    fn take_free(&mut self, format: BlurFormat, width: u32, height: u32) -> Option<usize> {
        let index = (0..self.textures.len()).find(|index| {
            let texture = &self.textures[*index];
            let (free_width, free_height) = texture.size();
            self.uses[*index] == 0 && texture.format() == format && free_width >= width && free_height >= height
        })?;
        self.uses[index] = 1;
        Some(index)
    }

    /// Adds a texture of the pool, which an image now uses.
    fn add(&mut self, texture: PooledTexture) -> usize {
        self.textures.push(texture);
        self.uses.push(1);
        self.textures.len() - 1
    }

    fn retain(&mut self, index: usize) {
        self.uses[index] += 1;
    }

    fn release(&mut self, index: usize) {
        self.uses[index] = self.uses[index].saturating_sub(1);
    }

    /// The bytes of the textures, for the stats.
    pub(crate) fn bytes(&self) -> u64 {
        self.textures.iter().map(PooledTexture::bytes).sum()
    }
}

/// An image of a graph during its run: the texels of a texture that hold it, where they are in filter space, and the
/// color operations that wait on it. Each image holds one use of its texture.
#[derive(Clone, Debug)]
pub(crate) struct Image<'a> {
    pub(crate) input: Input<'a>,
    /// The rect of filter space that the texels hold. Outside it, the image is transparent.
    pub(crate) rect: Edges,
    /// Where texel (0, 0) of the texture is in filter space.
    pub(crate) origin: (i64, i64),
    /// With a mirror crop: the rect of filter space that repeats mirrored, which is `rect`.
    mirror: Option<Edges>,
    /// The color operations that wait, and the rect where the image can be visible once they apply.
    colors: Vec<ColorOperation>,
    bounds: Edges,
    /// For the result of a blur at a level that no pass has drawn at full resolution yet: the level, which a pass
    /// reads with filtering, as the output pass of blurs does. `rect` is then where the image is not transparent, and
    /// `origin` has no use.
    pub(crate) level: Option<Level>,
    /// For the backdrop of a backdrop filter that no pass has read yet: the texels of `rect` repeat their edges past
    /// this rect of filter space, and the image is read over the color, premultiplied. A blur reads it so in the pass
    /// that it reads its input with, also through a mirror inside the rect.
    clamp: Option<(Edges, [f32; 4])>,
}

/// The texels of a blur at a level, see `Image::level`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Level {
    /// The texels of the texture that hold the level, from (0, 0).
    pub(crate) place: IntRect,
    /// The pixels of filter space for each texel of the level, along x and y.
    pub(crate) scale: (u32, u32),
    /// The point of filter space at the top-left corner of texel (0, 0).
    pub(crate) corner: (i64, i64),
}

impl Level {
    /// The rect of filter space that the texels of the level cover.
    pub(crate) fn covered(&self) -> Edges {
        let (x, y) = self.corner;
        [
            x,
            y,
            x + i64::from(self.place.width) * i64::from(self.scale.0),
            y + i64::from(self.place.height) * i64::from(self.scale.1),
        ]
    }
}

impl Image<'_> {
    /// The texels of `rect` in the texture.
    pub(crate) fn texel_rect(&self) -> [i32; 4] {
        [
            (self.rect[0] - self.origin.0) as i32,
            (self.rect[1] - self.origin.1) as i32,
            (self.rect[2] - self.origin.0) as i32,
            (self.rect[3] - self.origin.1) as i32,
        ]
    }

    fn is_plain(&self) -> bool {
        self.colors.is_empty() && self.mirror.is_none() && self.level.is_none() && self.clamp.is_none()
    }
}

/// An image that a texture holds from texel (0, 0) on, over `rect` of filter space.
pub(crate) fn plain(input: Input<'_>, rect: Edges) -> Image<'_> {
    placed(input, rect, (rect[0], rect[1]))
}

/// An image that a texture holds over `rect` of filter space, whose texel (0, 0) is at `origin`.
pub(crate) fn placed(input: Input<'_>, rect: Edges, origin: (i64, i64)) -> Image<'_> {
    Image {
        input,
        rect,
        origin,
        mirror: None,
        colors: Vec::new(),
        bounds: rect,
        level: None,
        clamp: None,
    }
}

/// The backdrop of a backdrop filter: the texels of `image` over `color`, which repeat their edges past `edges`. The
/// graph reads it over `read`, see `Image::clamp`.
pub(crate) fn backdrop(image: Image<'_>, edges: Edges, color: [f32; 4], read: Edges) -> Image<'_> {
    Image {
        clamp: Some((edges, color)),
        bounds: read,
        ..image
    }
}

/// What a run of a graph needs of the renderer.
pub(crate) struct Runner<'r, 'a> {
    pub(crate) device: &'r wgpu::Device,
    pub(crate) pool: &'r mut TexturePool,
    pub(crate) texture_layout: &'r wgpu::BindGroupLayout,
    pub(crate) sampler: &'r wgpu::Sampler,
    pub(crate) textures: &'r mut FilterTextures,
    pub(crate) passes: &'r mut Vec<FilterPass<'a>>,
    pub(crate) instances: &'r mut Vec<FilterInstance>,
    pub(crate) blur_instances: &'r mut Vec<BlurInstance>,
    pub(crate) kernels: &'r mut KernelTable,
    /// The data texture of the list, and how many texels it can hold.
    pub(crate) data: &'r mut Vec<[f32; 4]>,
    pub(crate) data_capacity: usize,
    /// The largest side of a texture of the pool.
    pub(crate) max_side: u32,
    /// The layout of the bind groups of image draws, and the mip levels that the list makes before its passes, for
    /// image nodes that read mip levels.
    pub(crate) image_layout: &'r wgpu::BindGroupLayout,
    pub(crate) mip_jobs: &'r mut Vec<MipJob>,
}

/// The run of a graph did not fit the data texture, a kernel table or the largest texture.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DoesNotFit;

/// The size of a rect, or DoesNotFit if a side is larger than the largest texture.
fn size_of_edges(rect: Edges, max_side: u32) -> Result<(u32, u32), DoesNotFit> {
    let (width, height) = (rect[2] - rect[0], rect[3] - rect[1]);
    if width <= 0 || height <= 0 || width > i64::from(max_side) || height > i64::from(max_side) {
        return Err(DoesNotFit);
    }
    Ok((width as u32, height as u32))
}

fn to_int_rect(edges: Edges) -> IntRect {
    IntRect::new(
        edges[0] as i32,
        edges[1] as i32,
        (edges[2] - edges[0]) as i32,
        (edges[3] - edges[1]) as i32,
    )
}

impl<'a> Runner<'_, 'a> {
    /// Takes a texture for the rect of filter space, and starts a pass into it, cleared to the color. Returns the image
    /// that the pass makes, which holds the use of the texture.
    pub(crate) fn begin(&mut self, rect: Edges, format: BlurFormat, clear: [f32; 4]) -> Result<Image<'a>, DoesNotFit> {
        let (width, height) = size_of_edges(rect, self.max_side)?;
        let target = match self.textures.take_free(format, width, height) {
            Some(index) => index,
            None => {
                let texture = self
                    .pool
                    .acquire(self.device, self.texture_layout, self.sampler, format, width, height);
                self.textures.add(texture)
            }
        };
        self.passes.push(FilterPass {
            target,
            clear,
            draws: Vec::new(),
        });
        Ok(plain(Input::Pooled(target), rect))
    }

    /// The size of the texture of the last pass.
    fn pass_size(&self) -> (u32, u32) {
        self.passes
            .last()
            .map_or((1, 1), |pass| self.textures.textures[pass.target].size())
    }

    /// The instance of a pass of filter.wgsl over `rect` of filter space, whose texel (0, 0) is at the top-left of the
    /// texture of the last pass.
    fn instance(
        &self,
        rect: Edges,
        inputs: [Option<&Image<'_>>; 2],
        params: [u32; 4],
        values: [f32; 4],
        extra: [f32; 4],
    ) -> FilterInstance {
        let (width, height) = self.pass_size();
        let (width, height) = (f64::from(width), f64::from(height));
        let clip_x = |x: i64| (2.0 * x as f64 / width - 1.0) as f32;
        let clip_y = |y: i64| (1.0 - 2.0 * y as f64 / height) as f32;
        let offset = |image: Option<&Image<'_>>| {
            image.map_or([0, 0], |image| {
                [(rect[0] - image.origin.0) as i32, (rect[1] - image.origin.1) as i32]
            })
        };
        FilterInstance {
            clip_rect: [
                clip_x(0),
                clip_y(0),
                clip_x(rect[2] - rect[0]),
                clip_y(rect[3] - rect[1]),
            ],
            origin: [0, 0],
            offset0: offset(inputs[0]),
            offset1: offset(inputs[1]),
            rect0: inputs[0].map_or([0; 4], Image::texel_rect),
            rect1: inputs[1].map_or([0; 4], Image::texel_rect),
            params,
            values,
            extra,
        }
    }

    /// Adds a draw of a filter pipeline to the last pass.
    fn push(&mut self, pipeline: FilterPipeline, inputs: [Input<'a>; 2], instance: FilterInstance) {
        let index = self.instances.len() as u32;
        self.instances.push(instance);
        self.push_draw(FilterDraw::Filter {
            pipeline,
            inputs,
            instance: index,
        });
    }

    /// Adds a draw that reads the images over `rect` to the last pass.
    fn draw(
        &mut self,
        pipeline: FilterPipeline,
        rect: Edges,
        inputs: [Option<&Image<'a>>; 2],
        params: [u32; 4],
        values: [f32; 4],
        extra: [f32; 4],
    ) {
        let instance = self.instance(rect, inputs, params, values, extra);
        let input = |image: Option<&Image<'a>>| image.map_or(Input::None, |image| image.input);
        self.push(pipeline, [input(inputs[0]), input(inputs[1])], instance);
    }

    fn push_draw(&mut self, draw: FilterDraw<'a>) {
        if let Some(pass) = self.passes.last_mut() {
            pass.draws.push(draw);
        }
    }

    fn push_blur_instance(&mut self, instance: BlurInstance) -> u32 {
        self.blur_instances.push(instance);
        self.blur_instances.len() as u32 - 1
    }

    /// Gives up the use of the texture of an image.
    pub(crate) fn done_with(&mut self, image: &Image<'_>) {
        if let Input::Pooled(index) = image.input {
            self.textures.release(index);
        }
    }

    /// Another image of the same texture, which holds a use of its own.
    fn share(&mut self, image: &Image<'a>) -> Image<'a> {
        if let Input::Pooled(index) = image.input {
            self.textures.retain(index);
        }
        image.clone()
    }

    /// Applies the color operations and the mirror that wait on an image, over `needed`, in passes. An image without
    /// them stays as it is. Takes the image.
    fn resolve(
        &mut self,
        graph: &FilterGraph<'a>,
        image: Image<'a>,
        needed: Edges,
    ) -> Result<Option<Image<'a>>, DoesNotFit> {
        if image.is_plain() {
            return Ok(Some(image));
        }
        let Some(rect) = intersect(needed, image.bounds) else {
            self.done_with(&image);
            return Ok(None);
        };
        let mut image = image;
        // A backdrop is read in one pass, through the mirror inside its clamp rect if it has one.
        if let Some((edges, color)) = image.clamp.take() {
            let target = self.begin(rect, BlurFormat::Color, [0.0; 4])?;
            let edge = match image.mirror.take() {
                Some(mirror) => (mirror, BlurEdge::Mirror),
                None => (edges, BlurEdge::Clamp),
            };
            self.prepare(&image, edge, rect, BlurFormat::Color, (1, 1), color);
            self.done_with(&image);
            image = Image {
                colors: image.colors,
                bounds: image.bounds,
                ..target
            };
        }
        if image.level.is_some() {
            let colors = std::mem::take(&mut image.colors);
            let Some(drawn) = self.full_resolution(image, rect)? else {
                return Ok(None);
            };
            image = Image { colors, ..drawn };
        }
        if let Some(mirror) = image.mirror {
            let target = self.begin(rect, BlurFormat::Color, [0.0; 4])?;
            self.prepare(
                &image,
                (mirror, BlurEdge::Mirror),
                rect,
                BlurFormat::Color,
                (1, 1),
                [0.0; 4],
            );
            self.done_with(&image);
            image = Image {
                colors: image.colors,
                ..target
            };
        }
        if image.colors.is_empty() {
            return Ok(Some(image));
        }
        let first = self.data.len() as u32;
        for operation in &image.colors {
            write_color_operation(self.data, &graph.nodes[operation.0]);
        }
        if self.data.len() > self.data_capacity {
            return Err(DoesNotFit);
        }
        let target = self.begin(rect, BlurFormat::Color, [0.0; 4])?;
        let params = [first, image.colors.len() as u32, 0, 0];
        let input = (!matches!(image.input, Input::None)).then_some(&image);
        self.draw(FilterPipeline::Color, rect, [input, None], params, [0.0; 4], [0.0; 4]);
        self.done_with(&image);
        Ok(Some(target))
    }

    /// Adds the prepare pass of blurs to the last pass: it copies `source` of filter space from the image, with what the
    /// edge mode gives past it, into `rect`, as the averages of rects of `scale` texels, or their alpha alone.
    pub(crate) fn prepare(
        &mut self,
        image: &Image<'a>,
        (source, edge): (Edges, BlurEdge),
        rect: Edges,
        format: BlurFormat,
        scale: (u32, u32),
        base: [f32; 4],
    ) {
        // A pass into a texture of one byte per texel keeps the alpha alone.
        let alpha_only = format == BlurFormat::Mask;
        let level = [
            0,
            0,
            (rect[2] - rect[0] + i64::from(scale.0) - 1) / i64::from(scale.0),
            (rect[3] - rect[1] + i64::from(scale.1) - 1) / i64::from(scale.1),
        ];
        let mut instance = BlurInstance::new(
            to_int_rect(level),
            self.pass_size(),
            [(rect[0] - image.origin.0) as i32, (rect[1] - image.origin.1) as i32],
            to_int_rect(shift(source, -image.origin.0, -image.origin.1)),
            blur::prepare_params(edge, alpha_only, scale),
            base,
        );
        // The target of a list can hold only a part of the larger target, whose other pixels are transparent, as are
        // those around a texture.
        if matches!(image.input, Input::Target | Input::Texture(_)) {
            instance = instance.with_texels(image.texel_rect());
        }
        let draw = FilterDraw::BlurPrepare {
            format,
            input: image.input,
            instance: self.push_blur_instance(instance),
        };
        self.push_draw(draw);
    }

    /// An image that holds all texels of `rect`, transparent where the image is: the image itself if it does, else a
    /// copy. Takes the image.
    pub(crate) fn filled(&mut self, image: Image<'a>, rect: Edges) -> Result<Image<'a>, DoesNotFit> {
        if image.rect == rect {
            return Ok(image);
        }
        if image.level.is_some() {
            let drawn = self.full_resolution(image, rect)?;
            return drawn.map_or_else(|| self.begin(rect, BlurFormat::Color, [0.0; 4]), Ok);
        }
        let target = self.begin(rect, BlurFormat::Color, [0.0; 4])?;
        self.draw(
            FilterPipeline::Copy,
            rect,
            [Some(&image), None],
            [0; 4],
            [0.0; 4],
            [0.0; 4],
        );
        self.done_with(&image);
        Ok(target)
    }

    /// Draws a blur at a level into a texture at full resolution over `rect`, as the output pass of blurs, transparent
    /// outside the rect of the image. Takes the image. None if the image is transparent there.
    fn full_resolution(&mut self, image: Image<'a>, rect: Edges) -> Result<Option<Image<'a>>, DoesNotFit> {
        let Some(level) = image.level else {
            return Ok(Some(image));
        };
        let target = self.begin(rect, BlurFormat::Color, [0.0; 4])?;
        if let Some(output) = intersect(image.rect, rect) {
            let instance = BlurInstance::new(
                to_int_rect(shift(output, -rect[0], -rect[1])),
                self.pass_size(),
                [(output[0] - level.corner.0) as i32, (output[1] - level.corner.1) as i32],
                level.place,
                blur::output_params(level.scale, false),
                [0.0; 4],
            );
            let draw = FilterDraw::BlurOutput {
                input: image.input,
                instance: self.push_blur_instance(instance),
            };
            self.push_draw(draw);
        }
        self.done_with(&image);
        Ok(Some(Image {
            bounds: image.bounds,
            ..target
        }))
    }

    /// Runs a graph whose source is `source`, with the rects of `geometry`. Returns the image of the result, or None if
    /// it is transparent. The run takes a use of the texture of the source for each node that reads it, and leaves the
    /// use of the caller as it is.
    pub(crate) fn run(
        &mut self,
        graph: &FilterGraph<'a>,
        geometry: &Geometry,
        source: Option<&Image<'a>>,
    ) -> Result<Option<Image<'a>>, DoesNotFit> {
        let count = graph.nodes.len();
        if count == 0 {
            let Some(source) = source.map(|source| self.share(source)) else {
                return Ok(None);
            };
            let needed = geometry.output().unwrap_or(source.bounds);
            return self.resolve(graph, source, needed);
        }
        // How many nodes read each node, so that the last read takes its image.
        let mut reads = vec![0usize; count];
        for (index, node) in graph.nodes.iter().enumerate() {
            if geometry.required[index].is_some() {
                node.for_each_input(|_, input| {
                    if let FilterInput::Node(other) = input
                        && other < index
                    {
                        reads[other] += 1;
                    }
                });
            }
        }
        let mut images: Vec<Option<Image<'a>>> = vec![None; count];
        for index in 0..count {
            let (Some(needed), valid) = (geometry.required[index], geometry.valid[index]) else {
                continue;
            };
            let node = graph.nodes[index];
            // A read that is not the last of a node, and a read of the source, share the image, which takes a use of its
            // texture; the last read of a node takes its image.
            let mut inputs: Vec<Option<Image<'a>>> = Vec::new();
            let textures = &mut *self.textures;
            node.for_each_input(|_, input| {
                let image = match input {
                    FilterInput::Source => source.cloned(),
                    FilterInput::Node(other) if other < index => {
                        reads[other] -= 1;
                        if reads[other] == 0 {
                            inputs.push(images[other].take());
                            return;
                        }
                        images[other].clone()
                    }
                    FilterInput::Node(_) => None,
                };
                if let Some(Input::Pooled(texture)) = image.as_ref().map(|image| image.input) {
                    textures.retain(texture);
                }
                inputs.push(image);
            });
            let result = self.node(graph, index, inputs, needed, valid)?;
            images[index] = result;
        }
        let result = images[count - 1].take();
        // The images that no node read give up their textures.
        for image in images.iter().flatten() {
            self.done_with(image);
        }
        match result {
            // The draw of the list reads a blur at a level itself, see `Image::level`.
            Some(image) if image.level.is_some() && image.colors.is_empty() && image.mirror.is_none() => {
                Ok(Some(image))
            }
            Some(image) => {
                let needed = geometry.output().unwrap_or(image.bounds);
                self.resolve(graph, image, needed)
            }
            None => Ok(None),
        }
    }

    /// Runs one node on the images of its inputs, which it takes.
    fn node(
        &mut self,
        graph: &FilterGraph<'a>,
        index: usize,
        mut inputs: Vec<Option<Image<'a>>>,
        needed: Edges,
        valid: Option<Edges>,
    ) -> Result<Option<Image<'a>>, DoesNotFit> {
        let Some(bounds) = valid else {
            for image in inputs.iter().flatten() {
                self.done_with(image);
            }
            return Ok(None);
        };
        let first = inputs.first_mut().and_then(Option::take);
        let second = inputs.get_mut(1).and_then(Option::take);
        match graph.nodes[index] {
            FilterNode::ColorMatrix { .. }
            | FilterNode::ColorTable { .. }
            | FilterNode::LinearLight { .. }
            | FilterNode::ForceDark { .. } => {
                // A transparent input that the operation makes visible has no texture.
                let mut image = first.unwrap_or_else(|| plain(Input::None, bounds));
                image.colors.push(ColorOperation(index));
                image.bounds = bounds;
                Ok(Some(image))
            }
            FilterNode::Offset { dx, dy, .. } => Ok(first.map(|mut image| {
                let (dx, dy) = (round_offset(dx), round_offset(dy));
                image.rect = shift(image.rect, dx, dy);
                image.bounds = shift(image.bounds, dx, dy);
                image.origin = (image.origin.0 + dx, image.origin.1 + dy);
                image.mirror = image.mirror.map(|mirror| shift(mirror, dx, dy));
                if let Some(level) = &mut image.level {
                    level.corner = (level.corner.0 + dx, level.corner.1 + dy);
                }
                image.clamp = image.clamp.map(|(edges, color)| (shift(edges, dx, dy), color));
                image
            })),
            FilterNode::Crop { rect, edge, .. } => {
                let (Some(image), Some(crop)) = (first, round_out(rect)) else {
                    return Ok(None);
                };
                let wanted = match edge {
                    CropEdge::Transparent => intersect(needed, crop),
                    CropEdge::Mirror => Some(crop),
                };
                let Some(wanted) = wanted else {
                    self.done_with(&image);
                    return Ok(None);
                };
                // Color operations that keep transparent pixels transparent give the same pixels after the crop, so they
                // wait, and apply in one pass with those after it.
                if edge == CropEdge::Transparent
                    && image.mirror.is_none()
                    && image.clamp.is_none()
                    && !matches!(image.input, Input::None)
                    && !image
                        .colors
                        .iter()
                        .any(|operation| shows_transparent(&graph.nodes[operation.0]))
                {
                    let Some(inside) = intersect(image.rect, crop) else {
                        self.done_with(&image);
                        return Ok(None);
                    };
                    let mut image = image;
                    image.rect = inside;
                    image.bounds = inside;
                    return Ok(Some(image));
                }
                // A mirror inside the clamp rect of a backdrop waits for the pass that reads the backdrop.
                if let (CropEdge::Mirror, Some((edges, _)), None, true) =
                    (edge, image.clamp, image.mirror, image.colors.is_empty())
                    && intersect(crop, edges) == Some(crop)
                {
                    let mut image = image;
                    image.mirror = Some(crop);
                    image.bounds = bounds;
                    return Ok(Some(image));
                }
                // Color operations and a mirror before the crop apply first.
                let Some(mut image) = self.resolve(graph, image, wanted)? else {
                    return Ok(None);
                };
                let Some(inside) = intersect(image.rect, crop) else {
                    self.done_with(&image);
                    return Ok(None);
                };
                image.rect = inside;
                image.bounds = inside;
                if edge == CropEdge::Mirror {
                    let mut filled = self.filled(image, crop)?;
                    filled.mirror = Some(crop);
                    filled.bounds = bounds;
                    return Ok(Some(filled));
                }
                Ok(Some(image))
            }
            FilterNode::Flood { color } => self.begin(bounds, BlurFormat::Color, color.premultiplied()).map(Some),
            FilterNode::Merge { .. } => {
                let mut resolved = Vec::new();
                for image in [first, second].into_iter().chain(inputs.into_iter().skip(2)).flatten() {
                    resolved.push(self.resolve(graph, image, needed)?);
                }
                let target = self.begin(bounds, BlurFormat::Color, [0.0; 4])?;
                for image in resolved.iter().flatten() {
                    self.draw(
                        FilterPipeline::CopyOver,
                        bounds,
                        [Some(image), None],
                        [0; 4],
                        [0.0; 4],
                        [0.0; 4],
                    );
                    self.done_with(image);
                }
                Ok(Some(target))
            }
            FilterNode::Blend { mode, .. } => self.two_inputs(
                graph,
                FilterPipeline::Blend,
                (first, second),
                bounds,
                (needed, needed),
                ([mode as u32, 0, 0, 0], [0.0; 4]),
            ),
            FilterNode::Arithmetic { k, .. } => self.two_inputs(
                graph,
                FilterPipeline::Arithmetic,
                (first, second),
                bounds,
                (needed, needed),
                ([0; 4], k),
            ),
            FilterNode::DisplacementMap {
                scale,
                x_channel,
                y_channel,
                ..
            } => {
                let reach = displacement_reach(scale);
                let params = [x_channel as u32, y_channel as u32, 0, 0];
                let needs = (outset(needed, reach, reach), needed);
                self.two_inputs(
                    graph,
                    FilterPipeline::Displacement,
                    (first, second),
                    bounds,
                    needs,
                    (params, [scale, 0.0, 0.0, 0.0]),
                )
            }
            FilterNode::Blur { sigma_x, sigma_y, .. } => match first {
                Some(image) => self.blur(graph, image, bounds, (sigma_x, sigma_y), None),
                None => Ok(None),
            },
            FilterNode::DropShadow {
                dx,
                dy,
                sigma_x,
                sigma_y,
                color,
                ..
            } => {
                let Some(image) = first else {
                    return Ok(None);
                };
                let Some(image) = self.resolve(graph, image, needed)? else {
                    return Ok(None);
                };
                let shadow = ((round_offset(dx), round_offset(dy)), color);
                let input = self.share(&image);
                let result = self.blur(graph, input, bounds, (sigma_x, sigma_y), Some(shadow))?;
                // The input over its shadow, in the last pass, which made the shadow.
                if result.is_some() {
                    self.draw(
                        FilterPipeline::CopyOver,
                        bounds,
                        [Some(&image), None],
                        [0; 4],
                        [0.0; 4],
                        [0.0; 4],
                    );
                }
                self.done_with(&image);
                Ok(result)
            }
            FilterNode::DropShadowOnly {
                dx,
                dy,
                sigma_x,
                sigma_y,
                color,
                ..
            } => match first {
                Some(image) => {
                    let shadow = ((round_offset(dx), round_offset(dy)), color);
                    self.blur(graph, image, bounds, (sigma_x, sigma_y), Some(shadow))
                }
                None => Ok(None),
            },
            FilterNode::Morphology {
                radius_x,
                radius_y,
                dilate,
                ..
            } => match first {
                Some(image) => {
                    let radii = (morphology_radius(radius_x), morphology_radius(radius_y));
                    self.morphology(graph, image, bounds, needed, radii, dilate)
                }
                None => Ok(None),
            },
            FilterNode::Turbulence {
                fractal_noise,
                base_frequency_x,
                base_frequency_y,
                octaves,
                seed,
                stitch_tile,
                to_noise_space: map,
            } => {
                let AffineTransform { a, b, c, d, e, f } = map;
                if ![a, b, c, d, e, f].iter().all(|value| value.is_finite()) {
                    return self.begin(bounds, BlurFormat::Color, [0.0; 4]).map(Some);
                }
                let first_texel = self.data.len() as u32;
                let noise = Noise::new(base_frequency_x, base_frequency_y, seed, stitch_tile);
                noise.write_lattice(self.data);
                if self.data.len() > self.data_capacity {
                    return Err(DoesNotFit);
                }
                let target = self.begin(bounds, BlurFormat::Color, [0.0; 4])?;
                let octaves = octaves.clamp(0, MAX_OCTAVES) as u32;
                let params = [
                    first_texel,
                    octaves,
                    u32::from(fractal_noise),
                    u32::from(noise.stitch.is_some()),
                ];
                // The point of the noise of the texel t of the result is M t + o: the map, applied to the center of
                // the pixel of filter space, plus half a unit.
                let [a, b, c, d, e, f] = [a, b, c, d, e, f].map(f64::from);
                let (x, y) = (bounds[0] as f64 + 0.5, bounds[1] as f64 + 0.5);
                let offset = [a * x + c * y + e + 0.5, b * x + d * y + f + 0.5].map(|value| value as f32);
                let values = [noise.frequency.0, noise.frequency.1, offset[0], offset[1]];
                let matrix = [a, b, c, d].map(|value| value as f32);
                let mut instance = self.instance(bounds, [None, None], params, values, matrix);
                // The stitch values go in place of the rect of the first input.
                instance.rect0 = noise.stitch.unwrap_or_default();
                self.push(FilterPipeline::Turbulence, [Input::None, Input::None], instance);
                Ok(Some(target))
            }
            FilterNode::Image {
                texture,
                source,
                destination,
                filter,
            } => self.image(texture, source, destination, filter, bounds),
        }
    }

    /// A node of two inputs that draws one pass over its bounds. `needs` are the rects of each input that it reads, and
    /// `uniforms` the params and the values of its instance.
    fn two_inputs(
        &mut self,
        graph: &FilterGraph<'a>,
        pipeline: FilterPipeline,
        inputs: (Option<Image<'a>>, Option<Image<'a>>),
        bounds: Edges,
        needs: (Edges, Edges),
        (params, values): ([u32; 4], [f32; 4]),
    ) -> Result<Option<Image<'a>>, DoesNotFit> {
        let first = match inputs.0 {
            Some(image) => self.resolve(graph, image, needs.0)?,
            None => None,
        };
        let second = match inputs.1 {
            Some(image) => self.resolve(graph, image, needs.1)?,
            None => None,
        };
        let target = self.begin(bounds, BlurFormat::Color, [0.0; 4])?;
        self.draw(
            pipeline,
            bounds,
            [first.as_ref(), second.as_ref()],
            params,
            values,
            [0.0; 4],
        );
        for image in [&first, &second].into_iter().flatten() {
            self.done_with(image);
        }
        Ok(Some(target))
    }

    /// Blurs an image over `bounds`, with the passes of `Renderer::blur()`. Takes the image. With a shadow, blurs its
    /// alpha, draws it in the color and moves it by the offset; the last pass is then the one that made the result.
    fn blur(
        &mut self,
        graph: &FilterGraph<'a>,
        image: Image<'a>,
        bounds: Edges,
        sigma: (f32, f32),
        shadow: Option<((i64, i64), Color)>,
    ) -> Result<Option<Image<'a>>, DoesNotFit> {
        let (offset, tint) = shadow.map_or(((0, 0), None), |(offset, color)| (offset, Some(color)));
        let sigma_x = blur::applied_sigma(f64::from(sigma.0), KernelStyle::Image);
        let sigma_y = blur::applied_sigma(f64::from(sigma.1), KernelStyle::Image);
        let scale = (blur::filter_level_scale(sigma_x), blur::filter_level_scale(sigma_y));
        let mut kernel_for = |sigma: f64, scale: u32| {
            if sigma > 0.0 {
                self.kernels.kernel(sigma, scale).map(Some).ok_or(DoesNotFit)
            } else {
                Ok(None)
            }
        };
        let kernel_x = kernel_for(sigma_x, scale.0)?;
        let kernel_y = kernel_for(sigma_y, scale.1)?;
        let reach = |kernel: Option<blur::KernelRef>, scale: u32| {
            kernel.map_or(0, |kernel| i64::from(blur::reach(kernel, scale)))
        };
        let (reach_x, reach_y) = (reach(kernel_x, scale.0), reach(kernel_y, scale.1));
        // The rect of filter space that the result shows, before the shadow moves it.
        let written = intersect(
            shift(bounds, -offset.0, -offset.1),
            outset(image.bounds, reach_x, reach_y),
        );
        // A mirror waits for the prepare pass, which applies it; color operations apply first.
        let image = match written {
            Some(written) if !image.colors.is_empty() || image.level.is_some() => {
                self.resolve(graph, image, outset(written, reach_x, reach_y))?
            }
            Some(_) => Some(image),
            None => {
                self.done_with(&image);
                None
            }
        };
        let (Some(image), Some(written)) = (image, written) else {
            // Nothing of the blur lands inside the bounds.
            return self.begin(bounds, BlurFormat::Color, [0.0; 4]).map(Some);
        };
        // The texels of a coarser level start at multiples of its scale in filter space, so that the blur gives the same
        // values wherever the bounds begin: in a part of a target, they begin at another place than in the target.
        let read = outset(written, reach_x, reach_y);
        let read = [
            read[0] - read[0].rem_euclid(i64::from(scale.0)),
            read[1] - read[1].rem_euclid(i64::from(scale.1)),
            read[2],
            read[3],
        ];
        let level_side = |length: i64, scale: u32| (length + i64::from(scale) - 1) / i64::from(scale);
        let level = [
            read[0],
            read[1],
            read[0] + level_side(read[2] - read[0], scale.0),
            read[1] + level_side(read[3] - read[1], scale.1),
        ];
        let format = if tint.is_some() {
            BlurFormat::Mask
        } else {
            BlurFormat::Color
        };
        // A backdrop is read over its color, past its clamp rect, or through the mirror inside it.
        let (source, edge) = match (image.mirror, image.clamp) {
            (Some(mirror), _) => (mirror, BlurEdge::Mirror),
            (None, Some((edges, _))) => (edges, BlurEdge::Clamp),
            (None, None) => (image.rect, BlurEdge::Transparent),
        };
        let base = image.clamp.map_or([0.0; 4], |(_, color)| color);
        let mut current = self.begin(level, format, [0.0; 4])?;
        self.prepare(&image, (source, edge), read, format, scale, base);
        self.done_with(&image);
        let place = to_int_rect(shift(level, -level[0], -level[1]));
        for (kernel, vertical) in [(kernel_x, false), (kernel_y, true)] {
            let Some(kernel) = kernel else {
                continue;
            };
            let next = self.begin(level, format, [0.0; 4])?;
            let instance = BlurInstance::new(
                place,
                self.pass_size(),
                [0, 0],
                place,
                blur::blur_params(kernel, vertical),
                [0.0; 4],
            );
            let draw = FilterDraw::Blur {
                format,
                input: current.input,
                instance: self.push_blur_instance(instance),
            };
            self.push_draw(draw);
            self.done_with(&current);
            current = next;
        }
        // A blur that is not a shadow leaves its level for the pass or the draw that reads it, see `Image::level`.
        if tint.is_none() && offset == (0, 0) {
            let Some(output) = intersect(written, bounds) else {
                self.done_with(&current);
                return Ok(None);
            };
            return Ok(Some(Image {
                rect: output,
                origin: (read[0], read[1]),
                bounds,
                level: Some(Level {
                    place,
                    scale,
                    corner: (read[0], read[1]),
                }),
                ..current
            }));
        }
        let result = self.begin(bounds, BlurFormat::Color, [0.0; 4])?;
        // The written texels, moved by the shadow, in texels of the result.
        if let Some(output) = intersect(shift(written, offset.0, offset.1), bounds) {
            let instance = BlurInstance::new(
                to_int_rect(shift(output, -bounds[0], -bounds[1])),
                self.pass_size(),
                [
                    (output[0] - offset.0 - read[0]) as i32,
                    (output[1] - offset.1 - read[1]) as i32,
                ],
                place,
                blur::output_params(scale, tint.is_some()),
                tint.map_or([0.0; 4], Color::premultiplied),
            );
            let draw = FilterDraw::BlurOutput {
                input: current.input,
                instance: self.push_blur_instance(instance),
            };
            self.push_draw(draw);
        }
        self.done_with(&current);
        Ok(Some(result))
    }

    /// Erodes or dilates along x, then along y, each in a pass. Takes the image.
    fn morphology(
        &mut self,
        graph: &FilterGraph<'a>,
        image: Image<'a>,
        bounds: Edges,
        needed: Edges,
        radii: (i64, i64),
        dilate: bool,
    ) -> Result<Option<Image<'a>>, DoesNotFit> {
        let Some(mut image) = self.resolve(graph, image, outset(needed, radii.0, radii.1))? else {
            return Ok(None);
        };
        if radii == (0, 0) {
            return Ok(Some(image));
        }
        // Along x over the rows that the pass along y reads, then along y.
        let rows = outset(bounds, 0, radii.1);
        for (axis, radius, rect) in [(0, radii.0, rows), (1, radii.1, bounds)] {
            if radius == 0 {
                continue;
            }
            let target = self.begin(rect, BlurFormat::Color, [0.0; 4])?;
            let params = [axis, radius as u32, u32::from(dilate), 0];
            self.draw(
                FilterPipeline::Morphology,
                rect,
                [Some(&image), None],
                params,
                [0.0; 4],
                [0.0; 4],
            );
            self.done_with(&image);
            image = target;
        }
        Ok(Some(image))
    }

    /// Draws a texture into a rect of filter space.
    fn image(
        &mut self,
        texture: &'a Texture,
        source: Rect,
        destination: Rect,
        filter: Filter,
        bounds: Edges,
    ) -> Result<Option<Image<'a>>, DoesNotFit> {
        if source.is_empty_or_invalid() || destination.is_empty_or_invalid() {
            return Ok(None);
        }
        let [left, top, right, bottom] = source.edges().map(f64::from);
        // The texels that the draw may read: those that the source touches, inside the texture.
        let readable = [
            left.floor().max(0.0) as i64,
            top.floor().max(0.0) as i64,
            right.ceil().min(f64::from(texture.width())) as i64,
            bottom.ceil().min(f64::from(texture.height())) as i64,
        ];
        if readable[0] >= readable[2] || readable[1] >= readable[3] {
            return Ok(None);
        }
        // Texels in another color space than sRGB are converted after the filter, as image draws convert them, with the
        // data of the conversion in the data texture.
        let conversion = match texture.state().conversion.as_deref() {
            Some(conversion) => {
                let header = self.data.len() as u32;
                self.data.extend_from_slice(conversion);
                if self.data.len() > self.data_capacity {
                    return Err(DoesNotFit);
                }
                header + 1
            }
            None => 0,
        };
        let target = self.begin(bounds, BlurFormat::Color, [0.0; 4])?;
        let scale = (source.width / destination.width, source.height / destination.height);
        // As image draws do, a draw of the whole texture with mip levels reads one level, or mixes two, by the longer
        // distance in texels that one pixel spans.
        let whole = readable == [0, 0, i64::from(texture.width()), i64::from(texture.height())];
        let span = f64::from(scale.0.abs().max(scale.1.abs()));
        let level = (filter == Filter::BilinearMipmap && whole)
            .then(|| crate::image::mip_level_of_span(span, texture.width(), texture.height()))
            .flatten();
        let mut second = None;
        if let Some((first, weight)) = level {
            let deepest = first + u32::from(weight > 0.0);
            mipmap::image_bind_group(
                self.device,
                self.image_layout,
                texture.wgpu_texture(),
                texture.state(),
                deepest,
                self.mip_jobs,
            );
            if let Some(levels) = mipmap::levels_texture(texture.state()) {
                let view = levels.create_view(&wgpu::TextureViewDescriptor {
                    mip_level_count: Some(deepest),
                    ..Default::default()
                });
                let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("compositor_renderer filter mip levels"),
                    layout: self.texture_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(self.sampler),
                        },
                    ],
                });
                self.textures.bind_groups.push(bind_group);
                second = Some((self.textures.bind_groups.len() - 1, first, weight));
            }
        }
        // From a point of filter space to a point of the texture, as image draws map it, so that both take the same
        // texel where a point lies between two.
        let to_texel = |source: f32, destination: f32, source_length: f32, destination_length: f32| {
            let scale = f64::from(source_length) / f64::from(destination_length);
            (
                scale as f32,
                (f64::from(source) - f64::from(destination) * scale) as f32,
            )
        };
        let (scale_x, offset_x) = to_texel(source.x, destination.x, source.width, destination.width);
        let (scale_y, offset_y) = to_texel(source.y, destination.y, source.height, destination.height);
        let values = [scale_x, scale_y, offset_x, offset_y];
        let alpha = match texture.alpha_type() {
            AlphaType::Premultiplied => 0,
            AlphaType::Unpremultiplied => 1,
            AlphaType::Opaque => 2,
        };
        // params.z is the first level to read plus 1, or 0 for the base level alone; params.w the weight of the next.
        let (levels_input, first, weight) = match second {
            Some((index, first, weight)) => (Input::Bound(index), first + 1, weight),
            None => (Input::None, 0, 0.0f32),
        };
        let params = [
            u32::from(filter != Filter::Nearest),
            alpha | conversion << 2,
            first,
            weight.to_bits(),
        ];
        let edges = [
            destination.x - bounds[0] as f32,
            destination.y - bounds[1] as f32,
            destination.x + destination.width - bounds[0] as f32,
            destination.y + destination.height - bounds[1] as f32,
        ];
        let input = placed(Input::Texture(texture), readable, (0, 0));
        let levels = placed(levels_input, readable, (0, 0));
        self.draw(
            FilterPipeline::Image,
            bounds,
            [Some(&input), second.is_some().then_some(&levels)],
            params,
            values,
            edges,
        );
        Ok(Some(target))
    }
}

/// Writes a color operation into the data texture: a header texel with its kind, then its data.
fn write_color_operation(data: &mut Vec<[f32; 4]>, node: &FilterNode<'_>) {
    match *node {
        FilterNode::ColorMatrix { matrix, .. } => {
            data.push([COLOR_MATRIX, 0.0, 0.0, 0.0]);
            for row in 0..4 {
                data.push([
                    matrix[row * 5],
                    matrix[row * 5 + 1],
                    matrix[row * 5 + 2],
                    matrix[row * 5 + 3],
                ]);
            }
            data.push([matrix[4], matrix[9], matrix[14], matrix[19]]);
        }
        FilterNode::ColorTable {
            red,
            green,
            blue,
            alpha,
            ..
        } => {
            data.push([COLOR_TABLE, 0.0, 0.0, 0.0]);
            let level =
                |table: Option<&[u8; 256]>, index: usize| table.map_or(index as f32, |table| f32::from(table[index]));
            for index in 0..256 {
                data.push([
                    level(red, index),
                    level(green, index),
                    level(blue, index),
                    level(alpha, index),
                ]);
            }
        }
        FilterNode::LinearLight { to_linear, .. } => {
            data.push([if to_linear { TO_LINEAR } else { TO_SRGB }, 0.0, 0.0, 0.0]);
        }
        FilterNode::ForceDark { .. } => data.push([FORCE_DARK, 0.0, 0.0, 0.0]),
        _ => {}
    }
}

/// The most octaves of turbulence. More add nothing that 8 bits show.
const MAX_OCTAVES: i32 = 24;

/// The lattice of the noise of feTurbulence, after the reference code of the Filter Effects specification.
struct Noise {
    lattice: [i32; LATTICE_LENGTH],
    gradients: [[[f64; 2]; LATTICE_LENGTH]; 4],
    /// The base frequencies, which stitching adjusts.
    frequency: (f32, f32),
    /// The stitch values of the first octave: the width, the wrap along x, the height and the wrap along y.
    stitch: Option<[i32; 4]>,
}

const LATTICE_SIZE: usize = 256;
const LATTICE_LENGTH: usize = LATTICE_SIZE + LATTICE_SIZE + 2;
const PERLIN_N: f64 = 4096.0;
const RANDOM_M: i64 = 2_147_483_647;
const RANDOM_A: i64 = 16807;
const RANDOM_Q: i64 = 127_773;
const RANDOM_R: i64 = 2836;

fn setup_seed(seed: i64) -> i64 {
    let mut seed = seed;
    if seed <= 0 {
        seed = -(seed % (RANDOM_M - 1)) + 1;
    }
    seed.min(RANDOM_M - 1)
}

fn random(seed: i64) -> i64 {
    let result = RANDOM_A * (seed % RANDOM_Q) - RANDOM_R * (seed / RANDOM_Q);
    if result <= 0 { result + RANDOM_M } else { result }
}

impl Noise {
    fn new(frequency_x: f32, frequency_y: f32, seed: f32, stitch_tile: Option<Rect>) -> Self {
        let seed = if seed.is_finite() {
            f64::from(seed).trunc().clamp(-1e15, 1e15) as i64
        } else {
            0
        };
        let mut seed = setup_seed(seed);
        let mut lattice = [0; LATTICE_LENGTH];
        let mut gradients = [[[0.0; 2]; LATTICE_LENGTH]; 4];
        for channel in &mut gradients {
            for (index, gradient) in channel.iter_mut().take(LATTICE_SIZE).enumerate() {
                lattice[index] = index as i32;
                for value in gradient.iter_mut() {
                    seed = random(seed);
                    *value = ((seed % (2 * LATTICE_SIZE as i64)) - LATTICE_SIZE as i64) as f64 / LATTICE_SIZE as f64;
                }
                let length = (gradient[0] * gradient[0] + gradient[1] * gradient[1]).sqrt();
                if length > 0.0 {
                    gradient[0] /= length;
                    gradient[1] /= length;
                }
            }
        }
        for index in (1..LATTICE_SIZE).rev() {
            seed = random(seed);
            let other = (seed % LATTICE_SIZE as i64) as usize;
            lattice.swap(index, other);
        }
        for index in 0..LATTICE_SIZE + 2 {
            lattice[LATTICE_SIZE + index] = lattice[index];
            for channel in &mut gradients {
                channel[LATTICE_SIZE + index] = channel[index];
            }
        }
        let mut frequency = (f64::from(frequency_x), f64::from(frequency_y));
        let stitch = stitch_tile.filter(|tile| !tile.is_empty_or_invalid()).map(|tile| {
            let adjust = |frequency: f64, length: f64| {
                if frequency == 0.0 {
                    return frequency;
                }
                let low = (length * frequency).floor() / length;
                let high = (length * frequency).ceil() / length;
                if frequency / low < high / frequency { low } else { high }
            };
            frequency.0 = adjust(frequency.0, f64::from(tile.width));
            frequency.1 = adjust(frequency.1, f64::from(tile.height));
            let width = (f64::from(tile.width) * frequency.0 + 0.5).floor() as i32;
            let height = (f64::from(tile.height) * frequency.1 + 0.5).floor() as i32;
            let wrap_x = (f64::from(tile.x) * frequency.0 + PERLIN_N + f64::from(width)) as i32;
            let wrap_y = (f64::from(tile.y) * frequency.1 + PERLIN_N + f64::from(height)) as i32;
            [width, wrap_x, height, wrap_y]
        });
        Self {
            lattice,
            gradients,
            frequency: (frequency.0 as f32, frequency.1 as f32),
            stitch,
        }
    }

    /// Writes the gradients of red and green, then those of blue and alpha, then the lattice, see filter.wgsl.
    fn write_lattice(&self, data: &mut Vec<[f32; 4]>) {
        for pair in [[0, 1], [2, 3]] {
            for index in 0..LATTICE_LENGTH {
                let [a, b] = pair.map(|channel| self.gradients[channel][index]);
                data.push([a[0] as f32, a[1] as f32, b[0] as f32, b[1] as f32]);
            }
        }
        for value in self.lattice {
            data.push([value as f32, 0.0, 0.0, 0.0]);
        }
    }
}

/// Makes the pipelines that the passes need and that do not exist yet. Returns how many it made.
pub(crate) fn prepare_pipelines(
    device: &wgpu::Device,
    pipelines: &mut FilterPipelines,
    blur_pipelines: &mut blur::BlurPipelines,
    passes: &[FilterPass<'_>],
) -> u32 {
    let mut made = 0;
    for pass in passes {
        for draw in &pass.draws {
            made += u32::from(match draw {
                FilterDraw::Filter { pipeline, .. } => pipelines.prepare(device, *pipeline),
                FilterDraw::BlurPrepare { format, .. } => blur_pipelines.make(device, blur::BlurPass::Prepare(*format)),
                FilterDraw::Blur { format, .. } => blur_pipelines.make(device, blur::BlurPass::Blur(*format)),
                FilterDraw::BlurOutput { .. } => blur_pipelines.make(device, blur::BlurPass::Output),
            });
        }
    }
    made
}

/// What the recording of the passes of filters reads.
pub(crate) struct Recording<'b> {
    pub(crate) pipelines: &'b FilterPipelines,
    pub(crate) blur_pipelines: &'b blur::BlurPipelines,
    pub(crate) textures: &'b FilterTextures,
    pub(crate) instance_buffer: Option<&'b wgpu::Buffer>,
    pub(crate) blur_buffer: Option<&'b wgpu::Buffer>,
    /// The data texture and the kernel texture, in the layout of the gradient texture.
    pub(crate) data: &'b wgpu::BindGroup,
    pub(crate) kernels: &'b wgpu::BindGroup,
    /// A transparent texture in the layout of `Texture::bind_group`.
    pub(crate) empty: &'b wgpu::BindGroup,
    /// The target of the list, in that layout.
    pub(crate) target: &'b wgpu::BindGroup,
    /// See `frame::begin_render_pass()`.
    pub(crate) clear_alone: bool,
}

impl Recording<'_> {
    fn bind_group<'s>(&'s self, input: &Input<'s>) -> &'s wgpu::BindGroup {
        match input {
            Input::None => self.empty,
            Input::Target => self.target,
            Input::Texture(texture) => texture.bind_group(),
            Input::Pooled(index) => self
                .textures
                .textures
                .get(*index)
                .map_or(self.empty, |texture| &texture.bind_group),
            Input::Bound(index) => self.textures.bind_groups.get(*index).unwrap_or(self.empty),
        }
    }

    /// Records the passes. Returns the number of draw calls.
    pub(crate) fn record(&self, encoder: &mut wgpu::CommandEncoder, passes: &[FilterPass<'_>]) -> u32 {
        let mut draw_calls = 0;
        for pass in passes {
            let Some(target) = self.textures.textures.get(pass.target) else {
                continue;
            };
            let [red, green, blue, alpha] = pass.clear.map(f64::from);
            let clear = wgpu::LoadOp::Clear(wgpu::Color {
                r: red,
                g: green,
                b: blue,
                a: alpha,
            });
            // Only draws that blend read what the clear wrote, see `frame::begin_render_pass()`.
            let blends = pass.draws.iter().any(|draw| {
                matches!(
                    draw,
                    FilterDraw::Filter {
                        pipeline: FilterPipeline::CopyOver,
                        ..
                    }
                )
            });
            let mut render_pass = crate::frame::begin_render_pass(
                encoder,
                "compositor_renderer filter",
                &target.view,
                clear,
                self.clear_alone && blends,
            );
            for draw in &pass.draws {
                let instance = match *draw {
                    FilterDraw::Filter {
                        pipeline,
                        inputs,
                        instance,
                    } => {
                        let (Some(render_pipeline), Some(buffer)) =
                            (self.pipelines.get(pipeline), self.instance_buffer)
                        else {
                            continue;
                        };
                        render_pass.set_pipeline(render_pipeline);
                        render_pass.set_bind_group(0, self.bind_group(&inputs[0]), &[]);
                        render_pass.set_bind_group(1, self.bind_group(&inputs[1]), &[]);
                        render_pass.set_bind_group(2, self.data, &[]);
                        render_pass.set_vertex_buffer(0, buffer.slice(..));
                        instance
                    }
                    FilterDraw::BlurPrepare {
                        format,
                        input,
                        instance,
                    } => {
                        let Some(buffer) = self.blur_buffer else {
                            continue;
                        };
                        let Some(pipeline) = self.blur_pipelines.get(blur::BlurPass::Prepare(format)) else {
                            continue;
                        };
                        render_pass.set_pipeline(pipeline);
                        render_pass.set_bind_group(0, self.bind_group(&input), &[]);
                        render_pass.set_vertex_buffer(0, buffer.slice(..));
                        instance
                    }
                    FilterDraw::Blur {
                        format,
                        input,
                        instance,
                    } => {
                        let Some(buffer) = self.blur_buffer else {
                            continue;
                        };
                        let Some(pipeline) = self.blur_pipelines.get(blur::BlurPass::Blur(format)) else {
                            continue;
                        };
                        render_pass.set_pipeline(pipeline);
                        render_pass.set_bind_group(0, self.bind_group(&input), &[]);
                        render_pass.set_bind_group(1, self.kernels, &[]);
                        render_pass.set_vertex_buffer(0, buffer.slice(..));
                        instance
                    }
                    FilterDraw::BlurOutput { input, instance } => {
                        let Some(buffer) = self.blur_buffer else {
                            continue;
                        };
                        let Some(pipeline) = self.blur_pipelines.get(blur::BlurPass::Output) else {
                            continue;
                        };
                        render_pass.set_pipeline(pipeline);
                        render_pass.set_bind_group(0, self.bind_group(&input), &[]);
                        render_pass.set_vertex_buffer(0, buffer.slice(..));
                        instance
                    }
                };
                render_pass.draw(0..6, instance..instance + 1);
                draw_calls += 1;
            }
        }
        draw_calls
    }
}
