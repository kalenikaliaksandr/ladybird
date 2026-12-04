/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The filters of layers and of backdrops as filter graphs of the renderer.
//!
//! The replay gives a filter as the bytes of a `Filter` of LibGfx, of which the Skia player makes an image filter, see
//! to_skia_image_filter(). This module makes the same graph for the renderer. The renderer filters in pixels of the
//! target, so the parameters of the graph are mapped there: under a matrix that scales by positive factors and
//! translates, offsets, sigmas and radii scale, and rects map as the matrix maps them. A graph that this module cannot
//! make, as one with an image or with noise, stays with Skia.

use compositor_renderer::{
    Color as GpuColor, ColorChannel, CropEdge, CssColorFunction, FilterGraph, FilterInput, FilterNode, Rect,
    css_color_matrix,
};
use libgfx_rust::filter::{ChannelSelector, Filter};
use libgfx_rust::{ColorFilterType, FloatRect, InterpolationColorSpace};

/// How the parameters of a filter map into pixels of the target: the matrix of the canvas, which scales by positive
/// factors and translates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FilterSpace {
    pub scale_x: f32,
    pub scale_y: f32,
    pub translate_x: f32,
    pub translate_y: f32,
}

impl FilterSpace {
    /// Maps a rect as Skia maps it, edge by edge.
    pub fn map_rect(&self, rect: FloatRect) -> Rect {
        let left = rect.x * self.scale_x + self.translate_x;
        let top = rect.y * self.scale_y + self.translate_y;
        let right = (rect.x + rect.width) * self.scale_x + self.translate_x;
        let bottom = (rect.y + rect.height) * self.scale_y + self.translate_y;
        Rect::new(left, top, right - left, bottom - top)
    }
}

/// The most nodes that a graph of the renderer takes from one filter.
const MAX_NODES: usize = 128;

/// The largest sigma in pixels of a blur of a filter that the renderer draws, which is also the largest that was
/// measured against Skia's. The blur of a solid shape differs from Skia's by 1 level up to a sigma of 6, by 2 levels at
/// 12, and by 3 to 5 levels from 25 up to this sigma. Skia would draw a blur on the CPU here, which takes much longer
/// than the GPU for a wide blur, so these differences are accepted.
pub const LARGEST_MEASURED_SIGMA: f32 = 500.0;

/// A node of a filter graph that owns the data that the node points to.
#[derive(Clone, Debug)]
enum OwnedNode {
    Plain(FilterNode<'static>),
    ColorTable {
        input: FilterInput,
        red: Option<Box<[u8; 256]>>,
        green: Option<Box<[u8; 256]>>,
        blue: Option<Box<[u8; 256]>>,
        alpha: Option<Box<[u8; 256]>>,
    },
    Merge(Vec<FilterInput>),
}

/// A filter graph of the renderer that owns its data.
#[derive(Clone, Debug, Default)]
pub struct OwnedGraph {
    nodes: Vec<OwnedNode>,
}

impl OwnedGraph {
    /// The graph for the renderer, which borrows the data of this one.
    pub fn graph(&self) -> FilterGraph<'_> {
        FilterGraph {
            nodes: self
                .nodes
                .iter()
                .map(|node| match node {
                    OwnedNode::Plain(node) => *node,
                    OwnedNode::ColorTable {
                        input,
                        red,
                        green,
                        blue,
                        alpha,
                    } => FilterNode::ColorTable {
                        input: *input,
                        red: red.as_deref(),
                        green: green.as_deref(),
                        blue: blue.as_deref(),
                        alpha: alpha.as_deref(),
                    },
                    OwnedNode::Merge(inputs) => FilterNode::Merge { inputs },
                })
                .collect(),
        }
    }

    /// The largest sigma of the blurs of the graph, in pixels of the target.
    pub fn largest_sigma(&self) -> f32 {
        self.graph()
            .nodes
            .iter()
            .map(|node| match *node {
                FilterNode::Blur { sigma_x, sigma_y, .. }
                | FilterNode::DropShadow { sigma_x, sigma_y, .. }
                | FilterNode::DropShadowOnly { sigma_x, sigma_y, .. } => sigma_x.max(sigma_y),
                _ => 0.0,
            })
            .fold(0.0, f32::max)
    }

