/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The gradients of the GPU painter, as the Skia player draws them, see DisplayListPlayerSkia.cpp:
//!
//! - PaintLinearGradient: a rect without antialiasing. Under a matrix that scales by positive factors and translates,
//!   its edges are rounded to whole pixels, halves up. The line of the gradient goes through the middle of the rect,
//!   turned by the angle of the command, from the first stop, as long as the repeat length.
//! - PaintRadialGradient: an antialiased rect. The circle of the gradient has the height of the size of the command as
//!   its radius, and is stretched along x by the width of the size over its height.
//! - PaintConicGradient: an antialiased rect. The gradient turns from the start angle less 90 degrees, and always
//!   repeats.
//!
//!   These three mix the colors premultiplied, in the color space and with the hue method of the command, and dither.
//!   The color spaces that the player does not know are mixed in Oklab, as the player mixes them.
//! - FillPath and StrokePath with a linear or radial paint style: the coverage that a path in a color gets, see
//!   shape_draws.rs, with a linear or a two-point conical gradient in the space of the bounds of the path, times the
//!   opacity of the command. They mix the colors without premultiplication, in sRGB or in linear light, and do not
//!   dither. A pattern paint style is drawn by Skia.
//!
//! The renderer makes the knots of a gradient once, which can take long, see gradient.rs of the renderer. So a cache
//! keeps each gradient that was made with the identity transform, keyed on all else that makes it, and each draw
//! places it under its own transform, see `Gradient::with_transform()`. A CSS gradient is made relative to the corner
//! of its rect, so that boxes of one size with the same gradient share one.

use crate::surfaces::gpu_painter::LeafFallback;
use crate::surfaces::native_clips::affine_of;
use crate::surfaces::shape_draws::{PatternPaint, ShapeContext, ShapePaint, Shapes, blend_mode_of_operator, fill_rect};
use compositor_renderer::{
    AffineTransform, Color as GpuColor, ColorStop, Gradient, GradientDescription, GradientShape, HueInterpolation,
    Interpolation, InterpolationColorSpace, Point, Spread, Texture,
};
use libcompositing_rust::display_list::commands::{
    Canvas2DPaint, Canvas2DPaintKind, DisplayListDataSpan, DisplayListGradientColorStops,
    DisplayListGradientSpreadMethod, DisplayListPaintStyle, DisplayListPaintStyleType, PaintConicGradient,
    PaintLinearGradient, PaintRadialGradient,
};
use libgfx_rust::{
    Color, FloatMatrix4x4, FloatRect, GradientInterpolationMethod, GradientInterpolationType, HueInterpolationMethod,
    IntRect, InterpolationColorSpace as SvgColorSpace, PolarColorSpace, RectangularColorSpace,
};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// The bytes of the data of the gradients that the cache holds at most. Over the budget, the gradients used least
/// recently go first, until it holds three quarters of the budget.
const CACHE_BUDGET_BYTES: usize = 4 << 20;

/// The size of a texel of the data of a gradient, see gradient.wgsl of the renderer.
const TEXEL_BYTES: usize = 16;

/// An affine map (a, b, c, d, e, f): x' = a * x + c * y + e, y' = b * x + d * y + f.
type Affine = [f64; 6];

/// The map that applies `second` after `first`.
fn concat(second: Affine, first: Affine) -> Affine {
    let [a, b, c, d, e, f] = second;
    let [a1, b1, c1, d1, e1, f1] = first;
    [
        a * a1 + c * b1,
        b * a1 + d * b1,
        a * c1 + c * d1,
        b * c1 + d * d1,
        a * e1 + c * f1 + e,
        b * e1 + d * f1 + f,
    ]
}

fn translation(x: f64, y: f64) -> Affine {
    [1.0, 0.0, 0.0, 1.0, x, y]
}

/// A turn by the degrees about a point, as Skia's setRotate() makes it: in floats, with a sine or cosine below 1/4096
/// taken as 0.
fn rotation(degrees: f32, x: f32, y: f32) -> Affine {
    let (sin, cos) = ak::math::sincos(degrees * (std::f32::consts::PI / 180.0));
    let snap = |value: f32| if value.abs() <= 1.0 / 4096.0 { 0.0 } else { value };
    let (sin, cos) = (snap(sin), snap(cos));
    [
        f64::from(cos),
        f64::from(sin),
        f64::from(-sin),
        f64::from(cos),
        f64::from(sin * y + (1.0 - cos) * x),
        f64::from(-sin * x + (1.0 - cos) * y),
    ]
}

