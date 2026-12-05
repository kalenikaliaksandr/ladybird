/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The draws of the blend modes that dual-source blending gives, see blend.rs. This file comes first in the modules of
// these draws, in place of destination.wgsl, with the files and the entry points of the draws that read the
// destination. Only devices with dual-source blending make them.
//
// The GPU gives color * F + destination * factor, where F is the factor of the pipeline for the source. The draw
// outputs the premultiplied source times the coverage c of the pixel as the color, and as the factor:
//   Multiply: 1 - source alpha + source in each color channel, with source-over in the alpha channel;
//   SourceIn and SourceOut, with F = destination alpha or 1 - destination alpha: 1 - c, so the destination stays where
//   the draw does not cover the pixel;
//   DestinationIn and DestinationAtop, with F = 0 or 1 - destination alpha: 1 - c + source alpha.
enable dual_source_blending;

// The blend mode of the pipeline, as BlendMode in draw.rs and blend.wgsl. Each pipeline sets it.
override DUAL_MODE: u32 = MULTIPLY;

// What the draws that read the destination take of their header. Here the value of the instance is the clip.
struct DestinationDraw {
    mode: u32,
    clip: u32,
}

fn destination_draw(clip: u32) -> DestinationDraw {
    return DestinationDraw(DUAL_MODE, clip);
}

struct BlendOutput {
    @location(0) @blend_src(0) color: vec4<f32>,
    @location(0) @blend_src(1) factor: vec4<f32>,
}

fn blend_output(draw: DestinationDraw, source: vec4<f32>, coverage: f32, pixel: vec2<f32>) -> BlendOutput {
    let color = source * coverage;
    switch draw.mode {
        case MULTIPLY: {
            return BlendOutput(color, vec4<f32>(vec3<f32>(1.0 - color.a) + color.rgb, 1.0));
        }
        case SOURCE_IN, SOURCE_OUT: {
            return BlendOutput(color, vec4<f32>(1.0 - coverage));
        }
        default: {
            return BlendOutput(color, vec4<f32>(1.0 - coverage + color.a));
        }
    }
}