    /// Whether the result can hold pixels that are not transparent where the source is transparent, as a flood does.
    pub fn draws_without_source(&self) -> bool {
        let graph = self.graph();
        let mut shows = vec![false; graph.nodes.len()];
        for (index, node) in graph.nodes.iter().enumerate() {
            let input = |input: FilterInput| match input {
                FilterInput::Source => false,
                FilterInput::Node(other) => shows[other],
            };
            shows[index] = match *node {
                FilterNode::ColorMatrix { input: from, matrix } => matrix[19] > 0.0 || input(from),
                FilterNode::ColorTable { input: from, alpha, .. } => {
                    alpha.is_some_and(|table| table[0] > 0) || input(from)
                }
                FilterNode::Arithmetic {
                    background,
                    foreground,
                    k,
                } => k[3] > 0.0 || input(background) || input(foreground),
                FilterNode::Flood { color } => color.alpha > 0,
                FilterNode::Turbulence { .. } | FilterNode::Image { .. } => true,
                FilterNode::LinearLight { input: from, .. }
                | FilterNode::ForceDark { input: from }
                | FilterNode::Offset { input: from, .. }
                | FilterNode::Crop { input: from, .. }
                | FilterNode::Blur { input: from, .. }
                | FilterNode::DropShadow { input: from, .. }
                | FilterNode::DropShadowOnly { input: from, .. }
                | FilterNode::Morphology { input: from, .. } => input(from),
                FilterNode::Merge { inputs } => inputs.iter().any(|from| input(*from)),
                FilterNode::Blend {
                    background, foreground, ..
                } => input(background) || input(foreground),
                FilterNode::DisplacementMap { color, .. } => input(color),
            };
        }
        shows.last().copied().unwrap_or(false)
    }

    /// The rect of its source that Skia gives the layer of the filter where the result must be known within `region`,
    /// in pixels of the target, as (left, top, right, bottom). Skia reads 3 sigmas around for a blur, which can be more
    /// or less than the kernels of the renderer read, see `blur_reach()`. None where the graph reads no source.
    pub fn skia_source_rect(&self, region: [i64; 4]) -> Option<[i64; 4]> {
        let graph = self.graph();
        let count = graph.nodes.len();
        if count == 0 {
            return Some(region);
        }
        let mut needed: Vec<Option<[i64; 4]>> = vec![None; count];
        needed[count - 1] = Some(region);
        let mut source = None;
        for index in (0..count).rev() {
            let Some(rect) = needed[index] else {
                continue;
            };
            let mut wants = |input: FilterInput, wanted: Option<[i64; 4]>| match input {
                FilterInput::Source => source = union(source, wanted),
                FilterInput::Node(other) if other < index => needed[other] = union(needed[other], wanted),
                FilterInput::Node(_) => {}
            };
            match graph.nodes[index] {
                FilterNode::Offset { input, dx, dy } => wants(input, Some(shifted(rect, -dx, -dy))),
                FilterNode::Crop {
                    input,
                    rect: crop,
                    edge,
                } => {
                    let crop = round_out(crop);
                    match edge {
                        CropEdge::Transparent => wants(input, crop.and_then(|crop| intersection(rect, crop))),
                        CropEdge::Mirror => wants(input, crop),
                    }
                }
                FilterNode::Blur {
                    input,
                    sigma_x,
                    sigma_y,
                } => wants(input, Some(outset(rect, blur_reach(sigma_x), blur_reach(sigma_y)))),
                FilterNode::DropShadow {
                    input,
                    dx,
                    dy,
                    sigma_x,
                    sigma_y,
                    ..
                } => {
                    let shadow = outset(shifted(rect, -dx, -dy), shadow_reach(sigma_x), shadow_reach(sigma_y));
                    wants(input, union(Some(rect), Some(shadow)));
                }
                FilterNode::DropShadowOnly {
                    input,
                    dx,
                    dy,
                    sigma_x,
                    sigma_y,
                    ..
                } => wants(
                    input,
                    Some(outset(
                        shifted(rect, -dx, -dy),
                        shadow_reach(sigma_x),
                        shadow_reach(sigma_y),
                    )),
                ),
                FilterNode::Morphology {
                    input,
                    radius_x,
                    radius_y,
                    ..
                } => wants(input, Some(outset(rect, whole(radius_x), whole(radius_y)))),
                FilterNode::DisplacementMap {
                    color,
                    displacement,
                    scale,
                    ..
                } => {
                    let reach = (f64::from(scale).abs() / 2.0).ceil().min(1e6) as i64;
                    wants(color, Some(outset(rect, reach, reach)));
                    wants(displacement, Some(rect));
                }
                node => {
                    let mut inputs = Vec::new();
                    for_each_input(&node, |input| inputs.push(input));
                    for input in inputs {
                        wants(input, Some(rect));
                    }
                }
            }
        }
        source
    }

