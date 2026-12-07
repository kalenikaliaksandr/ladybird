/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Gradients, which fills draw in place of a solid color.
//!
//! `Gradient::new()` does the expensive work once. It puts the stops in order and turns the colors between each two
//! stops into knots: positions with a color in the form that is drawn. The shader computes the position of each
//! pixel from the shape, applies the spread, finds the two knots around the position and mixes their colors
//! linearly. Where the interpolation is not linear in the drawn form, for example in Oklab, the curve between two
//! stops gets more knots, until mixing them is never more than `KNOT_TOLERANCE` away from the exact color.

use crate::color_space;
use crate::draw::Color;
use crate::geometry::invert_affine;
use crate::instance::LocalOrigin;
use crate::path::{AffineTransform, Point};
use ak::math::hypot;

/// A radius, a distance between centers or a difference of angles at or below this is zero.
const NEARLY_ZERO: f64 = 1.0 / 32768.0;

/// The largest difference between a mixed knot color and the exact color, in the range 0 to 1 of a channel. This is
/// a quarter of a level of 8 bits.
const KNOT_TOLERANCE: f64 = 0.25 / 255.0;

/// The most times that the interval between two stops is halved. An interval gets at most 2^12 = 4096 parts.
const MAX_SUBDIVISION_DEPTH: u32 = 12;

/// A gradient with more knots draws nothing.
const MAX_KNOTS: usize = 1 << 18;

/// The texels before the knot positions, see gradient.wgsl.
pub(crate) const HEADER_TEXELS: usize = 3;

/// A ramp of the knots has from this many texels on, see `ramp_texels()`.
const MIN_RAMP_TEXELS: usize = 16;

/// A ramp of the knots has at most this many texels, which a draw list uploads with the gradient. A gradient that needs
/// more keeps the search of its knots.
const MAX_RAMP_TEXELS: usize = 256;

/// The most that a ramp can differ from the knots, in levels of 8 bits of the premultiplied color. The difference is
/// largest at a knot where the mix turns, and falls off linearly within a texel of the ramp on either side, so the color
/// stays smooth.
const RAMP_TOLERANCE: f64 = 1.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorStop {
    pub position: f32,
    pub color: Color,
}

impl ColorStop {
    pub const fn new(position: f32, color: Color) -> Self {
        Self { position, color }
    }
}

/// Where each point of gradient space is on the gradient. Position 0 has the color of the first stop, and 1 the
/// color of the last stop, unless the stops start later or end earlier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GradientShape {
    /// Position 0 is at `start` and 1 at `end`. All points on a line at right angles to the segment between them have
    /// the same position.
    Linear { start: Point, end: Point },
    /// Position 0 is at the center and 1 on the circle of the radius.
    Radial { center: Point, radius: f32 },
    /// A circle that moves and grows from the start circle at position 0 to the end circle at position 1, and on past
    /// them. A point gets the largest position where the circle goes through it and its radius is not negative.
    /// Where no circle goes through a point, nothing is drawn. This is the radial gradient of the canvas element and
    /// of SVG 2.
    TwoPointConical {
        start_center: Point,
        start_radius: f32,
        end_center: Point,
        end_radius: f32,
    },
    /// Position (angle - start_angle) / (end_angle - start_angle). The angle of a point around the center is in
    /// degrees from 0 to 360, from the positive x axis toward the positive y axis.
    Conic {
        center: Point,
        start_angle: f32,
        end_angle: f32,
    },
}

/// What a gradient draws before position 0 and after position 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Spread {
    /// The colors of the first and the last stop go on.
    #[default]
    Pad,
    /// The gradient starts again at each whole number.
    Repeat,
    /// The gradient runs forward and backward in turn.
    Reflect,
}

/// The color spaces that CSS Color 4 defines for interpolation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InterpolationColorSpace {
    #[default]
    Srgb,
    SrgbLinear,
    DisplayP3,
    A98Rgb,
    ProphotoRgb,
    Rec2020,
    Lab,
    Oklab,
    Lch,
    Oklch,
    Hsl,
    Hwb,
}

