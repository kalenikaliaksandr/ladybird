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

// The kinds of quads. They must match QuadKind in instance.rs.
const SOLID: u32 = 0u;
// The coverage of pixel (x + i, y + j) is byte (source + i) * 4 + j of the alpha texture.
const ALPHA_COLUMNS: u32 = 1u;
// The coverage of pixel (x + i, y + j) is texel (source_x + i, source_y + j) of the mask texture, where source_x is
// the low and source_y the high 16 bits of the source.
const MASK: u32 = 2u;

const PAINT_SHIFT: u32 = 3u;

// The alpha texture is 2^11 = 2048 texels wide, as ALPHA_TEXTURE_WIDTH in renderer.rs.
const ALPHA_WIDTH_BITS: u32 = 11u;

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
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32, quad: QuadInput) -> Varyings {
    // Two triangles that share the diagonal from the top-right corner to the bottom-left corner.
    var right = array<bool, 6>(false, true, false, false, true, true);
    var bottom = array<bool, 6>(false, false, true, true, false, true);
    let rect = quad.clip_rect;
    let position = vec4<f32>(select(rect.x, rect.z, right[vertex]), select(rect.y, rect.w, bottom[vertex]), 0.0, 1.0);
    return Varyings(position, quad.origin, quad.source, quad.kind, quad.color, quad.draw_clip);
}

// The coverage of the pixel by a quad that is not solid, from its alpha texture or its mask.
fn quad_coverage(varyings: Varyings, kind: u32) -> f32 {
    // Pixel centers are at half-integers, so this is the position of the pixel in the quad.
    let offset = vec2<u32>(vec2<i32>(floor(varyings.position.xy)) - varyings.origin);
    if kind == ALPHA_COLUMNS {
        let index = (varyings.source + offset.x) * 4u + offset.y;
        let width_mask = (1u << ALPHA_WIDTH_BITS) - 1u;
        return textureLoad(alpha_texture, vec2<u32>(index & width_mask, index >> ALPHA_WIDTH_BITS), 0).r;
    }
    let texel = vec2<u32>(varyings.source & 0xffffu, varyings.source >> 16u) + offset;
    return textureLoad(mask_texture, texel, 0).r;
}

@fragment
fn fragment_main(varyings: Varyings) -> @location(0) vec4<f32> {
    var color = varyings.color * clip_coverage(varyings.draw_clip, varyings.position.xy);
    let paint = varyings.kind >> PAINT_SHIFT;
    if paint != 0u {
        // The local space of quads is the space of target pixels.
        color = gradient_color(paint - 1u, varyings.position.xy, varyings.position.xy, color);
    }
    let kind = varyings.kind & ((1u << PAINT_SHIFT) - 1u);
    if kind == SOLID {
        return color;
    }
    return color * quad_coverage(varyings, kind);
}

// Draws the shapes of a clip into its region of a mask. The quad covers the region in the page of the mask, and the
// source is the first texel of the data of the clip.
@fragment
fn shapes_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let offset = clip_texel(varyings.source).zw;
    return vec4<f32>(clip_shapes(varyings.source, varyings.position.xy - offset));
}
