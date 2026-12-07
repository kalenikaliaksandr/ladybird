/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Image draws. The renderer puts coverage.wgsl, clip.wgsl and nearest.wgsl before this file. One draw is read from a
// vertex buffer that steps once per instance. The locations must match ImageInstance in image.rs.
struct ImageInput {
    // Rows of the map from a local point (x, y, 1) to clip space (x, y, w).
    @location(0) to_clip_x: vec3<f32>,
    @location(1) to_clip_y: vec3<f32>,
    @location(2) to_clip_w: vec3<f32>,
    // Rows of the map from a target pixel position (x, y, 1) to a local point in homogeneous form.
    @location(3) to_local_x: vec3<f32>,
    @location(4) to_local_y: vec3<f32>,
    @location(5) to_local_w: vec3<f32>,
    // The map from a local point to texel space: texel = local * xy + zw.
    @location(6) to_texel: vec4<f32>,
    // The quad to rasterize, as (left, top, right, bottom) in local space.
    @location(7) quad: vec4<f32>,
    // The edges that get antialiasing, in local space.
    @location(8) shape: vec4<f32>,
    // The texels that the draw reads, in texels of the texture. Whole numbers.
    @location(9) source: vec4<f32>,
    // The rounded rect that limits the draw, in local space, and its radii.
    @location(10) clip: vec4<f32>,
    @location(11) clip_radii_x: vec4<f32>,
    @location(12) clip_radii_y: vec4<f32>,
    // The distance from one copy to the next in texels, the first mip level to read and the weight of the next.
    @location(13) sampling: vec4<f32>,
    @location(14) flags: u32,
    // The clip of the draw, see clip.wgsl.
    @location(15) draw_clip: u32,
}

// The flags, as in image.rs.
const BILINEAR: u32 = 1u;
const MIPMAPS: u32 = 2u;
// Two bits of AlphaType: 0 premultiplied, 1 unpremultiplied, 2 opaque.
const ALPHA_SHIFT: u32 = 2u;
const UNPREMULTIPLIED: u32 = 1u;
const OPAQUE: u32 = 2u;
const ANTIALIAS: u32 = 16u;
const CLIP: u32 = 32u;
// Two bits for the mode of x, then two bits for the mode of y.
const MODE_SHIFT: u32 = 6u;
const ERASE: u32 = 1024u;
// The bits of the flags above this hold the first texel of the data of the conversion in the data texture, plus 1, see
// images_converted.wgsl. image.rs has the same value.
const CONVERSION_SHIFT: u32 = 12u;
// The modes of an axis. CLAMP positions are in texels of the texture, the other positions in texels of the copy at
// the tile.
const CLAMP: u32 = 0u;
const REPEAT: u32 = 1u;
const REPEAT_WITH_GAPS: u32 = 2u;
const DECAL: u32 = 3u;

// Group 0 holds the clip.
@group(1) @binding(0) var base_level: texture_2d<f32>;
// Mip levels 1 and on of the texture, as its levels 0 and on. A texture without them binds its base level here, which
// no draw then reads.
@group(1) @binding(1) var mip_levels: texture_2d<f32>;
@group(1) @binding(2) var linear_clamp: sampler;
@group(1) @binding(3) var linear_repeat_x: sampler;
@group(1) @binding(4) var linear_repeat_y: sampler;
@group(1) @binding(5) var linear_repeat_xy: sampler;

// The values of the instance that the fragment stage needs. They are the same for every vertex of the quad.
struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) to_local_x: vec3<f32>,
    @location(1) @interpolate(flat) to_local_y: vec3<f32>,
    @location(2) @interpolate(flat) to_local_w: vec3<f32>,
    @location(3) @interpolate(flat) shape: vec4<f32>,
    @location(4) @interpolate(flat) source: vec4<f32>,
    @location(5) @interpolate(flat) clip: vec4<f32>,
    @location(6) @interpolate(flat) clip_radii_x: vec4<f32>,
    @location(7) @interpolate(flat) clip_radii_y: vec4<f32>,
    @location(8) @interpolate(flat) sampling: vec4<f32>,
    @location(9) @interpolate(flat) flags: u32,
    @location(10) @interpolate(flat) draw_clip: u32,
    // Rows of the map from a target pixel position (x, y, 1) to a point in texel space in homogeneous form, with
    // to_local_w. Under a map without perspective, the third row is (0, 0, 1).
    @location(11) @interpolate(flat) texel_x: vec3<f32>,
    @location(12) @interpolate(flat) texel_y: vec3<f32>,
    @location(13) @interpolate(flat) clip_rows: vec4<f32>,
    @location(14) @interpolate(flat) clip_columns: vec4<f32>,
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32, instance: ImageInput) -> Varyings {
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
        instance.shape,
        instance.source,
        instance.clip,
        instance.clip_radii_x,
        instance.clip_radii_y,
        instance.sampling,
        instance.flags,
        instance.draw_clip,
        instance.to_texel.x * instance.to_local_x + instance.to_texel.z * instance.to_local_w,
        instance.to_texel.y * instance.to_local_y + instance.to_texel.w * instance.to_local_w,
        boxes.rows,
        boxes.columns,
    );
}

