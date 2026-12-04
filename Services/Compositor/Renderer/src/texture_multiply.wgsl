/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Texture draws with the Multiply blend mode through dual-source blending, see multiply() in blend.rs. The renderer puts
// lcd.wgsl and the files of fills before this file, in the module that only devices with dual-source blending make.
//
// Multiply of premultiplied colors is s * (1 - da) + d * (1 - sa) + s * d in each color channel, and source-over in
// the alpha channel. Where the coverage c of the pixel is below 1, the result is d + (that - d) * c, which is the same
// formula with the source s * c. The GPU gives color * (1 - da) + d * factor in each color channel, so the draw outputs
// the source times the coverage as the color, and 1 - sa + s, of that source, as the factor. The draw then needs no
// copy of the destination. The GPU rounds the result once, where Skia's CPU raster backend rounds each product, see
// blend.wgsl: the two differ by at most 2 levels of 8 bits.
@fragment
fn texture_multiply_fragment(input: Varyings) -> DualOutput {
    var varyings = input;
    varyings.position = in_target(input.position);
    let clip = draw_clip_coverage(varyings);
    let texel = sample_source(source_texture, source_texel(varyings), varyings.rect, (varyings.flags & 1u) != 0u);
    let source = varyings.color * texel * clip;
    return DualOutput(source, vec4<f32>(vec3<f32>(1.0 - source.a) + source.rgb, 1.0));
}
