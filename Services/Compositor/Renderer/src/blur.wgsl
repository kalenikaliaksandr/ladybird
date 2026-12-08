/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The passes of blurs. The renderer puts region.wgsl before this file. One rect is read from a vertex buffer that
// steps once per instance. The locations must match BlurInstance in blur.rs.
struct BlurInput {
    // The rect to draw, in clip space, as (left, top, right, bottom).
    @location(0) clip_rect: vec4<f32>,
    // The target texel at the top-left corner of the rect.
    @location(1) origin: vec2<i32>,
    // Added to the position of a target texel from the origin, gives the position in the source that the pass reads.
    @location(2) offset: vec2<i32>,
    // The source texels that the pass reads, as (left, top, right, bottom).
    @location(3) source_rect: vec4<i32>,
    // Blur: the first texel of the kernel in kernel_texture, the radius, and 1 for a vertical pass.
    // Prepare: the edge mode, 1 to keep only the alpha, and the scales along x and y.
    // Output: the scales along x and y, 1 to tint the coverage, and 1 for a fractional offset.
    @location(4) params: vec4<u32>,
    // Output: the premultiplied color of the tint. Prepare: the premultiplied color that the source is read over.
    @location(5) color: vec4<f32>,
    // Prepare: the source texels that hold the image, as (left, top, right, bottom). Outside them, it is transparent.
    // Output with a fractional offset: the first two components hold the fraction as floats.
    @location(6) texels: vec4<i32>,
}

// The edge modes of a prepare pass, as BlurEdge in blur.rs.
const TRANSPARENT: u32 = 0u;
const CLAMP: u32 = 1u;
const MIRROR: u32 = 2u;

// The texture of kernel weights is 2^8 = 256 texels wide, as KERNEL_TEXTURE_WIDTH in blur.rs.
const KERNEL_WIDTH_BITS: u32 = 8u;

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var bilinear_sampler: sampler;
// The weights of a kernel at the offsets 0 to radius, four to a texel. The binding is the one of the gradient texture,
// whose bind group layout the blur passes share.
@group(1) @binding(2) var kernel_texture: texture_2d<f32>;

struct Varyings {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) origin: vec2<i32>,
    @location(1) @interpolate(flat) offset: vec2<i32>,
    @location(2) @interpolate(flat) source_rect: vec4<i32>,
    @location(3) @interpolate(flat) params: vec4<u32>,
    @location(4) @interpolate(flat) color: vec4<f32>,
    @location(5) @interpolate(flat) texels: vec4<i32>,
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex: u32, input: BlurInput) -> Varyings {
    // Two triangles that share the diagonal from the top-right corner to the bottom-left corner.
    var right = array<bool, 6>(false, true, false, false, true, true);
    var bottom = array<bool, 6>(false, false, true, true, false, true);
    let rect = input.clip_rect;
    let position = vec4<f32>(select(rect.x, rect.z, right[vertex]), select(rect.y, rect.w, bottom[vertex]), 0.0, 1.0);
    return Varyings(position, input.origin, input.offset, input.source_rect, input.params, input.color, input.texels);
}

// The position of the target texel from the origin of the rect, plus the offset.
fn source_position(varyings: Varyings) -> vec2<i32> {
    return vec2<i32>(floor(varyings.position.xy)) - varyings.origin + varyings.offset;
}

fn kernel_weights(index: u32) -> vec4<f32> {
    let width_mask = (1u << KERNEL_WIDTH_BITS) - 1u;
    return textureLoad(kernel_texture, vec2<u32>(index & width_mask, index >> KERNEL_WIDTH_BITS), 0);
}

// True in the variant of the passes for regions of one byte per texel, which blurs the first channel alone.
override MASK: bool = false;

// What a pass along one axis reads: the texel centers at the ends of the source rect along the axis, the coordinate
// of the row or column across it, and the size of a texel along it, in coordinates of the sampler.
struct Axis {
    low: f32,
    high: f32,
    across: f32,
    texel: f32,
    vertical: bool,
}

// The sampler takes the part of a texel between two texel centers with a few bits, and a point exactly on a step of
// those bits can fall to the step below by the rounding of the coordinate. The points of the passes lie on steps of
// 1/256 texel, which the kernel table and the texel centers give exactly, so they all move by a quarter of a step: the
// filter then takes the same step at every place of a texture, with rounding to the nearest step or toward zero.
const SAMPLE_NUDGE: f32 = 1.0 / 1024.0;

// Two taps of the kernel next to each other, as one bilinear sample at `point` along the axis, where the filter gives
// each tap its part of `weight`. Past the ends of the source rect, the taps read transparent texels: a sample point
// that lies past the center of the end texel moves to that center, and keeps only the part of the weight that goes to
// the end texel.
fn pair_value(point: f32, weight: f32, axis: Axis) -> vec4<f32> {
    let inside = clamp(point, axis.low, axis.high);
    let kept = weight * saturate(1.0 - abs(point - inside));
    let coordinate = (inside + SAMPLE_NUDGE) * axis.texel;
    let uv = select(vec2<f32>(coordinate, axis.across), vec2<f32>(axis.across, coordinate), axis.vertical);
    return textureSampleLevel(source, bilinear_sampler, uv, 0.0) * kept;
}

