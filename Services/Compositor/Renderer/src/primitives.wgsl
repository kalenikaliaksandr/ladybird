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
    // texture draw from a mask, which multiplies the color by the red channel of the texel, or a masked texture draw by
    // the luminance of its mask. Bits 1 and 2 of a fill: see QUAD_SHIFT. The bits from PAINT_SHIFT up: for fills with
    // a gradient, the first texel of the gradient in gradient_texture plus 1, else 0.
    @location(11) flags: u32,
    // The clip of the draw, see clip.wgsl.
    @location(15) draw_clip: u32,
}

const PAINT_SHIFT: u32 = 3u;
// Bits 1 and 2 of the flags of a fill: 0 for a fill of a shape, or the kind of a quad of whole pixels plus 1, see
// quad_coverage.wgsl. Such a fill draws as quads.wgsl draws a quad with source-over, so that fills and quads share a
// draw call. Its rect holds the target pixel at the top-left corner of the quad and the source of its coverage.
const QUAD_SHIFT: u32 = 1u;

// Group 0 holds the clip. Texture draws read group 1 with bindings 0 and 1, fills group 1 with binding 2. Masked
// texture draws read their mask from group 2. Fills read the mask atlas of their quads from group 2, and the alpha
// texture of their quads from group 3.
@group(1) @binding(0) var source_texture: texture_2d<f32>;
@group(1) @binding(1) var bilinear_sampler: sampler;
@group(1) @binding(2) var gradient_texture: texture_2d<f32>;
@group(2) @binding(0) var mask_texture: texture_2d<f32>;
@group(3) @binding(0) var alpha_texture: texture_2d<f32>;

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
        instance.draw_clip,
    );
}

// The premultiplied color that a draw paints at its pixel, and the coverage of the pixel.
struct Painted {
    color: vec4<f32>,
    coverage: f32,
}

// Discards the pixels that the fill does not cover.
fn fill_painted(varyings: Varyings) -> Painted {
    let clip = clip_coverage(varyings.draw_clip, varyings.position.xy);
    if clip <= 0.0 {
        discard;
    }
    if varyings.flags == 0u {
        return Painted(varyings.color, clip);
    }
    let to_local_rows = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    var color = varyings.color;
    let paint = varyings.flags >> PAINT_SHIFT;
    if paint != 0u {
        let local = to_local(to_local_rows, varyings.position.xy);
        color = gradient_color(paint - 1u, local.xy / local.z, varyings.position.xy, color);
    }
    if (varyings.flags & 1u) == 0u {
        return Painted(color, clip);
    }
    let shape = Shape(to_local_rows, varyings.rect, varyings.radii_x, varyings.radii_y);
    let coverage = fill_coverage(shape, varyings.position.xy) * clip;
    if coverage <= 0.0 {
        discard;
    }
    return Painted(color, coverage);
}

@fragment
fn fill_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let quad = (varyings.flags >> QUAD_SHIFT) & 3u;
    if quad != 0u {
        return quad_color(varyings, quad - 1u);
    }
    let painted = fill_painted(varyings);
    return painted.color * painted.coverage;
}

// The color of a fill of a quad of whole pixels, with the computation of fragment_main of quads.wgsl.
fn quad_color(varyings: Varyings, kind: u32) -> vec4<f32> {
    var color = varyings.color * clip_coverage(varyings.draw_clip, varyings.position.xy);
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

// Returns the premultiplied color that a texture draw blends for a texel of the source.
fn texture_color(varyings: Varyings, color: vec4<f32>) -> vec4<f32> {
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

@fragment
fn texture_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let clip = clip_coverage(varyings.draw_clip, varyings.position.xy);
    let color = sample_source(source_texture, source_texel(varyings), varyings.rect, (varyings.flags & 1u) != 0u);
    if (varyings.flags & 4u) != 0u {
        return varyings.color * color.r * clip;
    }
    return texture_color(varyings, color) * clip;
}

// A texture draw whose texels are multiplied by a mask: by the alpha of the texel of the mask, or with bit 2 of the
// flags by its luminance. radii_x maps a texel of the source to a texel of the mask, as texel * xy + zw, and radii_y
// holds the rect of texels of the mask that the draw reads.
@fragment
fn masked_texture_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let clip = clip_coverage(varyings.draw_clip, varyings.position.xy);
    let bilinear = (varyings.flags & 1u) != 0u;
    let texel = source_texel(varyings);
    let color = sample_source(source_texture, texel, varyings.rect, bilinear);
    let mask_texel = texel * varyings.radii_x.xy + varyings.radii_x.zw;
    let mask = sample_source(mask_texture, mask_texel, varyings.radii_y, bilinear);
    // The luminance of the premultiplied color, with the coefficients of Rec. 709, as Skia's luma color filter gives
    // it.
    let luminance = dot(mask.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    let value = select(mask.a, luminance, (varyings.flags & 4u) != 0u);
    return texture_color(varyings, color * value) * clip;
}
