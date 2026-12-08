/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Gaussian blurs on the GPU and the textures that their passes use.
//!
//! At full resolution below sigma 2, the kernel is a sampled Gaussian with a radius of ceil(3 * sigma).
//! From sigma 2 on, it is the convolution of three boxes, as described in the SVG specification.
//! Let d = floor(sigma * 3 * sqrt(2 * pi) / 4 + 0.5). If d is odd, all three boxes have width d and are centered on
//! the texel. If d is even, two boxes of width d are centered half a texel to each side, and one centered box has
//! width d + 1.
//!
//! A blur pass applies the kernel of one axis, whose weights the renderer computes on the CPU and puts into a texture of
//! floats. It loads the center texel, and takes each two taps next to each other with one bilinear sample between
//! them, at the point where the filter gives each tap its weight. A pass over a region reads transparent texels outside
//! it.
//!
//! Each axis runs at the coarsest power-of-two scale where sigma is at least 6 texels for shadows or 3 for filters.
//! The first coarser level starts at sigma 12 for shadows or 6 for filters, measured at full resolution. At a coarser
//! level, each texel is the average of `scale` input texels along the axis. The result is read with bilinear filtering.
//! The kernel uses three boxes of fractional width. Its variance is the variance of the full-resolution kernel minus
//! the variance from averaging and filtering. The coarser levels can change pixel values by a few 8-bit levels.

use crate::draw::IntRect;
use crate::gpu;
use crate::renderer::TEXTURE_FORMAT;
use ak::math::exp;
use bytemuck::{Pod, Zeroable};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::time::{Duration, Instant};

/// Skia's blur image filter samples a Gaussian below this sigma, and applies three box blurs from it on.
const BOX_SIGMA: f64 = 2.0;

/// A blur of a shadow runs at the coarsest level where sigma is still at least this many texels of the level.
const LEVEL_SIGMA: f64 = 6.0;

/// A filter or backdrop blur runs at the coarsest level where sigma is still at least this many texels of the level.
/// The first coarser level starts at a sigma of 6 texels at full resolution.
const FILTER_LEVEL_SIGMA: f64 = 3.0;

/// A larger sigma counts as this one. Its kernel reaches about 1410 texels.
pub(crate) const MAX_SIGMA: f64 = 500.0;

/// Filters can use a coarser level and larger work textures than the shadow cache.
pub const MAX_FILTER_SIGMA: f32 = 768.0;

/// At this sigma and below, the sampled Gaussian changes an 8-bit channel by less than half a level.
const MINIMUM_SIGMA: f64 = 0.25;

/// The most taps on either side of the center that a pass accepts. The selected kernels need at most 33 for shadows
/// and 18 for filters, including kernels at full resolution.
pub(crate) const MAX_RADIUS: u32 = 48;

/// The width of the texture of kernel weights, in texels of four 32-bit floats. blur.wgsl has the same value.
pub(crate) const KERNEL_TEXTURE_WIDTH: u32 = 256;

/// The most rows of the texture of kernel weights. A blur whose kernel does not fit is not drawn.
pub(crate) const MAX_KERNEL_TEXTURE_ROWS: u32 = 256;

/// The sides of the textures that blurs draw into are multiples of this size.
const POOL_SIDE_STEP: u32 = 256;

/// The largest side of such a texture for the regions of shadows. The device limit can be lower. A filter takes
/// textures up to the device limit.
pub(crate) const MAX_POOL_SIDE: u32 = 4096;

/// A free texture of the pool that this many draw lists and blurs in a row did not use is dropped.
const POOL_KEEP_ROUNDS: u64 = 60;

/// The free textures of the pool take at most this many bytes. The oldest go first.
pub(crate) const POOL_FREE_BUDGET: u64 = 24 << 20;

const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(KERNEL_TEXTURE_WIDTH.is_power_of_two());
    assert!(KERNEL_TEXTURE_WIDTH <= limits.max_texture_dimension_2d);
    assert!(MAX_KERNEL_TEXTURE_ROWS <= limits.max_texture_dimension_2d);
    assert!(MAX_POOL_SIDE.is_multiple_of(POOL_SIDE_STEP));
};