    fn push(&mut self, node: OwnedNode) -> Option<FilterInput> {
        if self.nodes.len() >= MAX_NODES {
            return None;
        }
        self.nodes.push(node);
        Some(FilterInput::Node(self.nodes.len() - 1))
    }

    fn plain(&mut self, node: FilterNode<'static>) -> Option<FilterInput> {
        self.push(OwnedNode::Plain(node))
    }
}

/// The graph of a filter in the space, with the source of the graph as its source. `blur_edge` is where a blur() of a
/// backdrop mirrors, in pixels of the target. None where the renderer cannot draw the filter as Skia does.
pub fn graph_of(filter: &Filter, space: FilterSpace, blur_edge: Option<Rect>) -> Option<OwnedGraph> {
    if !(space.scale_x > 0.0 && space.scale_y > 0.0) {
        return None;
    }
    let mut builder = Builder {
        graph: OwnedGraph::default(),
        space,
        blur_edge,
    };
    let result = builder.node(filter, FilterInput::Source)?;
    let last = builder.graph.nodes.len().checked_sub(1);
    match result {
        // An empty graph gives its source.
        FilterInput::Source => return Some(OwnedGraph::default()),
        FilterInput::Node(index) if Some(index) != last => {
            // The last node is the result, so an offset by nothing gives that of an earlier node.
            builder.graph.plain(FilterNode::Offset {
                input: result,
                dx: 0.0,
                dy: 0.0,
            })?;
        }
        FilterInput::Node(_) => {}
    }
    Some(builder.graph)
}

struct Builder {
    graph: OwnedGraph,
    space: FilterSpace,
    blur_edge: Option<Rect>,
}

