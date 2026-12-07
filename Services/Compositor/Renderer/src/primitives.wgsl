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
    // Bit 0: an antialiased fill, or a bilinear texture draw. Bit 2: a masked texture draw by the luminance of its mask.
    // Bits 1 and 2 of a fill: see QUAD_SHIFT. Bit 3 of a fill: see RING. Bit 4: see SHADOW.
    // The bits from PAINT_SHIFT up: for fills with a gradient, the first texel of the gradient in clip_data plus 1,
    // else 0.
    @location(11) flags: u32,
    // The clip of the draw, see clip.wgsl.
    @location(15) draw_clip: u32,
}

const PAINT_SHIFT: u32 = 5u;
// Bits 1 and 2 of the flags of a fill: 0 for a fill of a shape, or the kind of a quad of whole pixels plus 1, see
// quad_coverage.wgsl. Such a fill draws as quads.wgsl draws a quad with source-over, so that fills and quads share a
// draw call. Its rect holds the target pixel at the top-left corner of the quad and the source of its coverage.
const QUAD_SHIFT: u32 = 1u;
// A fill of a ring: its shape is the outer rounded rect, and the bits from PAINT_SHIFT up hold the first texel of the
// inner rounded rect in the data texture plus 1. Its paint is the color.
const RING: u32 = 8u;
// Bit 3 of a fill of a quad of kind MASK, which is never a ring: the mask is a color mask, see COLOR_MASK.
const COLOR_QUAD: u32 = 8u;
// A shadow from the cache of shadows, see shadow_cache.rs and plan_cached() in shadow.rs. Its shape is the rounded rect
// of its clip, if it has one, which bit 0 then tells. The bits from PAINT_SHIFT up hold the first texel of its data in
// the data texture:
//   0: the place of its region in shadow_page, in texels of the level of the region, as (left, top, right, bottom)
//   1, 2: rows of the map from a target pixel position to a position in the region, in pixels of full resolution from
//      its top-left corner; then in w, the pixels per texel of the level, and the mode
//   3: where the region stretches: a position along x and y from (x, y) on reads the region there for (z, w) more
//      pixels, and the positions after those read it (z, w) pixels back
//   4, 5: for a clip by coverage, the place of its region in shadow_page, and the offset from a target pixel to its
//      texel there
// Its paint is the color. A shadow of mode SHADOW_ANALYTIC reads no region: the shader computes the blurred coverage of
// a rounded rect in local space, see analytic_shadow(), from this data:
//   0: the rect, as (left, top, right, bottom)
//   1: the radii along x of the corners, in the order top-left, top-right, bottom-right, bottom-left
//   2: 1 / sigma in target pixels; then in w the mode
//   3: the radii along y of the corners
const SHADOW: u32 = 16u;
// The mode of a shadow, as in shadow.rs: 1 minus the value, as for an inner shadow; a region read at whole texels; a
// value that the shader computes; and the clip from SHADOW_CLIP_SHIFT up.
const SHADOW_INVERTED: u32 = 1u;
const SHADOW_EXACT: u32 = 2u;
const SHADOW_ANALYTIC: u32 = 4u;
const SHADOW_CLIP_SHIFT: u32 = 3u;
// The clips of shadows, as in shadow.rs.
const SHADOW_INSIDE_ROUNDED_RECT: u32 = 1u;
const SHADOW_OUTSIDE_ROUNDED_RECT: u32 = 2u;
const SHADOW_INSIDE_COVERAGE: u32 = 3u;
const SHADOW_OUTSIDE_COVERAGE: u32 = 4u;

// Group 0 holds the clip and the data texture. Texture draws read group 1. Masked texture draws read their mask from
// group 2. Fills read the mask atlas of their quads from group 2, and the alpha texture of their quads from group 3.
@group(1) @binding(0) var source_texture: texture_2d<f32>;
@group(1) @binding(1) var bilinear_sampler: sampler;
@group(2) @binding(0) var mask_texture: texture_2d<f32>;
@group(3) @binding(0) var alpha_texture: texture_2d<f32>;
// The page of the cache of shadows, and the sampler that filters it. Bindings 0 to 6 of group 0 are in clip.wgsl.
@group(0) @binding(7) var shadow_page: texture_2d<f32>;
@group(0) @binding(8) var shadow_sampler: sampler;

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
    @location(8) @interpolate(flat) draw_clip: u32,
    @location(9) @interpolate(flat) clip_rows: vec4<f32>,
    @location(10) @interpolate(flat) clip_columns: vec4<f32>,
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
    let boxes = clip_boxes(instance.draw_clip);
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
        instance.draw_clip,
        boxes.rows,
        boxes.columns,
    );
}