/// The sigma in target texels that a blur applies, or 0 if the blur is too small to see or the sigma is NaN.
pub(crate) fn applied_sigma(sigma: f64) -> f64 {
    if sigma.is_nan() || sigma <= MINIMUM_SIGMA {
        return 0.0;
    }
    sigma.min(MAX_SIGMA)
}

pub(crate) fn applied_filter_sigma(sigma: f32) -> f64 {
    let sigma = f64::from(sigma);
    if sigma.is_nan() || sigma <= MINIMUM_SIGMA {
        return 0.0;
    }
    sigma.min(f64::from(MAX_FILTER_SIGMA))
}

/// The factor by which the level of a blur is coarser than full resolution along an axis, a power of two. An axis
/// without a blur stays at full resolution.
pub(crate) fn level_scale(sigma: f64) -> u32 {
    scale_for(sigma, LEVEL_SIGMA)
}

/// As `level_scale()`, for the blurs of filters, see FILTER_LEVEL_SIGMA.
pub(crate) fn filter_level_scale(sigma: f64) -> u32 {
    scale_for(sigma, FILTER_LEVEL_SIGMA)
}

fn scale_for(sigma: f64, level_sigma: f64) -> u32 {
    let mut scale = 1;
    while sigma / f64::from(scale * 2) >= level_sigma {
        scale *= 2;
    }
    scale
}

/// The weights of the kernel that a blur applies at the level of `scale` along one axis, at the offsets -radius to
/// radius, with the radius as the index of the middle.
fn level_kernel(sigma: f64, scale: u32) -> Vec<f64> {
    if scale == 1 {
        return full_kernel(sigma);
    }
    // At a coarser level, the full-resolution kernel is three boxes. A box of n texels has a variance of
    // (n^2 - 1) / 12. The variances of the boxes add up.
    let variance: f64 = box_widths(sigma)
        .iter()
        .map(|width| (width * width - 1) as f64 / 12.0)
        .sum();
    // Averaging `scale` texels adds a variance of (scale^2 - 1) / 12, and linear filtering from the level adds that of
    // a tent of the same size, (scale^2 - 1) / 6. Both are in texels of full resolution.
    let scale_squared = f64::from(scale) * f64::from(scale);
    fractional_triple_box((variance - (scale_squared - 1.0) / 4.0) / scale_squared)
}

/// The sigma of a blur by three boxes of continuous width, see shadow.rs, whose profile is nearest to that of Skia's kernel
/// at full resolution applied to the coverage of the pixels of a shape. From BOX_SIGMA on, it has the variance of that
/// kernel and 1/12 more for the area of a pixel, which keeps the profiles within 1 level. Below, the sampled Gaussian is
/// nearest to the boxes of its own sigma, though up to 2 levels off from sigma 1.5 and up to 11 levels at sigma 0.5.
pub(crate) fn coverage_sigma(sigma: f64) -> f64 {
    if sigma < BOX_SIGMA {
        return sigma;
    }
    let variance: f64 = box_widths(sigma)
        .iter()
        .map(|width| (width * width - 1) as f64 / 12.0)
        .sum();
    (variance + 1.0 / 12.0).sqrt()
}

/// The widths of Skia's three boxes for the sigma.
fn box_widths(sigma: f64) -> [i64; 3] {
    let window = (sigma * 3.0 * (2.0 * PI).sqrt() / 4.0 + 0.5).floor() as i64;
    if window % 2 == 1 {
        [window; 3]
    } else {
        [window, window, window + 1]
    }
}

/// How far in texels of full resolution a blur with the kernel at the level of `scale` reads from its input along one
/// axis. At a level, the averaging and the bilinear filtering reach one texel of the level further each.
pub(crate) fn reach(kernel: KernelRef, scale: u32) -> u32 {
    if scale == 1 {
        kernel.radius
    } else {
        (kernel.radius + 2) * scale
    }
}

