/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The path in device space that the strip generator takes, relative to the top-left corner of the clip rect.
//!
//! The strip generator stores points as f32, so a point far from the clip rect loses precision, and a huge curve would
//! become a huge number of lines. This keeps every point inside a guard box around the clip rect:
//! - A line that leaves the box is cut where it crosses the lines through the sides of the box, and the ends of each
//!   part are clamped into the box. Each part then lies on one side of each of these lines. A part left of the box
//!   moves onto its left side, where it crosses the same rows, and the winding of the clip pixels comes only from the
//!   rows that the lines left of them cross. A part above, below or right of the box moves to a place where it
//!   cannot change a pixel of the clip rect. The parts stay connected, because clamping moves a shared end the same
//!   way for both parts.
//! - A curve that leaves the box is cut in halves until each half is inside the box, or until all its points are
//!   on the outside of one side of the box. A curve that lies outside of one side crosses the same rows as its chord,
//!   so its chord takes its place.
//!
//! The strip generator only gets lines. Its own flattener has a fixed tolerance of 0.25 pixel, and for cubic curves it
//! can be much further off than that. So curves are flattened here: a conic or cubic curve becomes quadratic curves
//! within a quarter of the tolerance, and each quadratic curve becomes lines within the rest of it.

use crate::draw::IntRect;
use crate::path::{AffineTransform, PathElement, Point};
use vello_common::kurbo::{self, CubicBez, PathEl};

/// The default largest distance in pixels between a curve and the lines that replace it.
pub const DEFAULT_TOLERANCE: f64 = 0.1;

/// The distance in pixels from the clip rect to the sides of the guard box. An f32 value of this size has a precision
/// better than 1/1000 pixel.
const GUARD: f64 = 4096.0;
/// The most times that a curve is cut in halves. A part that still needs a cut then becomes its chord. Only a curve
/// that is far larger than the guard box can reach this.
const MAX_SPLITS: u32 = 32;

type DevicePoint = kurbo::Point;

/// A part of a curve that is not done yet. Quadratic curves and conics use the first three points.
#[derive(Clone, Copy, Debug)]
struct Piece {
    points: [DevicePoint; 4],
    weight: f64,
    splits: u32,
}

#[derive(Debug)]
pub(crate) struct DevicePath {
    pub elements: Vec<PathEl>,
    /// The largest distance in pixels between a curve and the lines that replace it.
    pub tolerance: f64,
    /// The guard box.
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    /// The parts of curves that are not done yet.
    pieces: Vec<Piece>,
}

impl Default for DevicePath {
    fn default() -> Self {
        Self {
            elements: Vec::new(),
            tolerance: DEFAULT_TOLERANCE,
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            pieces: Vec::new(),
        }
    }
}

impl DevicePath {
    /// Returns false if a value is not finite.
    pub fn build(
        &mut self,
        path: impl IntoIterator<Item = PathElement>,
        transform: &AffineTransform,
        clip: IntRect,
    ) -> bool {
        self.elements.clear();
        self.pieces.clear();
        self.left = -GUARD;
        self.top = -GUARD;
        self.right = f64::from(clip.width) + GUARD;
        self.bottom = f64::from(clip.height) + GUARD;

        let AffineTransform { a, b, c, d, e, f } = *transform;
        let [a, b, c, d, e, f] = [a, b, c, d, e, f].map(f64::from);
        if ![a, b, c, d, e, f].iter().all(|value| value.is_finite()) {
            return false;
        }
        let (e, f) = (e - f64::from(clip.x), f - f64::from(clip.y));
        let map = |point: Point| {
            let (x, y) = (f64::from(point.x), f64::from(point.y));
            (x.is_finite() && y.is_finite()).then(|| DevicePoint::new(a * x + c * y + e, b * x + d * y + f))
        };

        let mut start = DevicePoint::new(e, f);
        let mut current = start;
        self.elements.push(PathEl::MoveTo(self.clamp(start)));
        for element in path {
            match element {
                PathElement::MoveTo(point) => {
                    let Some(point) = map(point) else { return false };
                    self.line(current, start);
                    self.elements.push(PathEl::MoveTo(self.clamp(point)));
                    (start, current) = (point, point);
                }
                PathElement::LineTo(point) => {
                    let Some(point) = map(point) else { return false };
                    self.line(current, point);
                    current = point;
                }
                PathElement::QuadTo(control, point) => {
                    let (Some(control), Some(point)) = (map(control), map(point)) else {
                        return false;
                    };
                    self.curve([current, control, point, point], false, self.tolerance);
                    current = point;
                }
                PathElement::ConicTo(control, point, weight) => {
                    let (Some(control), Some(point), true) = (map(control), map(point), weight.is_finite()) else {
                        return false;
                    };
                    self.conic([current, control, point], f64::from(weight));
                    current = point;
                }
                PathElement::CubicTo(control1, control2, point) => {
                    let (Some(control1), Some(control2), Some(point)) = (map(control1), map(control2), map(point))
                    else {
                        return false;
                    };
                    self.curve([current, control1, control2, point], true, self.tolerance);
                    current = point;
                }
                PathElement::Close => {
                    self.line(current, start);
                    current = start;
                }
            }
        }
        // The strip generator also closes subpaths, but it only knows the clamped start.
        self.line(current, start);
        true
    }