// The coverage of the clip of the draw at its pixel.
fn draw_clip_coverage(varyings: Varyings) -> f32 {
    let boxes = ClipBoxes(varyings.clip_rows, varyings.clip_columns);
    return boxed_clip_coverage(varyings.draw_clip, boxes, varyings.position.xy);
}

// The premultiplied color that a draw paints at its pixel, and the coverage of the pixel.
struct Painted {
    color: vec4<f32>,
    coverage: f32,
}

// False in the variants of the fill pipelines for batches without rings and shadows. The driver then leaves out their
// code, which takes more registers, so that the other fills run as many at once as they did before rings.
override RINGS: bool = true;

// False in the pipelines of fills that read the destination, which draw no shadows. The driver then leaves out the
// code of computed shadows, so that these shaders compile as fast as before it.
override ANALYTIC_SHADOWS: bool = true;

// The coverage of the inner rounded rect of a ring at a pixel. Its data starts at texel `inner`.
fn ring_inner(inner: u32, to_local_rows: array<vec3<f32>, 3>, pixel: vec2<f32>) -> f32 {
    let shape = Shape(to_local_rows, clip_texel(inner), clip_texel(inner + 1u), clip_texel(inner + 2u));
    // A pixel that maps behind the viewer is not inside the inner rounded rect.
    return select(0.0, fill_coverage(shape, pixel), to_local(to_local_rows, pixel).z > 0.0);
}

// Discards the pixels that the fill does not cover. A ring is the fill of its outer rounded rect, less the coverage of
// its inner rounded rect: where the inner one lies inside the outer one, as for a border, this is the area of the ring
// in the pixel, also where both edges cross the pixel. A shadow is the fill of the rounded rect of its clip, or of 1
// minus it for a clip outside it, under its value, see shadow_value(). So the three share the code of fill_coverage(),
// which takes the most registers. `draw_clip` is the coverage of the clip of the draw at the pixel, see
// draw_clip_coverage().
fn fill_painted(varyings: Varyings, draw_clip: f32) -> Painted {
    var clip = draw_clip;
    let to_local_rows = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    var paint = varyings.flags >> PAINT_SHIFT;
    var outside = false;
    // The coverage that the inner rounded rect of a ring takes away.
    var inner = 0.0;
    if RINGS && (varyings.flags & SHADOW) != 0u {
        let mode = u32(clip_texel(paint + 2u).w);
        outside = (mode >> SHADOW_CLIP_SHIFT) == SHADOW_OUTSIDE_ROUNDED_RECT;
        clip *= shadow_value(paint, mode, to_local_rows, varyings.position.xy);
        paint = 0u;
    } else if RINGS && (varyings.flags & RING) != 0u {
        inner = ring_inner(paint - 1u, to_local_rows, varyings.position.xy);
        paint = 0u;
    }
    if clip <= 0.0 || inner >= 1.0 {
        discard;
    }
    if varyings.flags == 0u {
        return Painted(varyings.color, clip);
    }
    var color = varyings.color;
    if paint != 0u {
        let local = to_local(to_local_rows, varyings.position.xy);
        color = gradient_color(paint - 1u, local.xy / local.z, varyings.position.xy, color);
    }
    if (varyings.flags & 1u) == 0u {
        return Painted(color, clip);
    }
    let shape = Shape(to_local_rows, varyings.rect, varyings.radii_x, varyings.radii_y);
    var coverage = fill_coverage(shape, varyings.position.xy);
    if outside {
        coverage = 1.0 - coverage;
    }
    coverage = max(coverage - inner, 0.0) * clip;
    if coverage <= 0.0 {
        discard;
    }
    return Painted(color, coverage);
}