impl Builder {
    /// Adds the nodes of a filter whose absent inputs read `source`, and answers what its result is.
    fn node(&mut self, filter: &Filter, source: FilterInput) -> Option<FilterInput> {
        let space = self.space;
        let finite = |values: &[f32]| values.iter().all(|value| value.is_finite());
        match filter {
            Filter::Compose { outer, inner } => {
                let inner = self.node(inner, source)?;
                self.node(outer, inner)
            }
            Filter::Arithmetic {
                background,
                foreground,
                k1,
                k2,
                k3,
                k4,
            } => {
                let background = self.input(background.as_deref(), source)?;
                let foreground = self.input(foreground.as_deref(), source)?;
                self.graph.plain(FilterNode::Arithmetic {
                    background,
                    foreground,
                    k: [*k1, *k2, *k3, *k4],
                })
            }
            Filter::Blend {
                background,
                foreground,
                mode,
            } => {
                let background = self.input(background.as_deref(), source)?;
                let foreground = self.input(foreground.as_deref(), source)?;
                self.graph.plain(FilterNode::Blend {
                    background,
                    foreground,
                    mode: crate::surfaces::shape_draws::blend_mode_of_operator(*mode),
                })
            }
            Filter::Flood { color, opacity } => {
                // NB: The player replaces the alpha of the color with the opacity, truncated to 8 bits.
                let alpha = (opacity.clamp(0.0, 1.0) * 255.0) as u8;
                let mut color = GpuColor::from_argb(color.0);
                color.alpha = alpha;
                self.graph.plain(FilterNode::Flood { color })
            }
            Filter::DisplacementMap {
                color,
                displacement,
                scale,
                x_channel_selector,
                y_channel_selector,
            } => {
                // The scale of the map has one value for both axes.
                if space.scale_x != space.scale_y || !finite(&[*scale]) {
                    return None;
                }
                let color = self.input(color.as_deref(), source)?;
                let displacement = self.input(displacement.as_deref(), source)?;
                self.graph.plain(FilterNode::DisplacementMap {
                    color,
                    displacement,
                    scale: scale * space.scale_x,
                    x_channel: channel_of(*x_channel_selector),
                    y_channel: channel_of(*y_channel_selector),
                })
            }
            Filter::DropShadow {
                offset_x,
                offset_y,
                radius,
                color,
                input,
            } => {
                if !finite(&[*offset_x, *offset_y, *radius]) {
                    return None;
                }
                let input = self.input(input.as_deref(), source)?;
                self.graph.plain(FilterNode::DropShadow {
                    input,
                    dx: offset_x * space.scale_x,
                    dy: offset_y * space.scale_y,
                    sigma_x: radius * space.scale_x,
                    sigma_y: radius * space.scale_y,
                    color: GpuColor::from_argb(color.0),
                })
            }
            Filter::Blur {
                radius_x,
                radius_y,
                mirrors_at_backdrop_edge,
                input,
            } => {
                if !finite(&[*radius_x, *radius_y]) {
                    return None;
                }
                let mut input = self.input(input.as_deref(), source)?;
                if *mirrors_at_backdrop_edge && let Some(edge) = self.blur_edge {
                    input = self.graph.plain(FilterNode::Crop {
                        input,
                        rect: edge,
                        edge: CropEdge::Mirror,
                    })?;
                }
                self.graph.plain(FilterNode::Blur {
                    input,
                    sigma_x: radius_x * space.scale_x,
                    sigma_y: radius_y * space.scale_y,
                })
            }
            Filter::ColorFilter { kind, amount, input } => {
                let input = self.input(input.as_deref(), source)?;
                self.graph.plain(FilterNode::ColorMatrix {
                    input,
                    matrix: color_filter_matrix(*kind, *amount),
                })
            }
            Filter::ColorMatrix { matrix, input } => {
                let input = self.input(input.as_deref(), source)?;
                self.graph.plain(FilterNode::ColorMatrix { input, matrix: *matrix })
            }
            Filter::ColorTable { a, r, g, b, input } => {
                let input = self.input(input.as_deref(), source)?;
                // NB: Skia takes a table filter without tables as no filter, which does not round the channels.
                if a.is_none() && r.is_none() && g.is_none() && b.is_none() {
                    return Some(input);
                }
                self.graph.push(OwnedNode::ColorTable {
                    input,
                    red: r.clone(),
                    green: g.clone(),
                    blue: b.clone(),
                    alpha: a.clone(),
                })
            }
            Filter::Saturate { value, input } => {
                let input = self.input(input.as_deref(), source)?;
                self.graph.plain(FilterNode::ColorMatrix {
                    input,
                    matrix: css_color_matrix(CssColorFunction::Saturate, *value),
                })
            }
            Filter::HueRotate { angle_degrees, input } => {
                let input = self.input(input.as_deref(), source)?;
                self.graph.plain(FilterNode::ColorMatrix {
                    input,
                    matrix: hue_rotate_matrix(*angle_degrees),
                })
            }
            Filter::Merge { inputs } => {
                let mut merged = Vec::with_capacity(inputs.len());
                for input in inputs {
                    merged.push(self.input(input.as_ref(), source)?);
                }
                self.graph.push(OwnedNode::Merge(merged))
            }
            Filter::Offset { dx, dy, input } => {
                if !finite(&[*dx, *dy]) {
                    return None;
                }
                let input = self.input(input.as_deref(), source)?;
                self.graph.plain(FilterNode::Offset {
                    input,
                    dx: dx * space.scale_x,
                    dy: dy * space.scale_y,
                })
            }
            Filter::Erode {
                radius_x,
                radius_y,
                input,
            }
            | Filter::Dilate {
                radius_x,
                radius_y,
                input,
            } => {
                if !finite(&[*radius_x, *radius_y]) {
                    return None;
                }
                let input = self.input(input.as_deref(), source)?;
                self.graph.plain(FilterNode::Morphology {
                    input,
                    radius_x: radius_x * space.scale_x,
                    radius_y: radius_y * space.scale_y,
                    dilate: matches!(filter, Filter::Dilate { .. }),
                })
            }
            Filter::ColorSpaceConversion {
                source_color_space,
                destination_color_space,
                input,
            } => {
                let input = self.input(input.as_deref(), source)?;
                if source_color_space == destination_color_space {
                    return Some(input);
                }
                self.graph.plain(FilterNode::LinearLight {
                    input,
                    to_linear: *destination_color_space == InterpolationColorSpace::LinearRGB,
                })
            }
            Filter::Crop { rect, input } => {
                if !finite(&[rect.x, rect.y, rect.width, rect.height]) {
                    return None;
                }
                let input = self.input(input.as_deref(), source)?;
                self.graph.plain(FilterNode::Crop {
                    input,
                    rect: space.map_rect(*rect),
                    edge: CropEdge::Transparent,
                })
            }
            Filter::Image { .. } | Filter::Turbulence { .. } => None,
        }
    }

