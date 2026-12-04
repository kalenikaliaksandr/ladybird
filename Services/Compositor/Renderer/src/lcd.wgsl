/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Subpixel (LCD) glyph masks, see AtlasFormat::LcdMask in atlas.rs. This file comes first in the modules of the
// pipelines that draw them, which the renderer makes only on devices with dual-source blending. The file of fills or
// of quads comes after it, then lcd_fills.wgsl or lcd_quads.wgsl.
//
// These pipelines blend each color channel c as out.c = color.c + destination.c * (1 - factor.c), and the alpha as
// source-over does, from color.a. Each texel of an LCD mask holds the coverages (m.r, m.g, m.b) and m.a, the largest of
// them. For a premultiplied color C with alpha a, already multiplied by the clip, a pixel of the mask outputs
// color = C * m and factor = a * m. So:
//   out.c = destination.c * (1 - a * m.c) + C.c * m.c for c in red, green and blue,
//   out.a = a * m.a + destination.a * (1 - a * m.a).
// Over an opaque destination, out.a is 1. Over a destination that is not opaque, out.a is not less than any channel,
// so the pixel stays a valid premultiplied color. Every other draw of these pipelines outputs its color and its alpha
// as the factor, which is source-over in each channel: such draws join a batch of LCD masks.
enable dual_source_blending;

struct DualOutput {
    @location(0) @blend_src(0) color: vec4<f32>,
    @location(0) @blend_src(1) factor: vec4<f32>,
}

// The output of an LCD mask with the coverages of its texel.
fn lcd_output(color: vec4<f32>, coverage: vec4<f32>) -> DualOutput {
    return DualOutput(color * coverage, color.a * coverage);
}
