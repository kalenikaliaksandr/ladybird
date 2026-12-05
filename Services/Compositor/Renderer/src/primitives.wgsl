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
    // the luminance of its mask. Bits 1 and 2 of a fill: see QUAD_SHIFT. Bit 3 of a fill: see RING. Bit 4: see SHADOW.
    // The bits from PAINT_SHIFT up: for fills with a gradient, the first texel of the gradient in gradient_texture plus
    // 1, else 0.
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
// Its paint is the color.
const SHADOW: u32 = 16u;
// The mode of a shadow, as in shadow.rs: 1 minus the value of the region, as for an inner shadow; a region read at
// whole texels; and the clip from SHADOW_CLIP_SHIFT up.
const SHADOW_INVERTED: u32 = 1u;
const SHADOW_EXACT: u32 = 2u;
const SHADOW_CLIP_SHIFT: u32 = 2u;
// The clips of shadows, as in shadow.rs.
const SHADOW_INSIDE_ROUNDED_RECT: u32 = 1u;
const SHADOW_OUTSIDE_ROUNDED_RECT: u32 = 2u;
const SHADOW_INSIDE_COVERAGE: u32 = 3u;
const SHADOW_OUTSIDE_COVERAGE: u32 = 4u;

// Group 0 holds the clip. Texture draws read group 1 with bindings 0 and 1, fills group 1 with binding 2. Masked
// texture draws read their mask from group 2. Fills read the mask atlas of their quads from group 2, and the alpha
// texture of their quads from group 3.
@group(1) @binding(0) var source_texture: texture_2d<f32>;
@group(1) @binding(1) var bilinear_sampler: sampler;
@group(1) @binding(2) var gradient_texture: texture_2d<f32>;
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

// The coverage of the inner rounded rect of a ring at a pixel. Its data starts at texel `inner`.
fn ring_inner(inner: u32, to_local_rows: array<vec3<f32>, 3>, pixel: vec2<f32>) -> f32 {
    let shape = Shape(to_local_rows, clip_texel(inner), clip_texel(inner + 1u), clip_texel(inner + 2u));
    // A pixel that maps behind the viewer is not inside the inner rounded rect.
    return select(0.0, fill_coverage(shape, pixel), to_local(to_local_rows, pixel).z > 0.0);
}

// Discards the pixels that the fill does not cover. A ring is the fill of its outer rounded rect, less the coverage of
// its inner rounded rect: where the inner one lies inside the outer one, as for a border, this is the area of the ring
// in the pixel, also where both edges cross the pixel. A shadow is the fill of the rounded rect of its clip, or of 1
// minus it for a clip outside it, under the value of its region, see shadow_value(). So the three share the code of
// fill_coverage(), which takes the most registers. `draw_clip` is the coverage of the clip of the draw at the pixel,
// see draw_clip_coverage().
fn fill_painted(varyings: Varyings, draw_clip: f32) -> Painted {
    var clip = draw_clip;
    let to_local_rows = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    var paint = varyings.flags >> PAINT_SHIFT;
    var outside = false;
    // The coverage that the inner rounded rect of a ring takes away.
    var inner = 0.0;
    if RINGS && (varyings.flags & SHADOW) != 0u {
        let shadow = shadow_value(paint, varyings.position.xy);
        clip *= shadow.value;
        outside = shadow.outside;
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

// The value of a shadow at a pixel, see SHADOW: the value of its region, times a clip by coverage, and whether the
// rounded rect of its clip clips it outside.
struct ShadowValue {
    value: f32,
    outside: bool,
}

fn shadow_value(data: u32, pixel: vec2<f32>) -> ShadowValue {
    let place = clip_texel(data);
    let map_x = clip_texel(data + 1u);
    let map_y = clip_texel(data + 2u);
    let stretch = clip_texel(data + 3u);
    var position = vec2<f32>(dot(map_x.xyz, vec3<f32>(pixel, 1.0)), dot(map_y.xyz, vec3<f32>(pixel, 1.0)));
    position -= clamp(position - stretch.xy, vec2<f32>(0.0), stretch.zw);
    let mode = u32(map_y.w);
    var value = shadow_region(position, place, map_x.w, (mode & SHADOW_EXACT) != 0u);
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
    return ShadowValue(value, clip == SHADOW_OUTSIDE_ROUNDED_RECT);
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
fn texture_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let clip = draw_clip_coverage(varyings);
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
    return texture_color(varyings, color * value) * clip;
}