// The simple pipeline omits tiling, perspective, erasing and the rounded clip of the image. Its antialiasing uses
// the coverage of an axis-aligned rect, see variant() in image.rs.
override SIMPLE_ONLY: bool = false;

fn axis_modes(flags: u32) -> vec2<u32> {
    return (vec2<u32>(flags) >> vec2<u32>(MODE_SHIFT, MODE_SHIFT + 2u)) & vec2<u32>(3u);
}

fn with_texture_alpha(color: vec4<f32>, flags: u32) -> vec4<f32> {
    return vec4<f32>(color.rgb, select(color.a, 1.0, ((flags >> ALPHA_SHIFT) & 3u) == OPAQUE));
}

fn wrap_point(point: f32, period: f32) -> f32 {
    return point - period * floor(point / period);
}

// A nearest tap can read the copy on the other side of a seam. A negative index means it reads a gap.
fn nearest_axis(point: f32, mode: u32, start: i32, end: i32, period: f32) -> i32 {
    if mode == CLAMP {
        return clamp(nearest_index(point), start, end - 1);
    }
    let size = end - start;
    let copy_period = select(period, f32(size), mode == REPEAT);
    var at = point;
    if mode != DECAL {
        at = wrap_point(at, copy_period);
    }
    var index = nearest_index(at);
    if mode != DECAL && (index < 0 || index >= size) {
        let center = f32(index) + 0.5 + select(-copy_period, copy_period, index < 0);
        index = i32(floor(center));
    }
    return select(-1, start + index, index >= 0 && index < size);
}

fn nearest_color(varyings: Varyings, point: vec2<f32>) -> vec4<f32> {
    let first = vec2<i32>(varyings.source.xy);
    let end = vec2<i32>(varyings.source.zw);
    var texel = clamp(nearest_indices(point), first, end - 1);
    if !SIMPLE_ONLY {
        let modes = axis_modes(varyings.flags);
        if any(modes != vec2<u32>(CLAMP)) {
            texel = vec2<i32>(
                nearest_axis(point.x, modes.x, first.x, end.x, varyings.sampling.x),
                nearest_axis(point.y, modes.y, first.y, end.y, varyings.sampling.y),
            );
            if any(texel < vec2<i32>(0)) {
                return vec4<f32>(0.0);
            }
        }
    }
    return with_texture_alpha(textureLoad(base_level, texel, 0), varyings.flags);
}

fn linear_sample(image: texture_2d<f32>, uv: vec2<f32>, level: f32, repeat: vec2<bool>) -> vec4<f32> {
    if !SIMPLE_ONLY {
        if all(repeat) {
            return textureSampleLevel(image, linear_repeat_xy, uv, level);
        }
        if repeat.x {
            return textureSampleLevel(image, linear_repeat_x, uv, level);
        }
        if repeat.y {
            return textureSampleLevel(image, linear_repeat_y, uv, level);
        }
    }
    return textureSampleLevel(image, linear_clamp, uv, level);
}

fn linear_axis(point: f32, mode: u32, size: f32, period: f32) -> f32 {
    if mode == REPEAT {
        return wrap_point(point, size);
    }
    if mode == REPEAT_WITH_GAPS {
        let at = wrap_point(point, period);
        // In the gap, use the edge of the closer copy.
        return select(at, at - period, at > (size + period) * 0.5);
    }
    return point;
}

// The coverage of a copy falls from 1 to 0 over one texel of the sampled level.
fn edge_coverage(distance: vec2<f32>, size: vec2<f32>, fades: vec2<bool>) -> f32 {
    let coverage = select(vec2<f32>(1.0), clamp(distance * size + 0.5, vec2<f32>(0.0), vec2<f32>(1.0)), fades);
    return coverage.x * coverage.y;
}