/// Skia's kernel at full resolution.
fn full_kernel(sigma: f64) -> Vec<f64> {
    if sigma <= 0.0 {
        return vec![1.0];
    }
    if sigma < BOX_SIGMA {
        let radius = (3.0 * sigma).ceil() as i64;
        let weights: Vec<f64> = (-radius..=radius)
            .map(|offset| exp(-((offset * offset) as f64) / (2.0 * sigma * sigma)))
            .collect();
        let sum: f64 = weights.iter().sum();
        return weights.iter().map(|weight| weight / sum).collect();
    }
    // For an odd window, three boxes centered on the texel. For an even one, two boxes of the window, half a texel left
    // and right of the center, and a centered box one texel wider. Either way, the sum of the boxes is centered.
    let mut kernel = vec![1.0];
    for width in box_widths(sigma) {
        kernel = convolve(&kernel, &vec![1.0 / width as f64; width as usize]);
    }
    kernel
}

fn convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
    let mut result = vec![0.0; a.len() + b.len() - 1];
    for (i, x) in a.iter().enumerate() {
        for (j, y) in b.iter().enumerate() {
            result[i + j] += x * y;
        }
    }
    result
}

/// The variance of a centered kernel.
fn variance(kernel: &[f64]) -> f64 {
    let radius = (kernel.len() / 2) as f64;
    kernel
        .iter()
        .enumerate()
        .map(|(index, weight)| {
            let offset = index as f64 - radius;
            offset * offset * weight
        })
        .sum()
}

/// A box of `width` texels around the center texel, where the two end texels get the part of their width that is
/// inside the box.
fn fractional_box(width: f64) -> Vec<f64> {
    let radius = ((width - 1.0) / 2.0).ceil().max(0.0) as i64;
    (-radius..=radius)
        .map(|offset| {
            let offset = offset as f64;
            ((offset + 0.5).min(width / 2.0) - (offset - 0.5).max(-width / 2.0)).max(0.0) / width
        })
        .collect()
}

/// Three equal boxes of the width that gives the variance.
fn fractional_triple_box(target_variance: f64) -> Vec<f64> {
    if target_variance.is_nan() || target_variance <= 0.0 {
        return vec![1.0];
    }
    // The variance of a box grows with its width, so the width can be found by halving an interval that holds it.
    let (mut low, mut high) = (1.0, 2.0 * target_variance.sqrt() + 4.0);
    for _ in 0..48 {
        let middle = 0.5 * (low + high);
        if 3.0 * variance(&fractional_box(middle)) < target_variance {
            low = middle;
        } else {
            high = middle;
        }
    }
    let one = fractional_box(high);
    convolve(&convolve(&one, &one), &one)
}

/// Where the weights of one kernel are in the texture of kernel weights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KernelRef {
    pub(crate) first_texel: u32,
    pub(crate) radius: u32,
}

/// The kernels of one draw list or blur, in the layout of the texture of kernel weights. Each kernel starts at a texel,
/// which holds the weight at offset 0 in its first value. The texels after it hold the weights at the offsets 1 to
/// radius in pairs of offsets next to each other, 2k + 1 and 2k + 2, two pairs to a texel: the sum of the two weights,
/// and the part of the sum that goes to the second offset, in steps of 1/256. A blur pass reads each pair with one
/// bilinear sample.
#[derive(Default)]
pub(crate) struct KernelTable {
    pub(crate) texels: Vec<[f32; 4]>,
    known: HashMap<(u64, u32), KernelRef>,
}

impl KernelTable {
    pub(crate) fn clear(&mut self) {
        self.texels.clear();
        self.known.clear();
    }