    /// The result of an input of a node: the source where it is absent.
    fn input(&mut self, input: Option<&Filter>, source: FilterInput) -> Option<FilterInput> {
        match input {
            Some(filter) => self.node(filter, source),
            None => Some(source),
        }
    }
}

/// The largest sigma on an axis that Skia takes as no blur on that axis, where the blur is a node of its own: it then
/// reads no pixels around. A sigma of 0.03 was measured as no blur, and the next larger float as a blur. The blur of a
/// drop shadow was measured to read around at a sigma of 0.023.
const LARGEST_SIGMA_WITHOUT_BLUR: f32 = 0.03;

/// What Skia reads around a blur on an axis.
fn blur_reach(sigma: f32) -> i64 {
    if sigma > LARGEST_SIGMA_WITHOUT_BLUR {
        shadow_reach(sigma)
    } else {
        0
    }
}

/// What Skia reads around the blur of a drop shadow on an axis: 3 sigmas, rounded up.
fn shadow_reach(sigma: f32) -> i64 {
    let sigma = f64::from(sigma);
    if sigma > 0.0 {
        (3.0 * sigma).ceil().min(1e6) as i64
    } else {
        0
    }
}

fn whole(value: f32) -> i64 {
    let value = (f64::from(value) + 0.5).floor();
    if value.is_finite() {
        value.clamp(0.0, 1e6) as i64
    } else {
        0
    }
}

fn shifted(rect: [i64; 4], dx: f32, dy: f32) -> [i64; 4] {
    let (dx, dy) = (f64::from(dx), f64::from(dy));
    let edge = |value: i64, by: f64, round: fn(f64) -> f64| {
        let value = round(value as f64 + by);
        if value.is_finite() {
            value.clamp(-1e9, 1e9) as i64
        } else {
            0
        }
    };
    [
        edge(rect[0], dx, f64::floor),
        edge(rect[1], dy, f64::floor),
        edge(rect[2], dx, f64::ceil),
        edge(rect[3], dy, f64::ceil),
    ]
}

fn outset(rect: [i64; 4], x: i64, y: i64) -> [i64; 4] {
    [rect[0] - x, rect[1] - y, rect[2] + x, rect[3] + y]
}

fn union(a: Option<[i64; 4]>, b: Option<[i64; 4]>) -> Option<[i64; 4]> {
    match (a, b) {
        (Some(a), Some(b)) => Some([a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]),
        (a, None) => a,
        (None, b) => b,
    }
}

fn intersection(a: [i64; 4], b: [i64; 4]) -> Option<[i64; 4]> {
    let rect = [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])];
    (rect[0] < rect[2] && rect[1] < rect[3]).then_some(rect)
}

fn round_out(rect: Rect) -> Option<[i64; 4]> {
    let edges = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height].map(f64::from);
    if !edges.iter().all(|edge| edge.is_finite()) {
        return None;
    }
    let rect =
        [edges[0].floor(), edges[1].floor(), edges[2].ceil(), edges[3].ceil()].map(|edge| edge.clamp(-1e9, 1e9) as i64);
    (rect[0] < rect[2] && rect[1] < rect[3]).then_some(rect)
}

