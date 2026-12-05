/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The passes of filter graphs, see filter.rs. The renderer puts clip.wgsl and blend.wgsl before this file, for the
// blend modes, and source_color.wgsl, for images in other color spaces. One rect is read from a vertex buffer that steps once per instance. The locations must match
// FilterInstance in filter.rs.
struct FilterInput {
    // The rect to draw, in clip space, as (left, top, right, bottom).
    @location(0) clip_rect: vec4<f32>,
    // The target texel at the top-left corner of the rect.
    @location(1) origin: vec2<i32>,
    // Added to the position of a target texel from the origin, gives the texel of the first input, and of the second.
    @location(2) offset0: vec2<i32>,
    @location(3) offset1: vec2<i32>,
    // The texels of the first input and of the second that hold their images, as (left, top, right, bottom). The
    // images are transparent outside.
    @location(4) rect0: vec4<i32>,
    @location(5) rect1: vec4<i32>,
    // What the pass does, see each entry point.
    @location(6) params: vec4<u32>,
    @location(7) values: vec4<f32>,
    @location(8) extra: vec4<f32>,
}

@group(0) @binding(0) var input0: texture_2d<f32>;
@group(0) @binding(1) var bilinear_sampler: sampler;
@group(1) @binding(0) var input1: texture_2d<f32>;
// The data of the list: color operations and the lattices of turbulence. The binding is the one of the gradient
// texture, whose bind group layout the passes share.
@group(2) @binding(2) var data: texture_2d<f32>;

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) origin: vec2<i32>,
    @location(1) @interpolate(flat) offset0: vec2<i32>,
    @location(2) @interpolate(flat) offset1: vec2<i32>,
    @location(3) @interpolate(flat) rect0: vec4<i32>,
    @location(4) @interpolate(flat) rect1: vec4<i32>,
    @location(5) @interpolate(flat) params: vec4<u32>,
    @location(6) @interpolate(flat) values: vec4<f32>,
    @location(7) @interpolate(flat) extra: vec4<f32>,
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32, input: FilterInput) -> Varyings {
    // Two triangles that share the diagonal from the top-right corner to the bottom-left corner.
    var right = array<bool, 6>(false, true, false, false, true, true);
    var bottom = array<bool, 6>(false, false, true, true, false, true);
    let rect = input.clip_rect;
    let position = vec4<f32>(select(rect.x, rect.z, right[vertex]), select(rect.y, rect.w, bottom[vertex]), 0.0, 1.0);
    return Varyings(
        position,
        input.origin,
        input.offset0,
        input.offset1,
        input.rect0,
        input.rect1,
        input.params,
        input.values,
        input.extra,
    );
}

// The target texel from the origin of the rect.
fn local_texel(varyings: Varyings) -> vec2<i32> {
    return vec2<i32>(floor(varyings.position.xy)) - varyings.origin;
}

fn load0(texel: vec2<i32>, rect: vec4<i32>) -> vec4<f32> {
    if any(texel < rect.xy) || any(texel >= rect.zw) {
        return vec4<f32>(0.0);
    }
    return textureLoad(input0, texel, 0);
}

fn load1(texel: vec2<i32>, rect: vec4<i32>) -> vec4<f32> {
    if any(texel < rect.xy) || any(texel >= rect.zw) {
        return vec4<f32>(0.0);
    }
    return textureLoad(input1, texel, 0);
}

// The texture of data is 2^10 = 1024 texels wide, as GRADIENT_TEXTURE_WIDTH in renderer.rs.
const DATA_WIDTH_BITS: u32 = 10u;

fn data_texel(index: u32) -> vec4<f32> {
    let width_mask = (1u << DATA_WIDTH_BITS) - 1u;
    return textureLoad(data, vec2<u32>(index & width_mask, index >> DATA_WIDTH_BITS), 0);
}