    /// The kernel for the sigma at the level of `scale`, added if it is new. Returns None if it does not fit.
    pub(crate) fn kernel(&mut self, sigma: f64, scale: u32) -> Option<KernelRef> {
        if let Some(known) = self.known.get(&(sigma.to_bits(), scale)) {
            return Some(*known);
        }
        let kernel = level_kernel(sigma, scale);
        let radius = kernel.len() / 2;
        if radius > MAX_RADIUS as usize {
            return None;
        }
        let half = &kernel[radius..];
        // The part of each pair that goes to its far tap is a whole number of 1/256 texel, the steps with which the
        // sampler mixes two texels, so that the sample points of the passes lie on such steps, see blur.wgsl.
        let pairs: Vec<[f64; 2]> = half[1..]
            .chunks(2)
            .map(|pair| {
                let sum = pair.iter().sum::<f64>();
                let second = pair.get(1).copied().unwrap_or(0.0);
                let part = if sum > 0.0 { second / sum } else { 0.0 };
                [sum, (part * 256.0).round() / 256.0]
            })
            .collect();
        let texels = 1 + pairs.len().div_ceil(2);
        let capacity = (KERNEL_TEXTURE_WIDTH * MAX_KERNEL_TEXTURE_ROWS) as usize;
        if self.texels.len() + texels > capacity {
            return None;
        }
        let reference = KernelRef {
            first_texel: self.texels.len() as u32,
            radius: radius as u32,
        };
        self.texels.push([half[0] as f32, 0.0, 0.0, 0.0]);
        for two in pairs.chunks(2) {
            let second = two.get(1).copied().unwrap_or([0.0; 2]);
            self.texels
                .push([two[0][0], two[0][1], second[0], second[1]].map(|value| value as f32));
        }
        self.known.insert((sigma.to_bits(), scale), reference);
        Some(reference)
    }
}

/// The formats that blurs draw into.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BlurFormat {
    /// One byte per texel, for coverage.
    Mask = 0,
    /// TEXTURE_FORMAT, for colors.
    Color = 1,
}

impl BlurFormat {
    pub(crate) fn texture_format(self) -> wgpu::TextureFormat {
        match self {
            Self::Mask => wgpu::TextureFormat::R8Unorm,
            Self::Color => TEXTURE_FORMAT,
        }
    }

    fn bytes_per_texel(self) -> u64 {
        match self {
            Self::Mask => 1,
            Self::Color => 4,
        }
    }
}

/// One rect for a pass of blur.wgsl. The shaders read it as a vertex buffer that steps once per instance.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct BlurInstance {
    /// The rect to draw, in clip space, as (left, top, right, bottom).
    clip_rect: [f32; 4],
    /// The target texel at the top-left corner of the rect.
    origin: [i32; 2],
    /// Added to the position of a target texel from `origin`, gives the position in the source that the pass reads.
    offset: [i32; 2],
    /// The source texels that the pass reads, as (left, top, right, bottom). See blur.wgsl for what lies outside.
    source: [i32; 4],
    /// What the pass does, see blur.wgsl.
    params: [u32; 4],
    /// A premultiplied color.
    color: [f32; 4],
    /// The texels of the source that hold its image, which the prepare pass loads, as (left, top, right, bottom).
    /// Outside them, the image is transparent. The source rect, except where the source is a part of a larger target.
    texels: [i32; 4],
}

impl BlurInstance {
    pub(crate) fn with_output_fraction(mut self, fraction: [f32; 2]) -> Self {
        self.texels[..2].copy_from_slice(&fraction.map(|value| value.to_bits() as i32));
        self.params[3] = 1;
        self
    }

    /// The attributes in field order. Their shader locations must match `BlurInput` in blur.wgsl.
    const ATTRIBUTES: [wgpu::VertexAttribute; 7] = wgpu::vertex_attr_array![
        0 => Float32x4,
        1 => Sint32x2,
        2 => Sint32x2,
        3 => Sint32x4,
        4 => Uint32x4,
        5 => Float32x4,
        6 => Sint32x4,
    ];

    pub(crate) const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &Self::ATTRIBUTES,
    };

    /// `rect` is in texels of the target, `source` in texels of the source.
    pub(crate) fn new(
        rect: IntRect,
        target_size: (u32, u32),
        offset: [i32; 2],
        source: IntRect,
        params: [u32; 4],
        color: [f32; 4],
    ) -> Self {
        let (width, height) = (f64::from(target_size.0), f64::from(target_size.1));
        let clip_x = |x: i32| (2.0 * f64::from(x) / width - 1.0) as f32;
        let clip_y = |y: i32| (1.0 - 2.0 * f64::from(y) / height) as f32;
        let source = [source.x, source.y, source.x + source.width, source.y + source.height];
        Self {
            clip_rect: [
                clip_x(rect.x),
                clip_y(rect.y),
                clip_x(rect.x + rect.width),
                clip_y(rect.y + rect.height),
            ],
            origin: [rect.x, rect.y],
            offset,
            source,
            params,
            color,
            texels: source,
        }
    }

    /// The same prepare pass, which loads only the texels of `texels`, as (left, top, right, bottom).
    pub(crate) fn with_texels(mut self, texels: [i32; 4]) -> Self {
        self.texels = texels;
        self
    }
}