/// What a shape command fills with.
pub enum Fill {
    Color(Color),
    Gradient(GradientFill),
    Pattern(PatternFill),
}

/// The raster of the tile of a pattern, and where its texels lie in the local space of a command.
pub struct PatternFill {
    texture: Texture,
    to_local: Affine,
    opacity: f32,
    /// Whether the copies of the raster repeat along x and along y. Without a repeat, there is one copy on that axis.
    repeat_x: bool,
    repeat_y: bool,
}

/// A gradient that the cache made with the identity transform, and where it lies in the local space of a command.
pub struct GradientFill {
    gradient: Rc<Gradient>,
    to_local: Affine,
    opacity: f32,
}

impl Fill {
    /// What the paint multiplies its colors by: the opacity of a gradient paint style, else 1.
    pub fn opacity(&self) -> f32 {
        match self {
            Self::Color(_) => 1.0,
            Self::Gradient(gradient) => gradient.opacity,
            Self::Pattern(pattern) => pattern.opacity,
        }
    }

    /// Whether a draw with the fill and the blend mode changes nothing.
    pub fn draws_nothing(&self, blend_mode: compositor_renderer::BlendMode) -> bool {
        let source_over = blend_mode == compositor_renderer::BlendMode::SourceOver;
        match self {
            Self::Color(color) => color.alpha() == 0 && source_over,
            Self::Gradient(gradient) => (gradient.opacity.is_nan() || gradient.opacity <= 0.0) && source_over,
            Self::Pattern(pattern) => (pattern.opacity.is_nan() || pattern.opacity <= 0.0) && source_over,
        }
    }

    /// The same fill for a draw whose local space `local_to_command` maps to the space of the command. None where that
    /// map cannot be inverted.
    pub fn in_local_space(&self, local_to_command: libgfx_rust::AffineTransform) -> Option<Self> {
        let inverse = || {
            let [a, b, c, d, e, f] = local_to_command.values.map(f64::from);
            let determinant = a * d - b * c;
            let inverse = [
                d / determinant,
                -b / determinant,
                -c / determinant,
                a / determinant,
                (c * f - d * e) / determinant,
                (b * e - a * f) / determinant,
            ];
            (determinant != 0.0 && inverse.iter().all(|value| value.is_finite())).then_some(inverse)
        };
        Some(match self {
            Self::Color(color) => Self::Color(*color),
            Self::Gradient(fill) => Self::Gradient(GradientFill {
                gradient: fill.gradient.clone(),
                to_local: concat(inverse()?, fill.to_local),
                opacity: fill.opacity,
            }),
            Self::Pattern(fill) => Self::Pattern(PatternFill {
                texture: fill.texture.clone(),
                to_local: concat(inverse()?, fill.to_local),
                opacity: fill.opacity,
                repeat_x: fill.repeat_x,
                repeat_y: fill.repeat_y,
            }),
        })
    }

    /// The paint of a draw whose local space is that of the command, or pixels of the target where `matrix` maps the
    /// command to them. A gradient takes no perspective. A dither starts at `dither_origin`, see
    /// `Gradient::with_transform()`.
    pub(super) fn paint(
        &self,
        gradients: &mut GradientCache,
        dither_origin: [i32; 2],
        matrix: Option<&FloatMatrix4x4>,
    ) -> Result<ShapePaint, LeafFallback> {
        let fill = match self {
            Self::Color(color) => return Ok(ShapePaint::Color(GpuColor::from_argb(color.0))),
            Self::Gradient(fill) => fill,
            Self::Pattern(pattern) => {
                let to_draw = match matrix {
                    None => pattern.to_local,
                    Some(matrix) => {
                        let m = affine_of(matrix).ok_or(LeafFallback::Perspective)?;
                        concat([m.a, m.b, m.c, m.d, m.e, m.f].map(f64::from), pattern.to_local)
                    }
                };
                let [a, b, c, d, e, f] = to_draw.map(|value| value as f32);
                return Ok(ShapePaint::Pattern(Rc::new(PatternPaint {
                    texture: pattern.texture.clone(),
                    transform: AffineTransform { a, b, c, d, e, f },
                    repeat_x: pattern.repeat_x,
                    repeat_y: pattern.repeat_y,
                })));
            }
        };
        let to_draw = match matrix {
            None => fill.to_local,
            Some(matrix) => {
                let m = affine_of(matrix).ok_or(LeafFallback::GradientPerspective)?;
                let to_pixels = [m.a, m.b, m.c, m.d, m.e, m.f].map(f64::from);
                concat(to_pixels, fill.to_local)
            }
        };
        Ok(ShapePaint::Gradient(gradients.place(
            &fill.gradient,
            to_draw,
            dither_origin,
        )))
    }
}

