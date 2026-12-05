/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The fills and texture draws whose blend modes read the destination, see blend.wgsl. The renderer puts blend.wgsl and
// primitives.wgsl before this file, in a module that it makes on first use.

// A fill with a blend mode that reads the destination, see blend.wgsl. Its draw value is the header of the draw.
@fragment
fn fill_destination_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    var own = varyings;
    own.draw_clip = draw.clip;
    // The vertex stage read the boxes of the header of the draw, which is not a clip.
    let boxes = clip_boxes(draw.clip);
    own.clip_rows = boxes.rows;
    own.clip_columns = boxes.columns;
    let painted = fill_painted(own, draw_clip_coverage(own));
    let destination = destination_pixel(draw, varyings.position.xy);
    return composite(painted.color, 1.0, painted.coverage, destination, draw.mode);
}

// A texture draw with a blend mode that reads the destination, see blend.wgsl. The texels are the source, with the
// opacity of the draw. A draw from a mask paints its color with the texel as the coverage.
@fragment
fn texture_destination_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let clip = clip_coverage(draw.clip, varyings.position.xy);
    if clip <= 0.0 {
        discard;
    }
    let color = sample_source(source_texture, source_texel(varyings), varyings.rect, (varyings.flags & 1u) != 0u);
    let destination = destination_pixel(draw, varyings.position.xy);
    if (varyings.flags & 4u) != 0u {
        return composite(varyings.color, 1.0, clip * color.r, destination, draw.mode);
    }
    return composite(color, varyings.color.a, clip, destination, draw.mode);
}