const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(BlurInstance::ATTRIBUTES[6].offset == std::mem::offset_of!(BlurInstance, texels) as u64);
    assert!(size_of::<BlurInstance>() == std::mem::offset_of!(BlurInstance, texels) + size_of::<[i32; 4]>());
    assert!(size_of::<BlurInstance>() as u32 <= limits.max_vertex_buffer_array_stride);
    assert!(BlurInstance::ATTRIBUTES.len() as u32 <= limits.max_vertex_attributes);
    // The shader passes 6 of them on to the fragment stage.
    assert!(6 <= limits.max_inter_stage_shader_variables);
};

/// What the edge of the source of a prepare pass gives past it. blur.wgsl has the same values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BlurEdge {
    /// Transparent texels.
    #[default]
    Transparent = 0,
    /// The texels at the edge repeat.
    Clamp = 1,
    /// The texels repeat mirrored, with the edge texel twice: ... c b a | a b c ... as Skia's mirror tile mode.
    Mirror = 2,
}

/// Params of the passes, see blur.wgsl.
pub(crate) fn blur_params(kernel: KernelRef, vertical: bool) -> [u32; 4] {
    [kernel.first_texel, kernel.radius, u32::from(vertical), 0]
}

pub(crate) fn prepare_params(edge: BlurEdge, alpha_only: bool, scale: (u32, u32)) -> [u32; 4] {
    [edge as u32, u32::from(alpha_only), scale.0, scale.1]
}

pub(crate) fn output_params(scale: (u32, u32), tinted: bool) -> [u32; 4] {
    [scale.0, scale.1, u32::from(tinted), 0]
}

/// A pass of blurs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BlurPass {
    Prepare(BlurFormat),
    Blur(BlurFormat),
    /// Into TEXTURE_FORMAT, with the color replacing the target texels.
    Output,
}

/// A texture of the pool, which passes draw into and read from.
pub(crate) struct PooledTexture {
    pub(crate) allocation_id: u64,
    pub(crate) texture: wgpu::Texture,
    pub(crate) view: wgpu::TextureView,
    /// The texture with the bilinear sampler, in the layout of `Texture::bind_group`.
    pub(crate) bind_group: wgpu::BindGroup,
    /// The same view in the image draw layout, used to draw a backdrop filter result.
    pub(crate) image_bind_group: Option<wgpu::BindGroup>,
    format: BlurFormat,
    paint_counted: bool,
}

impl PooledTexture {
    pub(crate) fn size(&self) -> (u32, u32) {
        (self.texture.width(), self.texture.height())
    }

    pub(crate) fn bytes(&self) -> u64 {
        u64::from(self.texture.width()) * u64::from(self.texture.height()) * self.format.bytes_per_texel()
    }

    pub(crate) fn format(&self) -> BlurFormat {
        self.format
    }
}

/// The textures that blurs draw into, kept between draw lists. A draw list or a blur takes textures and gives them back
/// when its passes are recorded; the GPU runs the passes of later submissions after them.
///
/// The sides are multiples of POOL_SIDE_STEP, and a need takes a free texture that is at most
/// twice as large, so that similar needs share textures. A free texture that POOL_KEEP_ROUNDS draw lists and blurs in a
/// row did not use is dropped, and so is one that no frame took for a time, see `drop_idle()`. The free textures take
/// at most POOL_FREE_BUDGET bytes, the oldest going first. The
/// textures in use have limits of their own. A blur takes two textures for the texels that it reads.
#[derive(Default)]
pub(crate) struct TexturePool {
    /// The free textures, with the round and the time at which they were given back.
    free: Vec<(PooledTexture, u64, Instant)>,
    round: u64,
    /// The bytes of the textures given out and not yet given back, and the most at once since the last round.
    in_use_bytes: u64,
    peak_in_use_bytes: u64,
    paint: Option<PaintPool>,
}

