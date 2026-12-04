/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Quads of whole target pixels: the coverage of paths and the regions of mask atlases. One quad is read from a vertex
// buffer that steps once per instance. The locations must match QuadInstance in instance.rs.
struct QuadInput {
    // The quad in clip space, as (left, top, right, bottom).
    @location(0) clip_rect: vec4<f32>,
    // The target pixel at the top-left corner of the quad.
    @location(1) origin: vec2<i32>,
    // Where the coverage comes from. See the kinds below.
    @location(2) source: u32,
    // The bits below PAINT_SHIFT: the kind. The bits from PAINT_SHIFT up: for quads with a gradient, the first texel
    // of the gradient in gradient_texture plus 1, else 0.
    @location(3) kind: u32,
    // Premultiplied RGBA. Quads with a gradient multiply the gradient color by it.
    @location(4) color: vec4<f32>,
    // The clip of the draw, see clip.wgsl.
    @location(15) draw_clip: u32,
}

// The kinds of quads are in quad_coverage.wgsl. For a mask, source_x is the low and source_y the high 16 bits of the
// source.

const PAINT_SHIFT: u32 = 5u;

// Group 0 holds the clip.
@group(1) @binding(0) var alpha_texture: texture_2d<f32>;
@group(2) @binding(0) var mask_texture: texture_2d<f32>;
// The binding is the one of the fill pipelines, which share its bind group layout.
@group(3) @binding(2) var gradient_texture: texture_2d<f32>;

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) origin: vec2<i32>,
    @location(1) @interpolate(flat) source: u32,
    @location(2) @interpolate(flat) kind: u32,
    @location(3) @interpolate(flat) color: vec4<f32>,
    @location(4) @interpolate(flat) draw_clip: u32,
    @location(5) @interpolate(flat) clip_rows: vec4<f32>,
    @location(6) @interpolate(flat) clip_columns: vec4<f32>,
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32, quad: QuadInput) -> Varyings {
    // Two triangles that share the diagonal from the top-right corner to the bottom-left corner.
    var right = array<bool, 6>(false, true, false, false, true, true);
    var bottom = array<bool, 6>(false, false, true, true, false, true);
    let rect = quad.clip_rect;
    let position = vec4<f32>(select(rect.x, rect.z, right[vertex]), select(rect.y, rect.w, bottom[vertex]), 0.0, 1.0);
    let boxes = clip_boxes(quad.draw_clip);
    return Varyings(position, quad.origin, quad.source, quad.kind, quad.color, quad.draw_clip, boxes.rows, boxes.columns);
}

// The coverage of the pixel by a quad that is not solid, from its alpha texture or its mask.
fn quad_coverage(varyings: Varyings, kind: u32) -> f32 {
    // Pixel centers are at half-integers, so this is the position of the pixel in the quad.
    let offset = vec2<u32>(vec2<i32>(floor(varyings.position.xy)) - varyings.origin);
    let mask_source = vec2<u32>(varyings.source & 0xffffu, varyings.source >> 16u);
    let source = select(mask_source, vec2<u32>(varyings.source, 0u), kind == ALPHA_COLUMNS);
    return whole_pixel_coverage(kind, offset, source);
}

@fragment
fn fragment_main(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    return quad_fragment_color(varyings);
}

// The premultiplied color times the coverage that a quad blends at its pixel. The position of the varyings is in pixels
// of the larger target.
fn quad_fragment_color(varyings: Varyings) -> vec4<f32> {
    let boxes = ClipBoxes(varyings.clip_rows, varyings.clip_columns);
    var color = varyings.color * boxed_clip_coverage(varyings.draw_clip, boxes, varyings.position.xy);
    let paint = varyings.kind >> PAINT_SHIFT;
    if paint != 0u {
        // The local space of quads is the space of target pixels.
        color = gradient_color(paint - 1u, varyings.position.xy, varyings.position.xy, color);
    }
    let kind = varyings.kind & ((1u << PAINT_SHIFT) - 1u);
    if kind == SOLID {
        return color;
    }
    if kind == COLOR_MASK {
        return quad_texel(varyings) * color.a;
    }
    return color * quad_coverage(varyings, kind);
}

// The texel of the mask texture at the pixel of a quad of a mask.
fn quad_texel(varyings: Varyings) -> vec4<f32> {
    let offset = vec2<u32>(vec2<i32>(floor(varyings.position.xy)) - varyings.origin);
    let source = vec2<u32>(varyings.source & 0xffffu, varyings.source >> 16u);
    return textureLoad(mask_texture, source + offset, 0);
}

// Draws the shapes of a clip into its region of a mask. The quad covers the region in the page of the mask, and the
// source is the first texel of the data of the clip.
@fragment
fn shapes_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let offset = clip_texel(varyings.source).zw;
    return vec4<f32>(clip_shapes(varyings.source, varyings.position.xy - offset));
}