@fragment
fn fill_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    return fill_color(varyings, draw_clip_coverage(varyings));
}

// The premultiplied color times the coverage that a fill blends at its pixel. The position of the varyings is in pixels
// of the larger target, and `clip` is the coverage of the clip of the draw there, see draw_clip_coverage(). The callers
// compute the clip one time, before the branches. Each call of the clip code puts all of that code into the shader
// again, and each copy adds about a second to the compile time with FXC.
fn fill_color(varyings: Varyings, clip: f32) -> vec4<f32> {
    let quad = (varyings.flags >> QUAD_SHIFT) & 3u;
    if quad != 0u {
        return quad_color(varyings, quad - 1u, clip);
    }
    let painted = fill_painted(varyings, clip);
    return painted.color * painted.coverage;
}

// The value of a region of shadow_page at a position in pixels of full resolution from its top-left corner, as
// read_region() of region.wgsl gives it: the texel at the position, or the value filtered from a level of `scale`
// pixels per texel, where the edge texels repeat past their centers.
fn shadow_region(position: vec2<f32>, place: vec4<f32>, scale: f32, exact: bool) -> f32 {
    if exact {
        let texel = vec2<i32>(floor(position) + place.xy);
        if any(texel < vec2<i32>(place.xy)) || any(texel >= vec2<i32>(place.zw)) {
            return 0.0;
        }
        return textureLoad(shadow_page, texel, 0).r;
    }
    let point = clamp(position / scale + place.xy, place.xy + 0.5, place.zw - 0.5);
    return textureSampleLevel(shadow_page, shadow_sampler, point / vec2<f32>(textureDimensions(shadow_page)), 0.0).r;
}

// The value of a shadow at a pixel, see SHADOW: the value that the shader computes or that its region holds, times a
// clip by coverage. `mode` is the w of texel 2 of its data. Both kinds read texels 0 to 3, which are loaded at once.
fn shadow_value(data: u32, mode: u32, to_local_rows: array<vec3<f32>, 3>, pixel: vec2<f32>) -> f32 {
    let texels = array<vec4<f32>, 4>(clip_texel(data), clip_texel(data + 1u), clip_texel(data + 2u), clip_texel(data + 3u));
    var value: f32;
    if (mode & SHADOW_ANALYTIC) == 0u {
        let map_x = texels[1];
        let map_y = texels[2];
        let stretch = texels[3];
        var position = vec2<f32>(dot(map_x.xyz, vec3<f32>(pixel, 1.0)), dot(map_y.xyz, vec3<f32>(pixel, 1.0)));
        position -= clamp(position - stretch.xy, vec2<f32>(0.0), stretch.zw);
        value = shadow_region(position, texels[0], map_x.w, (mode & SHADOW_EXACT) != 0u);
    } else if ANALYTIC_SHADOWS {
        // The blur has the sigma of the data in target pixels across the edges at each pixel: in local units, the sigma
        // times the length of the gradient of local x, or of local y, by target position. A pixel that maps behind
        // the viewer has no value.
        let local = to_local(to_local_rows, pixel);
        let point = local.xy / local.z;
        let gradient_x = (to_local_rows[0].xy - point.x * to_local_rows[2].xy) / local.z;
        let gradient_y = (to_local_rows[1].xy - point.y * to_local_rows[2].xy) / local.z;
        let lengths = vec2<f32>(length(gradient_x), length(gradient_y));
        // The correlation of the blur along local x and along local y: the cosine of the angle between the gradients.
        let correlation = dot(gradient_x, gradient_y) / (lengths.x * lengths.y);
        value = select(0.0, analytic_shadow(texels, point, texels[2].x / lengths, correlation), local.z > 0.0);
    }
    if (mode & SHADOW_INVERTED) != 0u {
        value = 1.0 - value;
    }
    let clip = mode >> SHADOW_CLIP_SHIFT;
    if clip == SHADOW_INSIDE_COVERAGE || clip == SHADOW_OUTSIDE_COVERAGE {
        let clip_place = clip_texel(data + 4u);
        let texel = vec2<i32>(floor(pixel) + clip_texel(data + 5u).xy);
        var coverage = 0.0;
        if all(texel >= vec2<i32>(clip_place.xy)) && all(texel < vec2<i32>(clip_place.zw)) {
            coverage = textureLoad(shadow_page, texel, 0).r;
        }
        value *= select(1.0 - coverage, coverage, clip == SHADOW_INSIDE_COVERAGE);
    }
    return value;
}

