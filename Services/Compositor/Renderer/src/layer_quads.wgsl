/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The quads of path coverage that a draw list composites as a layer, see `Draw::Layered`. The renderer puts blend.wgsl,
// destination.wgsl, quads.wgsl and pattern.wgsl before this file, in a module that it makes on first use. The quads of a
// draw cover all the pixels that the layer changes: those around the path are solid quads in a transparent color. The
// mask texture holds the image of a pattern, so these quads are solid or read the alpha texture.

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

// Under a clip that is only a scissor rect, the blending of the GPU gives the blend mode from the color of the layer.
@fragment
fn layer_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    return layer_quad_color(varyings);
}

// Under any other clip, the shader blends the color of the layer with a copy of the destination, see blend.wgsl. The
// draw value is the header of the draw.
@fragment
fn layer_destination_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let clip = clip_coverage(draw.clip, varyings.position.xy);
    if clip <= 0.0 {
        discard;
    }
    let destination = destination_pixel(draw, varyings.position.xy);
    return composite(layer_quad_color(varyings), 1.0, clip, destination, draw.mode);
}
