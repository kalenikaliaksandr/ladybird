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

// Discards the pixels that the fill does not cover. The local space of the fill is the space of its pattern. As
// fill_painted() without a paint: a fill with a pattern is never a ring or a shadow. FXC fails with an internal error on
// fill_painted() here.
fn pattern_fill(varyings: Varyings) -> PatternFill {
    let header = pattern_header(varyings.flags >> PAINT_SHIFT);
    let clip = draw_clip_coverage(varyings);
    if clip <= 0.0 {
        discard;
    }
    let to_local_rows = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    var coverage = clip;
    if (varyings.flags & 1u) != 0u {
        let shape = Shape(to_local_rows, varyings.rect, varyings.radii_x, varyings.radii_y);
        coverage *= fill_coverage(shape, varyings.position.xy);
        if coverage <= 0.0 {
            discard;
        }
    }
    let local = to_local(to_local_rows, varyings.position.xy);
    return PatternFill(pattern_color(header, local.xy / local.z) * varyings.color.a, coverage);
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
    // The vertex stage read the boxes of the header of the draw, which is not a clip.
    let boxes = clip_boxes(draw.clip);
    varyings.clip_rows = boxes.rows;
    varyings.clip_columns = boxes.columns;
    let fill = pattern_fill(varyings);
    let destination = destination_pixel(draw, varyings.position.xy);
    return composite(fill.color, 1.0, fill.coverage, destination, draw.mode);
}