// The kinds of color operations, as ColorOperation in filter.rs. Each operation is a header texel with the kind,
// then its data.
const COLOR_MATRIX: u32 = 0u;
const COLOR_TABLE: u32 = 1u;
const TO_LINEAR: u32 = 2u;
const TO_SRGB: u32 = 3u;
const FORCE_DARK: u32 = 4u;

// The transfer functions of sRGB, after the CSS Color 4 specification, section 10.2.
fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    return select(pow((c + 0.055) / 1.055, vec3<f32>(2.4)), c / 12.92, c <= vec3<f32>(0.04045));
}

// The data of conversions of color spaces, for source_color.wgsl, whose linear_to_srgb() these passes use as well.
fn conversion_texel(index: u32) -> vec4<f32> {
    return data_texel(index);
}

// The color filter that Ladybird gives images in forced dark mode: it inverts the lightness in Oklab and moves the
// grays of a band to one dark color. `color` is not premultiplied.
fn force_dark(color: vec3<f32>) -> vec3<f32> {
    let linear = srgb_to_linear(color);
    let lms = pow(
        vec3<f32>(
            0.41222146 * linear.r + 0.53633255 * linear.g + 0.051445995 * linear.b,
            0.2119035 * linear.r + 0.6806995 * linear.g + 0.10739696 * linear.b,
            0.08830246 * linear.r + 0.28171885 * linear.g + 0.6299787 * linear.b,
        ),
        vec3<f32>(1.0 / 3.0),
    );
    var l = 0.21045426 * lms.x + 0.7936178 * lms.y - 0.004072047 * lms.z;
    let a = 1.9779985 * lms.x - 2.4285922 * lms.y + 0.4505937 * lms.z;
    let b = 0.025904037 * lms.x + 0.78277177 * lms.y - 0.80867577 * lms.z;
    l = min(1.2264 - l, 1.0);
    var back = vec3<f32>(
        l + 0.39633778 * a + 0.21580376 * b,
        l - 0.105561346 * a - 0.06385417 * b,
        l - 0.08948418 * a - 1.2914855 * b,
    );
    back = back * back * back;
    let rgb = vec3<f32>(
        4.0767417 * back.x - 3.3077116 * back.y + 0.23096994 * back.z,
        -1.268438 * back.x + 2.6097574 * back.y - 0.34131938 * back.z,
        -0.0041960863 * back.x - 0.7034186 * back.y + 1.7076147 * back.z,
    );
    var inverted = clamp(linear_to_srgb(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0))), vec3<f32>(0.0), vec3<f32>(1.0));
    let epsilon = 1.0 / 255.0;
    if abs(inverted.r - inverted.g) <= epsilon && abs(inverted.r - inverted.b) <= epsilon && inverted.r < 32.0 / 255.0
        && inverted.r > 18.0 / 255.0 {
        inverted = vec3<f32>(28.0, 28.0, 30.0) / 255.0;
    }
    return inverted;
}

