/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Image draws of textures whose texels are in another color space than sRGB, see source_color.rs. The renderer puts
// coverage.wgsl, clip.wgsl, images.wgsl and source_color.wgsl before this file, in a module that it makes on first use.
//
// As Skia does, the texels are filtered as the texture holds them, and the filtered color is converted in floats: it is
// not rounded to 8 bits.

// The bits of the flags above this hold the first texel of the data of the conversion in the data texture, plus 1.
// image.rs has the same value.
const CONVERSION_SHIFT: u32 = 12u;

fn conversion_texel(index: u32) -> vec4<f32> {
    return clip_texel(index);
}

// The premultiplied color of the image at the pixel, in sRGB.
fn converted_color(varyings: Varyings) -> vec4<f32> {
    var color = filtered_color(varyings);
    // The conversion reads the color without premultiplication. The texels of an opaque texture read as alpha 1.
    if ((varyings.flags >> ALPHA_SHIFT) & 3u) != UNPREMULTIPLIED {
        color = vec4<f32>(select(vec3<f32>(0.0), color.rgb / color.a, color.a > 0.0), color.a);
    }
    let header = (varyings.flags >> CONVERSION_SHIFT) - 1u;
    let srgb = linear_to_srgb(source_to_linear(color.rgb, header));
    // As Skia does, the premultiplied color is clamped to 0 to 1 before the coverage and the blend, but not to alpha.
    return with_opacity(clamp(vec4<f32>(srgb * color.a, color.a), vec4<f32>(0.0), vec4<f32>(1.0)), varyings);
}

@fragment
fn converted_fragment(input: Varyings) -> @location(0) vec4<f32> {
    var varyings = input;
    varyings.position = in_target(input.position);
    let coverage = image_coverage(varyings, varyings.draw_clip);
    return converted_color(varyings) * coverage;
}
