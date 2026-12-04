/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The coverage of rects and rounded rects under a projective map. The renderer puts this file before the shader
// modules that draw into targets and into masks of clips.

// The shape of a fill, in local space.
struct Shape {
    // Rows of the map from a target pixel position to a local point in homogeneous form.
    to_local: array<vec3<f32>, 3>,
    rect: vec4<f32>,
    radii_x: vec4<f32>,
    radii_y: vec4<f32>,
}

fn to_local(m: array<vec3<f32>, 3>, pixel: vec2<f32>) -> vec3<f32> {
    let p = vec3<f32>(pixel, 1.0);
    return vec3<f32>(dot(m[0], p), dot(m[1], p), dot(m[2], p));
}

// Returns the part of the pixel area that lies at most `offset` pixels past the pixel center along `normal`, a unit
// vector. Along the normal, the pixel square spreads its area over a width of |normal.x| + |normal.y|: the density
// rises over the narrow width, stays flat, and falls again. The result is exact for a straight edge.
fn area_before(offset: f32, normal: vec2<f32>) -> f32 {
    let wide = max(abs(normal.x), abs(normal.y));
    let narrow = min(abs(normal.x), abs(normal.y));
    let s = offset + 0.5 * (wide + narrow);
    if s <= 0.0 {
        return 0.0;
    }
    if s >= wide + narrow {
        return 1.0;
    }
    if s < narrow {
        return s * s / (2.0 * wide * narrow);
    }
    if s <= wide {
        return (s - 0.5 * narrow) / wide;
    }
    let rest = wide + narrow - s;
    return 1.0 - rest * rest / (2.0 * wide * narrow);
}

// Returns the part of the pixel area between two parallel edges. `near` and `far` are the distances in pixels from
// the pixel center to the edges, positive toward the inside.
fn strip_coverage(near: f32, far: f32, normal: vec2<f32>) -> f32 {
    return clamp(area_before(far, normal) - area_before(-near, normal), 0.0, 1.0);
}

// Returns the part of the box area that is inside a circle. The edge of the circle is `offset` box widths past the box
// center along `normal`, a unit vector that points away from the center of the circle, and its radius is `radius` box
// widths. This is the area before the tangent of the circle, see area_before(), less the area between the tangent and
// the arc: over the length t of the tangent inside the box, the arc moves away from it by x^2 / (2 radius) at the
// distance x from the middle, which adds up to t^3 / (24 radius). From a radius of 3 box widths on, the result is within
// 2 levels of 8 bits of the exact area.
fn arc_coverage(offset: f32, normal: vec2<f32>, radius: f32) -> f32 {
    let wide = max(abs(normal.x), abs(normal.y));
    let narrow = min(abs(normal.x), abs(normal.y));
    let s = offset + 0.5 * (wide + narrow);
    if s <= 0.0 {
        return 0.0;
    }
    if s >= wide + narrow {
        return 1.0;
    }
    // The area before the tangent, and the length of the tangent inside the box, which is how fast that area grows.
    var area: f32;
    var tangent: f32;
    if s < narrow {
        area = s * s / (2.0 * wide * narrow);
        tangent = s / (wide * narrow);
    } else if s <= wide {
        area = (s - 0.5 * narrow) / wide;
        tangent = 1.0 / wide;
    } else {
        let rest = wide + narrow - s;
        area = 1.0 - rest * rest / (2.0 * wide * narrow);
        tangent = rest / (wide * narrow);
    }
    return clamp(area - tangent * tangent * tangent / (24.0 * radius), 0.0, 1.0);
}

// An arc of a rounded corner that is a circle of at least this many pixels in radius on the target gets its coverage
// from arc_coverage(). Smaller arcs and arcs of ellipses get it from smaller boxes, see box_coverage().
const SMALLEST_ARC_RADIUS: f32 = 3.0;

struct BoxCoverage {
    value: f32,
    // The number of rows and columns of smaller boxes that give a better value, or 1. A box needs a finer split if
    // it holds a corner of two edges that are not parallel to the pixel grid, or a part of a rounded corner.
    split: u32,
}

