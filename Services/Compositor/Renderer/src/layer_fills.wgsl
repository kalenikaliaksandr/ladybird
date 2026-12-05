/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The fills of rects and rounded rects that a draw list composites as a layer, see `Draw::Layered`. The renderer puts
// blend.wgsl, destination.wgsl or dual.wgsl, primitives.wgsl and pattern.wgsl before this file, in modules that it
// makes on first use. The quad of such a fill covers all the pixels that the layer changes, not only its shape.

struct LayerFill {
    // The premultiplied color of the paint times the coverage of the shape: what the layer holds at the pixel.
    color: vec4<f32>,
    // The coverage of the clip.
    clip: f32,
}

// Discards only the pixels outside the clip. A pixel that the shape does not cover has a transparent color.
fn layer_fill(varyings: Varyings, draw_clip: u32) -> LayerFill {
    let clip = clip_coverage(draw_clip, varyings.position.xy);
    if clip <= 0.0 {
        discard;
    }
    let to_local_rows = array<vec3<f32>, 3>(varyings.to_local_x, varyings.to_local_y, varyings.to_local_w);
    let local = to_local(to_local_rows, varyings.position.xy);
    // A pixel that maps behind the viewer is not inside the shape.
    if local.z <= 0.0 {
        return LayerFill(vec4<f32>(0.0), clip);
    }
    let point = local.xy / local.z;
    var coverage: f32;
    if (varyings.flags & 1u) != 0u {
        let shape = Shape(to_local_rows, varyings.rect, varyings.radii_x, varyings.radii_y);
        coverage = fill_coverage(shape, varyings.position.xy);
    } else {
        // Without antialiasing, a pixel is filled if its center is inside the rect.
        coverage = f32(all(point >= varyings.rect.xy) && all(point < varyings.rect.zw));
    }
    if coverage <= 0.0 {
        return LayerFill(vec4<f32>(0.0), clip);
    }
    var color = varyings.color;
    let paint = varyings.flags >> PAINT_SHIFT;
    if (paint & PATTERN_PAINT) != 0u {
        color = pattern_color(pattern_header(paint), point) * color.a;
    } else if paint != 0u {
        color = gradient_color(paint - 1u, point, varyings.position.xy, color);
    }
    return LayerFill(color * coverage, clip);
}

// The shader blends the color of the layer with a copy of the destination, see blend.wgsl, whose header is the draw
// value, or through dual-source blending, see dual.wgsl.
@fragment
fn layer_destination_fragment(input: Varyings) -> BlendOutput {
    var varyings = input;
    varyings.position = in_target(input.position);
    let draw = destination_draw(varyings.draw_clip);
    let layer = layer_fill(varyings, draw.clip);
    return blend_output(draw, layer.color, layer.clip, varyings.position.xy);
}