// Applies the kernel along one axis. Taps outside the source rect read transparent texels. The first texel of the
// kernel holds the weight of the center. Each texel after it holds two pairs of taps, see KernelTable in blur.rs: the
// weight of the pair, and the part of it that goes to its far tap, which is where the sample lies between the two.
@fragment
fn blur_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let center = source_position(varyings);
    let vertical = varyings.params.z != 0u;
    let rect = vec4<f32>(varyings.source_rect);
    let size = vec2<f32>(textureDimensions(source));
    let point = vec2<f32>(center) + 0.5;
    let axis = Axis(
        select(rect.x, rect.y, vertical) + 0.5,
        select(rect.z, rect.w, vertical) - 0.5,
        (select(point.y, point.x, vertical) + SAMPLE_NUDGE) / select(size.y, size.x, vertical),
        1.0 / select(size.x, size.y, vertical),
        vertical,
    );
    let along = select(point.x, point.y, vertical);
    let kernel = varyings.params.x;
    let pairs = (i32(varyings.params.y) + 1) / 2;
    var sum = load_in_region(source, center, varyings.source_rect) * kernel_weights(kernel).x;
    for (var pair = 0; pair < pairs; pair += 2) {
        let weights = kernel_weights(kernel + 1u + u32(pair / 2));
        let offsets = vec2<f32>(f32(2 * pair + 1), f32(2 * pair + 3)) + weights.yw;
        var value = pair_value(along + offsets.x, weights.x, axis) + pair_value(along - offsets.x, weights.x, axis);
        if pair + 1 < pairs {
            value += pair_value(along + offsets.y, weights.z, axis) + pair_value(along - offsets.y, weights.z, axis);
        }
        if MASK {
            sum.x += value.x;
        } else {
            sum += value;
        }
    }
    return sum;
}

// Maps a position on one axis into [start, start + size) as the mirror mode does: ... c b a | a b c ... .
fn mirrored(position: i32, start: i32, size: i32) -> i32 {
    let period = 2 * size;
    var offset = (position - start) % period;
    if offset < 0 {
        offset += period;
    }
    if offset >= size {
        offset = period - 1 - offset;
    }
    return start + offset;
}

// The texel at `position` with what the edge mode gives past `rect`, from the texels of `texels`.
fn edge_texel(position: vec2<i32>, rect: vec4<i32>, texels: vec4<i32>, mode: u32) -> vec4<f32> {
    var texel = position;
    if mode == CLAMP {
        texel = clamp(position, rect.xy, rect.zw - 1);
    } else if mode == MIRROR {
        let size = rect.zw - rect.xy;
        texel = vec2<i32>(mirrored(position.x, rect.x, size.x), mirrored(position.y, rect.y, size.y));
    }
    if any(texel < rect.xy) || any(texel >= rect.zw) {
        return vec4<f32>(0.0);
    }
    return load_in_region(source, texel, texels);
}

// Copies the source rect into a region, with what the edge mode gives past it. With scales above 1, each target
// texel gets the average of a rect of scale x by scale y source texels.
@fragment
fn prepare_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let scale = vec2<i32>(max(varyings.params.zw, vec2<u32>(1u)));
    let first = (vec2<i32>(floor(varyings.position.xy)) - varyings.origin) * scale + varyings.offset;
    var sum = vec4<f32>(0.0);
    for (var row = 0; row < scale.y; row++) {
        for (var column = 0; column < scale.x; column++) {
            sum += edge_texel(first + vec2<i32>(column, row), varyings.source_rect, varyings.texels, varyings.params.x);
        }
    }
    let color = sum / f32(scale.x * scale.y);
    if varyings.params.y != 0u {
        return vec4<f32>(color.a);
    }
    // The backdrop of a backdrop filter is read over its base color. Other passes give a transparent color.
    return color + varyings.color * (1.0 - color.a);
}

// Writes a blurred region into the target. A region of coverage is drawn in the tint color.
@fragment
fn output_fragment(varyings: Varyings) -> @location(0) vec4<f32> {
    let position = source_position(varyings);
    var point = vec2<f32>(position) + 0.5;
    if varyings.params.w != 0u {
        point -= bitcast<vec2<f32>>(varyings.texels.xy);
        let region = varyings.source_rect;
        let low = vec2<f32>(region.xy) + 0.5;
        let high = vec2<f32>(region.zw) - 0.5;
        let texel = point / vec2<f32>(varyings.params.xy) + vec2<f32>(region.xy);
        let value = textureSampleLevel(source, bilinear_sampler, clamp(texel, low, high) / vec2<f32>(textureDimensions(source)), 0.0);
        return varyings.color * value.r;
    }
    let value = read_region(source, bilinear_sampler, point, varyings.source_rect, varyings.params.xy);
    if varyings.params.z != 0u {
        return varyings.color * value.r;
    }
    return value;
}
