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

@group(2) @binding(2) var linear_clamp: sampler;
@group(2) @binding(3) var linear_repeat_x: sampler;
@group(2) @binding(4) var linear_repeat_y: sampler;
@group(2) @binding(5) var linear_repeat_xy: sampler;

// The premultiplied color at `point` in the space where the draw fills.
fn pattern_color(header: u32, point: vec2<f32>) -> vec4<f32> {
    let row_x = clip_texel(header);
    let row_y = clip_texel(header + 1u);
    let flags = u32(row_x.w);
    let position = vec2<f32>(dot(row_x.xyz, vec3<f32>(point, 1.0)), dot(row_y.xyz, vec3<f32>(point, 1.0)));
    let size = vec2<i32>(textureDimensions(mask_texture));
    let repeat = (vec2<u32>(flags) & vec2<u32>(PATTERN_REPEAT_X, PATTERN_REPEAT_Y)) != vec2<u32>(0u);
    let alpha_type = (flags >> PATTERN_ALPHA_SHIFT) & 3u;
    var color: vec4<f32>;
    if (flags & PATTERN_BILINEAR) != 0u {
        let source = vec4<f32>(vec2<f32>(0.0), vec2<f32>(size));
        let modes = select(vec2<u32>(DECAL), vec2<u32>(REPEAT), repeat);
        color = linear_color(mask_texture, mask_texture, position, source, modes, vec2<f32>(0.0), alpha_type, 0u, 0.0);
    } else {
        // A tie takes the texel after the boundary for a nearest pattern.
        let texel = vec2<i32>(floor(position));
        let wrapped = ((texel % size) + size) % size;
        let outside = texel != clamp(texel, vec2<i32>(0), size - 1);
        if any(select(outside, vec2<bool>(false), repeat)) {
            return vec4<f32>(0.0);
        }
        color = with_texture_alpha(textureLoad(mask_texture, select(texel, wrapped, repeat), 0), alpha_type);
    }
    if alpha_type == UNPREMULTIPLIED {
        color = vec4<f32>(color.rgb * color.a, color.a);
    }
    return color;
}
