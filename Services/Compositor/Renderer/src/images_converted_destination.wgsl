/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The draws of images in another color space than sRGB whose blend modes read the destination, see blend.wgsl, or
// blend through dual-source blending, see dual.wgsl. The renderer puts blend.wgsl, destination.wgsl or dual.wgsl,
// images.wgsl, source_color.wgsl and images_converted.wgsl before this file, in modules that it makes on first use.

@fragment
fn converted_destination_fragment(input: Varyings) -> BlendOutput {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let coverage = image_coverage(varyings, draw.clip);
    return blend_output(draw, converted_color(varyings), coverage, varyings.position.xy);
}