/// What the cache did.
#[derive(Clone, Copy, Debug, Default)]
pub struct GradientCounters {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    /// The bytes of the data of the gradients that were made, and the time it took.
    pub made_bytes: u64,
    pub making: Duration,
    /// Gradients placed under the transform of a draw, and the bytes of the data they copied.
    pub placements: u64,
    pub placed_bytes: u64,
}

impl GradientCounters {
    pub fn add(&mut self, other: &Self) {
        self.hits += other.hits;
        self.misses += other.misses;
        self.evictions += other.evictions;
        self.made_bytes += other.made_bytes;
        self.making += other.making;
        self.placements += other.placements;
        self.placed_bytes += other.placed_bytes;
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"hits\":{},\"misses\":{},\"evictions\":{},\"made_bytes\":{},\"making_us\":{},\"placements\":{},\
             \"placed_bytes\":{}}}",
            self.hits,
            self.misses,
            self.evictions,
            self.made_bytes,
            self.making.as_micros(),
            self.placements,
            self.placed_bytes
        )
    }
}

struct Entry {
    gradient: Rc<Gradient>,
    last_use: u64,
    bytes: usize,
}

/// The gradients made with the identity transform, by all else that makes them.
#[derive(Default)]
pub struct GradientCache {
    entries: HashMap<Vec<u8>, Entry>,
    bytes: usize,
    uses: u64,
    pub counters: GradientCounters,
}

impl GradientCache {
    fn gradient(&mut self, spec: &Spec) -> Rc<Gradient> {
        let key = spec.key();
        self.uses += 1;
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_use = self.uses;
            self.counters.hits += 1;
            return entry.gradient.clone();
        }
        self.counters.misses += 1;
        let start = Instant::now();
        let gradient = Rc::new(Gradient::new(&GradientDescription {
            shape: spec.shape,
            transform: AffineTransform::IDENTITY,
            spread: spec.spread,
            stops: &spec.stops,
            interpolation: spec.interpolation,
            linear_light: spec.linear_light,
            dither: spec.dither,
        }));
        self.counters.making += start.elapsed();
        let bytes = data_texels(&gradient) * TEXEL_BYTES + key.len();
        self.counters.made_bytes += bytes as u64;
        self.bytes += bytes;
        self.entries.insert(
            key,
            Entry {
                gradient: gradient.clone(),
                last_use: self.uses,
                bytes,
            },
        );
        if self.bytes > CACHE_BUDGET_BYTES {
            self.evict();
        }
        gradient
    }

    /// The gradient under the transform of a draw.
    fn place(&mut self, gradient: &Gradient, transform: Affine, dither_origin: [i32; 2]) -> Rc<Gradient> {
        let [a, b, c, d, e, f] = transform.map(|value| value as f32);
        let placed = gradient.with_transform(AffineTransform { a, b, c, d, e, f }, dither_origin);
        self.counters.placements += 1;
        self.counters.placed_bytes += (data_texels(&placed) * TEXEL_BYTES) as u64;
        Rc::new(placed)
    }

    /// Drops the entries used least recently, until the cache holds three quarters of its budget.
    fn evict(&mut self) {
        let mut by_use: Vec<(u64, usize)> = self
            .entries
            .values()
            .map(|entry| (entry.last_use, entry.bytes))
            .collect();
        by_use.sort_unstable();
        let mut freed = 0;
        let mut oldest_kept = 0;
        for (last_use, bytes) in by_use {
            if self.bytes - freed <= CACHE_BUDGET_BYTES / 4 * 3 {
                oldest_kept = last_use;
                break;
            }
            freed += bytes;
            oldest_kept = last_use + 1;
        }
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.last_use >= oldest_kept);
        self.counters.evictions += (before - self.entries.len()) as u64;
        self.bytes = self.entries.values().map(|entry| entry.bytes).sum();
    }

    /// The entries and the bytes that the cache holds.
    pub fn usage(&self) -> (usize, usize) {
        (self.entries.len(), self.bytes)
    }

    pub fn take_counters(&mut self) -> GradientCounters {
        std::mem::take(&mut self.counters)
    }
}

