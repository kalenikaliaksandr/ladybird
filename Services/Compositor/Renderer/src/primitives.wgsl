/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// One quad, read from a vertex buffer that steps once per instance. The locations must match Instance in
// instance.rs.
struct InstanceInput {
    // Rows of the map from a local point (x, y, 1) to clip space (x, y, w).
    @location(0) to_clip_x: vec3<f32>,
    @location(1) to_clip_y: vec3<f32>,
    @location(2) to_clip_w: vec3<f32>,
    // Rows of the map from a target pixel position (x, y, 1) to a local point in homogeneous form. For texture
    // draws, this map goes on to texels of the source texture.
    @location(3) to_local_x: vec3<f32>,
    @location(4) to_local_y: vec3<f32>,
    @location(5) to_local_w: vec3<f32>,
    // The quad to rasterize, as (left, top, right, bottom) in local space.
    @location(6) quad: vec4<f32>,
    // Fills: the shape. Texture draws: the source rect in texels. As (left, top, right, bottom).
    @location(7) rect: vec4<f32>,
    // Corner radii in the order top-left, top-right, bottom-right, bottom-left.
    @location(8) radii_x: vec4<f32>,
    @location(9) radii_y: vec4<f32>,
    // Premultiplied RGBA. Texture draws multiply the texels by it, and gradient fills the gradient color.
    @location(10) color: vec4<f32>,
    // Bit 0: an antialiased fill, or a bilinear texture draw. Bit 1: a texture draw with an opacity below 1. Bit 2: a
    // texture draw from a mask, which multiplies the color by the red channel of the texel. The bits from PAINT_SHIFT
    // up: for fills with a gradient, the first texel of the gradient in gradient_texture plus 1, else 0.
    @location(11) flags: u32,
}

const PAINT_SHIFT: u32 = 3u;

// Texture draws read group 0 with bindings 0 and 1, fills group 0 with binding 2.
@group(0) @binding(0) var source_texture: texture_2d<f32>;
@group(0) @binding(1) var bilinear_sampler: sampler;
@group(0) @binding(2) var gradient_texture: texture_2d<f32>;

// The values of the instance that the fragment stage needs. They are the same for every vertex of the quad.
struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) to_local_x: vec3<f32>,
    @location(1) @interpolate(flat) to_local_y: vec3<f32>,
    @location(2) @interpolate(flat) to_local_w: vec3<f32>,
    @location(3) @interpolate(flat) rect: vec4<f32>,
    @location(4) @interpolate(flat) radii_x: vec4<f32>,
    @location(5) @interpolate(flat) radii_y: vec4<f32>,
    @location(6) @interpolate(flat) color: vec4<f32>,
    @location(7) @interpolate(flat) flags: u32,
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32, instance: InstanceInput) -> Varyings {
    // Two triangles that share the diagonal from the top-right corner to the bottom-left corner.
    var right = array<bool, 6>(false, true, false, false, true, true);
    var bottom = array<bool, 6>(false, false, true, true, false, true);
    let quad = instance.quad;
    let point = vec3<f32>(select(quad.x, quad.z, right[vertex]), select(quad.y, quad.w, bottom[vertex]), 1.0);
    let clip = vec3<f32>(
        dot(instance.to_clip_x, point),
        dot(instance.to_clip_y, point),
        dot(instance.to_clip_w, point),
    );
    // With a depth of zero, the rasterizer clips away the parts where w < 0. They are behind the viewer.
    return Varyings(
        vec4<f32>(clip.x, clip.y, 0.0, clip.z),
        instance.to_local_x,
        instance.to_local_y,
        instance.to_local_w,
        instance.rect,
        instance.radii_x,
        instance.radii_y,
        instance.color,
        instance.flags,
    );
}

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

// Returns the part of the pixel area that is inside the shape.
fn fill_coverage(shape: Shape, pixel: vec2<f32>) -> f32 {
    let m = shape.to_local;
    let q = to_local(m, pixel);
    // The gradients of the local x and y with respect to the pixel position.
    let gradient_x = (m[0].xy * q.z - q.x * m[2].xy) / (q.z * q.z);
    let gradient_y = (m[1].xy * q.z - q.y * m[2].xy) / (q.z * q.z);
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

@fragment
fn fill_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    if varyings.flags == 0u {
        return varyings.color;
    }
    let to_local_rows = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    var color = varyings.color;
    let paint = varyings.flags >> PAINT_SHIFT;
    if paint != 0u {
        let local = to_local(to_local_rows, varyings.position.xy);
        color = gradient_color(paint - 1u, local.xy / local.z, varyings.position.xy, color);
    }
    if (varyings.flags & 1u) == 0u {
        return color;
    }
    let shape = Shape(to_local_rows, varyings.rect, varyings.radii_x, varyings.radii_y);
    let coverage = fill_coverage(shape, varyings.position.xy);
    if coverage <= 0.0 {
        discard;
    }
    return color * coverage;
}

@fragment
fn texture_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let m = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    let q = to_local(m, varyings.position.xy);
    let texel = q.xy / q.z;
    let source = varyings.rect;
    var color: vec4<f32>;
    if (varyings.flags & 1u) == 0u {
        let first = vec2<i32>(floor(source.xy));
        let last = vec2<i32>(ceil(source.zw)) - 1;
        color = textureLoad(source_texture, clamp(vec2<i32>(floor(texel)), first, last), 0);
    } else {
        // Keep the sample point half a texel inside the source rect, so that the filter never reads a texel
        // outside it.
        let middle = 0.5 * (source.xy + source.zw);
        let low = min(source.xy + 0.5, middle);
        let high = max(source.zw - 0.5, middle);
        let size = vec2<f32>(textureDimensions(source_texture));
        color = textureSampleLevel(source_texture, bilinear_sampler, clamp(texel, low, high) / size, 0.0);
    }
    if (varyings.flags & 4u) != 0u {
        return varyings.color * color.r;
    }
    if (varyings.flags & 2u) != 0u {
        // Skia's CPU blitter draws a layer with an opacity as (source * scale + destination * destination_scale) / 256,
        // rounded down, where the scale is the 8-bit opacity plus 1. The source part goes out as the color, and the
        // alpha makes the blending scale the destination by the same factor.
        let scale = round(varyings.color.a * 255.0) + 1.0;
        let source = round(color * 255.0);
        let product = 65535.0 - source.a * scale;
        let destination_scale = floor((product + floor(product / 256.0)) / 256.0);
        return vec4<f32>(source.rgb * scale / (256.0 * 255.0), (256.0 - destination_scale) / 256.0);
    }
    return varyings.color * color;
}
