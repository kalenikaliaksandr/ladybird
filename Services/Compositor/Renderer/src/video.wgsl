/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// Converts the planes of a video frame into R'G'B', see video.rs. The renderer puts source_color.wgsl before this file.
// One triangle covers the target, which has the size of the frame, and each pixel reads the samples of its texel. A
// subsampled chroma plane is interpolated linearly between its samples, which lie at the centers of their blocks.
//
// The texels of the parameters:
//   0: the flags, the bit depth, and whether the chroma is subsampled along x and along y
//   1: KR, KB, and the shift that moves samples from the high bits of 16 to the low bits
//   with a tone map:
//   2: the curve above the reference white: the gain below it, the peak, and the control point of the curve
//   3 to 5: the rows of the matrix from linear BT.2020 to linear sRGB
//   6 and 7: the parametric curve that encodes linear light
//   8 on: the data of the conversion of the color space of the frame to linear BT.2020, see source_color.wgsl

// The flags, as in video.rs.
const BIPLANAR: u32 = 1u;
const IDENTITY: u32 = 2u;
const FULL_RANGE: u32 = 4u;
const TONE_MAP: u32 = 8u;
const ROLL_OFF: u32 = 16u;
const CONVERSION_TEXEL: u32 = 8u;

@group(0) @binding(0) var luma_plane: texture_2d<u32>;
// The plane of U, or of U and V.
@group(0) @binding(1) var chroma_plane: texture_2d<u32>;
// The plane of V. A frame of two planes binds the plane of U and V here as well.
@group(0) @binding(2) var v_plane: texture_2d<u32>;
@group(0) @binding(3) var parameters: texture_2d<f32>;

fn parameter(index: u32) -> vec4<f32> {
    return textureLoad(parameters, vec2<u32>(index, 0u), 0);
}