// The distribution function of the sum of three uniform variables on [-1, 1], whose variance is 1: a piecewise cubic.
// It is the profile of an edge under a blur by three boxes of continuous width, which approximates a Gaussian blur.
fn triple_box_distribution(t: f32) -> f32 {
    let near = abs(t);
    let far = max(3.0 - near, 0.0);
    let tail = select(far * far * far / 48.0, 0.5 - (3.0 * near - near * near * near / 3.0) / 8.0, near < 1.0);
    return select(1.0 - tail, tail, t < 0.0);
}

// The density of the same sum, the derivative of triple_box_distribution().
fn triple_box_density(t: f32) -> f32 {
    let near = abs(t);
    let far = max(3.0 - near, 0.0);
    return select(far * far / 16.0, (3.0 - near * near) / 8.0, near < 1.0);
}

// The derivative of triple_box_density().
fn triple_box_slope(t: f32) -> f32 {
    let near = abs(t);
    return -sign(t) * select(max(3.0 - near, 0.0) / 8.0, near / 4.0, near < 1.0);
}

// The parameter s at which the arc of a corner is `a` from the corner along x, see corner_cut().
fn arc_parameter(a: f32, rx: f32) -> f32 {
    let m = saturate(1.0 - a / rx);
    return sqrt(1.0 - sqrt(1.0 - m * m));
}

// The blurred coverage of the part of a corner of a rounded rect that its arc cuts off, at (u, v) from the corner of
// the rect toward the inside. Lengths are in units of the sigma of their axis, the radii too. The part holds the rows
// y from 0 to ry, each from x = 0 to a = rx (1 - sqrt(1 - (1 - y / ry)^2)). With y = ry s^2, a = rx (1 - s sqrt(2 - s^2))
// is smooth in s. The blur of a row along x is exact; along y, the rows are summed by Gauss-Legendre over the values
// of s where the blur of the row reaches the pixel and where the end of the row is within 3 of the pixel. The rows
// before those reach past the pixel, so their part along x is the same, and their sum along y is exact. Larger radii
// take more nodes: 2, 4, 6 and 8 keep the sum within 1 level of 8 bits up to radii of 1, 3 and 8, and of 128 at least.
fn corner_cut(u: f32, v: f32, rx: f32, ry: f32, correlation: f32) -> f32 {
    let first = sqrt(saturate((v - 3.0) / ry));
    let last = min(sqrt(saturate((v + 3.0) / ry)), arc_parameter(u - 3.0, rx));
    let middle = clamp(arc_parameter(u + 3.0, rx), first, max(last, first));
    let half = 0.5 * (max(last, middle) - middle);
    let center = middle + half;
    let along_x = vec3<f32>(triple_box_distribution(u), correlation * triple_box_density(u), correlation);
    let ends = vec2<f32>(v - ry * first * first, v - ry * middle * middle);
    var cut = along_x.x * (triple_box_distribution(ends.x) - triple_box_distribution(ends.y));
    cut += along_x.y * (triple_box_density(ends.x) - triple_box_density(ends.y));
    // The nodes on [0, 1] of the pairs on either side of the center, and their weights.
    let radius = max(rx, ry);
    let pairs = 1u + u32(radius > 1.0) + u32(radius > 3.0) + u32(radius > 8.0);
    var nodes = vec4<f32>(0.1834346425, 0.5255324099, 0.7966664774, 0.9602898565);
    var weights = vec4<f32>(0.3626837834, 0.3137066459, 0.2223810345, 0.1012285363);
    if pairs == 1u {
        nodes = vec4<f32>(0.5773502692, 0.0, 0.0, 0.0);
        weights = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    } else if pairs == 2u {
        nodes = vec4<f32>(0.3399810436, 0.8611363116, 0.0, 0.0);
        weights = vec4<f32>(0.6521451549, 0.3478548451, 0.0, 0.0);
    } else if pairs == 3u {
        nodes = vec4<f32>(0.2386191861, 0.6612093865, 0.9324695142, 0.0);
        weights = vec4<f32>(0.4679139346, 0.3607615730, 0.1713244924, 0.0);
    }
    for (var pair = 0u; pair < pairs; pair++) {
        let offset = half * nodes[pair];
        let rows = corner_rows(center - offset, u, v, rx, ry, along_x) + corner_rows(center + offset, u, v, rx, ry, along_x);
        cut += weights[pair] * half * rows;
    }
    return cut;
}

