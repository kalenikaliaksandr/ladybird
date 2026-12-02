/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Makes a mip level from the level above it, as Skia's CPU raster backend makes mip levels. Along an axis where the
// level above has an even size, texel i of the new level takes texels 2i and 2i + 1 with the weights 1 and 1. Where
// the size is odd, it takes texels 2i, 2i + 1 and 2i + 2 with the weights 1, 2 and 1. Where the size is 1, it takes
// that texel. Each channel of 8 bits is the weighted sum divided by the sum of the weights, rounded down. The channels
// are mixed as they are, premultiplied or not.

@group(0) @binding(0) var above: texture_2d<f32>;

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4<f32> {
    // One triangle that covers the whole level: (-1, -1), (3, -1) and (-1, 3).
    let x = f32((vertex << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(vertex & 2u) * 2.0 - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

// The weights of the taps 2i, 2i + 1 and 2i + 2 along an axis whose size in the level above is `size`.
fn axis_weights(size: i32) -> vec3<f32> {
    if size == 1 {
        return vec3<f32>(1.0, 0.0, 0.0);
    }
    if (size & 1) == 1 {
        return vec3<f32>(1.0, 2.0, 1.0);
    }
    return vec3<f32>(1.0, 1.0, 0.0);
}

@fragment
fn fragment_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let texel = vec2<i32>(floor(position.xy));
    let size = vec2<i32>(textureDimensions(above));
    let weights_x = axis_weights(size.x);
    let weights_y = axis_weights(size.y);
    // The sums are whole numbers below 2^12, and the sum of the weights is a power of two, so the division and the
    // rounding down are exact in floats.
    var sum = vec4<f32>(0.0);
    var total = 0.0;
    for (var j = 0; j < 3; j++) {
        for (var i = 0; i < 3; i++) {
            let weight = weights_x[i] * weights_y[j];
            if weight == 0.0 {
                continue;
            }
            let tap = min(texel * 2 + vec2<i32>(i, j), size - 1);
            sum += weight * round(textureLoad(above, tap, 0) * 255.0);
            total += weight;
        }
    }
    return floor(sum / total) / 255.0;
}