/// How hues move between two stops in a polar color space (Lch, Oklch, Hsl, Hwb), after CSS Color 4.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HueInterpolation {
    #[default]
    Shorter,
    Longer,
    Increasing,
    Decreasing,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interpolation {
    pub color_space: InterpolationColorSpace,
    pub hue: HueInterpolation,
    /// If true, the colors are mixed with their alpha multiplied in, as CSS gradients are. A hue is never
    /// multiplied. If false, they are mixed as they are, and premultiplied after. Then, in sRGB without
    /// `linear_light` and without a dither, each mixed color is rounded to 8 bits and premultiplied as the color of a
    /// solid fill is.
    pub premultiplied: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct GradientDescription<'a> {
    pub shape: GradientShape,
    /// Maps gradient space to the space where the draw fills: the local space of the rect of `Draw::FillRect` and
    /// `Draw::FillRoundedRect`, or target pixels for `Draw::FillCoverage`. If it is not invertible, nothing is drawn.
    pub transform: AffineTransform,
    pub spread: Spread,
    /// Positions are made to be from 0 to 1 and no smaller than the position before them. Between two stops at the
    /// same position, the color changes at once. With no stops, nothing is drawn.
    pub stops: &'a [ColorStop],
    pub interpolation: Interpolation,
    /// If true, the stop colors are linear-light sRGB values, so each interpolated color is encoded with the sRGB
    /// transfer function before it is drawn.
    pub linear_light: bool,
    /// If true, the drawn colors get an ordered dither of less than half a level of 8 bits, so that a smooth
    /// gradient shows no bands.
    pub dither: bool,
}

/// A gradient, ready for draws. It can be used by any number of draws and draw lists. A draw list uploads the data of
/// each gradient that it uses once.
pub struct Gradient {
    prepared: Prepared,
    /// The map from gradient space to field space, which `with_transform()` composes again, and the map from the space
    /// of the draws to field space, whose rows the texels hold in f32. None where the gradient draws nothing or one
    /// color.
    maps: Option<(Affine, Affine)>,
}

pub(crate) enum Prepared {
    /// Draws with the gradient draw nothing.
    Nothing,
    /// The gradient has one color everywhere, premultiplied as the color of a solid fill, from 0 to 1.
    Solid([f32; 4]),
    /// The texels that the shaders read: a header, the knot positions and colors, and an optional ramp.
    Texels(Vec<[f32; 4]>),
}

impl Gradient {
    pub fn new(description: &GradientDescription<'_>) -> Self {
        match prepare(description) {
            Some((prepared, maps)) => Self { prepared, maps },
            None => Self {
                prepared: Prepared::Nothing,
                maps: None,
            },
        }
    }

    /// The same gradient under another transform, as `new()` makes it with that transform, see
    /// `GradientDescription::transform`. This copies the knots, which costs much less than to make them. A gradient of
    /// one color keeps it under any transform. The pattern of a dither starts at the pixel `dither_origin` of the
    /// target instead of (0, 0), as Skia starts it at the corner of the layer that it draws into.
    pub fn with_transform(&self, transform: AffineTransform, dither_origin: [i32; 2]) -> Self {
        let nothing = Self {
            prepared: Prepared::Nothing,
            maps: None,
        };
        let (Prepared::Texels(texels), Some((field_map, _))) = (&self.prepared, self.maps) else {
            return match self.prepared {
                Prepared::Solid(color) => Self {
                    prepared: Prepared::Solid(color),
                    maps: None,
                },
                _ => nothing,
            };
        };
        let Some(local_to_gradient) = invert_affine(&transform) else {
            return nothing;
        };
        let map = compose(&field_map, &local_to_gradient);
        if !map.iter().flatten().all(|value| value.is_finite()) {
            return nothing;
        }
        let mut texels = texels.clone();
        for (row, values) in texels.iter_mut().zip(map) {
            row[..3].copy_from_slice(&values.map(|value| value as f32));
        }
        // See gradient.wgsl. No field uses the last parameter.
        let [x, y] = dither_origin.map(|value| (8 - value.rem_euclid(8)) % 8);
        texels[2][3] = (x + 8 * y) as f32;
        Self {
            prepared: Prepared::Texels(texels),
            maps: Some((field_map, map)),
        }
    }

