/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The fills of rects and rounded rects with a pattern, see pattern.wgsl. The renderer puts blend.wgsl, destination.wgsl,
// primitives.wgsl and pattern.wgsl before this file, in a module that it makes on first use.

struct PatternFill {
    // The premultiplied color of the pattern times the opacity of the draw.
    color: vec4<f32>,
    coverage: f32,
}

// Discards the pixels that the fill does not cover. The local space of the fill is the space of its pattern.
fn pattern_fill(varyings: Varyings) -> PatternFill {
    let header = pattern_header(varyings.flags >> PAINT_SHIFT);
    // The fill without its paint gives the opacity of the draw as its color.
    var plain = varyings;
    plain.flags = varyings.flags & ((1u << PAINT_SHIFT) - 1u);
    let painted = fill_painted(plain);
    let to_local_rows = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    let local = to_local(to_local_rows, varyings.position.xy);
    return PatternFill(pattern_color(header, local.xy / local.z) * painted.color.a, painted.coverage);
}

@fragment
fn pattern_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let fill = pattern_fill(varyings);
    return fill.color * fill.coverage;
}

// A fill with a pattern and a blend mode that reads the destination, see blend.wgsl. Its draw value is the header of
// the draw.
@fragment
fn pattern_destination_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    varyings.draw_clip = draw.clip;
    let fill = pattern_fill(varyings);
    let destination = destination_pixel(draw, varyings.position.xy);
    return composite(fill.color, 1.0, fill.coverage, destination, draw.mode);
}