struct PaintPool {
    limit: u64,
    allocated: u64,
    refusals: u64,
    under_pressure: bool,
}

impl TexturePool {
    pub(crate) fn begin_paint(&mut self, limit: u64) {
        for (texture, ..) in &mut self.free {
            texture.paint_counted = true;
        }
        self.paint = Some(PaintPool {
            limit,
            allocated: self.free_bytes(),
            refusals: 0,
            under_pressure: false,
        });
    }

    pub(crate) fn paint_refusals(&self) -> u64 {
        self.paint.as_ref().map_or(0, |paint| paint.refusals)
    }

    pub(crate) fn retire_paint(&mut self) {
        let allocated = self.free_bytes() + self.in_use_bytes;
        if let Some(paint) = &mut self.paint {
            paint.allocated = allocated;
            paint.under_pressure = true;
            for (texture, ..) in &mut self.free {
                texture.paint_counted = true;
            }
        }
    }

    pub(crate) fn end_paint(&mut self) {
        if self.paint.take().is_some_and(|paint| paint.under_pressure) {
            self.end_round();
        }
    }

    /// A texture of the format with at least the size, which the caller gives back with `release()`.
    pub(crate) fn acquire(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        format: BlurFormat,
        width: u32,
        height: u32,
    ) -> PooledTexture {
        self.acquire_impl(device, layout, sampler, format, (width, height), false)
            .expect("an allocation outside the paint filter pool")
    }

    pub(crate) fn acquire_filter(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        format: BlurFormat,
        size: (u32, u32),
    ) -> Option<PooledTexture> {
        self.acquire_impl(device, layout, sampler, format, size, true)
    }

    fn acquire_impl(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        format: BlurFormat,
        (width, height): (u32, u32),
        filter: bool,
    ) -> Option<PooledTexture> {
        let (width, height) = (pool_side(width), pool_side(height));
        let area = u64::from(width) * u64::from(height);
        // The smallest free texture that fits and is at most twice as large.
        let found = self
            .free
            .iter()
            .enumerate()
            .filter(|(_, (texture, _, _))| {
                let (free_width, free_height) = texture.size();
                let free_area = u64::from(free_width) * u64::from(free_height);
                texture.format == format
                    && free_width >= width
                    && free_height >= height
                    && free_area <= 2 * area
                    && (!filter
                        || texture.paint_counted
                        || self
                            .paint
                            .as_ref()
                            .is_none_or(|paint| texture.bytes() <= paint.limit.saturating_sub(paint.allocated)))
            })
            .min_by_key(|(_, (texture, _, _))| texture.bytes())
            .map(|(index, _)| index);
        let mut texture = match found {
            Some(index) => self.free.swap_remove(index).0,
            None => {
                if filter && let Some(paint) = &mut self.paint {
                    let bytes = area * format.bytes_per_texel();
                    if bytes > paint.limit.saturating_sub(paint.allocated) {
                        paint.refusals += 1;
                        return None;
                    }
                }
                create_pooled_texture(device, layout, sampler, format, (width, height), POOL_USAGES)
            }
        };
        if filter
            && !texture.paint_counted
            && let Some(paint) = &mut self.paint
        {
            paint.allocated += texture.bytes();
            texture.paint_counted = true;
        }
        self.in_use_bytes += texture.bytes();
        self.peak_in_use_bytes = self.peak_in_use_bytes.max(self.in_use_bytes);
        Some(texture)
    }

    pub(crate) fn release(&mut self, texture: PooledTexture) {
        self.in_use_bytes -= texture.bytes();
        self.free.push((texture, self.round, Instant::now()));
    }