fn conversion_texel(index: u32) -> vec4<f32> {
    return parameter(index);
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4<f32> {
    // One triangle that covers the whole target: (-1, -1), (3, -1) and (-1, 3).
    let x = f32((vertex << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(vertex & 2u) * 2.0 - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

// A sample of G, B or R of a frame with the identity matrix, as the player scales it: in full range the top 8 bits, in
// limited range ITU-T H.273, section 8.3, clamped to the range and rounded to 8 bits.
fn identity_sample(sample: u32, bit_depth: u32, full_range: bool) -> f32 {
    let bits_beyond_8 = bit_depth - 8u;
    if full_range {
        return f32(sample >> bits_beyond_8) / 255.0;
    }
    let black = 16u << bits_beyond_8;
    let span = 219u << bits_beyond_8;
    let level = ((clamp(sample, black, black + span) - black) * 255u + span / 2u) / span;
    return f32(level) / 255.0;
}

// ITU-T H.273, equations 23 to 31: Y'CbCr samples to R'G'B'. As the player does, luma below black counts as black in
// limited range.
fn ycbcr_to_rgb(values: vec3<f32>, bit_depth: u32, full_range: bool, kr: f32, kb: f32) -> vec3<f32> {
    let scale = f32(1u << (bit_depth - 8u));
    var luma: f32;
    var chroma: vec2<f32>;
    if full_range {
        let maximum = f32((1u << bit_depth) - 1u);
        luma = values.x / maximum;
        chroma = (values.yz - 128.0 * scale) / maximum;
    } else {
        luma = max(values.x - 16.0 * scale, 0.0) / (219.0 * scale);
        chroma = (values.yz - 128.0 * scale) / (224.0 * scale);
    }
    let red = luma + 2.0 * (1.0 - kr) * chroma.y;
    let blue = luma + 2.0 * (1.0 - kb) * chroma.x;
    let green = (luma - kr * red - kb * blue) / (1.0 - kr - kb);
    return vec3<f32>(red, green, blue);
}

// The light of the curve above the reference white at light `x`, which is between 1 and the peak: the quadratic Bezier
// curve from (1, gain) through the control point to (peak, 1). `t` solves the x of the curve for `x`.
fn roll_off(x: f32, curve: vec4<f32>) -> f32 {
    let gain = curve.x;
    let peak = curve.y;
    let control = curve.zw;
    let a = 1.0 - 2.0 * control.x + peak;
    let b = 2.0 * (control.x - 1.0);
    let t = 2.0 * (x - 1.0) / (b + sqrt(b * b + 4.0 * a * (x - 1.0)));
    return (1.0 - t) * (1.0 - t) * gain + 2.0 * t * (1.0 - t) * control.y + t * t;
}

// Maps linear BT.2020 light into SDR, see ToneMap in video.rs.
fn tone_map(light: vec3<f32>, flags: u32) -> vec3<f32> {
    if (flags & ROLL_OFF) == 0u {
        return light;
    }
    let curve = parameter(2u);
    let brightest = max(max(light.r, light.g), light.b);
    var gain = curve.x;
    if brightest >= curve.y {
        gain = 1.0 / brightest;
    } else if brightest > 1.0 {
        gain = roll_off(brightest, curve) / brightest;
    }
    return light * gain;
}

// The U and V samples at a texel of the chroma planes, clamped to the planes.
fn chroma_samples(texel: vec2<i32>, biplanar: bool, shift: u32) -> vec2<f32> {
    let last = vec2<i32>(textureDimensions(chroma_plane)) - 1;
    let place = vec2<u32>(clamp(texel, vec2<i32>(0), last));
    if biplanar {
        return vec2<f32>(textureLoad(chroma_plane, place, 0).xy >> vec2<u32>(shift));
    }
    let u = textureLoad(chroma_plane, place, 0).x;
    let v = textureLoad(v_plane, place, 0).x;
    return vec2<f32>(vec2<u32>(u, v) >> vec2<u32>(shift));
}

@fragment
fn fragment_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let head = parameter(0u);
    let flags = u32(head.x);
    let bit_depth = u32(head.y);
    let pixel = vec2<u32>(position.xy);
    let coefficients = parameter(1u);
    let shift = u32(coefficients.z);
    let luma = textureLoad(luma_plane, pixel, 0).x >> shift;
    // The place of the center of the pixel in texels of the chroma planes, from the center of the first texel.
    let subsampled = head.zw;
    let place = (position.xy * (1.0 - 0.5 * subsampled)) - 0.5;
    let first = vec2<i32>(floor(place));
    let weight = place - floor(place);
    let biplanar = (flags & BIPLANAR) != 0u;
    let top = mix(
        chroma_samples(first, biplanar, shift),
        chroma_samples(first + vec2<i32>(1, 0), biplanar, shift),
        weight.x,
    );
    let bottom = mix(
        chroma_samples(first + vec2<i32>(0, 1), biplanar, shift),
        chroma_samples(first + vec2<i32>(1, 1), biplanar, shift),
        weight.x,
    );
    let chroma = mix(top, bottom, weight.y);
    let full_range = (flags & FULL_RANGE) != 0u;
    var rgb: vec3<f32>;
    if (flags & IDENTITY) != 0u {
        // The planes hold G, B and R, without subsampling.
        let samples = vec2<u32>(round(chroma));
        rgb = vec3<f32>(
            identity_sample(samples.y, bit_depth, full_range),
            identity_sample(luma, bit_depth, full_range),
            identity_sample(samples.x, bit_depth, full_range),
        );
    } else {
        rgb = ycbcr_to_rgb(vec3<f32>(f32(luma), chroma), bit_depth, full_range, coefficients.x, coefficients.y);
    }
    if (flags & TONE_MAP) != 0u {
        // The player maps the RGB image of the frame, which holds 8 bits per channel.
        let encoded = round(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)) * 255.0) / 255.0;
        let light = tone_map(source_to_linear(encoded, CONVERSION_TEXEL), flags);
        let srgb_light = vec3<f32>(
            dot(parameter(3u).xyz, light),
            dot(parameter(4u).xyz, light),
            dot(parameter(5u).xyz, light),
        );
        let encoding = parameter(6u);
        let encoding_rest = parameter(7u);
        rgb = vec3<f32>(
            parametric_curve(srgb_light.r, encoding, encoding_rest),
            parametric_curve(srgb_light.g, encoding, encoding_rest),
            parametric_curve(srgb_light.b, encoding, encoding_rest),
        );
    }
    return vec4<f32>(rgb, 1.0);
}
