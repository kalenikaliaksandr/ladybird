/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Patterns: fills that draw their pixels with an image, see `Pattern` in draw.rs. The renderer puts this file into the
// modules of the fills and of the quads with a pattern, which it makes on first use. Both declare mask_texture, which
// holds the image of the pattern here, as these draws read no mask.
//
// A pattern is two texels of the data texture, which renderer/canvas.rs writes: the two rows of the affine map from
// the space where the draw fills to texels of the image, and after the first row, the flags.

// The flags of a pattern.
const PATTERN_BILINEAR: u32 = 1u;
const PATTERN_REPEAT_X: u32 = 2u;
const PATTERN_REPEAT_Y: u32 = 4u;
// Two bits of AlphaType: 0 premultiplied, 1 unpremultiplied, 2 opaque.
const PATTERN_ALPHA_SHIFT: u32 = 3u;

// The paint of a draw with a pattern holds this bit, its highest one, and below it the first texel of the pattern plus
// 1. instance.rs has the same value.
const PATTERN_PAINT: u32 = 0x4000000u;

// The first texel of the pattern of a paint.
fn pattern_header(paint: u32) -> u32 {
    return (paint & (PATTERN_PAINT - 1u)) - 1u;
}

// Maps a tap of the filter to a texel of an axis of `size` texels. The second value is 1 if the tap reads that texel,
// or 0 if it is transparent. With a repeat, a tap past the image reads the texel of the next copy.
fn pattern_tap(index: i32, size: i32, repeats: bool) -> vec2<i32> {
    if repeats {
        return vec2<i32>(((index % size) + size) % size, 1);
    }
    return vec2<i32>(clamp(index, 0, size - 1), i32(index >= 0 && index < size));
}

fn pattern_load(x: vec2<i32>, y: vec2<i32>, opaque: bool) -> vec4<f32> {
    if x.y == 0 || y.y == 0 {
        return vec4<f32>(0.0);
    }
    var texel = textureLoad(mask_texture, vec2<i32>(x.x, y.x), 0);
    if opaque {
        texel.a = 1.0;
    }
    return texel;
}

// The premultiplied color of the pattern whose data starts at texel `header`, at `point` in the space where the draw
// fills. The four texels around the point are mixed with weights in floats, as Skia's CPU raster backend mixes them.
fn pattern_color(header: u32, point: vec2<f32>) -> vec4<f32> {
    let row_x = clip_texel(header);
    let row_y = clip_texel(header + 1u);
    let flags = u32(row_x.w);
    let position = vec2<f32>(dot(row_x.xyz, vec3<f32>(point, 1.0)), dot(row_y.xyz, vec3<f32>(point, 1.0)));
    let size = vec2<i32>(textureDimensions(mask_texture));
    let repeat_x = (flags & PATTERN_REPEAT_X) != 0u;
    let repeat_y = (flags & PATTERN_REPEAT_Y) != 0u;
    let alpha_type = (flags >> PATTERN_ALPHA_SHIFT) & 3u;
    let opaque = alpha_type == 2u;
    var color: vec4<f32>;
    if (flags & PATTERN_BILINEAR) != 0u {
        // Texel centers are at half-integers, so the first tap is the texel center at or before the point.
        let shifted = position - 0.5;
        let first = floor(shifted);
        let fraction = shifted - first;
        let x0 = pattern_tap(i32(first.x), size.x, repeat_x);
        let x1 = pattern_tap(i32(first.x) + 1, size.x, repeat_x);
        let y0 = pattern_tap(i32(first.y), size.y, repeat_y);
        let y1 = pattern_tap(i32(first.y) + 1, size.y, repeat_y);
        let top = mix(pattern_load(x0, y0, opaque), pattern_load(x1, y0, opaque), fraction.x);
        let bottom = mix(pattern_load(x0, y1, opaque), pattern_load(x1, y1, opaque), fraction.x);
        color = mix(top, bottom, fraction.y);
    } else {
        let texel = vec2<i32>(floor(position));
        color = pattern_load(pattern_tap(texel.x, size.x, repeat_x), pattern_tap(texel.y, size.y, repeat_y), opaque);
    }
    // Skia keeps the filtered color of an image shader in floats, unlike that of an image draw: it is not rounded to
    // 8 bits before it is premultiplied.
    if alpha_type == 1u {
        color = vec4<f32>(color.rgb * color.a, color.a);
    }
    return color;
}