    /// The number of knots that the shaders search. It is 0 if the gradient draws nothing or one color.
    pub fn knot_count(&self) -> usize {
        match &self.prepared {
            Prepared::Texels(texels) => texels[1][3] as usize,
            Prepared::Nothing | Prepared::Solid(_) => 0,
        }
    }

    /// The texels that a draw list uploads for this gradient, or zero for a solid or empty gradient.
    pub fn data_texels(&self) -> usize {
        match &self.prepared {
            Prepared::Texels(texels) => texels.len(),
            Prepared::Nothing | Prepared::Solid(_) => 0,
        }
    }

    pub(crate) fn prepared(&self) -> &Prepared {
        &self.prepared
    }

    /// The first two rows of the texels of the gradient for draws in the local space at `origin`, which take the place
    /// of those of the texels. None where the texels have them already, or where the gradient has no texels.
    pub(crate) fn rows_from(&self, origin: LocalOrigin) -> Option<[[f32; 3]; 2]> {
        let (_, map) = self.maps?;
        (origin != LocalOrigin::ZERO).then(|| origin.rows(map).map(|row| row.map(|value| value as f32)))
    }
}

impl std::fmt::Debug for Gradient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("Gradient");
        match &self.prepared {
            Prepared::Nothing => debug.field("draws", &"nothing"),
            Prepared::Solid(color) => debug.field("solid", color),
            Prepared::Texels(texels) => debug.field("knots", &self.knot_count()).field("texels", &texels.len()),
        }
        .finish()
    }
}

/// The kinds of fields, as gradient.wgsl numbers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// t = x.
    Linear = 0,
    /// t = length(x, y) * scale + bias.
    Radial = 1,
    /// The start circle is at (0, 0) and the end circle at (1, 0), with the radii in the parameters.
    Conical = 2,
    /// t = (angle / 360 + bias) * scale.
    Conic = 3,
}

/// Rows of an affine map of points (x, y, 1).
type Affine = [[f64; 3]; 2];

/// How the shader computes the position of a point.
struct Field {
    kind: Kind,
    /// Maps gradient space to the space where the formula of the kind applies.
    map: Affine,
    params: [f64; 4],
}

enum Geometry {
    Field(Field),
    /// A shape that is too thin to keep its gradient, but keeps an edge: the first color inside, the last outside.
    Edge(Field),
    LastColor,
    /// The average color of the stops.
    Average,
}

struct Stop {
    position: f32,
    /// Not premultiplied, from 0 to 1.
    color: [f64; 4],
}

