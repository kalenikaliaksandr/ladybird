/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Paths that outline a rounded rect, as clip-path: circle(), ellipse() and inset() make them, and SVG rects, circles and
//! ellipses. The renderer fills and clips such a path as a rounded rect, with the coverage of rounded rect fills, so that
//! it covers the same pixels as a box with the same border-radius, and costs no work on the CPU.
//!
//! A path is a rounded rect where it has one closed contour, every point of which lies on the outline of the rounded
//! rect that its bounds and the ends of its curves give: lines along the straight parts of the sides, and curves that
//! follow the ellipse of a corner, within a tolerance of 1/1000 of the size of the path. Its area must then also be that
//! of the rounded rect, so that it goes around it once.

use compositor_renderer::{CornerRadii, CornerRadius, Rect};
use libgfx_rust::FloatPoint;
use libgfx_rust::path::PathVerb;

/// How far a point may lie from the outline, relative to the longer side of the bounds.
const TOLERANCE: f64 = 1e-3;
/// The most segments of such a path: four sides, and four corners of up to four curves each.
const MOST_SEGMENTS: usize = 24;

#[derive(Clone, Copy)]
struct Segment {
    /// The points of the segment, from its start. A line has 2, a quadratic curve and a conic 3, a cubic curve 4.
    points: [(f64, f64); 4],
    count: usize,
    weight: f64,
}

impl Segment {
    fn point_at(&self, t: f64) -> (f64, f64) {
        let p = &self.points;
        let lerp = |a: (f64, f64), b: (f64, f64), t: f64| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        match self.count {
            2 => lerp(p[0], p[1], t),
            3 => {
                // A conic, which is a quadratic curve with a weight of 1.
                let (u, w) = (1.0 - t, self.weight);
                let (a, b, c) = (u * u, 2.0 * u * t * w, t * t);
                let denominator = a + b + c;
                (
                    (a * p[0].0 + b * p[1].0 + c * p[2].0) / denominator,
                    (a * p[0].1 + b * p[1].1 + c * p[2].1) / denominator,
                )
            }
            _ => {
                let u = 1.0 - t;
                let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                (
                    a * p[0].0 + b * p[1].0 + c * p[2].0 + d * p[3].0,
                    a * p[0].1 + b * p[1].1 + c * p[2].1 + d * p[3].1,
                )
            }
        }
    }

    fn end(&self) -> (f64, f64) {
        self.points[self.count - 1]
    }
}