/// The texels that the data of the gradient takes in the data texture of a draw list: a header, the positions of the
/// knots four to a texel, and their colors.
pub fn data_texels(gradient: &Gradient) -> usize {
    match gradient.knot_count() {
        0 => 0,
        knots => 3 + knots.div_ceil(4) + knots,
    }
}

/// All that makes a gradient but its transform.
struct Spec {
    shape: GradientShape,
    spread: Spread,
    stops: Vec<ColorStop>,
    interpolation: Interpolation,
    linear_light: bool,
    dither: bool,
}

impl Spec {
    fn key(&self) -> Vec<u8> {
        let mut key = Vec::with_capacity(48 + self.stops.len() * 8);
        let floats = |key: &mut Vec<u8>, values: &[f32]| {
            for value in values {
                key.extend_from_slice(&value.to_bits().to_le_bytes());
            }
        };
        match self.shape {
            GradientShape::Linear { start, end } => {
                key.push(0);
                floats(&mut key, &[start.x, start.y, end.x, end.y]);
            }
            GradientShape::Radial { center, radius } => {
                key.push(1);
                floats(&mut key, &[center.x, center.y, radius]);
            }
            GradientShape::TwoPointConical {
                start_center,
                start_radius,
                end_center,
                end_radius,
            } => {
                key.push(2);
                floats(
                    &mut key,
                    &[
                        start_center.x,
                        start_center.y,
                        start_radius,
                        end_center.x,
                        end_center.y,
                        end_radius,
                    ],
                );
            }
            GradientShape::Conic {
                center,
                start_angle,
                end_angle,
            } => {
                key.push(3);
                floats(&mut key, &[center.x, center.y, start_angle, end_angle]);
            }
        }
        let interpolation = self.interpolation;
        key.extend_from_slice(&[
            self.spread as u8,
            interpolation.color_space as u8,
            interpolation.hue as u8,
            u8::from(interpolation.premultiplied),
            u8::from(self.linear_light),
            u8::from(self.dither),
        ]);
        for stop in &self.stops {
            floats(&mut key, &[stop.position]);
            let color = stop.color;
            key.extend_from_slice(&[color.red, color.green, color.blue, color.alpha]);
        }
        key
    }
}

/// The stops of a command: as many colors as positions, at least one.
fn stops_of(payload: &[u8], stops: DisplayListGradientColorStops) -> Result<Vec<ColorStop>, LeafFallback> {
    let span = |span: DisplayListDataSpan| {
        let start = span.offset as usize;
        payload
            .get(start..start + span.size as usize)
            .ok_or(LeafFallback::Shape)
    };
    let colors = span(stops.colors)?.as_chunks::<4>().0;
    let positions = span(stops.positions)?.as_chunks::<4>().0;
    if colors.is_empty() || colors.len() != positions.len() {
        return Err(LeafFallback::Shape);
    }
    Ok(colors
        .iter()
        .zip(positions)
        .map(|(color, position)| {
            ColorStop::new(
                f32::from_ne_bytes(*position),
                GpuColor::from_argb(u32::from_ne_bytes(*color)),
            )
        })
        .collect())
}