// Applies a chain of color operations to the first input: params.x is the first texel of the chain, params.y the
// number of operations. Each operation takes the color without premultiplication; a color whose alpha becomes 0 loses
// its channels, as it does when it is premultiplied between two operations.
@fragment
fn color_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let premultiplied = load0(local_texel(varyings) + varyings.offset0, varyings.rect0);
    var color = vec4<f32>(0.0);
    if premultiplied.a > 0.0 {
        color = vec4<f32>(premultiplied.rgb / premultiplied.a, premultiplied.a);
    }
    var index = varyings.params.x;
    for (var operation = 0u; operation < varyings.params.y; operation++) {
        let kind = u32(data_texel(index).x);
        index += 1u;
        switch kind {
            case COLOR_MATRIX: {
                let rows = mat4x4<f32>(data_texel(index), data_texel(index + 1u), data_texel(index + 2u), data_texel(index + 3u));
                // The rows of the matrix are the columns of `rows`, so the product goes from the left.
                color = clamp(color * rows + data_texel(index + 4u), vec4<f32>(0.0), vec4<f32>(1.0));
                index += 5u;
            }
            case COLOR_TABLE: {
                // Skia rounds each channel to 8 bits, halves up, to look it up, and the tables hold levels.
                let levels = vec4<u32>(floor(clamp(color, vec4<f32>(0.0), vec4<f32>(1.0)) * 255.0 + 0.5));
                color = vec4<f32>(
                    data_texel(index + levels.r).r,
                    data_texel(index + levels.g).g,
                    data_texel(index + levels.b).b,
                    data_texel(index + levels.a).a,
                ) / 255.0;
                index += 256u;
            }
            case TO_LINEAR: {
                color = vec4<f32>(srgb_to_linear(color.rgb), color.a);
            }
            case TO_SRGB: {
                color = vec4<f32>(linear_to_srgb(color.rgb), color.a);
            }
            default: {
                color = vec4<f32>(force_dark(color.rgb), color.a);
            }
        }
        if color.a <= 0.0 {
            color = vec4<f32>(0.0);
        }
    }
    return vec4<f32>(color.rgb * color.a, color.a);
}

// Copies the first input, transparent outside its rect. Merges draw each input with this and source-over blending.
@fragment
fn copy_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    return load0(local_texel(varyings) + varyings.offset0, varyings.rect0);
}

// The first input is the background, the second the foreground, as the destination and the source of the blend mode
// params.x, see blend.wgsl.
@fragment
fn blend_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let texel = local_texel(varyings);
    let background = load0(texel + varyings.offset0, varyings.rect0);
    let foreground = load1(texel + varyings.offset1, varyings.rect1);
    return composite(foreground, 1.0, 1.0, background, varyings.params.x);
}

// k1 * i1 * i2 + k2 * i1 + k3 * i2 + k4 on premultiplied colors, with i1 the foreground (the second input) and i2 the
// background (the first), as the Filter Effects specification gives feComposite with the arithmetic operator. The
// result is clamped, and no channel exceeds the alpha.
@fragment
fn arithmetic_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let texel = local_texel(varyings);
    let i2 = load0(texel + varyings.offset0, varyings.rect0);
    let i1 = load1(texel + varyings.offset1, varyings.rect1);
    let k = varyings.values;
    let result = clamp(k.x * i1 * i2 + k.y * i1 + k.z * i2 + k.w, vec4<f32>(0.0), vec4<f32>(1.0));
    return vec4<f32>(min(result.rgb, vec3<f32>(result.a)), result.a);
}

// The minimum (erode) or the maximum (dilate) of each channel over params.y texels on either side along one axis:
// params.x is 1 for the vertical axis, params.z 1 to dilate. Transparent texels outside the rect take part.
@fragment
fn morphology_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let center = local_texel(varyings) + varyings.offset0;
    let step = select(vec2<i32>(1, 0), vec2<i32>(0, 1), varyings.params.x != 0u);
    let radius = i32(varyings.params.y);
    let dilate = varyings.params.z != 0u;
    var result = load0(center, varyings.rect0);
    for (var distance = 1; distance <= radius; distance++) {
        let a = load0(center + step * distance, varyings.rect0);
        let b = load0(center - step * distance, varyings.rect0);
        if dilate {
            result = max(result, max(a, b));
        } else {
            result = min(result, min(a, b));
        }
    }
    return result;
}

fn channel(color: vec4<f32>, index: u32) -> f32 {
    return color[index & 3u];
}