    /// Ends a draw list or a blur: drops the free textures that are too old or over the budget. Returns the most bytes
    /// in use at once during the round.
    pub(crate) fn end_round(&mut self) -> u64 {
        let round = self.round;
        self.free.retain(|(_, last_use, _)| round - last_use < POOL_KEEP_ROUNDS);
        self.free.sort_by_key(|(_, last_use, _)| std::cmp::Reverse(*last_use));
        let budget = self
            .paint
            .as_ref()
            .filter(|paint| paint.under_pressure)
            .map_or(POOL_FREE_BUDGET, |paint| paint.limit);
        let mut bytes = 0;
        self.free.retain(|(texture, _, _)| {
            bytes += texture.bytes();
            bytes <= budget
        });
        self.round += 1;
        let peak = self.peak_in_use_bytes;
        self.peak_in_use_bytes = self.in_use_bytes;
        peak
    }

    /// The bytes of all textures of the pool: free ones and those in use.
    pub(crate) fn free_bytes(&self) -> u64 {
        self.free.iter().map(|(texture, _, _)| texture.bytes()).sum()
    }

    pub(crate) fn in_use_bytes(&self) -> u64 {
        self.in_use_bytes
    }

    /// Drops the free textures.
    pub(crate) fn trim(&mut self) {
        self.free.clear();
    }

    /// Drops the free textures that were given back `keep` ago or earlier: a frame takes them again within a frame,
    /// and an idle renderer runs no rounds, see `end_round()`.
    pub(crate) fn drop_idle(&mut self, keep: Duration) {
        self.free.retain(|(_, _, given_back)| given_back.elapsed() < keep);
    }
}

/// The side of a texture of the pool that holds `length` texels.
pub(crate) fn pool_side(length: u32) -> u32 {
    length.max(1).next_multiple_of(POOL_SIDE_STEP)
}

/// What the textures of the pool are used for. Copies of the destination of a list go into them.
pub(crate) const POOL_USAGES: wgpu::TextureUsages = wgpu::TextureUsages::RENDER_ATTACHMENT
    .union(wgpu::TextureUsages::TEXTURE_BINDING)
    .union(wgpu::TextureUsages::COPY_DST);

pub(crate) fn create_pooled_texture(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    format: BlurFormat,
    (width, height): (u32, u32),
    usage: wgpu::TextureUsages,
) -> PooledTexture {
    let (label, allocation_id) = gpu::texture_allocation_name("compositor_renderer blur");
    let texture = gpu::texture(device, &label, (width, height), format.texture_format(), usage);
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = gpu::texture_bind_group(device, "compositor_renderer blur", layout, &view, Some(sampler));
    PooledTexture {
        allocation_id,
        texture,
        view,
        bind_group,
        image_bind_group: None,
        format,
        paint_counted: false,
    }
}

/// Places rects in rows from top to bottom. Each row is as high as the first rect that it gets, so the rects should
/// come from the highest to the lowest.
pub(crate) struct Shelves {
    width: u32,
    height: u32,
    /// The top, the height and the used width of each row.
    rows: Vec<(u32, u32, u32)>,
}

impl Shelves {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            rows: Vec::new(),
        }
    }

    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    /// The height that the rows take.
    pub(crate) fn used_height(&self) -> u32 {
        self.rows.last().map_or(0, |(top, row_height, _)| top + row_height)
    }

    /// The top-left corner of a free rect of the size, or None if none is left.
    pub(crate) fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width > self.width || height > self.height {
            return None;
        }
        for (top, row_height, used) in &mut self.rows {
            if height <= *row_height && width <= self.width - *used {
                let x = *used;
                *used += width;
                return Some((x, *top));
            }
        }
        let top = self.rows.last().map_or(0, |(top, row_height, _)| top + row_height);
        if height > self.height - top {
            return None;
        }
        self.rows.push((top, height, width));
        Some((0, top))
    }
}

/// Records one render pass into a texture of the pool. It clears the texture to transparent black first if `clear`, in
/// a pass of its own if `clear_alone`, see `frame::begin_render_pass()`.
pub(crate) fn begin_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    label: &str,
    view: &wgpu::TextureView,
    (clear, clear_alone): (bool, bool),
) -> wgpu::RenderPass<'a> {
    let load = if clear {
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
    } else {
        wgpu::LoadOp::Load
    };
    crate::frame::begin_render_pass(encoder, label, view, load, clear_alone)
}
