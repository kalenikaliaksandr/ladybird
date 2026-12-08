/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

@group(0) @binding(0) var above: texture_2d<f32>;
@group(0) @binding(1) var linear_clamp: sampler;

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4<f32> {
    // One triangle that covers the whole level: (-1, -1), (3, -1) and (-1, 3).
    let x = f32((vertex << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(vertex & 2u) * 2.0 - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

// A tap on the border between two texels of the level above takes both in equal parts. Along an even side, one tap
// takes the two texels of the new texel. An odd side has one texel more than two for each new texel. There, a second
// tap one texel farther gives three texels the weights 1/4, 1/2 and 1/4, so that the level leaves out no texel.
@fragment
fn fragment_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let above_size = textureDimensions(above);
    let size = vec2<f32>(above_size);
    let odd = ((above_size % vec2<u32>(2u)) == vec2<u32>(1u)) & (above_size > vec2<u32>(1u));
    let first = 2.0 * position.xy / size;
    if !any(odd) {
        return textureSampleLevel(above, linear_clamp, first, 0.0);
    }
    let second = first + select(vec2<f32>(0.0), vec2<f32>(1.0), odd) / size;
    return 0.25
        * (textureSampleLevel(above, linear_clamp, first, 0.0)
            + textureSampleLevel(above, linear_clamp, vec2<f32>(second.x, first.y), 0.0)
            + textureSampleLevel(above, linear_clamp, vec2<f32>(first.x, second.y), 0.0)
            + textureSampleLevel(above, linear_clamp, second, 0.0));
}
