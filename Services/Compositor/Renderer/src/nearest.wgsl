/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The nearest filter of image draws and of the image nodes of filters. The renderer puts this file before the shader
// modules that hold them.

// A point where two texels meet takes the texel before it, as in Skia. The f32 steps that map a pixel center to texel
// space can put an exact meeting point a little past it, so a point at most this many texels past it counts as on it.
const NEAREST_TIE_MARGIN: f32 = 1.0 / 1024.0;

// The index of the texel that the nearest filter takes at `point`, along one axis or two.
fn nearest_index(point: f32) -> i32 {
    return i32(ceil(point - NEAREST_TIE_MARGIN)) - 1;
}

fn nearest_indices(point: vec2<f32>) -> vec2<i32> {
    return vec2<i32>(ceil(point - NEAREST_TIE_MARGIN)) - 1;
}