// Returns the part of a square box that is inside the shape. The box is `size` pixels wide and its center maps to
// `local`. `gradient_x` and `gradient_y` are the gradients of the local x and y with respect to the pixel position.
//
// The coverage of a rect is the product of its two strips. This is exact if the edges are parallel to the pixel
// grid, and if only one edge crosses the box.
fn box_coverage(
    shape: Shape,
    local: vec2<f32>,
    gradient_x: vec2<f32>,
    gradient_y: vec2<f32>,
    size: f32,
) -> BoxCoverage {
    let length_x = length(gradient_x);
    let length_y = length(gradient_y);
    let normal_x = gradient_x / length_x;
    let normal_y = gradient_y / length_y;
    let rect = shape.rect;
    // Distances in box widths from the box center to the edges, positive toward the inside.
    let left = (local.x - rect.x) / (length_x * size);
    let right = (rect.z - local.x) / (length_x * size);
    let top = (local.y - rect.y) / (length_y * size);
    let bottom = (rect.w - local.y) / (length_y * size);
    var result = BoxCoverage(strip_coverage(left, right, normal_x) * strip_coverage(top, bottom, normal_y), 1u);
    let reach_x = 0.5 * (abs(normal_x.x) + abs(normal_x.y));
    let reach_y = 0.5 * (abs(normal_y.x) + abs(normal_y.y));
    let crosses_x = min(abs(left), abs(right)) < reach_x;
    let crosses_y = min(abs(top), abs(bottom)) < reach_y;
    let tilted = min(abs(normal_x.x), abs(normal_x.y)) > 1e-4 || min(abs(normal_y.x), abs(normal_y.y)) > 1e-4;
    if crosses_x && crosses_y && tilted {
        result.split = 4u;
    }

    // The box reaches at most this far from its center, in local units.
    let half_extent =
        0.5 * size * vec2<f32>(abs(gradient_x.x) + abs(gradient_x.y), abs(gradient_y.x) + abs(gradient_y.y));
    // True if the map keeps the shape of a circle: it scales x and y alike and keeps them at a right angle.
    let keeps_circles = abs(length_x - length_y) <= 1e-4 * length_x && abs(dot(normal_x, normal_y)) <= 1e-4;
    // Each rounded corner limits the shape inside its corner box. The boxes of two opposite corners can overlap.
    for (var corner = 0u; corner < 4u; corner++) {
        let radius = vec2<f32>(shape.radii_x[corner], shape.radii_y[corner]);
        if radius.x <= 0.0 {
            continue;
        }
        let right = corner == 1u || corner == 2u;
        let bottom = corner >= 2u;
        let inward = vec2<f32>(select(1.0, -1.0, right), select(1.0, -1.0, bottom));
        let center = vec2<f32>(select(rect.x, rect.z, right), select(rect.y, rect.w, bottom)) + inward * radius;
        // How far the point lies past the ellipse center toward the corner, in local units. The point is in the
        // corner box if both values are positive.
        let past = (center - local) * inward;
        // An arc that is a circle on the target, and not a small one, needs no finer split: where the center of the
        // box is in the corner box, the circle limits the shape, and elsewhere the straight edges do. At the box where
        // the arc meets a straight edge, that is off by at most 1 / (48 radius) of the box area.
        let arc_radius = radius.x / length_x;
        if keeps_circles && radius.x == radius.y && arc_radius >= SMALLEST_ARC_RADIUS {
            if all(past > vec2<f32>(0.0)) {
                let offset = local - center;
                // The direction on the target in which the distance from the center of the circle grows.
                let outward = gradient_x * offset.x + gradient_y * offset.y;
                let outward_length = length(outward);
                if outward_length > 0.0 {
                    let distance = (radius.x - length(offset)) / (length_x * size);
                    result.value = min(result.value, arc_coverage(distance, outward / outward_length, arc_radius / size));
                }
            }
            continue;
        }
        // A box that reaches into the corner box needs a finer split too: there, the arc meets the straight edge.
        if any(past <= -half_extent) {
            continue;
        }
        // The ellipse is where k = 1. The distance to it is about (1 - k) / |gradient of k|. Near the ellipse, it is
        // treated as a straight edge.
        let scaled = (local - center) / radius;
        let k = length(scaled);
        let local_gradient = scaled / (radius * max(k, 1e-6));
        let gradient = gradient_x * local_gradient.x + gradient_y * local_gradient.y;
        let gradient_length = length(gradient);
        if gradient_length > 0.0 {
            let distance = (1.0 - k) / (gradient_length * size);
            if all(past > vec2<f32>(0.0)) {
                result.value = min(result.value, area_before(distance, gradient / gradient_length));
            }
            // The distance above is poor far from the ellipse, so it cannot tell if the box reaches the ellipse. But
            // k changes by at most |scaled offset| across the box.
            if abs(k - 1.0) <= length(half_extent / radius) {
                // The straight edge model fails near the tip of an ellipse whose small radius is below one pixel.
                // A finer split keeps that error small.
                let thin = min(radius.x / length_x, radius.y / length_y) < 1.0;
                result.split = max(result.split, select(4u, 8u, thin));
            }
        }
    }
    return result;
}