    fn contains(&self, point: DevicePoint) -> bool {
        point.x >= self.left && point.x <= self.right && point.y >= self.top && point.y <= self.bottom
    }

    fn clamp(&self, point: DevicePoint) -> DevicePoint {
        DevicePoint::new(
            point.x.clamp(self.left, self.right),
            point.y.clamp(self.top, self.bottom),
        )
    }

    fn is_outside_one_side(&self, points: &[DevicePoint]) -> bool {
        points.iter().all(|point| point.x <= self.left)
            || points.iter().all(|point| point.x >= self.right)
            || points.iter().all(|point| point.y <= self.top)
            || points.iter().all(|point| point.y >= self.bottom)
    }

    /// Adds a line from the end of the last element.
    fn line(&mut self, from: DevicePoint, to: DevicePoint) {
        if from == to {
            return;
        }
        if self.contains(from) && self.contains(to) {
            self.elements.push(PathEl::LineTo(to));
            return;
        }
        let delta = to - from;
        let mut cuts = [0.0; 4];
        let mut count = 0;
        for (start, length, side) in [
            (from.x, delta.x, self.left),
            (from.x, delta.x, self.right),
            (from.y, delta.y, self.top),
            (from.y, delta.y, self.bottom),
        ] {
            // A length of zero gives an infinite or NaN parameter, which the test leaves out.
            let t = (side - start) / length;
            if t > 0.0 && t < 1.0 {
                cuts[count] = t;
                count += 1;
            }
        }
        cuts[..count].sort_by(f64::total_cmp);
        for t in &cuts[..count] {
            self.elements.push(PathEl::LineTo(self.clamp(from + delta * *t)));
        }
        self.elements.push(PathEl::LineTo(self.clamp(to)));
    }

    /// Adds lines for a quadratic curve (`points[2]` is the end, `points[3]` is not used) or a cubic curve from the end
    /// of the last element. The lines are at most `tolerance` pixels away from the curve.
    fn curve(&mut self, points: [DevicePoint; 4], is_cubic: bool, tolerance: f64) {
        let count = if is_cubic { 4 } else { 3 };
        let base = self.pieces.len();
        self.pieces.push(Piece {
            points,
            weight: 1.0,
            splits: 0,
        });
        while self.pieces.len() > base {
            let Some(piece) = self.pieces.pop() else { break };
            let points = &piece.points[..count];
            let (start, end) = (points[0], points[count - 1]);
            if points.iter().all(|point| self.contains(*point)) {
                let [p0, p1, p2, p3] = piece.points;
                if is_cubic {
                    // The quadratic curve with the control point (3 (p1 + p2) - p0 - p3) / 4 differs from the cubic
                    // curve by (p3 - 3 p2 + 3 p1 - p0) (t^3 - 3/2 t^2 + 1/2 t), which is at most sqrt(3) / 36 times
                    // as long as that vector. Cutting the cubic curve into n equal parts divides it by n^3.
                    let cubic = CubicBez::new(p0, p1, p2, p3);
                    for (_, _, quad) in cubic.to_quads(tolerance * 0.25) {
                        self.flatten_quad(quad.p0, quad.p1, quad.p2, tolerance * 0.75);
                    }
                } else {
                    self.flatten_quad(p0, p1, p2, tolerance);
                }
                continue;
            }
            if piece.splits >= MAX_SPLITS || self.is_outside_one_side(points) {
                self.line(start, end);
                continue;
            }
            let halves = if is_cubic {
                split_cubic(piece.points)
            } else {
                split_quad(piece.points)
            };
            // The first half must come out first.
            for points in [halves[1], halves[0]] {
                self.pieces.push(Piece {
                    points,
                    weight: 1.0,
                    splits: piece.splits + 1,
                });
            }
        }
    }