// Moves each texel of the first input by the second, the map, as the Filter Effects specification gives
// feDisplacementMap: P'(x, y) = P(x + scale * (C_x(x, y) - 0.5), y + scale * (C_y(x, y) - 0.5)), with the channels
// params.x and params.y of the map without premultiplication, and values.x the scale. Skia reads the nearest texel.
@fragment
fn displacement_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let texel = local_texel(varyings);
    let map = load1(texel + varyings.offset1, varyings.rect1);
    var unpremultiplied = vec4<f32>(0.0);
    if map.a > 0.0 {
        unpremultiplied = vec4<f32>(map.rgb / map.a, map.a);
    }
    let shift = varyings.values.x * (vec2<f32>(channel(unpremultiplied, varyings.params.x), channel(unpremultiplied, varyings.params.y)) - 0.5);
    let point = vec2<f32>(texel + varyings.offset0) + 0.5 + shift;
    return load0(vec2<i32>(floor(point)), varyings.rect0);
}

// Turbulence and fractal noise, after the reference code of the Filter Effects specification, section 15.12.21
// (feTurbulence). The data holds, from texel params.x on, the lattice: for each of the 2 * 256 + 2 places, the
// gradients of the red and green channels, then those of blue and alpha, then the lattice selector. params.y is the
// number of octaves, params.z 1 for fractal noise, params.w 1 to stitch the tiles. values holds the base frequencies
// along x and y, and the point of the noise of the first texel of the rect. extra holds the map from a texel of the rect
// to the space of the noise, as (a, b, c, d) of x' = a x + c y and y' = b x + d y. rect0 holds the stitch values of the
// first octave: the width, the wrap along x, the height and the wrap along y.
const LATTICE_SIZE: u32 = 256u;
const LATTICE_MASK: i32 = 255;
const PERLIN_N: f32 = 4096.0;

struct Stitch {
    width: i32,
    height: i32,
    wrap_x: i32,
    wrap_y: i32,
}

fn lattice(index: i32, first: u32) -> i32 {
    return i32(data_texel(first + 2u * (2u * LATTICE_SIZE + 2u) + u32(index)).x);
}

fn gradient(channel_index: u32, index: i32, first: u32) -> vec2<f32> {
    let texel = data_texel(first + (channel_index / 2u) * (2u * LATTICE_SIZE + 2u) + u32(index));
    return select(texel.xy, texel.zw, (channel_index & 1u) != 0u);
}

fn s_curve(t: f32) -> f32 {
    return t * t * (3.0 - 2.0 * t);
}

fn noise2(channel_index: u32, vector: vec2<f32>, stitching: bool, stitch: Stitch, first: u32) -> f32 {
    let t = vector + PERLIN_N;
    var b00 = i32(t.x);
    var b10 = b00 + 1;
    var b01 = i32(t.y);
    var b11 = b01 + 1;
    let r0 = t - floor(t);
    let r1 = r0 - 1.0;
    if stitching {
        if b00 >= stitch.wrap_x {
            b00 -= stitch.width;
        }
        if b10 >= stitch.wrap_x {
            b10 -= stitch.width;
        }
        if b01 >= stitch.wrap_y {
            b01 -= stitch.height;
        }
        if b11 >= stitch.wrap_y {
            b11 -= stitch.height;
        }
    }
    b00 &= LATTICE_MASK;
    b10 &= LATTICE_MASK;
    b01 &= LATTICE_MASK;
    b11 &= LATTICE_MASK;
    let i = lattice(b00, first);
    let j = lattice(b10, first);
    let c00 = lattice(i + b01, first);
    let c10 = lattice(j + b01, first);
    let c01 = lattice(i + b11, first);
    let c11 = lattice(j + b11, first);
    let sx = s_curve(r0.x);
    let sy = s_curve(r0.y);
    let u0 = dot(vec2<f32>(r0.x, r0.y), gradient(channel_index, c00, first));
    let v0 = dot(vec2<f32>(r1.x, r0.y), gradient(channel_index, c10, first));
    let a = mix(u0, v0, sx);
    let u1 = dot(vec2<f32>(r0.x, r1.y), gradient(channel_index, c01, first));
    let v1 = dot(vec2<f32>(r1.x, r1.y), gradient(channel_index, c11, first));
    let b = mix(u1, v1, sx);
    return mix(a, b, sy);
}

