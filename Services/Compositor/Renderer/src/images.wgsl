/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Image draws. The renderer puts coverage.wgsl, clip.wgsl and nearest.wgsl before this file. One draw is read from a
// vertex buffer that steps once per instance. The locations must match ImageInstance in image.rs.
//
// The texels are read with loads, and filtered here: a bilinear filter mixes the four texels around the point with
// weights in floats, as Skia's CPU raster backend does, and each tap can wrap, repeat the edge or be transparent.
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
// Set by the vertex stage in the flags of the varyings of a draw that simple_color() reads: with CLAMP on both axes,
// under a map without perspective. Such a draw has no conversion, so the bit is free.
const SIMPLE: u32 = 0x80000000u;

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
    let flags = instance.flags;
    let simple = all(instance.to_local_w == vec3<f32>(0.0, 0.0, 1.0))
        && ((flags >> MODE_SHIFT) & 15u) == CLAMP
        && (flags >> CONVERSION_SHIFT) == 0u;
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
        flags | select(0u, SIMPLE, simple),
        instance.draw_clip,
        instance.to_texel.x * instance.to_local_x + instance.to_texel.z * instance.to_local_w,
        instance.to_texel.y * instance.to_local_y + instance.to_texel.w * instance.to_local_w,
        boxes.rows,
        boxes.columns,
    );
}

// The taps of the filter along one axis: the texel indices of the first and the second tap, the weight of the second,
// and whether each tap reads a texel. A tap that does not is transparent.
struct AxisTaps {
    first: i32,
    second: i32,
    fraction: f32,
    first_inside: bool,
    second_inside: bool,
}

// Maps a tap of a copy, where 0 is the first texel of the source, to a texel of the texture. The second value is 1 if
// the tap reads that texel, or 0 if it is transparent. A tap past the copy reads the texel of the copy before or after
// it that holds the center of the tap, or nothing in a gap.
fn copy_tap(index: i32, mode: u32, start: i32, size: i32, period: f32) -> vec2<i32> {
    if index >= 0 && index < size {
        return vec2<i32>(start + index, 1);
    }
    if mode == DECAL {
        return vec2<i32>(start, 0);
    }
    let center = f32(index) + 0.5 + select(-period, period, index < 0);
    let other = i32(floor(center));
    if other >= 0 && other < size {
        return vec2<i32>(start + other, 1);
    }
    return vec2<i32>(start, 0);
}

// `position` is in texels of the level. `start` and `size` give the texels of the source in the level, and `period`
// the distance from one copy to the next.
fn axis_taps(position: f32, mode: u32, start: i32, size: i32, period: f32, bilinear: bool) -> AxisTaps {
    // The copies of REPEAT touch, so the period is the size.
    let copy_period = select(period, f32(size), mode == REPEAT);
    var point = position;
    if mode == REPEAT || mode == REPEAT_WITH_GAPS {
        point = position - copy_period * floor(position / copy_period);
    }
    var taps = AxisTaps(0, 0, 0.0, true, true);
    if bilinear {
        // Texel centers are at half-integers, so the first tap is the texel center at or before the point.
        let shifted = point - 0.5;
        let first = floor(shifted);
        taps.first = i32(first);
        taps.fraction = shifted - first;
    } else {
        // A point where two texels meet takes the texel before it, see nearest.wgsl.
        taps.first = nearest_index(point);
    }
    taps.second = taps.first + 1;
    if mode == CLAMP {
        taps.first = clamp(taps.first, start, start + size - 1);
        taps.second = clamp(taps.second, start, start + size - 1);
        return taps;
    }
    let first = copy_tap(taps.first, mode, start, size, copy_period);
    let second = copy_tap(taps.second, mode, start, size, copy_period);
    taps.first = first.x;
    taps.second = second.x;
    taps.first_inside = first.y != 0;
    taps.second_inside = second.y != 0;
    return taps;
}