// The blurred coverage per unit of s of the rows of a corner at s, see corner_cut(). `along_x` holds the profile along
// x at u, the correlation times the density there, and the correlation.
fn corner_rows(s: f32, u: f32, v: f32, rx: f32, ry: f32, along_x: vec3<f32>) -> f32 {
    let a = rx * (1.0 - s * sqrt(2.0 - s * s));
    let t = v - ry * s * s;
    let along = triple_box_density(t) * (along_x.x - triple_box_distribution(u - a));
    let correlated = triple_box_slope(t) * (along_x.y - along_x.z * triple_box_density(u - a));
    return 2.0 * ry * s * (along + correlated);
}

// The blurred coverage of a rounded rect at a local point, see SHADOW_ANALYTIC: the blur of its rect, a product of two
// profiles, less the blur of the parts that the arcs of its corners cut off.
// `scale` is 1 / sigma in local units along x and y.
fn analytic_shadow(texels: array<vec4<f32>, 4>, local: vec2<f32>, scale: vec2<f32>, correlation: f32) -> f32 {
    let rect = texels[0];
    let radii_x = texels[1];
    let radii_y = texels[3];
    // From each edge toward the inside, in units of sigma.
    let low = (local - rect.xy) * scale;
    let high = (rect.zw - local) * scale;
    let along = triple_box_distribution(low.x) + triple_box_distribution(high.x) - 1.0;
    let across = triple_box_distribution(low.y) + triple_box_distribution(high.y) - 1.0;
    // Correlated axes add to the product the terms of first and second order in the correlation of the expansion of
    // the blur of a rect, products of differences of the density, and of the edge times the density, at the edges.
    let low_density = vec2<f32>(triple_box_density(low.x), triple_box_density(low.y));
    let high_density = vec2<f32>(triple_box_density(high.x), triple_box_density(high.y));
    let first = high_density - low_density;
    let second = high * high_density + low * low_density;
    var value = along * across + correlation * (first.x * first.y + 0.5 * correlation * second.x * second.y);
    for (var corner = 0u; corner < 4u; corner++) {
        let u = select(low.x, high.x, corner == 1u || corner == 2u);
        let v = select(low.y, high.y, corner >= 2u);
        let rx = radii_x[corner] * scale.x;
        let ry = radii_y[corner] * scale.y;
        // The part lies inside the triangle of the corner and the ends of its arc, so the blur of a pixel reaches it
        // only if the square of 3 around the pixel reaches that triangle. Measured from the edges of a corner, the
        // correlation changes sign where one axis turns.
        if rx > 0.0 && ry > 0.0 && min(u, v) > -3.0 && max(u - 3.0, 0.0) * ry + max(v - 3.0, 0.0) * rx < rx * ry {
            value -= corner_cut(u, v, rx, ry, select(correlation, -correlation, corner == 1u || corner == 3u));
        }
    }
    return saturate(value);
}

// The color of a fill of a quad of whole pixels, with the computation of fragment_main of quads.wgsl. `clip` is the
// coverage of the clip of the draw at the pixel.
fn quad_color(varyings: Varyings, kind: u32, clip: f32) -> vec4<f32> {
    var color = varyings.color * clip;
    let paint = varyings.flags >> PAINT_SHIFT;
    if paint != 0u {
        // The local space of quads is the space of target pixels.
        color = gradient_color(paint - 1u, varyings.position.xy, varyings.position.xy, color);
    }
    if kind == SOLID {
        return color;
    }
    // Pixel centers are at half-integers, so this is the position of the pixel in the quad.
    let offset = vec2<u32>(vec2<i32>(floor(varyings.position.xy)) - vec2<i32>(varyings.rect.xy));
    if (varyings.flags & COLOR_QUAD) != 0u {
        return textureLoad(mask_texture, vec2<u32>(varyings.rect.zw) + offset, 0) * color.a;
    }
    return color * whole_pixel_coverage(kind, offset, vec2<u32>(varyings.rect.zw));
}