// Returns true if the pixel box, whose center maps to `local`, lies inside the shape by a margin: inside the rect, and
// outside the box of each rounded corner. box_coverage() then gives exactly 1. The margin is far larger than the
// rounding errors of either test.
fn is_inside(shape: Shape, local: vec2<f32>, gradient_x: vec2<f32>, gradient_y: vec2<f32>) -> bool {
    let reach = (0.5 * 1.0001) * vec2<f32>(abs(gradient_x.x) + abs(gradient_x.y), abs(gradient_y.x) + abs(gradient_y.y));
    let rect = shape.rect;
    if any(local - rect.xy < reach) || any(rect.zw - local < reach) {
        return false;
    }
    // How far the point lies past the center of each corner toward the corner, in the order top-left, top-right,
    // bottom-right, bottom-left.
    let rx = shape.radii_x;
    let ry = shape.radii_y;
    let past_x = vec4<f32>(rect.x - local.x, local.x - rect.z, local.x - rect.z, rect.x - local.x) + rx;
    let past_y = vec4<f32>(rect.y - local.y, rect.y - local.y, local.y - rect.w, local.y - rect.w) + ry;
    let near = ones_where(rx > vec4<f32>(0.0)) * ones_where(past_x > vec4<f32>(-reach.x))
        * ones_where(past_y > vec4<f32>(-reach.y));
    return all(near == vec4<f32>(0.0));
}

// 1 where the condition holds, else 0. Products of these stand for the logical and of conditions, which some shading
// languages do not take for vectors of booleans.
fn ones_where(condition: vec4<bool>) -> vec4<f32> {
    return select(vec4<f32>(0.0), vec4<f32>(1.0), condition);
}

