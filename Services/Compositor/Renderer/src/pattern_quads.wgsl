/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The quads of path coverage with a pattern, see pattern.wgsl. The renderer puts blend.wgsl, destination.wgsl,
// quads.wgsl and pattern.wgsl before this file, in a module that it makes on first use. The mask texture holds the
// image of the pattern, so these quads are solid or read the alpha texture.

// The coverage of the pixel by the quad under the clip whose value is `draw_clip`.
fn pattern_quad_coverage(varyings: Varyings, draw_clip: u32) -> f32 {
    let kind = varyings.kind & ((1u << PAINT_SHIFT) - 1u);
    var coverage = clip_coverage(draw_clip, varyings.position.xy);
    if kind == ALPHA_COLUMNS {
        let offset = vec2<u32>(vec2<i32>(floor(varyings.position.xy)) - varyings.origin);
        coverage *= whole_pixel_coverage(kind, offset, vec2<u32>(varyings.source, 0u));
    }
    if coverage <= 0.0 {
        discard;
    }
    return coverage;
}

// The premultiplied color of the pattern at the pixel, times the opacity of the draw. The space of the pattern is the
// space of target pixels.
fn pattern_quad_color(varyings: Varyings) -> vec4<f32> {
    let header = pattern_header(varyings.kind >> PAINT_SHIFT);
    return pattern_color(header, varyings.position.xy) * varyings.color.a;
}

@fragment
fn pattern_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let coverage = pattern_quad_coverage(varyings, varyings.draw_clip);
    return pattern_quad_color(varyings) * coverage;
}

// A quad with a pattern and a blend mode that reads the destination, see blend.wgsl. Its draw value is the header of
// the draw.
@fragment
fn pattern_destination_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let coverage = pattern_quad_coverage(varyings, draw.clip);
    let destination = destination_pixel(draw, varyings.position.xy);
    return composite(pattern_quad_color(varyings), 1.0, coverage, destination, draw.mode);
}
