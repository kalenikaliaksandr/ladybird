/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The quads whose blend modes read the destination, see blend.wgsl. The renderer puts blend.wgsl and quads.wgsl before
// this file, in a module that it makes on first use.

// Quads with a blend mode that reads the destination, see blend.wgsl. Their draw value is the header of the draw.
@fragment
fn destination_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let kind = varyings.kind & ((1u << PAINT_SHIFT) - 1u);
    var coverage = clip_coverage(draw.clip, varyings.position.xy);
    if kind != SOLID && kind != COLOR_MASK {
        coverage *= quad_coverage(varyings, kind);
    }
    if coverage <= 0.0 {
        discard;
    }
    var color = varyings.color;
    let paint = varyings.kind >> PAINT_SHIFT;
    if paint != 0u {
        color = gradient_color(paint - 1u, varyings.position.xy, varyings.position.xy, color);
    }
    if kind == COLOR_MASK {
        color = quad_texel(varyings) * color.a;
    }
    let destination = destination_pixel(draw, varyings.position.xy);
    return composite(color, 1.0, coverage, destination, draw.mode);
}
