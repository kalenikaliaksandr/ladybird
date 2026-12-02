/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Reads the result of a blur from its region of a texture. The renderer puts this file before blur.wgsl and
// shadow.wgsl.

// Returns the texel of `region` (left, top, right, bottom) at `texel`, or transparent black outside the region.
fn load_in_region(source: texture_2d<f32>, texel: vec2<i32>, region: vec4<i32>) -> vec4<f32> {
    if any(texel < region.xy) || any(texel >= region.zw) {
        return vec4<f32>(0.0);
    }
    return textureLoad(source, texel, 0);
}

// Returns the value of a blurred region at a texel of full resolution. `position` is the texel relative to the
// top-left corner of the region at full resolution. A region at a coarser level holds the averages of rects of
// `scale.x` by `scale.y` texels, and is filtered bilinearly. Past the texel centers at its edges, the edge texels
// repeat.
fn read_region(
    source: texture_2d<f32>,
    bilinear: sampler,
    position: vec2<i32>,
    region: vec4<i32>,
    scale: vec2<u32>,
) -> vec4<f32> {
    if all(scale <= vec2<u32>(1u)) {
        return load_in_region(source, position + region.xy, region);
    }
    // Texel centers are at half-integers at both levels.
    let point = (vec2<f32>(position) + 0.5) / vec2<f32>(scale) + vec2<f32>(region.xy);
    let low = vec2<f32>(region.xy) + 0.5;
    let high = vec2<f32>(region.zw) - 0.5;
    let size = vec2<f32>(textureDimensions(source));
    return textureSampleLevel(source, bilinear, clamp(point, low, high) / size, 0.0);
}
