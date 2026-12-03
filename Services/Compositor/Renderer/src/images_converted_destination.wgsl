/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The draws of images in another color space than sRGB whose blend modes read the destination, see blend.wgsl. The
// renderer puts blend.wgsl, images.wgsl, source_color.wgsl and images_converted.wgsl before this file, in a module that
// it makes on first use.

@fragment
fn converted_destination_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let coverage = image_coverage(varyings, draw.clip);
    let destination = destination_pixel(draw, varyings.position.xy);
    return composite(converted_color(varyings), 1.0, coverage, destination, draw.mode);
}
