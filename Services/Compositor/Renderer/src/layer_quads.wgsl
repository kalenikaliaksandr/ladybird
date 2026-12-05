/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The quads of path coverage that a draw list composites as a layer, see `Draw::Layered`. The renderer puts blend.wgsl,
// destination.wgsl or dual.wgsl, quads.wgsl and pattern.wgsl before this file, in modules that it makes on first use.
// The quads of a draw cover all the pixels that the layer changes: those around the path are solid quads in a
// transparent color. The mask texture holds the image of a pattern, so these quads are solid or read the alpha
// texture.

// The premultiplied color of the paint times the coverage of the path: what the layer holds at the pixel.
fn layer_quad_color(varyings: Varyings) -> vec4<f32> {
    var color = varyings.color;
    let paint = varyings.kind >> PAINT_SHIFT;
    // The space where the quads fill is the space of target pixels.
    if (paint & PATTERN_PAINT) != 0u {
        color = pattern_color(pattern_header(paint), varyings.position.xy) * color.a;
    } else if paint != 0u {
        color = gradient_color(paint - 1u, varyings.position.xy, varyings.position.xy, color);
    }
    let kind = varyings.kind & ((1u << PAINT_SHIFT) - 1u);
    if kind == ALPHA_COLUMNS {
        let offset = vec2<u32>(vec2<i32>(floor(varyings.position.xy)) - varyings.origin);
        color *= whole_pixel_coverage(kind, offset, vec2<u32>(varyings.source, 0u));
    }
    return color;
}

// The shader blends the color of the layer with a copy of the destination, see blend.wgsl, whose header is the draw
// value, or through dual-source blending, see dual.wgsl.
@fragment
fn layer_destination_fragment(input: Varyings) -> BlendOutput {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let clip = clip_coverage(draw.clip, varyings.position.xy);
    if clip <= 0.0 {
        discard;
    }
    return blend_output(draw, layer_quad_color(varyings), clip, varyings.position.xy);
}
