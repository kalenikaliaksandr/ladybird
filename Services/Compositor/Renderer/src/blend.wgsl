/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The formulas of the blend modes, for the draws that read the destination and for the filters that blend two inputs.
//
// The formulas come from the Compositing and Blending specification, section 5 for the blend modes and section 9 for
// the Porter-Duff operators, in the premultiplied form that section 5.1 gives: source * (1 - destination alpha) +
// destination * (1 - source alpha) + source alpha * destination alpha * B(Cb, Cs). The rounding follows Skia's CPU
// raster backend, as black-box tests with its output show:
// - It scales the source of an 8-bit draw by the opacity of the draw as floor((source * opacity + 255) / 256) in levels.
// - It computes Multiply, Overlay, Darken, Lighten, HardLight, Difference, Exclusion, SourceAtop, DestinationAtop and
//   Xor in levels, where each product of two levels x is divided by 255 as floor((x + 255) / 256).
// - It computes SourceIn, DestinationIn, SourceOut, DestinationOut, DestinationOver, Screen, Plus, Source and Clear on
//   levels and rounds the result.
// - It draws an image with SourceOver as source + floor(destination * (256 - source alpha) / 256) in levels.
// - It computes ColorDodge, ColorBurn, SoftLight, Hue, Saturation, Color, Luminosity, PlusLighter and PlusDarker in
//   floats, with the opacity as a float factor, and rounds the result.

// The blend modes, as BlendMode in draw.rs.
const SOURCE_OVER: u32 = 0u;
const SOURCE: u32 = 1u;
const DESTINATION_OVER: u32 = 3u;
const SOURCE_IN: u32 = 4u;
const DESTINATION_IN: u32 = 5u;
const SOURCE_OUT: u32 = 6u;
const DESTINATION_OUT: u32 = 7u;
const SOURCE_ATOP: u32 = 8u;
const DESTINATION_ATOP: u32 = 9u;
const XOR: u32 = 10u;
const PLUS: u32 = 11u;
const PLUS_LIGHTER: u32 = 12u;
const PLUS_DARKER: u32 = 13u;
const MULTIPLY: u32 = 14u;
const SCREEN: u32 = 15u;
const OVERLAY: u32 = 16u;
const DARKEN: u32 = 17u;
const LIGHTEN: u32 = 18u;
const COLOR_DODGE: u32 = 19u;
const COLOR_BURN: u32 = 20u;
const HARD_LIGHT: u32 = 21u;
const SOFT_LIGHT: u32 = 22u;
const DIFFERENCE: u32 = 23u;
const EXCLUSION: u32 = 24u;
const HUE: u32 = 25u;
const SATURATION: u32 = 26u;
const COLOR: u32 = 27u;
const LUMINOSITY: u32 = 28u;

// x / 255 for a product x of two levels, as Skia's 8-bit pipeline divides it.
fn divide_255(x: vec4<f32>) -> vec4<f32> {
    return floor((x + 255.0) / 256.0);
}

// The modes that Skia computes in levels. `s` and `d` are premultiplied, in levels. Returns levels.
fn blend_levels(s: vec4<f32>, d: vec4<f32>, mode: u32) -> vec4<f32> {
    let sa = s.a;
    let da = d.a;
    // The alpha of every blend mode: source alpha + destination alpha * (1 - source alpha).
    let over = s + divide_255(d * (255.0 - sa));
    switch mode {
        case SOURCE_OVER: {
            return s + floor(d * (256.0 - sa) / 256.0);
        }
        case SOURCE: {
            return s;
        }
        case DESTINATION_OVER: {
            return s * (255.0 - da) / 255.0 + d;
        }
        case DESTINATION_OUT: {
            return d * (255.0 - sa) / 255.0;
        }
        case SOURCE_ATOP: {
            return divide_255(s * da + d * (255.0 - sa));
        }
        case XOR: {
            return divide_255(s * (255.0 - da) + d * (255.0 - sa));
        }
        case PLUS: {
            return min(s + d, vec4<f32>(255.0));
        }
        case SOURCE_IN: {
            return s * da / 255.0;
        }
        case DESTINATION_IN: {
            return d * sa / 255.0;
        }
        case SOURCE_OUT: {
            return s * (255.0 - da) / 255.0;
        }
        case SCREEN: {
            return s + d - s * d / 255.0;
        }
        case DESTINATION_ATOP: {
            return divide_255(d * sa + s * (255.0 - da));
        }
        case MULTIPLY: {
            return divide_255(s * (255.0 - da) + d * (255.0 - sa) + s * d);
        }
        case DARKEN: {
            return vec4<f32>((s + d - divide_255(max(s * da, d * sa))).rgb, over.a);
        }
        case LIGHTEN: {
            return vec4<f32>((s + d - divide_255(min(s * da, d * sa))).rgb, over.a);
        }
        case DIFFERENCE: {
            return vec4<f32>((s + d - 2.0 * divide_255(min(s * da, d * sa))).rgb, over.a);
        }
        case EXCLUSION: {
            return vec4<f32>((s + d - 2.0 * divide_255(s * d)).rgb, over.a);
        }
        case HARD_LIGHT, OVERLAY: {
            // HardLight(Cb, Cs) = Multiply(Cb, 2 Cs) for Cs <= 0.5, else Screen(Cb, 2 Cs - 1). Overlay is HardLight
            // with the source and the destination swapped.
            let low = 2.0 * s * d;
            let high = sa * da - 2.0 * (da - d) * (sa - s);
            let dark = select(2.0 * s <= vec4<f32>(sa), 2.0 * d <= vec4<f32>(da), mode == OVERLAY);
            let mixed = s * (255.0 - da) + d * (255.0 - sa) + select(high, low, dark);
            return vec4<f32>(divide_255(mixed).rgb, over.a);
        }
        default: {
            // Clear.
            return vec4<f32>(0.0);
        }
    }
}

