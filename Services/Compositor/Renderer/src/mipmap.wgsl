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

// The normalized center of the new texel is the center of its footprint in the level above.
@fragment
fn fragment_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let size = max(textureDimensions(above) / 2u, vec2<u32>(1u));
    return textureSampleLevel(above, linear_clamp, position.xy / vec2<f32>(size), 0.0);
}

// Filter image nodes keep their weighted mip levels and round each channel down.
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
fn filter_fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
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