fn linear_color(varyings: Varyings, point: vec2<f32>, level: u32, weight: f32) -> vec4<f32> {
    let size = vec2<f32>(textureDimensions(base_level));
    let first = varyings.source.xy;
    let end = varyings.source.zw;
    var at = point;
    var repeat = vec2<bool>(false);
    var fades = vec2<bool>(false);
    var distance = vec2<f32>(0.0);
    if !SIMPLE_ONLY {
        let modes = axis_modes(varyings.flags);
        if any(modes != vec2<u32>(CLAMP)) {
            let extent = end - first;
            let local = vec2<f32>(
                linear_axis(point.x, modes.x, extent.x, varyings.sampling.x),
                linear_axis(point.y, modes.y, extent.y, varyings.sampling.y),
            );
            at = local + select(first, vec2<f32>(0.0), modes == vec2<u32>(CLAMP));
            if all(first == vec2<f32>(0.0)) && all(end == size) {
                repeat = modes == vec2<u32>(REPEAT);
            }
            fades = modes >= vec2<u32>(REPEAT_WITH_GAPS);
            distance = min(local, extent - local) / size;
        }
    }

    var base = vec4<f32>(0.0);
    if level == 0u {
        let clamped = clamp(at, first + 0.5, end - 0.5);
        let uv = select(clamped, at, repeat) / size;
        base = with_texture_alpha(linear_sample(base_level, uv, 0.0, repeat), varyings.flags);
        if !SIMPLE_ONLY && any(fades) {
            base *= edge_coverage(distance, size, fades);
        }
        if weight == 0.0 {
            return base;
        }
    }

    // The mip levels cover the whole texture. The sampler clamps each level to its own edge texel centers.
    let first_mip = max(level, 1u) - 1u;
    var mip_weight = select(weight, 0.0, level == 0u);
    var coverage = 1.0;
    if !SIMPLE_ONLY && any(fades) {
        coverage = edge_coverage(distance, vec2<f32>(textureDimensions(mip_levels, first_mip)), fades);
        if mip_weight > 0.0 {
            let next = edge_coverage(distance, vec2<f32>(textureDimensions(mip_levels, first_mip + 1u)), fades);
            let covered_weight = mip_weight * next;
            coverage = mix(coverage, next, mip_weight);
            // Give each level its share of the covered sample.
            mip_weight = covered_weight / select(1.0, coverage, coverage > 0.0);
        }
    }
    let mip = with_texture_alpha(
        linear_sample(mip_levels, at / size, f32(first_mip) + mip_weight, repeat), varyings.flags,
    ) * coverage;
    if level == 0u {
        return mix(base, mip, weight);
    }
    return mip;
}

// The coverage of the pixel by the draw, with the clip whose value is `draw_clip`. Discards the pixels that it does not
// cover.
fn image_coverage(varyings: Varyings, draw_clip: u32) -> f32 {
    let flags = varyings.flags;
    let to_local_rows = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    // The vertex stage read the boxes of `draw_clip` only where it is the clip of the varyings.
    var coverage: f32;
    if draw_clip == varyings.draw_clip {
        let boxes = ClipBoxes(varyings.clip_rows, varyings.clip_columns);
        coverage = boxed_clip_coverage(draw_clip, boxes, varyings.position.xy);
    } else {
        coverage = clip_coverage(draw_clip, varyings.position.xy);
    }
    // A pixel that the clip leaves out needs no coverage of the image, which costs more under perspective.
    if coverage <= 0.0 {
        discard;
    }
    if SIMPLE_ONLY {
        // The map keeps the axes, so aligned_coverage() gives the value that fill_coverage() gives.
        if (flags & ANTIALIAS) != 0u {
            let shape = Shape(to_local_rows, varyings.shape, vec4<f32>(0.0), vec4<f32>(0.0));
            coverage *= aligned_coverage(shape, varyings.position.xy);
        }
        if coverage <= 0.0 {
            discard;
        }
        return coverage;
    }
    if (flags & ANTIALIAS) != 0u {
        let shape = Shape(to_local_rows, varyings.shape, vec4<f32>(0.0), vec4<f32>(0.0));
        coverage *= fill_coverage(shape, varyings.position.xy);
    }
    if (flags & CLIP) != 0u {
        let clip = Shape(to_local_rows, varyings.clip, varyings.clip_radii_x, varyings.clip_radii_y);
        coverage *= fill_coverage(clip, varyings.position.xy);
    }
    if coverage <= 0.0 {
        discard;
    }
    return coverage;
}