/// The interpolation of a CSS gradient, as the player asks Skia for it. Skia has no space for XYZ.
fn css_interpolation(method: GradientInterpolationMethod) -> Result<Interpolation, LeafFallback> {
    use InterpolationColorSpace as Space;
    let (color_space, hue) = match method.interpolation_type {
        GradientInterpolationType::Rectangular => {
            let space = match method.rectangular_color_space {
                RectangularColorSpace::Srgb => Space::Srgb,
                RectangularColorSpace::SrgbLinear => Space::SrgbLinear,
                RectangularColorSpace::DisplayP3 => Space::DisplayP3,
                RectangularColorSpace::A98Rgb => Space::A98Rgb,
                RectangularColorSpace::ProphotoRgb => Space::ProphotoRgb,
                RectangularColorSpace::Rec2020 => Space::Rec2020,
                RectangularColorSpace::Lab => Space::Lab,
                RectangularColorSpace::Oklab
                | RectangularColorSpace::DisplayP3Linear
                | RectangularColorSpace::XyzD50
                | RectangularColorSpace::XyzD65 => Space::Oklab,
                RectangularColorSpace::Xyz => return Err(LeafFallback::GradientColorSpace),
            };
            (space, HueInterpolation::Shorter)
        }
        GradientInterpolationType::Polar => {
            let space = match method.polar_color_space {
                PolarColorSpace::Hsl => Space::Hsl,
                PolarColorSpace::Hwb => Space::Hwb,
                PolarColorSpace::Lch => Space::Lch,
                PolarColorSpace::Oklch => Space::Oklch,
            };
            let hue = match method.hue_interpolation_method {
                HueInterpolationMethod::Shorter => HueInterpolation::Shorter,
                HueInterpolationMethod::Longer => HueInterpolation::Longer,
                HueInterpolationMethod::Increasing => HueInterpolation::Increasing,
                HueInterpolationMethod::Decreasing => HueInterpolation::Decreasing,
            };
            (space, hue)
        }
    };
    Ok(Interpolation {
        color_space,
        hue,
        premultiplied: true,
    })
}

/// The fill of a CSS gradient whose shape is relative to the corner of the rect, under `to_rect`, which maps that
/// space to the space of the rect at the corner.
fn css_fill(
    gradients: &mut GradientCache,
    shape: GradientShape,
    spread: Spread,
    stops: Vec<ColorStop>,
    interpolation: Interpolation,
    to_local: Affine,
) -> Fill {
    // An opaque gradient of one color is that color: Skia's dither keeps its levels, which a dither on the GPU does
    // not always do, as it can round half a level the other way.
    let first = stops[0].color;
    if first.alpha == 255 && stops.iter().all(|stop| stop.color == first) {
        return Fill::Color(Color::from_rgba(first.red, first.green, first.blue, first.alpha));
    }
    let gradient = gradients.gradient(&Spec {
        shape,
        spread,
        stops,
        interpolation,
        linear_light: false,
        dither: true,
    });
    Fill::Gradient(GradientFill {
        gradient,
        to_local,
        opacity: 1.0,
    })
}

fn css_spread(stops: DisplayListGradientColorStops) -> Spread {
    if stops.repeating { Spread::Repeat } else { Spread::Pad }
}

fn point(x: f64, y: f64) -> Point {
    Point::new(x as f32, y as f32)
}

pub(super) fn linear(
    context: &mut ShapeContext<'_>,
    command: &PaintLinearGradient,
    payload: &[u8],
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let rect = command.gradient_rect;
    if rect.width <= 0 || rect.height <= 0 {
        return Ok(());
    }
    let stops = stops_of(payload, command.color_stops)?;
    let interpolation = css_interpolation(command.interpolation_method)?;
    // As calculate_gradient_length() and the player compute them, in floats.
    let (x, y, width, height) = (rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32);
    let (sin, cos) = ak::math::sincos((90.0 - command.gradient_angle) * std::f32::consts::PI / 180.0);
    let length = (height * sin).abs() + (width * cos).abs();
    let center = (x + width / 2.0, y + height / 2.0);
    let start_y = center.1 + (0.5 - command.first_stop_position) * length;
    let end_y = start_y + command.repeat_length * -length;
    let (x, y) = (f64::from(x), f64::from(y));
    let shape = GradientShape::Linear {
        start: point(f64::from(center.0) - x, f64::from(start_y) - y),
        end: point(f64::from(center.0) - x, f64::from(end_y) - y),
    };
    let to_local = concat(rotation(command.gradient_angle, center.0, center.1), translation(x, y));
    let fill = css_fill(
        context.gradients,
        shape,
        css_spread(command.color_stops),
        stops,
        interpolation,
        to_local,
    );
    let blend_mode = blend_mode_of_operator(command.compositing_and_blending_operator);
    fill_rect(context, to_float_rect(rect), &fill, blend_mode, false, out)
}