fn luminosity(color: vec3<f32>) -> f32 {
    return dot(color, vec3<f32>(0.3, 0.59, 0.11));
}

// ClipColor and SetLum of section 5.8.
fn with_luminosity(color: vec3<f32>, value: f32) -> vec3<f32> {
    let c = color + (value - luminosity(color));
    let l = luminosity(c);
    let low = min(min(c.r, c.g), c.b);
    let high = max(max(c.r, c.g), c.b);
    var result = c;
    if low < 0.0 {
        result = l + (result - l) * l / (l - low);
    }
    if high > 1.0 {
        result = l + (result - l) * (1.0 - l) / (high - l);
    }
    return result;
}

fn saturation(color: vec3<f32>) -> f32 {
    return max(max(color.r, color.g), color.b) - min(min(color.r, color.g), color.b);
}

// SetSat of section 5.8: the channels keep their order, the smallest becomes 0 and the largest `value`.
fn with_saturation(color: vec3<f32>, value: f32) -> vec3<f32> {
    let low = min(min(color.r, color.g), color.b);
    let range = max(max(color.r, color.g), color.b) - low;
    if range <= 0.0 {
        return vec3<f32>(0.0);
    }
    return (color - low) * value / range;
}

fn soft_light(cb: f32, cs: f32) -> f32 {
    if cs <= 0.5 {
        return cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb);
    }
    var d = sqrt(cb);
    if cb <= 0.25 {
        d = ((16.0 * cb - 12.0) * cb + 4.0) * cb;
    }
    return cb + (2.0 * cs - 1.0) * (d - cb);
}

fn color_dodge(cb: f32, cs: f32) -> f32 {
    if cb == 0.0 {
        return 0.0;
    }
    if cs >= 1.0 {
        return 1.0;
    }
    return min(1.0, cb / (1.0 - cs));
}

fn color_burn(cb: f32, cs: f32) -> f32 {
    if cb >= 1.0 {
        return 1.0;
    }
    if cs <= 0.0 {
        return 0.0;
    }
    return 1.0 - min(1.0, (1.0 - cb) / cs);
}

// The modes that Skia computes in floats. `s` and `d` are premultiplied, from 0 to 1.
fn blend_floats(s: vec4<f32>, d: vec4<f32>, mode: u32) -> vec4<f32> {
    if mode == PLUS_LIGHTER {
        return min(s + d, vec4<f32>(1.0));
    }
    if mode == PLUS_DARKER {
        let sum = vec4<f32>(saturate(d.a + s.a));
        return saturate(sum - saturate(d.a - d) - saturate(s.a - s));
    }
    let cs = select(vec3<f32>(0.0), s.rgb / s.a, s.a > 0.0);
    let cb = select(vec3<f32>(0.0), d.rgb / d.a, d.a > 0.0);
    var b: vec3<f32>;
    switch mode {
        case COLOR_DODGE: {
            b = vec3<f32>(color_dodge(cb.r, cs.r), color_dodge(cb.g, cs.g), color_dodge(cb.b, cs.b));
        }
        case COLOR_BURN: {
            b = vec3<f32>(color_burn(cb.r, cs.r), color_burn(cb.g, cs.g), color_burn(cb.b, cs.b));
        }
        case SOFT_LIGHT: {
            b = vec3<f32>(soft_light(cb.r, cs.r), soft_light(cb.g, cs.g), soft_light(cb.b, cs.b));
        }
        case HUE: {
            b = with_luminosity(with_saturation(cs, saturation(cb)), luminosity(cb));
        }
        case SATURATION: {
            b = with_luminosity(with_saturation(cb, saturation(cs)), luminosity(cb));
        }
        case COLOR: {
            b = with_luminosity(cs, luminosity(cb));
        }
        default: {
            // Luminosity.
            b = with_luminosity(cb, luminosity(cs));
        }
    }
    let rgb = s.rgb * (1.0 - d.a) + d.rgb * (1.0 - s.a) + s.a * d.a * b;
    return vec4<f32>(rgb, s.a + d.a * (1.0 - s.a));
}

// The modes that Skia computes in floats, one bit for each.
const FLOAT_MODES: u32 = (1u << PLUS_LIGHTER) | (1u << PLUS_DARKER) | (1u << COLOR_DODGE) | (1u << COLOR_BURN)
    | (1u << SOFT_LIGHT) | (1u << HUE) | (1u << SATURATION) | (1u << COLOR) | (1u << LUMINOSITY);

// Returns what a draw writes at a pixel: the blend of the premultiplied source with the destination, mixed with the
// destination by the coverage of the pixel. `opacity` multiplies the source, as an 8-bit level.
fn composite(source: vec4<f32>, opacity: f32, coverage: f32, destination: vec4<f32>, mode: u32) -> vec4<f32> {
    var result: vec4<f32>;
    if ((FLOAT_MODES >> mode) & 1u) != 0u {
        result = blend_floats(source * opacity, destination, mode);
    } else {
        var s = round(source * 255.0);
        if opacity < 1.0 {
            s = floor((s * round(opacity * 255.0) + 255.0) / 256.0);
        }
        result = blend_levels(s, round(destination * 255.0), mode) / 255.0;
    }
    return destination + (result - destination) * coverage;
}