/// The data of the gradient, and where it has knots, the maps to field space from gradient space and from the space of
/// the draws.
fn prepare(description: &GradientDescription<'_>) -> Option<(Prepared, Option<(Affine, Affine)>)> {
    let mut stops = normalized_stops(description.stops);
    let ramp = Ramp::new(description.interpolation, description.linear_light);
    let (first, last) = (stops.first()?, stops.last()?);
    if stops.len() == 1 {
        return Some((Prepared::Solid(ramp.solid(first.color)), None));
    }
    let local_to_gradient = invert_affine(&description.transform)?;
    let field = match geometry(description.shape, description.spread)? {
        Geometry::Field(field) => field,
        Geometry::Edge(field) => {
            let (first, last) = (first.color, last.color);
            stops = vec![
                Stop {
                    position: 0.0,
                    color: first,
                },
                Stop {
                    position: 1.0,
                    color: first,
                },
                Stop {
                    position: 1.0,
                    color: last,
                },
            ];
            field
        }
        Geometry::LastColor => return Some((Prepared::Solid(ramp.solid(last.color)), None)),
        Geometry::Average => return Some((Prepared::Solid(ramp.solid(average_color(&stops))), None)),
    };
    let map = compose(&field.map, &local_to_gradient);
    if !map.iter().flatten().all(|value| value.is_finite()) {
        return None;
    }
    let knots = ramp.knots(&stops)?;
    // Unpremultiplied sRGB colors without a dither are mixed, then rounded to 8 bits and premultiplied as the colors of
    // solid fills are.
    let eight_bit = !ramp.premultiplied && ramp.is_linear() && !description.dither;
    let samples = ramp_texels(&knots, !ramp.premultiplied);
    let flags = field.kind as u32
        | (description.spread as u32) << 2
        | u32::from(!ramp.premultiplied) << 4
        | u32::from(description.dither) << 5
        | u32::from(eight_bit) << 6
        | samples
            .as_ref()
            .map_or(0, |samples| RAMP | (samples.len() as u32) << RAMP_SHIFT);
    let ramp_length = samples.as_ref().map_or(0, Vec::len);
    let mut texels = Vec::with_capacity(HEADER_TEXELS + knots.len().div_ceil(4) + knots.len() + ramp_length);
    let row = |row: [f64; 3], last: f32| [row[0] as f32, row[1] as f32, row[2] as f32, last];
    texels.push(row(map[0], flags as f32));
    texels.push(row(map[1], knots.len() as f32));
    texels.push(field.params.map(|value| value as f32));
    for chunk in knots.chunks(4) {
        let last = chunk[chunk.len() - 1].position;
        texels.push(std::array::from_fn(|i| chunk.get(i).map_or(last, |knot| knot.position)));
    }
    texels.extend(knots.iter().map(|knot| knot.color));
    texels.extend(samples.into_iter().flatten());
    Some((Prepared::Texels(texels), Some((field.map, map))))
}

/// The flag of a gradient whose knots have a ramp after their colors, see gradient.wgsl, and where the flags hold the
/// number of its texels.
const RAMP: u32 = 128;
const RAMP_SHIFT: u32 = 8;

/// The color of the knots at position t, as the search of gradient.wgsl mixes them: before the first knot its color,
/// after the last knot its color, and between two knots their mix. Of several knots at one position, the last one is
/// at or before it.
fn knot_color(knots: &[Knot], t: f64) -> [f64; 4] {
    let low = knots.partition_point(|knot| f64::from(knot.position) <= t);
    let color = |knot: &Knot| knot.color.map(f64::from);
    if low == 0 {
        return color(&knots[0]);
    }
    if low == knots.len() {
        return color(&knots[low - 1]);
    }
    let (start, end) = (&knots[low - 1], &knots[low]);
    let fraction = (t - f64::from(start.position)) / (f64::from(end.position) - f64::from(start.position));
    let (from, to) = (color(start), color(end));
    std::array::from_fn(|i| from[i] + (to[i] - from[i]) * fraction)
}

/// The colors of the knots at evenly spaced positions from 0 to 1, which the shaders mix linearly in place of a search
/// of the knots: one load of the ramp in place of a chain of loads for each pixel. Between two texels of the ramp, the
/// mix of the knots can turn at a knot, which the ramp cuts short; so the ramp has the fewest texels, from
/// MIN_RAMP_TEXELS on, with which it stays within RAMP_TOLERANCE of the color of every knot at its position, where the
/// difference is largest. None if no ramp of at most MAX_RAMP_TEXELS does, as where the color jumps at a position of
/// two knots.
fn ramp_texels(knots: &[Knot], unpremultiplied: bool) -> Option<Vec<[f32; 4]>> {
    let premultiplied = |color: [f64; 4]| {
        if unpremultiplied {
            [color[0] * color[3], color[1] * color[3], color[2] * color[3], color[3]]
        } else {
            color
        }
    };
    let mut length = MIN_RAMP_TEXELS;
    while length <= MAX_RAMP_TEXELS {
        let step = 1.0 / (length - 1) as f64;
        let samples: Vec<[f64; 4]> = (0..length)
            .map(|index| knot_color(knots, index as f64 * step))
            .collect();
        let within = knots.iter().all(|knot| {
            let t = f64::from(knot.position).clamp(0.0, 1.0);
            let x = t / step;
            let index = (x.floor() as usize).min(length - 2);
            let fraction = x - index as f64;
            let (from, to) = (samples[index], samples[index + 1]);
            let mixed: [f64; 4] = std::array::from_fn(|i| from[i] + (to[i] - from[i]) * fraction);
            // The color of the knot itself, which differs from the mix at its position where the color jumps there.
            let (exact, mixed) = (premultiplied(knot.color.map(f64::from)), premultiplied(mixed));
            (0..4).all(|i| (exact[i] - mixed[i]).abs() * 255.0 <= RAMP_TOLERANCE)
        });
        if within {
            return Some(samples.iter().map(|color| color.map(|value| value as f32)).collect());
        }
        length *= 2;
    }
    None
}