pub(super) fn radial(
    context: &mut ShapeContext<'_>,
    command: &PaintRadialGradient,
    payload: &[u8],
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let rect = command.rect;
    if rect.width <= 0 || rect.height <= 0 {
        return Ok(());
    }
    // Skia was measured to fill the rect with the last color where the circle has no radius, as for a height of 0 with
    // any width. Where only the width is 0, the player stretches the circle along x by 0, and Skia fills the rect with
    // opaque black, the color of a paint without a shader. A repeating gradient without a radius was not measured.
    let stops = stops_of(payload, command.color_stops)?;
    if command.size.width <= 0 || command.size.height <= 0 {
        let color = if command.size.height <= 0 {
            if command.color_stops.repeating {
                return Err(LeafFallback::GradientDegenerate);
            }
            let last = stops[stops.len() - 1].color;
            Color::from_rgba(last.red, last.green, last.blue, last.alpha)
        } else {
            Color::from_rgba(0, 0, 0, 255)
        };
        let blend_mode = blend_mode_of_operator(command.compositing_and_blending_operator);
        return fill_rect(context, to_float_rect(rect), &Fill::Color(color), blend_mode, true, out);
    }
    let interpolation = css_interpolation(command.interpolation_method)?;
    let center = ((command.center.x + rect.x) as f32, (command.center.y + rect.y) as f32);
    let (width, height) = (command.size.width as f32, command.size.height as f32);
    let stretch = width / height;
    let stretch = if stretch.is_infinite() { 1.0 } else { stretch };
    // A scale by the stretch along x about the center, as Skia's setScale() makes it.
    let scale = [
        f64::from(stretch),
        0.0,
        0.0,
        1.0,
        f64::from(center.0 - stretch * center.0),
        0.0,
    ];
    let shape = GradientShape::Radial {
        center: Point::new(command.center.x as f32, command.center.y as f32),
        radius: height,
    };
    let to_local = concat(scale, translation(f64::from(rect.x), f64::from(rect.y)));
    let fill = css_fill(
        context.gradients,
        shape,
        css_spread(command.color_stops),
        stops,
        interpolation,
        to_local,
    );
    let blend_mode = blend_mode_of_operator(command.compositing_and_blending_operator);
    fill_rect(context, to_float_rect(rect), &fill, blend_mode, true, out)
}

pub(super) fn conic(
    context: &mut ShapeContext<'_>,
    command: &PaintConicGradient,
    payload: &[u8],
    out: &mut Shapes,
) -> Result<(), LeafFallback> {
    let rect = command.rect;
    if rect.width <= 0 || rect.height <= 0 {
        return Ok(());
    }
    // Skia's sweep of no angle was not measured.
    if command.repeat_length.is_nan() || command.repeat_length <= 0.0 || !command.first_stop_position.is_finite() {
        return Err(LeafFallback::GradientDegenerate);
    }
    let stops = stops_of(payload, command.color_stops)?;
    let interpolation = css_interpolation(command.interpolation_method)?;
    let center = (
        (command.position.x + rect.x) as f32,
        (command.position.y + rect.y) as f32,
    );
    let shape = GradientShape::Conic {
        center: Point::new(command.position.x as f32, command.position.y as f32),
        start_angle: command.first_stop_position * 360.0,
        end_angle: (command.first_stop_position + command.repeat_length) * 360.0,
    };
    let to_local = concat(
        rotation(-90.0 + command.start_angle, center.0, center.1),
        translation(f64::from(rect.x), f64::from(rect.y)),
    );
    let fill = css_fill(context.gradients, shape, Spread::Repeat, stops, interpolation, to_local);
    let blend_mode = blend_mode_of_operator(command.compositing_and_blending_operator);
    fill_rect(context, to_float_rect(rect), &fill, blend_mode, true, out)
}