/// The rounded rect that the path outlines, with its radii in the order of `CornerRadii`, or None.
pub fn rounded_rect_of_path(
    verbs: &[PathVerb],
    points: &[FloatPoint],
    conic_weights: &[f32],
) -> Option<(Rect, CornerRadii)> {
    if verbs.len() > MOST_SEGMENTS + 3 {
        return None;
    }
    let segments = contour(verbs, points, conic_weights)?;
    let on_curve = || std::iter::once(segments[0].points[0]).chain(segments.iter().map(Segment::end));
    let all = || {
        segments
            .iter()
            .flat_map(|segment| segment.points[..segment.count].iter().copied())
    };
    let (mut left, mut top, mut right, mut bottom) =
        (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (x, y) in all() {
        (left, top, right, bottom) = (left.min(x), top.min(y), right.max(x), bottom.max(y));
    }
    let (width, height) = (right - left, bottom - top);
    if !(width > 0.0 && height > 0.0) || !width.is_finite() || !height.is_finite() {
        return None;
    }
    let epsilon = TOLERANCE * width.max(height);
    let near = |a: f64, b: f64| (a - b).abs() <= epsilon;

    // Where the straight part of each side ends: the points on the curve nearest to the corners.
    let extreme = |on_side: &dyn Fn((f64, f64)) -> bool, value: &dyn Fn((f64, f64)) -> f64, lowest: bool| {
        on_curve()
            .filter(|point| on_side(*point))
            .map(value)
            .reduce(|a, b| if (a < b) == lowest { a } else { b })
    };
    let on_top = |p: (f64, f64)| near(p.1, top);
    let on_bottom = |p: (f64, f64)| near(p.1, bottom);
    let on_left = |p: (f64, f64)| near(p.0, left);
    let on_right = |p: (f64, f64)| near(p.0, right);
    let x = |p: (f64, f64)| p.0;
    let y = |p: (f64, f64)| p.1;
    let top_start = extreme(&on_top, &x, true)?;
    let top_end = extreme(&on_top, &x, false)?;
    let bottom_start = extreme(&on_bottom, &x, true)?;
    let bottom_end = extreme(&on_bottom, &x, false)?;
    let left_start = extreme(&on_left, &y, true)?;
    let left_end = extreme(&on_left, &y, false)?;
    let right_start = extreme(&on_right, &y, true)?;
    let right_end = extreme(&on_right, &y, false)?;
    // Radii in the order top-left, top-right, bottom-right, bottom-left, as (horizontal, vertical).
    let snap = |radius: f64| if radius <= epsilon { 0.0 } else { radius };
    let radii = [
        (snap(top_start - left), snap(left_start - top)),
        (snap(right - top_end), snap(right_start - top)),
        (snap(right - bottom_end), snap(bottom - right_end)),
        (snap(bottom_start - left), snap(bottom - left_end)),
    ];
    if radii
        .iter()
        .any(|(horizontal, vertical)| (*horizontal == 0.0) != (*vertical == 0.0))
    {
        return None;
    }
    // The corners: their points, the centers of their ellipses, and the directions towards the corners.
    let corners = [
        ((left, top), (-1.0, -1.0)),
        ((right, top), (1.0, -1.0)),
        ((right, bottom), (1.0, 1.0)),
        ((left, bottom), (-1.0, 1.0)),
    ];
    let on_outline = |point: (f64, f64)| {
        for (index, ((corner_x, corner_y), (towards_x, towards_y))) in corners.iter().enumerate() {
            let (radius_x, radius_y) = radii[index];
            let center = (corner_x - towards_x * radius_x, corner_y - towards_y * radius_y);
            let past = ((point.0 - center.0) * towards_x, (point.1 - center.1) * towards_y);
            if radius_x > 0.0 && past.0 > epsilon && past.1 > epsilon {
                // In the box of a rounded corner: on its ellipse.
                let (dx, dy) = ((point.0 - center.0) / radius_x, (point.1 - center.1) / radius_y);
                let k = (dx * dx + dy * dy).sqrt();
                return (k - 1.0).abs() * radius_x.min(radius_y) <= epsilon;
            }
        }
        // Elsewhere: on a side, within the bounds.
        (on_top(point) || on_bottom(point) || on_left(point) || on_right(point))
            && point.0 >= left - epsilon
            && point.0 <= right + epsilon
            && point.1 >= top - epsilon
            && point.1 <= bottom + epsilon
    };
    let mut area = 0.0;
    for segment in &segments {
        let mut previous = segment.points[0];
        let steps = if segment.count == 2 { 1 } else { 16 };
        for step in 1..=steps {
            let point = segment.point_at(f64::from(step) / f64::from(steps));
            if !on_outline(point) {
                return None;
            }
            // A line that cuts across a rounded corner has its middle off the outline.
            if segment.count == 2 && !on_outline(segment.point_at(0.5)) {
                return None;
            }
            area += previous.0 * point.1 - point.0 * previous.1;
            previous = point;
        }
    }
    let corner_area: f64 = radii
        .iter()
        .map(|(horizontal, vertical)| (1.0 - std::f64::consts::FRAC_PI_4) * horizontal * vertical)
        .sum();
    let expected = width * height - corner_area;
    // The polylines through the curves cut their corners a little, and the area allows for that.
    if (area.abs() / 2.0 - expected).abs() > expected * 0.01 {
        return None;
    }
    let radius = |(horizontal, vertical): (f64, f64)| CornerRadius::new(horizontal as f32, vertical as f32);
    Some((
        Rect::new(left as f32, top as f32, width as f32, height as f32),
        CornerRadii {
            top_left: radius(radii[0]),
            top_right: radius(radii[1]),
            bottom_right: radius(radii[2]),
            bottom_left: radius(radii[3]),
        },
    ))
}

/// The most contours of a path whose contours are rounded rects.
const MOST_CONTOURS: usize = 64;

/// The rounded rects that the contours of the path outline, each as `rounded_rect_of_path()` finds it, or None where a
/// contour is not one.
pub fn rounded_rects_of_contours(
    verbs: &[PathVerb],
    points: &[FloatPoint],
    conic_weights: &[f32],
) -> Option<Vec<(Rect, CornerRadii)>> {
    let mut rects = Vec::new();
    let (mut verb_start, mut point_start, mut weight_start) = (0, 0, 0);
    let (mut point_index, mut weight_index) = (0, 0);
    for index in 0..=verbs.len() {
        let starts_contour = index == verbs.len() || (verbs[index] == PathVerb::Move && index > verb_start);
        if starts_contour {
            if rects.len() == MOST_CONTOURS {
                return None;
            }
            // A move that ends the path starts nothing.
            if index - verb_start == 1 && index == verbs.len() {
                break;
            }
            rects.push(rounded_rect_of_path(
                &verbs[verb_start..index],
                points.get(point_start..point_index)?,
                conic_weights.get(weight_start..weight_index)?,
            )?);
            (verb_start, point_start, weight_start) = (index, point_index, weight_index);
        }
        if let Some(verb) = verbs.get(index) {
            point_index += verb.stored_point_count();
            weight_index += usize::from(*verb == PathVerb::Conic);
        }
    }
    Some(rects)
}

/// The segments of the one closed contour of the path, with the closing line where it is needed. None for a path with
/// more than one contour, with a contour that is not closed, or with a value that is not finite.
fn contour(verbs: &[PathVerb], points: &[FloatPoint], conic_weights: &[f32]) -> Option<Vec<Segment>> {
    let point = |index: usize| {
        let point = points.get(index)?;
        let point = (f64::from(point.x), f64::from(point.y));
        (point.0.is_finite() && point.1.is_finite()).then_some(point)
    };
    let mut segments = Vec::new();
    let (mut index, mut weight_index) = (0, 0);
    let mut start = None;
    let mut current = (0.0, 0.0);
    let mut closed = false;
    for (verb_index, verb) in verbs.iter().enumerate() {
        let count = verb.stored_point_count();
        match verb {
            PathVerb::Move => {
                // Only a move that ends the path may follow the contour.
                if start.is_some() {
                    return (verb_index + 1 == verbs.len())
                        .then_some(())
                        .and(finish(segments, start, current));
                }
                current = point(index)?;
                start = Some(current);
            }
            PathVerb::Close => {
                closed = true;
                if verb_index + 1 != verbs.len() && verbs[verb_index + 1] != PathVerb::Move {
                    return None;
                }
            }
            _ => {
                if start.is_none() || closed {
                    return None;
                }
                let mut segment = Segment {
                    points: [current; 4],
                    count: count + 1,
                    weight: 1.0,
                };
                for offset in 0..count {
                    segment.points[offset + 1] = point(index + offset)?;
                }
                if *verb == PathVerb::Conic {
                    segment.weight = f64::from(*conic_weights.get(weight_index)?);
                    weight_index += 1;
                    if !segment.weight.is_finite() || segment.weight <= 0.0 {
                        return None;
                    }
                }
                current = segment.end();
                segments.push(segment);
            }
        }
        index += count;
    }
    finish(segments, start, current)
}

/// The segments with the line that closes the contour, as fills and clips close it.
fn finish(mut segments: Vec<Segment>, start: Option<(f64, f64)>, current: (f64, f64)) -> Option<Vec<Segment>> {
    let start = start?;
    if segments.is_empty() {
        return None;
    }
    if current != start {
        segments.push(Segment {
            points: [current, start, start, start],
            count: 2,
            weight: 1.0,
        });
    }
    Some(segments)
}