@fragment
fn fragment_main(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let coverage = image_coverage(varyings, varyings.draw_clip);
    if !SIMPLE_ONLY && (varyings.flags & ERASE) != 0u {
        return vec4<f32>(coverage);
    }
    return image_color(varyings) * coverage;
}

// The filtered texels of the image at the pixel, as the texture holds them.
fn filtered_color(varyings: Varyings) -> vec4<f32> {
    let flags = varyings.flags;
    let pixel = vec3<f32>(varyings.position.xy, 1.0);
    let w = select(dot(varyings.to_local_w, pixel), 1.0, SIMPLE_ONLY);
    let point = vec2<f32>(dot(varyings.texel_x, pixel), dot(varyings.texel_y, pixel)) / w;
    if (flags & BILINEAR) == 0u {
        return nearest_color(varyings, point);
    }
    var taps = Taps(1u, vec2<f32>(0.0), 0u, 0.0);
    if (flags & MIPMAPS) != 0u {
        taps.level = u32(varyings.sampling.z) % OPACITY_STEP;
        taps.weight = varyings.sampling.w;
        if !SIMPLE_ONLY && any(varyings.to_local_w.xy != vec2<f32>(0.0)) {
            taps = footprint_taps(varyings, point, w, taps.level);
        }
    }
    // Keep one call site for the sampling code, which the driver can inline.
    var color = vec4<f32>(0.0);
    for (var tap = 0u; tap < taps.count; tap++) {
        let at = point + taps.span * ((f32(tap) + 0.5) / f32(taps.count) - 0.5);
        color += linear_color(varyings, at, taps.level, taps.weight);
    }
    return color / f32(taps.count);
}

// The taps of the filter at a pixel: `count` taps over `span` in texel space, centered on the point, each from level
// `level`, mixed with the next level by `weight`.
struct Taps {
    count: u32,
    span: vec2<f32>,
    level: u32,
    weight: f32,
}

// The most taps along the longer axis of the footprint of a pixel, see footprint_taps().
const MOST_TAPS: u32 = 8u;

// The taps at the pixel under perspective, which changes the footprint of a pixel in texels over the draw, and makes it
// long and narrow where the draw is seen at a low angle. The taps lie along the longer axis of the footprint, up to
// MOST_TAPS, each from the level that image.rs chooses for a draw whose pixels span the length of one tap: half a level
// finer than log2 of that length, down to the deepest level, `deepest`.
fn footprint_taps(varyings: Varyings, point: vec2<f32>, w: f32, deepest: u32) -> Taps {
    // The distances in texels that the pixel spans along x and along y.
    let along_x = (vec2<f32>(varyings.texel_x.x, varyings.texel_y.x) - point * varyings.to_local_w.x) / w;
    let along_y = (vec2<f32>(varyings.texel_x.y, varyings.texel_y.y) - point * varyings.to_local_w.y) / w;
    let longer = select(along_y, along_x, length(along_x) >= length(along_y));
    let major = max(length(longer), 1e-6);
    let minor = max(abs(along_x.x * along_y.y - along_x.y * along_y.x) / major, 1e-6);
    let count = u32(clamp(ceil(major / minor), 1.0, f32(MOST_TAPS)));
    let chosen = clamp(log2(major / f32(count)) - 0.5, 0.0, f32(deepest));
    return Taps(count, longer, u32(floor(chosen)), chosen - floor(chosen));
}

// The opacity of a draw in levels is stored times this value in sampling.z, above its first mip level, as in image.rs.
const OPACITY_STEP: u32 = 16u;

// The premultiplied color times the opacity of the draw.
fn with_opacity(color: vec4<f32>, varyings: Varyings) -> vec4<f32> {
    return color * (floor(varyings.sampling.z / f32(OPACITY_STEP)) / 255.0);
}

// The premultiplied color of the image at the pixel.
fn image_color(varyings: Varyings) -> vec4<f32> {
    return with_opacity(image_color_without_opacity(varyings), varyings);
}

fn image_color_without_opacity(varyings: Varyings) -> vec4<f32> {
    let flags = varyings.flags;
    var color = filtered_color(varyings);
    if ((flags >> ALPHA_SHIFT) & 3u) == UNPREMULTIPLIED {
        color = vec4<f32>(color.rgb * color.a, color.a);
    }
    return color;
}