@fragment
fn turbulence_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let first = varyings.params.x;
    let octaves = varyings.params.y;
    let fractal = varyings.params.z != 0u;
    let stitching = varyings.params.w != 0u;
    // The map of the center of the pixel, plus half a unit of the noise, as black-box tests of Skia show.
    let texel = vec2<f32>(local_texel(varyings));
    let map = varyings.extra;
    let point = vec2<f32>(map.x * texel.x + map.z * texel.y, map.y * texel.x + map.w * texel.y) + varyings.values.zw;
    var frequency = varyings.values.xy;
    var stitch = Stitch(varyings.rect0.x, varyings.rect0.z, varyings.rect0.y, varyings.rect0.w);
    var sum = vec4<f32>(0.0);
    var ratio = 1.0;
    for (var octave = 0u; octave < octaves; octave++) {
        let vector = point * frequency;
        // One call per channel, without a loop: FXC cannot compile a loop that writes a component of a vector at an
        // index that the loop counts.
        let value = vec4<f32>(
            noise2(0u, vector, stitching, stitch, first),
            noise2(1u, vector, stitching, stitch, first),
            noise2(2u, vector, stitching, stitch, first),
            noise2(3u, vector, stitching, stitch, first),
        );
        sum += select(abs(value), value, fractal) / ratio;
        frequency *= 2.0;
        ratio *= 2.0;
        if stitching {
            stitch.width *= 2;
            stitch.wrap_x = 2 * stitch.wrap_x - i32(PERLIN_N);
            stitch.height *= 2;
            stitch.wrap_y = 2 * stitch.wrap_y - i32(PERLIN_N);
        }
    }
    var color = sum;
    if fractal {
        color = (sum + 1.0) / 2.0;
    }
    color = clamp(color, vec4<f32>(0.0), vec4<f32>(1.0));
    return vec4<f32>(color.rgb * color.a, color.a);
}

// Draws the texels of rect0 of the first input into a rect of filter space, as an image draw does: values holds the
// scale and the offset from a point of filter space to a point of the input. The input is placed at the origin of
// filter space, so offset0 gives the place of a texel of the target in filter space. params.x is 1 for a bilinear
// filter. The low 2 bits of params.y are the alpha type of the texture (0 premultiplied, 1 unpremultiplied, 2 opaque),
// and the bits above them the first texel of the data of the conversion of its color space plus 1, or 0 for sRGB.
// extra holds the edges of the rect from the origin, as (left, top, right, bottom), which are antialiased. With mip
// levels, params.z is the first level to read plus 1 and params.w the bits of the weight of the next level, and the
// second input holds the levels below the base level of the texture, from level 1 on.
@fragment
fn image_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    // The part of the pixel inside the rect.
    let edges = varyings.extra;
    let pixel = vec2<f32>(local_texel(varyings));
    let covered = max(min(pixel + 1.0, edges.zw) - max(pixel, edges.xy), vec2<f32>(0.0));
    let coverage = covered.x * covered.y;
    if coverage <= 0.0 {
        discard;
    }
    let point = (vec2<f32>(local_texel(varyings) + varyings.offset0) + 0.5) * varyings.values.xy + varyings.values.zw;
    let rect = vec4<f32>(varyings.rect0);
    let alpha_type = varyings.params.y & 3u;
    let conversion = varyings.params.y >> 2u;
    var color: vec4<f32>;
    if varyings.params.z != 0u || conversion != 0u {
        // As image draws with mip levels or of converted texels: one level, or two mixed, and the filtered color is
        // not rounded.
        if varyings.params.z == 0u {
            color = image_texel(point, rect, varyings.params.x != 0u);
        } else {
            let first = varyings.params.z - 1u;
            let weight = bitcast<f32>(varyings.params.w);
            color = image_level(point, rect, first);
            if weight > 0.0 {
                color = mix(color, image_level(point, rect, first + 1u), weight);
            }
        }
        if alpha_type == 2u {
            color.a = 1.0;
        }
        if conversion != 0u {
            // The conversion reads the color without premultiplication, and its result is clamped as for image draws.
            if alpha_type != 1u {
                color = vec4<f32>(select(vec3<f32>(0.0), color.rgb / color.a, color.a > 0.0), color.a);
            }
            let linear = source_to_linear(color.rgb, conversion - 1u);
            let srgb = select(linear_to_srgb(linear), linear, conversion_texel(conversion - 1u).w > 0.5);
            return clamp(vec4<f32>(srgb * color.a, color.a), vec4<f32>(0.0), vec4<f32>(1.0)) * coverage;
        }
        if alpha_type == 1u {
            color = vec4<f32>(color.rgb * color.a, color.a);
        }
        return color * coverage;
    }
    color = image_texel(point, rect, varyings.params.x != 0u);
    if alpha_type == 2u {
        color.a = 1.0;
    }
    // As image draws do, the filtered color is rounded to 8 bits and premultiplied as 8-bit colors are.
    color = round(color * 255.0);
    if alpha_type == 1u {
        color = vec4<f32>(floor((color.rgb * color.a + 127.0) / 255.0), color.a);
    }
    return color / 255.0 * coverage;
}