// Reads a texel of a level. The alpha of an opaque texture counts as 1.
fn load(level: u32, x: i32, y: i32, inside: bool, opaque: bool) -> vec4<f32> {
    if !inside {
        return vec4<f32>(0.0);
    }
    var texel: vec4<f32>;
    if level == 0u {
        texel = textureLoad(base_level, vec2<i32>(x, y), 0);
    } else {
        texel = textureLoad(mip_levels, vec2<i32>(x, y), level - 1u);
    }
    if opaque {
        texel.a = 1.0;
    }
    return texel;
}

// Returns the filtered texels of a level at `point`, in texel space.
fn sample_level(varyings: Varyings, point: vec2<f32>, level: u32) -> vec4<f32> {
    let flags = varyings.flags;
    let bilinear = (flags & BILINEAR) != 0u;
    let opaque = ((flags >> ALPHA_SHIFT) & 3u) == OPAQUE;
    var position = point;
    var start = vec2<i32>(varyings.source.xy);
    var size = vec2<i32>(varyings.source.zw) - start;
    var period = varyings.sampling.xy;
    if level > 0u {
        // Only draws whose source is the whole texture read mip levels. A level has the size of the level above,
        // halved and rounded down, so positions scale by the ratio of the sizes, as in Skia.
        let level_size = vec2<i32>(textureDimensions(mip_levels, level - 1u));
        let ratio = vec2<f32>(level_size) / vec2<f32>(textureDimensions(base_level));
        position = point * ratio;
        period = period * ratio;
        start = vec2<i32>(0);
        size = level_size;
    }
    let x = axis_taps(position.x, (flags >> MODE_SHIFT) & 3u, start.x, size.x, period.x, bilinear);
    let y = axis_taps(position.y, (flags >> (MODE_SHIFT + 2u)) & 3u, start.y, size.y, period.y, bilinear);
    let top_left = load(level, x.first, y.first, x.first_inside && y.first_inside, opaque);
    if !bilinear {
        return top_left;
    }
    let top_right = load(level, x.second, y.first, x.second_inside && y.first_inside, opaque);
    let bottom_left = load(level, x.first, y.second, x.first_inside && y.second_inside, opaque);
    let bottom_right = load(level, x.second, y.second, x.second_inside && y.second_inside, opaque);
    return mix(mix(top_left, top_right, x.fraction), mix(bottom_left, bottom_right, x.fraction), y.fraction);
}

// True in the variants of the image pipelines for steps whose draws are all SIMPLE, without a rounded rect of their own
// or ERASE, and antialiased only under a map that keeps the axes, see is_simple() in image.rs. The driver then leaves
// out the code of the other draws, which takes more registers and steps.
override SIMPLE_ONLY: bool = false;
// False in the variant of SIMPLE_ONLY for steps without draws that read mip levels, which then holds no code for them.
override SIMPLE_MIPMAPS: bool = true;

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
    let w = dot(varyings.to_local_w, pixel);
    let point = vec2<f32>(dot(varyings.texel_x, pixel), dot(varyings.texel_y, pixel)) / w;
    var taps = Taps(1u, vec2<f32>(0.0), 0u, 0.0);
    if (flags & MIPMAPS) != 0u {
        // Skia reads one level, or mixes two levels next to each other with the weight of the second.
        taps.level = u32(varyings.sampling.z) % OPACITY_STEP;
        taps.weight = varyings.sampling.w;
        if any(varyings.to_local_w.xy != vec2<f32>(0.0)) {
            taps = footprint_taps(varyings, point, w, taps.level);
        }
    }
    // Each call of sample_level() adds a copy of its long code to the shader. All taps use these two calls: with more
    // calls, the software adapter of Direct3D 12 drew nothing for some draws.
    var color = vec4<f32>(0.0);
    for (var tap = 0u; tap < taps.count; tap++) {
        let at = point + taps.span * ((f32(tap) + 0.5) / f32(taps.count) - 0.5);
        var tap_color = sample_level(varyings, at, taps.level);
        if taps.weight > 0.0 {
            tap_color = mix(tap_color, sample_level(varyings, at, taps.level + 1u), taps.weight);
        }
        color += tap_color;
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
    if SIMPLE_ONLY || (varyings.flags & SIMPLE) != 0u {
        return with_opacity(simple_color(varyings), varyings);
    }
    return with_opacity(image_color_without_opacity(varyings), varyings);
}