fn for_each_input(node: &FilterNode<'_>, mut visit: impl FnMut(FilterInput)) {
    match *node {
        FilterNode::ColorMatrix { input, .. }
        | FilterNode::ColorTable { input, .. }
        | FilterNode::LinearLight { input, .. }
        | FilterNode::ForceDark { input }
        | FilterNode::Offset { input, .. }
        | FilterNode::Crop { input, .. }
        | FilterNode::Blur { input, .. }
        | FilterNode::DropShadow { input, .. }
        | FilterNode::DropShadowOnly { input, .. }
        | FilterNode::Morphology { input, .. } => visit(input),
        FilterNode::Blend {
            background, foreground, ..
        }
        | FilterNode::Arithmetic {
            background, foreground, ..
        } => {
            visit(background);
            visit(foreground);
        }
        FilterNode::DisplacementMap {
            color, displacement, ..
        } => {
            visit(color);
            visit(displacement);
        }
        FilterNode::Merge { inputs } => inputs.iter().for_each(|input| visit(*input)),
        FilterNode::Flood { .. } | FilterNode::Turbulence { .. } | FilterNode::Image { .. } => {}
    }
}

fn channel_of(selector: ChannelSelector) -> ColorChannel {
    match selector {
        ChannelSelector::Red => ColorChannel::Red,
        ChannelSelector::Green => ColorChannel::Green,
        ChannelSelector::Blue => ColorChannel::Blue,
        ChannelSelector::Alpha => ColorChannel::Alpha,
    }
}

/// The matrix that the player gives Skia for a CSS color filter function, with the same float operations.
fn color_filter_matrix(kind: ColorFilterType, amount: f32) -> [f32; 20] {
    let a = amount;
    match kind {
        ColorFilterType::Grayscale => [
            0.2126 + 0.7874 * (1.0 - a),
            0.7152 - 0.7152 * (1.0 - a),
            0.0722 - 0.0722 * (1.0 - a),
            0.0,
            0.0,
            0.2126 - 0.2126 * (1.0 - a),
            0.7152 + 0.2848 * (1.0 - a),
            0.0722 - 0.0722 * (1.0 - a),
            0.0,
            0.0,
            0.2126 - 0.2126 * (1.0 - a),
            0.7152 - 0.7152 * (1.0 - a),
            0.0722 + 0.9278 * (1.0 - a),
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
        ],
        ColorFilterType::Brightness => [
            a, 0.0, 0.0, 0.0, 0.0, 0.0, a, 0.0, 0.0, 0.0, 0.0, 0.0, a, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
        ],
        ColorFilterType::Contrast => {
            let intercept = -(0.5 * a) + 0.5;
            [
                a, 0.0, 0.0, 0.0, intercept, 0.0, a, 0.0, 0.0, intercept, 0.0, 0.0, a, 0.0, intercept, 0.0, 0.0, 0.0,
                1.0, 0.0,
            ]
        }
        ColorFilterType::Invert => {
            let scale = 1.0 - 2.0 * a;
            [
                scale, 0.0, 0.0, 0.0, a, 0.0, scale, 0.0, 0.0, a, 0.0, 0.0, scale, 0.0, a, 0.0, 0.0, 0.0, 1.0, 0.0,
            ]
        }
        ColorFilterType::Opacity => [
            1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, a, 0.0,
        ],
        ColorFilterType::Sepia => [
            0.393 + 0.607 * (1.0 - a),
            0.769 - 0.769 * (1.0 - a),
            0.189 - 0.189 * (1.0 - a),
            0.0,
            0.0,
            0.349 - 0.349 * (1.0 - a),
            0.686 + 0.314 * (1.0 - a),
            0.168 - 0.168 * (1.0 - a),
            0.0,
            0.0,
            0.272 - 0.272 * (1.0 - a),
            0.534 - 0.534 * (1.0 - a),
            0.131 + 0.869 * (1.0 - a),
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            1.0,
            0.0,
        ],
        ColorFilterType::Saturate => [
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
    }
}

/// The matrix that the player gives Skia for a rotation of the hue, with the same float operations.
fn hue_rotate_matrix(angle_degrees: f32) -> [f32; 20] {
    let radians = angle_degrees * std::f32::consts::PI / 180.0;
    let (sin, cos) = ak::math::sincos(radians);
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