/// Positions become no smaller than the one before (or 0) and no larger than 1. NaN takes the position before.
fn normalized_stops(stops: &[ColorStop]) -> Vec<Stop> {
    let mut previous = 0.0f32;
    stops
        .iter()
        .map(|stop| {
            let position = if stop.position.is_nan() {
                previous
            } else {
                stop.position.clamp(previous, 1.0)
            };
            previous = position;
            let channel = |value: u8| f64::from(value) / 255.0;
            let color = stop.color;
            Stop {
                position,
                color: [
                    channel(color.red),
                    channel(color.green),
                    channel(color.blue),
                    channel(color.alpha),
                ],
            }
        })
        .collect()
}

/// The mean color over positions 0 to 1, where the first and the last color go on to the ends. Not premultiplied.
fn average_color(stops: &[Stop]) -> [f64; 4] {
    let mut sum = [0.0; 4];
    let mut add = |color: [f64; 4], weight: f64| {
        for (total, channel) in sum.iter_mut().zip(color) {
            *total += channel * weight;
        }
    };
    let (first, last) = (&stops[0], &stops[stops.len() - 1]);
    add(first.color, f64::from(first.position));
    for pair in stops.windows(2) {
        let length = f64::from(pair[1].position - pair[0].position);
        add(pair[0].color, length / 2.0);
        add(pair[1].color, length / 2.0);
    }
    add(last.color, 1.0 - f64::from(last.position));
    sum
}

