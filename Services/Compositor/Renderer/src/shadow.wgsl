/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Draws shadows in a draw list. The renderer puts coverage.wgsl, clip.wgsl and region.wgsl before this file. One shadow
// is read from a vertex buffer that steps once per instance. The locations must match ShadowInstance in shadow.rs.
struct ShadowInput {
    // The quad to draw, in clip space, as (left, top, right, bottom).
    @location(0) clip_rect: vec4<f32>,
    // The target pixel at the top-left corner of the quad.
    @location(1) origin: vec2<i32>,
    // Added to the position of a pixel from the origin, gives the position in the region of the job.
    @location(2) mask_offset: vec2<i32>,
    // The region of the job in mask_texture, in texels of its level, as (left, top, right, bottom).
    @location(3) mask_rect: vec4<i32>,
    // Rows of the map from a target pixel position to a local point of the clip, in homogeneous form.
    @location(4) to_local_x: vec3<f32>,
    @location(5) to_local_y: vec3<f32>,
    @location(6) to_local_w: vec3<f32>,
    // A rounded rect clip: its rect in local space. A clip by coverage: its region in clip_texture.
    @location(7) clip: vec4<f32>,
    @location(8) clip_radii_x: vec4<f32>,
    @location(9) clip_radii_y: vec4<f32>,
    // The closed form: the rect in target pixels.
    @location(10) shape: vec4<f32>,
    // Premultiplied RGBA.
    @location(11) color: vec4<f32>,
    // The flags; the scale of the level of the region, or the bits of sigma for the closed form; the offset from a
    // target pixel to its texel in clip_texture.
    @location(12) params: vec4<u32>,
    // The clip of the draw, see clip.wgsl.
    @location(15) draw_clip: u32,
}

// The kinds and the clips, as in shadow.rs.
const KIND_RECT: u32 = 1u;
const CLIP_SHIFT: u32 = 2u;
const CLIP_INSIDE_ROUNDED_RECT: u32 = 1u;
const CLIP_OUTSIDE_ROUNDED_RECT: u32 = 2u;
const CLIP_INSIDE_COVERAGE: u32 = 3u;
const CLIP_OUTSIDE_COVERAGE: u32 = 4u;

// Group 0 holds the clip of the draw.
@group(1) @binding(0) var mask_texture: texture_2d<f32>;
@group(1) @binding(1) var mask_sampler: sampler;
@group(2) @binding(0) var clip_texture: texture_2d<f32>;

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) origin: vec2<i32>,
    @location(1) @interpolate(flat) mask_offset: vec2<i32>,
    @location(2) @interpolate(flat) mask_rect: vec4<i32>,
    @location(3) @interpolate(flat) to_local_x: vec3<f32>,
    @location(4) @interpolate(flat) to_local_y: vec3<f32>,
    @location(5) @interpolate(flat) to_local_w: vec3<f32>,
    @location(6) @interpolate(flat) clip: vec4<f32>,
    @location(7) @interpolate(flat) clip_radii_x: vec4<f32>,
    @location(8) @interpolate(flat) clip_radii_y: vec4<f32>,
    @location(9) @interpolate(flat) shape: vec4<f32>,
    @location(10) @interpolate(flat) color: vec4<f32>,
    @location(11) @interpolate(flat) params: vec4<u32>,
    @location(12) @interpolate(flat) draw_clip: u32,
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32, input: ShadowInput) -> Varyings {
    // Two triangles that share the diagonal from the top-right corner to the bottom-left corner.
    var right = array<bool, 6>(false, true, false, false, true, true);
    var bottom = array<bool, 6>(false, false, true, true, false, true);
    let rect = input.clip_rect;
    let position = vec4<f32>(select(rect.x, rect.z, right[vertex]), select(rect.y, rect.w, bottom[vertex]), 0.0, 1.0);
    return Varyings(
        position,
        input.origin,
        input.mask_offset,
        input.mask_rect,
        input.to_local_x,
        input.to_local_y,
        input.to_local_w,
        input.clip,
        input.clip_radii_x,
        input.clip_radii_y,
        input.shape,
        input.color,
        input.params,
        input.draw_clip,
    );
}

// The distribution function of the sum of three uniform variables on [-1, 1], whose variance is 1: a piecewise cubic,
// and the integral of three box blurs of continuous width.
fn triple_box_distribution(t: f32) -> f32 {
    let distance = abs(t);
    var tail = 0.0;
    if distance < 1.0 {
        tail = 0.5 - (3.0 * distance - distance * distance * distance / 3.0) / 8.0;
    } else if distance < 3.0 {
        let rest = 3.0 - distance;
        tail = rest * rest * rest / 48.0;
    }
    return select(1.0 - tail, tail, t < 0.0);
}

// The blurred coverage of the span from `low` to `high` at `position`, for a blur of `sigma`.
fn span_profile(position: f32, low: f32, high: f32, sigma: f32) -> f32 {
    return triple_box_distribution((position - low) / sigma) - triple_box_distribution((position - high) / sigma);
}

@fragment
fn fragment_main(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let flags = varyings.params.x;
    let pixel = vec2<i32>(floor(varyings.position.xy));
    // A pixel that the clip of the draw leaves out reads no region, and needs no clip of the shadow.
    let draw_clip = clip_coverage(varyings.draw_clip, varyings.position.xy);
    if draw_clip <= 0.0 {
        discard;
    }
    var value: f32;
    if (flags & 3u) == KIND_RECT {
        // Skia samples the profiles at the pixel centers.
        let sigma = bitcast<f32>(varyings.params.y);
        let center = varyings.position.xy;
        let shape = varyings.shape;
        value = span_profile(center.x, shape.x, shape.z, sigma) * span_profile(center.y, shape.y, shape.w, sigma);
    } else {
        let position = pixel - varyings.origin + varyings.mask_offset;
        value = read_region(mask_texture, mask_sampler, position, varyings.mask_rect, vec2<u32>(varyings.params.y)).r;
    }
    let clip = flags >> CLIP_SHIFT;
    if clip == CLIP_INSIDE_ROUNDED_RECT || clip == CLIP_OUTSIDE_ROUNDED_RECT {
        let to_local_rows = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
        let shape = Shape(to_local_rows, varyings.clip, varyings.clip_radii_x, varyings.clip_radii_y);
        let coverage = fill_coverage(shape, varyings.position.xy);
        value *= select(1.0 - coverage, coverage, clip == CLIP_INSIDE_ROUNDED_RECT);
    } else if clip == CLIP_INSIDE_COVERAGE || clip == CLIP_OUTSIDE_COVERAGE {
        let texel = pixel + bitcast<vec2<i32>>(varyings.params.zw);
        let coverage = load_in_region(clip_texture, texel, vec4<i32>(varyings.clip)).r;
        value *= select(1.0 - coverage, coverage, clip == CLIP_INSIDE_COVERAGE);
    }
    value *= draw_clip;
    if value <= 0.0 {
        discard;
    }
    return varyings.color * value;
}