    /// Adds lines for a quadratic curve from the end of the last element. The flattener maps the curve onto a
    /// parabola and spaces the points evenly in the integral of the square root of its curvature, which gives close to
    /// the fewest lines for the tolerance. The last line ends exactly at the end of the curve.
    fn flatten_quad(&mut self, p0: DevicePoint, p1: DevicePoint, p2: DevicePoint, tolerance: f64) {
        let elements = &mut self.elements;
        kurbo::flatten([PathEl::MoveTo(p0), PathEl::QuadTo(p1, p2)], tolerance, |element| {
            if let PathEl::LineTo(point) = element {
                elements.push(PathEl::LineTo(point));
            }
        });
    }

    /// Adds lines for a conic from the end of the last element.
    ///
    /// For the quadratic curve Q with the same points, the conic is
    /// C(t) = Q(t) + (w - 1) B(t) (p1 - Q(t)) / (1 + (w - 1) B(t)), where B(t) = 2t (1 - t) is at most 1/2. Q(t) lies
    /// in the triangle of the points, so |p1 - Q(t)| is at most max(|p1 - p0|, |p1 - p2|). So the distance between
    /// C and Q is at most |w - 1| max(|p1 - p0|, |p1 - p2|) / min(2, 1 + w). The conic is cut in halves until this
    /// bound is within a quarter of the tolerance. Each half has a weight closer to 1 and shorter sides, so this takes
    /// few cuts: with a tolerance of 0.1 pixel, a quarter of a circle with a radius of 256 pixels becomes 16 quadratic
    /// curves.
    fn conic(&mut self, [p0, p1, p2]: [DevicePoint; 3], weight: f64) {
        if weight <= 0.0 {
            self.line(p0, p2);
            return;
        }
        let base = self.pieces.len();
        self.pieces.push(Piece {
            points: [p0, p1, p2, p2],
            weight,
            splits: 0,
        });
        while self.pieces.len() > base {
            let Some(piece) = self.pieces.pop() else { break };
            let [p0, p1, p2, _] = piece.points;
            let w = piece.weight;
            if self.is_outside_one_side(&[p0, p1, p2]) {
                self.line(p0, p2);
                continue;
            }
            let error = (w - 1.0).abs() * (p1 - p0).hypot().max((p1 - p2).hypot()) / (1.0 + w).min(2.0);
            if error <= self.tolerance * 0.25 || piece.splits >= MAX_SPLITS {
                self.curve([p0, p1, p2, p2], false, self.tolerance * 0.75);
                continue;
            }
            // In homogeneous coordinates the conic is the quadratic curve with the points (p0, 1), (w p1, w) and
            // (p2, 1), so the usual cut at t = 1/2 applies to them. Each half then has the end weights 1 and
            // (1 + w) / 2, and the middle weight (1 + w) / 2. Scaling the parameter makes the end weights 1, and the
            // middle weight becomes sqrt((1 + w) / 2).
            let scale = 1.0 / (1.0 + w);
            let left_control = (p0.to_vec2() + p1.to_vec2() * w) * scale;
            let right_control = (p1.to_vec2() * w + p2.to_vec2()) * scale;
            let middle = (p0.to_vec2() + p1.to_vec2() * (2.0 * w) + p2.to_vec2()) * (0.5 * scale);
            let (left_control, right_control, middle) =
                (left_control.to_point(), right_control.to_point(), middle.to_point());
            let weight = ((1.0 + w) * 0.5).sqrt();
            for points in [[middle, right_control, p2, p2], [p0, left_control, middle, middle]] {
                self.pieces.push(Piece {
                    points,
                    weight,
                    splits: piece.splits + 1,
                });
            }
        }
    }
}

/// Cuts a quadratic curve at t = 1/2. The halves share the exact middle point.
fn split_quad([p0, p1, p2, _]: [DevicePoint; 4]) -> [[DevicePoint; 4]; 2] {
    let p01 = p0.midpoint(p1);
    let p12 = p1.midpoint(p2);
    let middle = p01.midpoint(p12);
    [[p0, p01, middle, middle], [middle, p12, p2, p2]]
}

/// Cuts a cubic curve at t = 1/2. The halves share the exact middle point.
fn split_cubic([p0, p1, p2, p3]: [DevicePoint; 4]) -> [[DevicePoint; 4]; 2] {
    let p01 = p0.midpoint(p1);
    let p12 = p1.midpoint(p2);
    let p23 = p2.midpoint(p3);
    let p012 = p01.midpoint(p12);
    let p123 = p12.midpoint(p23);
    let middle = p012.midpoint(p123);
    [[p0, p01, p012, middle], [middle, p123, p23, p3]]
}