fn geometry(shape: GradientShape, spread: Spread) -> Option<Geometry> {
    // A gradient that is squashed to nothing has, in the limit, the last color where it pads, and the average color
    // where it repeats.
    let degenerate = || {
        if spread == Spread::Pad {
            Geometry::LastColor
        } else {
            Geometry::Average
        }
    };
    match shape {
        GradientShape::Linear { start, end } => {
            let (start, end) = (to_f64(start)?, to_f64(end)?);
            let direction = [end[0] - start[0], end[1] - start[1]];
            let length = hypot(direction[0], direction[1]);
            if !length.is_finite() {
                return None;
            }
            if length <= NEARLY_ZERO {
                return Some(degenerate());
            }
            Some(Geometry::Field(Field {
                kind: Kind::Linear,
                map: to_unit_segment(start, direction),
                params: [0.0; 4],
            }))
        }
        GradientShape::Radial { center, radius } => {
            let (center, radius) = (to_f64(center)?, f64::from(radius));
            if !(radius >= 0.0 && radius.is_finite()) {
                return None;
            }
            if radius <= NEARLY_ZERO {
                return Some(degenerate());
            }
            Some(Geometry::Field(radial(center, radius, 1.0, 0.0)))
        }
        GradientShape::TwoPointConical {
            start_center,
            start_radius,
            end_center,
            end_radius,
        } => {
            let (start, end) = (to_f64(start_center)?, to_f64(end_center)?);
            let (start_radius, end_radius) = (f64::from(start_radius), f64::from(end_radius));
            if !(start_radius >= 0.0 && end_radius >= 0.0 && start_radius.is_finite() && end_radius.is_finite()) {
                return None;
            }
            let direction = [end[0] - start[0], end[1] - start[1]];
            let distance = hypot(direction[0], direction[1]);
            if !distance.is_finite() {
                return None;
            }
            let growth = end_radius - start_radius;
            if distance <= NEARLY_ZERO {
                if growth.abs() <= NEARLY_ZERO {
                    // The circles become one circle: an edge at its radius, if it pads.
                    if spread == Spread::Pad && end_radius > NEARLY_ZERO {
                        return Some(Geometry::Edge(radial(start, end_radius, 1.0, 0.0)));
                    }
                    return Some(degenerate());
                }
                if start_radius <= NEARLY_ZERO {
                    return Some(Geometry::Field(radial(start, end_radius, 1.0, 0.0)));
                }
                // Circles around one center: t = (distance - start radius) / growth.
                let field = radial(start, growth.abs(), growth.signum(), -start_radius / growth);
                return Some(Geometry::Field(field));
            }
            // In units of the distance between the centers. The parameters are the start radius, the growth of the
            // radius per unit of t, and 1 - growth^2, the coefficient of t^2 in the equation of the circle through
            // a point. See gradient.wgsl.
            let start_radius = start_radius / distance;
            let growth = growth / distance;
            Some(Geometry::Field(Field {
                kind: Kind::Conical,
                map: to_unit_segment(start, direction),
                params: [start_radius, growth, 1.0 - growth * growth, 0.0],
            }))
        }
        GradientShape::Conic {
            center,
            start_angle,
            end_angle,
        } => {
            let center = to_f64(center)?;
            let (start_angle, end_angle) = (f64::from(start_angle), f64::from(end_angle));
            if !(start_angle.is_finite() && end_angle.is_finite()) || start_angle > end_angle {
                return None;
            }
            let translation = [[1.0, 0.0, -center[0]], [0.0, 1.0, -center[1]]];
            if end_angle - start_angle <= NEARLY_ZERO {
                // The first color from angle 0 to the end angle, then the last color, if it pads.
                if spread == Spread::Pad && end_angle > NEARLY_ZERO {
                    return Some(Geometry::Edge(Field {
                        kind: Kind::Conic,
                        map: translation,
                        params: [0.0, 360.0 / end_angle, 0.0, 0.0],
                    }));
                }
                return Some(degenerate());
            }
            Some(Geometry::Field(Field {
                kind: Kind::Conic,
                map: translation,
                params: [-start_angle / 360.0, 360.0 / (end_angle - start_angle), 0.0, 0.0],
            }))
        }
    }
}

fn to_f64(point: Point) -> Option<[f64; 2]> {
    (point.x.is_finite() && point.y.is_finite()).then_some([f64::from(point.x), f64::from(point.y)])
}

/// The map that moves `start` to (0, 0) and `start + direction` to (1, 0), with no shear.
fn to_unit_segment(start: [f64; 2], direction: [f64; 2]) -> Affine {
    let [dx, dy] = direction;
    let length_squared = dx * dx + dy * dy;
    let rows = [[dx, dy], [-dy, dx]];
    rows.map(|[a, b]| {
        let (a, b) = (a / length_squared, b / length_squared);
        [a, b, -(a * start[0] + b * start[1])]
    })
}

/// A field where t = distance from the center / `unit` * scale + bias.
fn radial(center: [f64; 2], unit: f64, scale: f64, bias: f64) -> Field {
    Field {
        kind: Kind::Radial,
        map: [
            [1.0 / unit, 0.0, -center[0] / unit],
            [0.0, 1.0 / unit, -center[1] / unit],
        ],
        params: [scale, bias, 0.0, 0.0],
    }
}

/// The map that applies `second` after `first`.
fn compose(second: &Affine, first: &Affine) -> Affine {
    second.map(|row| {
        [
            row[0] * first[0][0] + row[1] * first[1][0],
            row[0] * first[0][1] + row[1] * first[1][1],
            row[0] * first[0][2] + row[1] * first[1][2] + row[2],
        ]
    })
}

struct Knot {
    position: f32,
    color: [f32; 4],
}

/// The two ends of the interval between two stops, in the interpolation space, ready to be mixed linearly.
struct Interval {
    from: [f64; 4],
    to: [f64; 4],
}

/// Turns stops into knots for an interpolation.
struct Ramp {
    space: InterpolationColorSpace,
    hue_method: HueInterpolation,
    hue_index: Option<usize>,
    premultiplied: bool,
    linear_light: bool,
}