// The texel of the base level of the texture of an image node at `point`: the nearest one, or bilinear filtered.
fn image_texel(point: vec2<f32>, rect: vec4<f32>, bilinear: bool) -> vec4<f32> {
    if bilinear {
        return image_level(point, rect, 0u);
    }
    // As image draws do, a point where two texels meet takes the texel before it, see nearest.wgsl.
    return textureLoad(input0, clamp(nearest_indices(point), vec2<i32>(rect.xy), vec2<i32>(rect.zw) - 1), 0);
}

// The bilinear filter of a level of the texture of an image node at `point`, in texels of the base level, whose texels
// `rect` the draw may read. A level has the size of the level above, halved and rounded down, so positions scale by
// the ratio of the sizes. As image draws do, the four texels around the point are loaded, those past the texels repeat
// the edge, and their weights are in floats.
fn image_level(point: vec2<f32>, rect: vec4<f32>, level: u32) -> vec4<f32> {
    var position = point;
    var texels = vec4<i32>(rect);
    if level > 0u {
        let level_size = vec2<i32>(textureDimensions(input1, level - 1u));
        position = point * vec2<f32>(level_size) / vec2<f32>(textureDimensions(input0));
        texels = vec4<i32>(vec2<i32>(0), level_size);
    }
    // Texel centers are at half-integers, so the first tap is the texel center at or before the point.
    let shifted = position - 0.5;
    let first = floor(shifted);
    let fraction = shifted - first;
    let low = clamp(vec2<i32>(first), texels.xy, texels.zw - 1);
    let high = clamp(vec2<i32>(first) + 1, texels.xy, texels.zw - 1);
    var top_left: vec4<f32>;
    var top_right: vec4<f32>;
    var bottom_left: vec4<f32>;
    var bottom_right: vec4<f32>;
    if level > 0u {
        top_left = textureLoad(input1, low, level - 1u);
        top_right = textureLoad(input1, vec2<i32>(high.x, low.y), level - 1u);
        bottom_left = textureLoad(input1, vec2<i32>(low.x, high.y), level - 1u);
        bottom_right = textureLoad(input1, high, level - 1u);
    } else {
        top_left = textureLoad(input0, low, 0);
        top_right = textureLoad(input0, vec2<i32>(high.x, low.y), 0);
        bottom_left = textureLoad(input0, vec2<i32>(low.x, high.y), 0);
        bottom_right = textureLoad(input0, high, 0);
    }
    return mix(mix(top_left, top_right, fraction.x), mix(bottom_left, bottom_right, fraction.x), fraction.y);
}