// The color of a SIMPLE draw before its opacity, as image_color_without_opacity() gives it, with fewer steps: the taps
// of CLAMP lie in the source or in the level.
fn simple_color(varyings: Varyings) -> vec4<f32> {
    let pixel = vec3<f32>(varyings.position.xy, 1.0);
    let point = vec2<f32>(dot(varyings.texel_x, pixel), dot(varyings.texel_y, pixel));
    let first = vec2<i32>(varyings.source.xy);
    let last = vec2<i32>(varyings.source.zw) - 1;
    let flags = varyings.flags;
    var color: vec4<f32>;
    if (flags & BILINEAR) == 0u {
        // A point where two texels meet takes the texel before it, see nearest.wgsl.
        color = textureLoad(base_level, clamp(nearest_indices(point), first, last), 0);
    } else if !SIMPLE_MIPMAPS || (flags & MIPMAPS) == 0u {
        color = clamped_bilinear(0u, point, first, last);
    } else {
        // As filtered_color() mixes the levels.
        let level = u32(varyings.sampling.z) % OPACITY_STEP;
        let weight = varyings.sampling.w;
        color = simple_level(level, point, first, last);
        if weight > 0.0 {
            color = mix(color, simple_level(level + 1u, point, first, last), weight);
        }
    }
    let alpha = (flags >> ALPHA_SHIFT) & 3u;
    if alpha == OPAQUE {
        color.a = 1.0;
    }
    if alpha == UNPREMULTIPLIED {
        color = vec4<f32>(color.rgb * color.a, color.a);
    }
    return color;
}

// The bilinear filter of a level at `point`, as sample_level() gives it in CLAMP mode: the source in the base level, the
// whole level below it.
fn simple_level(level: u32, point: vec2<f32>, first: vec2<i32>, last: vec2<i32>) -> vec4<f32> {
    if level == 0u {
        return clamped_bilinear(0u, point, first, last);
    }
    let size = vec2<i32>(textureDimensions(mip_levels, level - 1u));
    let ratio = vec2<f32>(size) / vec2<f32>(textureDimensions(base_level));
    return clamped_bilinear(level, point * ratio, vec2<i32>(0), size - 1);
}

// The bilinear filter of a level at `point` in its texels, with the taps limited to the texels from `first` to `last`.
fn clamped_bilinear(level: u32, point: vec2<f32>, first: vec2<i32>, last: vec2<i32>) -> vec4<f32> {
    // Texel centers are at half-integers, so the first tap is the texel center at or before the point.
    let shifted = point - 0.5;
    let corner = floor(shifted);
    let fraction = shifted - corner;
    let low = clamp(vec2<i32>(corner), first, last);
    let high = clamp(vec2<i32>(corner) + 1, first, last);
    let top_left = level_texel(level, low);
    let top_right = level_texel(level, vec2<i32>(high.x, low.y));
    let bottom_left = level_texel(level, vec2<i32>(low.x, high.y));
    let bottom_right = level_texel(level, high);
    return mix(mix(top_left, top_right, fraction.x), mix(bottom_left, bottom_right, fraction.x), fraction.y);
}

fn level_texel(level: u32, texel: vec2<i32>) -> vec4<f32> {
    if level == 0u {
        return textureLoad(base_level, texel, 0);
    }
    return textureLoad(mip_levels, texel, level - 1u);
}

fn image_color_without_opacity(varyings: Varyings) -> vec4<f32> {
    let flags = varyings.flags;
    var color = filtered_color(varyings);
    if ((flags >> ALPHA_SHIFT) & 3u) == UNPREMULTIPLIED {
        color = vec4<f32>(color.rgb * color.a, color.a);
    }
    return color;
}