/// The fill of a path whose paint style is a gradient, in the space of the bounds of the path.
pub(super) fn fill_of_paint_style(
    gradients: &mut GradientCache,
    style: &DisplayListPaintStyle,
    bounds: FloatRect,
    opacity: f32,
    payload: &[u8],
) -> Result<Fill, LeafFallback> {
    let shape = match style.paint_style_type {
        DisplayListPaintStyleType::LinearGradient => GradientShape::Linear {
            start: Point::new(style.linear_gradient_start_point.x, style.linear_gradient_start_point.y),
            end: Point::new(style.linear_gradient_end_point.x, style.linear_gradient_end_point.y),
        },
        DisplayListPaintStyleType::RadialGradient => GradientShape::TwoPointConical {
            start_center: Point::new(
                style.radial_gradient_start_center.x,
                style.radial_gradient_start_center.y,
            ),
            start_radius: style.radial_gradient_start_radius,
            end_center: Point::new(style.radial_gradient_end_center.x, style.radial_gradient_end_center.y),
            end_radius: style.radial_gradient_end_radius,
        },
        DisplayListPaintStyleType::Pattern | DisplayListPaintStyleType::None => {
            return Err(LeafFallback::ShapePaintStyle);
        }
    };
    let gradient_style = &style.gradient;
    // NB: Skia makes no shader of a gradient without stops, and the player then fills with the paint alone: opaque
    //     black at the opacity.
    if gradient_style.color_stops.colors.size == 0 && gradient_style.color_stops.positions.size == 0 {
        if opacity.is_nan() {
            return Err(LeafFallback::Shape);
        }
        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
        return Ok(Fill::Color(Color(alpha << 24)));
    }
    let spread = match gradient_style.spread_method {
        DisplayListGradientSpreadMethod::Pad => Spread::Pad,
        DisplayListGradientSpreadMethod::Repeat => Spread::Repeat,
        DisplayListGradientSpreadMethod::Reflect => Spread::Reflect,
    };
    let stops = stops_of(payload, gradient_style.color_stops)?;
    let gradient = gradients.gradient(&Spec {
        shape,
        spread,
        stops,
        interpolation: Interpolation {
            color_space: InterpolationColorSpace::Srgb,
            hue: HueInterpolation::Shorter,
            premultiplied: false,
        },
        linear_light: gradient_style.color_space == SvgColorSpace::LinearRGB,
        dither: false,
    });
    let mut to_local = translation(f64::from(bounds.x), f64::from(bounds.y));
    if let Some(transform) = gradient_style.gradient_transform.get() {
        to_local = concat(to_local, transform.values.map(f64::from));
    }
    if opacity.is_nan() {
        return Err(LeafFallback::Shape);
    }
    let opacity = opacity.clamp(0.0, 1.0);
    Ok(Fill::Gradient(GradientFill {
        gradient,
        to_local,
        opacity,
    }))
}

/// The fill of a pattern, as the Skia player paints it: the raster of the tile maps onto the rect of the tile, under
/// the transform of the pattern, and repeats. `raster` is the raster of the tile that the GPU painted, which the replay
/// made just before the command.
pub(super) fn fill_of_pattern(
    style: &DisplayListPaintStyle,
    opacity: f32,
    raster: Option<&Texture>,
) -> Result<Fill, LeafFallback> {
    let tile = style.pattern_tile_rect;
    let scale = style.pattern_content_scale;
    let (width, height) = ((tile.width * scale.width).ceil(), (tile.height * scale.height).ceil());
    if opacity.is_nan() {
        return Err(LeafFallback::Shape);
    }
    // NB: The player gives Skia a paint without a shader for a tile without pixels, which fills with opaque black at the
    //     opacity.
    if !(width >= 1.0 && height >= 1.0) {
        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
        return Ok(Fill::Color(Color(alpha << 24)));
    }
    let raster = raster.ok_or(LeafFallback::TileRasterInSkia)?;
    let texels_to_tile = [
        f64::from(tile.width / width),
        0.0,
        0.0,
        f64::from(tile.height / height),
        f64::from(tile.x),
        f64::from(tile.y),
    ];
    let to_local = match style.pattern_transform.get() {
        Some(transform) => concat(transform.values.map(f64::from), texels_to_tile),
        None => texels_to_tile,
    };
    if !to_local.iter().all(|value| value.is_finite()) {
        return Err(LeafFallback::Shape);
    }
    Ok(Fill::Pattern(PatternFill {
        texture: raster.clone(),
        to_local,
        opacity: opacity.clamp(0.0, 1.0),
        repeat_x: true,
        repeat_y: true,
    }))
}

