/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The image draws whose blend modes read the destination, see blend.wgsl. The renderer puts blend.wgsl and images.wgsl
// before this file, in a module that it makes on first use.

// An image draw with a blend mode that reads the destination, see blend.wgsl. Its draw value is the header of the
// draw.
@fragment
fn destination_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let coverage = image_coverage(varyings, draw.clip);
    let destination = destination_pixel(draw, varyings.position.xy);
    return composite(image_color(varyings), 1.0, coverage, destination, draw.mode);
}