// Returns the texel of `texture` at the point `texel` in texels, read from the texels of `source` (left, top, right,
// bottom) only: the nearest one, or bilinear filtered.
fn sample_source(texture: texture_2d<f32>, texel: vec2<f32>, source: vec4<f32>, bilinear: bool) -> vec4<f32> {
    if !bilinear {
        let first = vec2<i32>(floor(source.xy));
        let last = vec2<i32>(ceil(source.zw)) - 1;
        return textureLoad(texture, clamp(vec2<i32>(floor(texel)), first, last), 0);
    }
    // Keep the sample point half a texel inside the source rect, so that the filter never reads a texel outside it.
    let middle = 0.5 * (source.xy + source.zw);
    let low = min(source.xy + 0.5, middle);
    let high = max(source.zw - 0.5, middle);
    let size = vec2<f32>(textureDimensions(texture));
    return textureSampleLevel(texture, bilinear_sampler, clamp(texel, low, high) / size, 0.0);
}

// The texel of the source texture that a texture draw reads at its pixel, in texels.
fn source_texel(varyings: Varyings) -> vec2<f32> {
    let m = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    let q = to_local(m, varyings.position.xy);
    return q.xy / q.z;
}

// False in the pipelines of texture draws that apply no color operations. The driver then leaves out their code.
override COLORS: bool = false;

// The data of chains of color operations, for colors.wgsl, and of conversions of color spaces, for source_color.wgsl.
fn conversion_texel(index: u32) -> vec4<f32> {
    return clip_texel(index);
}

// The premultiplied color that a texture draw reads at its pixel: its texel, after the chain of color operations whose
// first texel plus 1 the bits of the flags from PAINT_SHIFT up hold, if they are not 0.
fn texture_color(varyings: Varyings) -> vec4<f32> {
    let color = sample_source(source_texture, source_texel(varyings), varyings.rect, (varyings.flags & 1u) != 0u);
    let colors = varyings.flags >> PAINT_SHIFT;
    if COLORS && colors != 0u {
        return apply_colors(color, colors - 1u);
    }
    return color;
}

@fragment
fn texture_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let clip = draw_clip_coverage(varyings);
    return varyings.color * texture_color(varyings) * clip;
}

// A texture draw that copies texels, see `Instance::copies_texels()`: the map to texels only moves by whole texels,
// held in the third column of its rows, and the draw has no clip, no color operations and an opacity of 1. It gives
// the values that texture_fragment gives for such a draw.
@fragment
fn texture_copy_fragment(input: Varyings) -> @location(0) vec4<f32> {
    let texel = in_target(input.position).xy + vec2<f32>(input.to_local_x.z, input.to_local_y.z);
    return textureLoad(source_texture, vec2<i32>(floor(texel)), 0);
}

// A texture draw whose texels are multiplied by a mask: by the alpha of the texel of the mask, or with bit 2 of the
// flags by its luminance. radii_x maps a texel of the source to a texel of the mask, as texel * xy + zw, and radii_y
// holds the rect of texels of the mask that the draw reads.
@fragment
fn masked_texture_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let clip = draw_clip_coverage(varyings);
    let bilinear = (varyings.flags & 1u) != 0u;
    let texel = source_texel(varyings);
    let color = sample_source(source_texture, texel, varyings.rect, bilinear);
    let mask_texel = texel * varyings.radii_x.xy + varyings.radii_x.zw;
    let mask = sample_source(mask_texture, mask_texel, varyings.radii_y, bilinear);
    // The luminance of the premultiplied color, with the coefficients of Rec. 709, as Skia's luma color filter gives
    // it.
    let luminance = dot(mask.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    let value = select(mask.a, luminance, (varyings.flags & 4u) != 0u);
    return varyings.color * color * value * clip;
}