/// The fill of the paint of a 2D canvas draw that is a gradient or a pattern, as the Skia player paints it, in the
/// coordinates of the draw, with the global alpha as its opacity:
/// - A gradient pads its end colors, mixes the colors without premultiplication in sRGB, and does not dither. A linear
///   gradient whose points are the same, a radial gradient whose circles are the same, and a gradient without stops
///   paint nothing. A conic gradient is a sweep from 0 to 360 degrees, turned to its start angle as Skia's setRotate()
///   turns it.
/// - A pattern repeats or not on each axis, filters linearly, and maps its texels through its transform. `pattern` is
///   the texture of its image, None where it has none, which paints the default color of a paint: opaque black.
pub(super) fn canvas_fill(
    gradients: &mut GradientCache,
    paint: &Canvas2DPaint,
    payload: &[u8],
    global_alpha: f32,
    pattern: Option<&Texture>,
) -> Result<Fill, LeafFallback> {
    if global_alpha.is_nan() {
        return Err(LeafFallback::Shape);
    }
    let opacity = global_alpha.clamp(0.0, 1.0);
    let transparent = Fill::Color(Color(0));
    let point = |point: libgfx_rust::FloatPoint| Point::new(point.x, point.y);
    let (shape, to_local) = match paint.kind {
        Canvas2DPaintKind::Color => return Err(LeafFallback::Shape),
        Canvas2DPaintKind::Pattern => {
            let Some(texture) = pattern else {
                let alpha = (opacity * 255.0).round() as u32;
                return Ok(Fill::Color(Color(alpha << 24)));
            };
            let to_local = paint
                .pattern_transform
                .get()
                .map_or(IDENTITY, |transform| transform.values.map(f64::from));
            if !to_local.iter().all(|value| value.is_finite()) {
                return Err(LeafFallback::Shape);
            }
            use libcompositing_rust::display_list::commands::Canvas2DPatternRepetition as Repetition;
            let repetition = paint.pattern_repetition;
            return Ok(Fill::Pattern(PatternFill {
                texture: texture.clone(),
                to_local,
                opacity,
                repeat_x: matches!(repetition, Repetition::Repeat | Repetition::RepeatX),
                repeat_y: matches!(repetition, Repetition::Repeat | Repetition::RepeatY),
            }));
        }
        Canvas2DPaintKind::LinearGradient => {
            if paint.start_point == paint.end_point {
                return Ok(transparent);
            }
            let shape = GradientShape::Linear {
                start: point(paint.start_point),
                end: point(paint.end_point),
            };
            (shape, IDENTITY)
        }
        Canvas2DPaintKind::RadialGradient => {
            if paint.start_point == paint.end_point && paint.start_radius == paint.end_radius {
                return Ok(transparent);
            }
            let shape = GradientShape::TwoPointConical {
                start_center: point(paint.start_point),
                start_radius: paint.start_radius,
                end_center: point(paint.end_point),
                end_radius: paint.end_radius,
            };
            (shape, IDENTITY)
        }
        Canvas2DPaintKind::ConicGradient => {
            let center = paint.start_point;
            let shape = GradientShape::Conic {
                center: point(center),
                start_angle: 0.0,
                end_angle: 360.0,
            };
            let degrees = paint.start_angle * (180.0 / std::f32::consts::PI);
            (shape, rotation(degrees, center.x, center.y))
        }
    };
    if paint.color_stops.colors.size == 0 {
        return Ok(transparent);
    }
    let stops = stops_of(payload, paint.color_stops)?;
    let gradient = gradients.gradient(&Spec {
        shape,
        spread: Spread::Pad,
        stops,
        interpolation: Interpolation {
            color_space: InterpolationColorSpace::Srgb,
            hue: HueInterpolation::Shorter,
            premultiplied: false,
        },
        linear_light: false,
        dither: false,
    });
    Ok(Fill::Gradient(GradientFill {
        gradient,
        to_local,
        opacity,
    }))
}

/// The fill of an image draw of `source` of the texture into `destination` with the opacity, as a pattern without
/// repeat, for the draws that only a shape takes. None where a side of the source has no length.
pub(super) fn image_fill(texture: &Texture, source: FloatRect, destination: FloatRect, opacity: f32) -> Option<Fill> {
    if !(source.width > 0.0 && source.height > 0.0) {
        return None;
    }
    let scale_x = f64::from(destination.width) / f64::from(source.width);
    let scale_y = f64::from(destination.height) / f64::from(source.height);
    let to_local = [
        scale_x,
        0.0,
        0.0,
        scale_y,
        f64::from(destination.x) - f64::from(source.x) * scale_x,
        f64::from(destination.y) - f64::from(source.y) * scale_y,
    ];
    to_local.iter().all(|value| value.is_finite()).then(|| {
        Fill::Pattern(PatternFill {
            texture: texture.clone(),
            to_local,
            opacity,
            repeat_x: false,
            repeat_y: false,
        })
    })
}

const IDENTITY: Affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

fn to_float_rect(rect: IntRect) -> FloatRect {
    FloatRect {
        x: rect.x as f32,
        y: rect.y as f32,
        width: rect.width as f32,
        height: rect.height as f32,
    }
}