impl Ramp {
    fn new(interpolation: Interpolation, linear_light: bool) -> Self {
        Self {
            space: interpolation.color_space,
            hue_method: interpolation.hue,
            hue_index: color_space::hue_index(interpolation.color_space),
            premultiplied: interpolation.premultiplied,
            linear_light,
        }
    }

    /// Returns true if mixing two knots linearly gives the exact colors, so that the stops are the knots. The knots
    /// hold premultiplied colors if the interpolation is premultiplied, and colors that the shader premultiplies
    /// after mixing if it is not.
    fn is_linear(&self) -> bool {
        self.space == InterpolationColorSpace::Srgb && !self.linear_light
    }

    /// Returns None if the gradient needs more than `MAX_KNOTS` knots.
    fn knots(&self, stops: &[Stop]) -> Option<Vec<Knot>> {
        let mut knots = Vec::with_capacity(stops.len());
        for (index, pair) in stops.windows(2).enumerate() {
            let interval = self.interval(&pair[0], &pair[1]);
            if index == 0 {
                knots.push(self.knot(&interval, 0.0, pair[0].position, 0.0));
            }
            let (from, to) = (pair[0].position, pair[1].position);
            if from < to && !self.is_linear() {
                let start = self.color(&interval, 0.0);
                let end = self.color(&interval, 1.0);
                let mut part = Part {
                    ramp: self,
                    interval: &interval,
                    from,
                    to,
                    knots: &mut knots,
                };
                part.subdivide((0.0, start), (1.0, end), 0);
            } else {
                knots.push(self.knot(&interval, 1.0, from, to));
            }
            if knots.len() > MAX_KNOTS {
                return None;
            }
        }
        // Of three or more knots at one position, only the first and the last are ever mixed.
        let mut kept: Vec<Knot> = Vec::with_capacity(knots.len());
        for knot in knots {
            let length = kept.len();
            if length >= 2 && kept[length - 1].position == knot.position && kept[length - 2].position == knot.position {
                kept[length - 1] = knot;
            } else {
                kept.push(knot);
            }
        }
        Some(kept)
    }

    fn knot(&self, interval: &Interval, u: f64, from: f32, to: f32) -> Knot {
        Knot {
            position: position_between(from, to, u),
            color: self.color(interval, u).map(|value| value as f32),
        }
    }

    fn interval(&self, from: &Stop, to: &Stop) -> Interval {
        let convert = |stop: &Stop| {
            let [red, green, blue, _] = stop.color;
            color_space::from_srgb(self.space, [red, green, blue])
        };
        let (mut start, mut end) = (convert(from), convert(to));
        if let Some(hue) = self.hue_index {
            // A powerless hue takes the hue of the other end, so that a gray mixes with a color in that color's hue.
            let start_powerless = color_space::hue_is_powerless(self.space, start);
            let end_powerless = color_space::hue_is_powerless(self.space, end);
            if start_powerless && !end_powerless {
                start[hue] = end[hue];
            } else if end_powerless && !start_powerless {
                end[hue] = start[hue];
            }
            fix_hues(&mut start[hue], &mut end[hue], self.hue_method);
        }
        Interval {
            from: self.premultiply([start[0], start[1], start[2], from.color[3]]),
            to: self.premultiply([end[0], end[1], end[2], to.color[3]]),
        }
    }

    fn premultiply(&self, color: [f64; 4]) -> [f64; 4] {
        if !self.premultiplied {
            return color;
        }
        let alpha = color[3];
        std::array::from_fn(|i| {
            if i == 3 || Some(i) == self.hue_index {
                color[i]
            } else {
                color[i] * alpha
            }
        })
    }

    /// The color at `u` from 0 to 1 between the ends of the interval, in the form that the knots hold.
    fn color(&self, interval: &Interval, u: f64) -> [f64; 4] {
        let mixed: [f64; 4] = std::array::from_fn(|i| interval.from[i] + (interval.to[i] - interval.from[i]) * u);
        let alpha = mixed[3];
        let mut components = [mixed[0], mixed[1], mixed[2]];
        if self.premultiplied {
            for (i, component) in components.iter_mut().enumerate() {
                if Some(i) != self.hue_index {
                    *component = if alpha > 0.0 { *component / alpha } else { 0.0 };
                }
            }
        }
        let rgb = color_space::to_srgb(self.space, components);
        self.output(rgb, alpha)
    }