// The coverage of the pixel by the shape under a map that only scales, moves and turns by quarter turns, which maps the
// pixel box to a box in local space, or -1 where this cannot give the value of box_coverage(). Where that box reaches
// into no rounded corner, the coverage is the product of how much of it each pair of sides keeps. Where it reaches only
// into corners that are circles on the target of at least SMALLEST_ARC_RADIUS pixels, the arcs limit that product. This
// is what box_coverage() computes for such a box, with fewer steps.
fn aligned_coverage(shape: Shape, pixel: vec2<f32>) -> f32 {
    let m = shape.to_local;
    if any(m[2] != vec3<f32>(0.0, 0.0, 1.0)) || m[0].x * m[0].y != 0.0 || m[1].x * m[1].y != 0.0 {
        return -1.0;
    }
    let local = vec2<f32>(dot(m[0].xy, pixel) + m[0].z, dot(m[1].xy, pixel) + m[1].z);
    // The lengths of the gradients of the local x and y, see box_coverage(), and half of each.
    let unit = vec2<f32>(abs(m[0].x) + abs(m[0].y), abs(m[1].x) + abs(m[1].y));
    let half = 0.5 * unit;
    let rect = shape.rect;
    let rx = shape.radii_x;
    let ry = shape.radii_y;
    let kept = clamp((min(local + half, rect.zw) - max(local - half, rect.xy)) / unit, vec2<f32>(0.0), vec2<f32>(1.0));
    var value = kept.x * kept.y;
    // The arcs only take coverage away, so a box outside the rect needs no more steps.
    if value <= 0.0 {
        return 0.0;
    }
    // How far the center lies past the center of each corner toward the corner, in the order top-left, top-right,
    // bottom-right, bottom-left. The box reaches into the box of a corner where both are above -half.
    let past_x = vec4<f32>(rect.x - local.x, local.x - rect.z, local.x - rect.z, rect.x - local.x) + rx;
    let past_y = vec4<f32>(rect.y - local.y, rect.y - local.y, local.y - rect.w, local.y - rect.w) + ry;
    let rounded = ones_where(rx > vec4<f32>(0.0));
    let reached = rounded * ones_where(past_x > vec4<f32>(-half.x)) * ones_where(past_y > vec4<f32>(-half.y));
    if all(reached == vec4<f32>(0.0)) {
        return value;
    }
    let keeps_circles = abs(unit.x - unit.y) <= 1e-4 * unit.x;
    let arcs = ones_where(rx == ry) * ones_where(rx / unit.x >= vec4<f32>(SMALLEST_ARC_RADIUS));
    if !keeps_circles || any(reached > arcs) {
        return -1.0;
    }
    let inside = rounded * ones_where(past_x > vec4<f32>(0.0)) * ones_where(past_y > vec4<f32>(0.0));
    for (var corner = 0u; corner < 4u; corner++) {
        if inside[corner] == 0.0 {
            continue;
        }
        let right = corner == 1u || corner == 2u;
        let bottom = corner >= 2u;
        let inward = vec2<f32>(select(1.0, -1.0, right), select(1.0, -1.0, bottom));
        let radius = rx[corner];
        let offset = local - (vec2<f32>(select(rect.x, rect.z, right), select(rect.y, rect.w, bottom)) + inward * radius);
        let distance = (radius - length(offset)) / unit.x;
        let outward = m[0].xy * offset.x + m[1].xy * offset.y;
        let outward_length = length(outward);
        if outward_length > 0.0 {
            value = min(value, arc_coverage(distance, outward / outward_length, radius / unit.x));
        }
    }
    return value;
}

// Returns the part of the pixel area that is inside the shape.
fn fill_coverage(shape: Shape, pixel: vec2<f32>) -> f32 {
    let aligned = aligned_coverage(shape, pixel);
    if aligned >= 0.0 {
        return aligned;
    }
    let m = shape.to_local;
    let q = to_local(m, pixel);
    // The gradients of the local x and y with respect to the pixel position.
    let gradient_x = (m[0].xy * q.z - q.x * m[2].xy) / (q.z * q.z);
    let gradient_y = (m[1].xy * q.z - q.y * m[2].xy) / (q.z * q.z);
    // Most pixels of a large shape lie well inside it.
    if is_inside(shape, q.xy / q.z, gradient_x, gradient_y) {
        return 1.0;
    }
    let whole = box_coverage(shape, q.xy / q.z, gradient_x, gradient_y, 1.0);
    if whole.split == 1u {
        return whole.value;
    }
    // Split the pixel into smaller boxes. A corner or a curve then fills a smaller part of each box that it crosses,
    // so the error shrinks with the box area.
    let size = 1.0 / f32(whole.split);
    var sum = 0.0;
    for (var row = 0u; row < whole.split; row++) {
        for (var column = 0u; column < whole.split; column++) {
            let offset = (vec2<f32>(f32(column), f32(row)) + 0.5) * size - 0.5;
            let sub = to_local(m, pixel + offset);
            sum += box_coverage(shape, sub.xy / sub.z, gradient_x, gradient_y, size).value;
        }
    }
    return sum * size * size;
}
