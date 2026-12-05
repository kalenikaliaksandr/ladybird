/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The image draws whose blend modes read the destination, see blend.wgsl, or blend through dual-source blending, see
// dual.wgsl. The renderer puts blend.wgsl, destination.wgsl or dual.wgsl, and images.wgsl before this file, in modules
// that it makes on first use.

// An image draw with a blend mode that reads the destination, see blend.wgsl. Its draw value is the header of the
// draw.
@fragment
fn destination_fragment(input: Varyings) -> BlendOutput {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let coverage = image_coverage(varyings, draw.clip);
    return blend_output(draw, image_color(varyings), coverage, varyings.position.xy);
}