    /// Encodes the channel if the colors are linear-light, and clips it to 0 to 1.
    fn encoded(&self, channel: f64) -> f64 {
        let channel = if self.linear_light {
            color_space::linear_to_srgb(channel)
        } else {
            channel
        };
        channel.clamp(0.0, 1.0)
    }

    /// Encodes and clips the color, and premultiplies it if the knots are premultiplied.
    fn output(&self, rgb: [f64; 3], alpha: f64) -> [f64; 4] {
        let scale = if self.premultiplied { alpha } else { 1.0 };
        let [red, green, blue] = rgb.map(|channel| self.encoded(channel) * scale);
        [red, green, blue, alpha]
    }

    /// A color that the gradient has everywhere, premultiplied and then rounded to 8 bits per channel. For a color of
    /// 8-bit channels, this is the premultiplied color of a solid fill.
    fn solid(&self, color: [f64; 4]) -> [f32; 4] {
        let alpha = color[3].clamp(0.0, 1.0);
        let level = |value: f64| ((value * 255.0).round() / 255.0) as f32;
        let [red, green, blue] = [color[0], color[1], color[2]].map(|channel| level(self.encoded(channel) * alpha));
        [red, green, blue, level(alpha)]
    }
}

/// The interval from `from` to `to` (as positions in the gradient) while it is split into parts.
struct Part<'a> {
    ramp: &'a Ramp,
    interval: &'a Interval,
    from: f32,
    to: f32,
    knots: &'a mut Vec<Knot>,
}

impl Part<'_> {
    /// Adds the knots after `start` up to and with `end`. Each pair is (u, color). A part is split in half while the
    /// chord between its ends is too far from the curve at a quarter, the middle or three quarters of it.
    fn subdivide(&mut self, start: (f64, [f64; 4]), end: (f64, [f64; 4]), depth: u32) {
        let (u0, c0) = start;
        let (u1, c1) = end;
        let at = |fraction: f64| self.ramp.color(self.interval, u0 + (u1 - u0) * fraction);
        let middle = at(0.5);
        let error = [(0.25, at(0.25)), (0.5, middle), (0.75, at(0.75))]
            .iter()
            .flat_map(|(fraction, exact)| (0..4).map(move |i| (exact[i] - (c0[i] + (c1[i] - c0[i]) * fraction)).abs()))
            .fold(0.0, f64::max);
        if error > KNOT_TOLERANCE && depth < MAX_SUBDIVISION_DEPTH && self.knots.len() <= MAX_KNOTS {
            let middle = ((u0 + u1) / 2.0, middle);
            self.subdivide(start, middle, depth + 1);
            self.subdivide(middle, end, depth + 1);
            return;
        }
        self.knots.push(Knot {
            position: position_between(self.from, self.to, u1),
            color: c1.map(|value| value as f32),
        });
    }
}

fn position_between(from: f32, to: f32, u: f64) -> f32 {
    (f64::from(from) + (f64::from(to) - f64::from(from)) * u) as f32
}

/// Moves one of two hues by 360 degrees, so that mixing them goes the way that the method asks for.
fn fix_hues(start: &mut f64, end: &mut f64, method: HueInterpolation) {
    let delta = *end - *start;
    match method {
        HueInterpolation::Shorter => {
            if delta > 180.0 {
                *start += 360.0;
            } else if delta < -180.0 {
                *end += 360.0;
            }
        }
        HueInterpolation::Longer => {
            if 0.0 < delta && delta < 180.0 {
                *start += 360.0;
            } else if -180.0 < delta && delta <= 0.0 {
                *end += 360.0;
            }
        }
        HueInterpolation::Increasing => {
            if delta < 0.0 {
                *end += 360.0;
            }
        }
        HueInterpolation::Decreasing => {
            if delta > 0.0 {
                *start += 360.0;
            }
        }
    }
}
