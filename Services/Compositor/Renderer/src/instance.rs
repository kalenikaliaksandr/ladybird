/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The per-quad data that the shaders read, and how draws turn into it.

use crate::draw::{CornerRadii, Filter, IntRect, MaskKind, Rect, RoundedRect, Transform};
use crate::geometry::{Edges, Matrix3, apply, intersect, invert, multiply};
use crate::shadow::ClampedRoundedRect;
use bytemuck::{Pod, Zeroable};

/// The location of the clip of a draw in the instances of every pipeline that draws: a u32, the last field of the
/// instance. See clip.wgsl for its value. The other attributes of an instance have the locations below it.
pub(crate) const CLIP_LOCATION: u32 = 15;

const _: () = assert!(CLIP_LOCATION < wgpu::Limits::downlevel_webgl2_defaults().max_vertex_attributes);

/// The target of a draw: the space of the draws, the scissor rect that the renderer cuts the quad of the draw to, as
/// edges inside the space, and the clip of the draw, see clip.wgsl. The scissor rect is None where the scissor rect of
/// the GPU is the one of the draw, which needs no cut then.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
    /// 2 / width and 2 / height of the space of the draws, which clip space spans, and the clip x and the clip y of
    /// target pixel (0, 0): clip x is x * pixel_to_clip[0] + clip_origin[0], clip y is clip_origin[1] - y *
    /// pixel_to_clip[1]. For a list into a part of a larger target, see `Renderer::render_part()`, the space is the
    /// larger target with the part.
    pub(crate) pixel_to_clip: [f64; 2],
    pub(crate) clip_origin: [f64; 2],
    pub(crate) scissor: Option<Edges>,
    pub(crate) clip: u32,
}

impl Target {
    /// The target of a texture of the size, without a cut and without a clip.
    pub(crate) fn whole(size: (u32, u32)) -> Self {
        Self::of_space([0, 0, i64::from(size.0), i64::from(size.1)])
    }

    /// The target of a space, (left, top, right, bottom), without a cut and without a clip.
    pub(crate) fn of_space(space: Edges) -> Self {
        let pixel_to_clip = [2.0 / (space[2] - space[0]) as f64, 2.0 / (space[3] - space[1]) as f64];
        Self {
            pixel_to_clip,
            // -1 and 1 for a space from (0, 0), as for a whole target.
            clip_origin: [
                -1.0 - space[0] as f64 * pixel_to_clip[0],
                1.0 + space[1] as f64 * pixel_to_clip[1],
            ],
            scissor: None,
            clip: 0,
        }
    }

    /// Clip x of a target pixel position x.
    #[inline(always)]
    pub(crate) fn clip_x(&self, x: f64) -> f64 {
        x * self.pixel_to_clip[0] + self.clip_origin[0]
    }

    /// Clip y of a target pixel position y.
    #[inline(always)]
    pub(crate) fn clip_y(&self, y: f64) -> f64 {
        self.clip_origin[1] - y * self.pixel_to_clip[1]
    }
}

/// An instance whose quad is cut to the scissor rect where the renderer can cut it, and whether the GPU must still
/// apply the scissor rect to it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fitted<T> {
    pub(crate) instance: T,
    pub(crate) needs_scissor: bool,
}

/// The GPU time of one more quad of a ring is about that of the shader of a ring on this many pixels. See `ring()`.
const RING_PART_COST: f32 = 32.0;

/// The largest translation, in target pixels, for which a quad is cut to the scissor rect. Below it, the GPU puts the
/// cut edges within 0.15 pixels of the edges of the scissor rect, and pixel centers are 0.5 pixels away from those. So
/// the cut quad covers the pixel centers of the quad that are inside the scissor rect, and no others.
const MAX_CUT_TRANSLATION: f64 = (1u64 << 19) as f64;

/// One quad. The shaders read it as a vertex buffer that steps once per instance, so it must fit the vertex limits
/// of WebGL 2 class devices: at most 16 attributes and a stride of at most 255 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct Instance {
    /// Rows of the map from a local point (x, y, 1) to clip space (x, y, w).
    to_clip: [[f32; 3]; 3],
    /// Rows of the map from a target pixel position (x, y, 1) to a local point in homogeneous form. For texture
    /// draws, this map goes on to texels of the source texture.
    to_local: [[f32; 3]; 3],
    /// The quad to rasterize, as (left, top, right, bottom) in local space.
    quad: [f32; 4],
    /// Fills: the shape. Texture draws: the source rect in texels. As (left, top, right, bottom).
    rect: [f32; 4],
    /// Corner radii in the order top-left, top-right, bottom-right, bottom-left.
    radii_x: [f32; 4],
    radii_y: [f32; 4],
    /// Premultiplied RGBA. Texture draws multiply the texels by it, and fills with a gradient the gradient color.
    color: [f32; 4],
    /// Bit 0: an antialiased fill, or a bilinear texture draw. Bit 2: a masked texture draw by the luminance of its
    /// mask. Bit 3: a fill of a ring, see `RING`. Bit 4: a shadow, see `SHADOW`. The bits from `PAINT_SHIFT` up hold the
    /// paint, and for a texture draw the chain of color operations that it applies, see `with_colors()`.
    flags: u32,
    /// The clip of the draw, see clip.wgsl.
    draw_clip: u32,
}

/// Flags of `Instance`.
const FILTERED_OR_ANTIALIASED: u32 = 1;
const LUMINANCE: u32 = 4;
/// A fill of a ring: the bits from `PAINT_SHIFT` up hold the first texel of the data of the inner rounded rect plus 1,
/// in place of the paint, and the paint is the color. See primitives.wgsl.
const RING: u32 = 8;
/// A shadow from the cache of regions, see shadow_cache.rs: the bits from `PAINT_SHIFT` up hold the first texel of its
/// data, in place of the paint, and the paint is the color. See primitives.wgsl.
const SHADOW: u32 = 16;

/// The flags of `Instance` and the kind of `QuadInstance` hold the paint in the bits from here up: 0 for the color of
/// the instance, or the first texel of a gradient in the gradient texture plus 1. The shaders have the same value.
pub(crate) const PAINT_SHIFT: u32 = 5;

/// A paint with this bit is a pattern: the bits below it hold the first texel of the data of the pattern in the data
/// texture plus 1, see pattern.wgsl, which has the same value. It is the highest bit of the paint, which takes the bits
/// from `PAINT_SHIFT` up, so it moves down when a flag takes a bit from the paint. The data texture has fewer than 2^20
/// texels.
pub(crate) const PATTERN_PAINT: u32 = 1 << (31 - PAINT_SHIFT);

// pattern.wgsl has the value as a number.
const _: () = assert!(PATTERN_PAINT == 0x400_0000);

/// Bits 1 and 2 of the flags of a fill: 0 for a fill of a shape, or the `QuadKind` of a quad of whole pixels plus 1,
/// see primitives.wgsl. `QuadKind::LcdMask` and `QuadKind::ColorMask` have the value of `QuadKind::Mask` there, with
/// `LCD_QUAD` or `COLOR_QUAD`.
const QUAD_SHIFT: u32 = 1;

/// Bit 0 of the flags of a fill of a quad: the quad is of an LCD mask, see lcd_fills.wgsl.
const LCD_QUAD: u32 = 1;
/// Bit 3 of the flags of a fill of a quad: the quad is of a color mask, see primitives.wgsl. Quads are never rings.
const COLOR_QUAD: u32 = 8;

impl Instance {
    /// The attributes in field order. Their shader locations must match `InstanceInput` in primitives.wgsl.
    const ATTRIBUTES: [wgpu::VertexAttribute; 13] = wgpu::vertex_attr_array![
        0 => Float32x3,
        1 => Float32x3,
        2 => Float32x3,
        3 => Float32x3,
        4 => Float32x3,
        5 => Float32x3,
        6 => Float32x4,
        7 => Float32x4,
        8 => Float32x4,
        9 => Float32x4,
        10 => Float32x4,
        11 => Uint32,
        CLIP_LOCATION => Uint32,
    ];

    pub(crate) const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &Self::ATTRIBUTES,
    };

    pub(crate) fn draw_clip(&self) -> u32 {
        self.draw_clip
    }

    pub(crate) fn set_draw_clip(&mut self, clip: u32) {
        self.draw_clip = clip;
    }

    /// True for a fill whose paint is a pattern, see `PATTERN_PAINT`.
    pub(crate) fn has_pattern(&self) -> bool {
        self.flags & (RING | SHADOW) == 0 && (self.flags >> PAINT_SHIFT) & PATTERN_PAINT != 0
    }

    /// About how many target pixels the quad of the instance covers on the target: exact under a transform without
    /// perspective, and infinite under one with perspective.
    pub(crate) fn pixel_area(&self, target: &Target) -> f32 {
        let [x, y, w] = self.to_clip;
        if w != [0.0, 0.0, 1.0] {
            return f32::INFINITY;
        }
        let quad = self.quad;
        let clip_area = (quad[2] - quad[0]) * (quad[3] - quad[1]) * (x[0] * y[1] - x[1] * y[0]);
        let [scale_x, scale_y] = target.pixel_to_clip;
        clip_area.abs() / (scale_x * scale_y) as f32
    }

    /// Whether the texture draw copies texels: each target pixel reads the nearest texel at its own place moved by
    /// whole texels, times 1. Without a clip, `texture_copy_fragment` in primitives.wgsl then gives what
    /// `texture_fragment` gives. The move stays far below 2^23, where adding it to a pixel position is exact.
    pub(crate) fn copies_texels(&self) -> bool {
        let [x, y, w] = self.to_local;
        let whole_move = |value: f32| value.fract() == 0.0 && value.abs() < 4_194_304.0;
        x[0] == 1.0
            && x[1] == 0.0
            && whole_move(x[2])
            && y[0] == 0.0
            && y[1] == 1.0
            && whole_move(y[2])
            && w == [0.0, 0.0, 1.0]
            && self.color == [1.0; 4]
            && self.flags == 0
    }

    /// The same quad drawn in opaque white, without a gradient. Its alpha output is the coverage of each pixel.
    pub(crate) fn with_white_color(mut self) -> Self {
        self.color = [1.0; 4];
        // The bits of a ring hold its inner rounded rect, those of a shadow its data, and their paint is the color.
        if self.flags & (RING | SHADOW) == 0 {
            self.flags &= (1 << PAINT_SHIFT) - 1;
        }
        self
    }

    /// The same draw over the quad `edges` in local space, which must lie inside its quad.
    pub(crate) fn with_quad(mut self, edges: [f32; 4]) -> Self {
        self.quad = edges;
        self
    }

    /// The same texture draw, which applies the chain of color operations that starts at texel `first` of the data
    /// texture to its texels, see colors.wgsl: the bits from `PAINT_SHIFT` up hold `first` plus 1.
    pub(crate) fn with_colors(mut self, first: u32) -> Self {
        self.flags |= (first + 1) << PAINT_SHIFT;
        self
    }

    /// The same texture draw of `source`, with its texels multiplied by the texels of `mask_source` of a mask texture
    /// at the same place. Returns None if the mask source is empty or not finite.
    pub(crate) fn with_mask(mut self, source: Rect, mask_source: Rect, kind: MaskKind) -> Option<Self> {
        if mask_source.is_empty_or_invalid() {
            return None;
        }
        let scale_x = f64::from(mask_source.width) / f64::from(source.width);
        let scale_y = f64::from(mask_source.height) / f64::from(source.height);
        self.radii_x = [
            scale_x,
            scale_y,
            f64::from(mask_source.x) - f64::from(source.x) * scale_x,
            f64::from(mask_source.y) - f64::from(source.y) * scale_y,
        ]
        .map(|value| value as f32);
        self.radii_y = mask_source.edges();
        if kind == MaskKind::Luminance {
            self.flags |= LUMINANCE;
        }
        Some(self)
    }
}

// The attributes must cover the struct exactly, the struct must fit the vertex limits of every device, and the
// locations must stay below the one of the clip.
const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(Instance::ATTRIBUTES[12].offset == std::mem::offset_of!(Instance, draw_clip) as u64);
    assert!(size_of::<Instance>() == std::mem::offset_of!(Instance, draw_clip) + size_of::<u32>());
    assert!(size_of::<Instance>() as u32 <= limits.max_vertex_buffer_array_stride);
    assert!(Instance::ATTRIBUTES.len() as u32 - 1 <= CLIP_LOCATION);
    // The shaders pass 11 values on to the fragment stage.
    assert!(11 <= limits.max_inter_stage_shader_variables);
};

/// What a `QuadInstance` draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum QuadKind {
    /// Every pixel is fully covered.
    Solid = 0,
    /// The coverage of pixel (x + i, y + j) is byte (source + i) * 4 + j of the alpha texture.
    AlphaColumns = 1,
    /// The coverage of pixel (x + i, y + j) is texel (source_x + i, source_y + j) of the mask texture, where source_x
    /// is the low and source_y the high 16 bits of the source.
    Mask = 2,
    /// As `Mask`, with a coverage for each color channel, from the page of an LCD mask atlas. Only the pipelines of LCD
    /// masks draw it, see lcd.wgsl.
    LcdMask = 3,
    /// Pixel (x + i, y + j) gets the premultiplied texel (source_x + i, source_y + j) of the page of a color atlas times
    /// the alpha of the color: a color glyph.
    ColorMask = 4,
}

/// One quad of whole target pixels for the quad pipeline, which draws path coverage and mask regions. The shaders
/// read it as a vertex buffer that steps once per instance.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct QuadInstance {
    /// The quad in clip space, as (left, top, right, bottom).
    clip_rect: [f32; 4],
    /// The target pixel at the top-left corner of the quad.
    origin: [i32; 2],
    /// Where the coverage comes from, see `QuadKind`.
    source: u32,
    /// The `QuadKind`, and the paint in the bits from `PAINT_SHIFT` up.
    kind: u32,
    /// Premultiplied RGBA. Quads with a gradient multiply the gradient color by it.
    color: [f32; 4],
    /// The clip of the draw, see clip.wgsl.
    draw_clip: u32,
}

impl QuadInstance {
    /// The attributes in field order. Their shader locations must match `QuadInput` in quads.wgsl.
    const ATTRIBUTES: [wgpu::VertexAttribute; 6] = wgpu::vertex_attr_array![
        0 => Float32x4,
        1 => Sint32x2,
        2 => Uint32,
        3 => Uint32,
        4 => Float32x4,
        CLIP_LOCATION => Uint32,
    ];

    pub(crate) const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &Self::ATTRIBUTES,
    };

    /// `rect` is in target pixels. `paint` is 0, or the first texel of a gradient in the gradient texture plus 1. The
    /// quad covers the pixels of `rect` inside the scissor rect, or None if there are none. The caller tells with
    /// `inside` that `rect` lies inside the scissor rect, where the quad needs no cut. Always inlined into the loop of
    /// glyph masks.
    #[inline(always)]
    pub(crate) fn new(
        rect: IntRect,
        kind: QuadKind,
        source: u32,
        color: [f32; 4],
        paint: u32,
        target: &Target,
        inside: bool,
    ) -> Option<Self> {
        let drawn = cut_quad(rect, target, inside)?;
        let clip_x = |x: i64| target.clip_x(x as f64) as f32;
        let clip_y = |y: i64| target.clip_y(y as f64) as f32;
        Some(Self {
            clip_rect: [clip_x(drawn[0]), clip_y(drawn[1]), clip_x(drawn[2]), clip_y(drawn[3])],
            origin: [rect.x, rect.y],
            source,
            kind: kind as u32 | paint << PAINT_SHIFT,
            color,
            draw_clip: target.clip,
        })
    }

    pub(crate) fn set_draw_clip(&mut self, clip: u32) {
        self.draw_clip = clip;
    }

    /// The target pixels that the quad covers on the target.
    pub(crate) fn pixel_area(&self, target: &Target) -> f32 {
        let [left, top, right, bottom] = self.clip_rect;
        let [scale_x, scale_y] = target.pixel_to_clip;
        ((right - left) * (top - bottom)).abs() / (scale_x * scale_y) as f32
    }
}

// The attributes must cover the struct exactly, the struct must fit the vertex limits of every device, and the
// locations must stay below the one of the clip.
const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(QuadInstance::ATTRIBUTES[5].offset == std::mem::offset_of!(QuadInstance, draw_clip) as u64);
    assert!(size_of::<QuadInstance>() == std::mem::offset_of!(QuadInstance, draw_clip) + size_of::<u32>());
    assert!(size_of::<QuadInstance>() as u32 <= limits.max_vertex_buffer_array_stride);
    assert!(QuadInstance::ATTRIBUTES.len() as u32 - 1 <= CLIP_LOCATION);
    // The shader passes 5 values on to the fragment stage.
    assert!(5 <= limits.max_inter_stage_shader_variables);
};

/// The smallest and the largest length in target pixels that the transform gives a local unit, in any direction, or
/// None for a transform with perspective or without area.
pub(crate) fn singular_values(transform: &Transform) -> Option<(f64, f64)> {
    let m = transform.elements.map(|row| row.map(f64::from));
    if !transform.is_affine() {
        return None;
    }
    let (a, b, c, d) = (m[0][0], m[1][0], m[0][1], m[1][1]);
    // Most transforms of a page only scale and translate.
    if b == 0.0 && c == 0.0 {
        let (smallest, largest) = (a.abs().min(d.abs()), a.abs().max(d.abs()));
        return (smallest > 0.0 && largest.is_finite()).then_some((smallest, largest));
    }
    let sum = a * a + b * b + c * c + d * d;
    let determinant = a * d - b * c;
    let spread = (sum * sum - 4.0 * determinant * determinant).max(0.0).sqrt();
    let (smallest, largest) = (((sum - spread) * 0.5).sqrt(), ((sum + spread) * 0.5).sqrt());
    (smallest > 0.0 && largest.is_finite()).then_some((smallest, largest))
}

/// The step between the places where the local space of a draw can start, in local units. A power of two, so that a
/// move by whole steps keeps the bits of the coordinates.
const LOCAL_ORIGIN_STEP: f64 = 1024.0;

/// The origin of the local space in which the renderer makes the values of a draw for the shaders, in the local space
/// of the caller. The shaders compute in f32, so a shape far from the origin of the caller would get other values than
/// the same shape near it. See `of()`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LocalOrigin {
    x: f32,
    y: f32,
}

impl LocalOrigin {
    /// The origin of the caller.
    pub(crate) const ZERO: Self = Self { x: 0.0, y: 0.0 };

    /// The origin for a shape in `rect` under `transform`. On each axis, it is the multiple of `LOCAL_ORIGIN_STEP`
    /// nearest to the edge of the shape that is nearest to the origin of the caller, so that no point of the shape moves
    /// farther from the origin by more than half a step; it stays 0 where the shape reaches over the origin of the
    /// caller, or where that edge is not finite or 2^32 or more from it. It is ZERO for a transform that the move could
    /// take past the range of f32, so that the values of the moved draw are finite where those of the draw are.
    #[inline]
    pub(crate) fn of(rect: Rect, transform: &Transform) -> Self {
        // A shape within half a step of the origin of the caller keeps it. This test costs less than the steps.
        const HALF_STEP: f32 = (LOCAL_ORIGIN_STEP / 2.0) as f32;
        if rect.x.abs() < HALF_STEP && rect.y.abs() < HALF_STEP {
            return Self::ZERO;
        }
        Self::in_steps(rect, transform)
    }

    /// Not inlined, so that the loop of the draws of a list, into which `of()` is inlined, stays small.
    #[inline(never)]
    fn in_steps(rect: Rect, transform: &Transform) -> Self {
        let origin = Self {
            x: Self::step_toward(rect.x, rect.width),
            y: Self::step_toward(rect.y, rect.height),
        };
        if origin.is_zero() || !Self::can_move(transform) {
            return Self::ZERO;
        }
        origin
    }

    /// The step of the axis of a shape from `low` over `size`: near its edge nearest to 0, or 0 where it reaches over
    /// 0. A NaN edge counts as 0.
    #[inline(always)]
    fn step_toward(low: f32, size: f32) -> f32 {
        let high = low + size;
        let low_or_zero = if low > 0.0 { low } else { 0.0 };
        Self::step_near(if high < low_or_zero { high } else { low_or_zero })
    }

    /// The multiple of the step nearest to `edge`, which is an f32 too. An edge from 2^32 on, or one that is not
    /// finite, gets 0: there an f32 holds no part of a unit.
    #[inline(always)]
    fn step_near(edge: f32) -> f32 {
        // Below 2^22, the sum of a value and 1.5 * 2^23 rounds it to a whole number, and the difference is exact.
        const ROUND: f32 = 12_582_912.0;
        const LIMIT: f32 = 4_294_967_296.0;
        const STEP: f32 = LOCAL_ORIGIN_STEP as f32;
        if edge.abs() < LIMIT {
            ((edge * (1.0 / STEP) + ROUND) - ROUND) * STEP
        } else {
            0.0
        }
    }

    /// True if the entries of the transform that multiply the origin add up to less than 2^64 in size, false for NaN.
    /// With an origin below 2^32, each moved translation then changes by less than 2^97, which keeps a finite one inside
    /// the range of f32: past 2^127, f32 values are 2^104 apart.
    #[inline(always)]
    fn can_move(transform: &Transform) -> bool {
        const LIMIT: f32 = (1u128 << 64) as f32;
        let sum: f32 = transform.elements.iter().map(|row| row[0].abs() + row[1].abs()).sum();
        sum < LIMIT
    }

    #[inline]
    fn is_zero(self) -> bool {
        self.x == 0.0 && self.y == 0.0
    }

    /// The transform from this local space: the transform times a translation by the origin, in f64.
    #[inline]
    pub(crate) fn transform(self, transform: &Transform) -> Transform {
        if self.is_zero() {
            return *transform;
        }
        self.moved_transform(transform)
    }

    /// Not inlined, so that the loop of the draws of a list, into which `transform()` is inlined, stays small.
    #[inline(never)]
    fn moved_transform(self, transform: &Transform) -> Transform {
        let (x, y) = (f64::from(self.x), f64::from(self.y));
        let mut moved = *transform;
        for (row, elements) in transform.elements.iter().enumerate() {
            let m = elements.map(f64::from);
            moved.elements[row][3] = (m[0] * x + m[1] * y + m[3]) as f32;
        }
        moved
    }

    /// The rect in this local space. Its size stays as it is.
    #[inline]
    pub(crate) fn rect(self, rect: Rect) -> Rect {
        if self.is_zero() {
            return rect;
        }
        // The difference of two f32 is rounded as that of their f64 values would be rounded to f32.
        Rect::new(rect.x - self.x, rect.y - self.y, rect.width, rect.height)
    }

    /// A rect of this local space in the local space of the caller.
    pub(crate) fn unmoved(self, rect: Rect) -> Rect {
        Self { x: -self.x, y: -self.y }.rect(rect)
    }

    #[inline]
    pub(crate) fn rounded(self, rounded: RoundedRect) -> RoundedRect {
        RoundedRect {
            rect: self.rect(rounded.rect),
            radii: rounded.radii,
        }
    }

    /// The rows of an affine map of points (x, y, 1) of the local space of the caller, as the same map of the points of
    /// this local space.
    pub(crate) fn rows<const N: usize>(self, rows: [[f64; 3]; N]) -> [[f64; 3]; N] {
        if self.is_zero() {
            return rows;
        }
        let (x, y) = (f64::from(self.x), f64::from(self.y));
        rows.map(|[a, b, c]| [a, b, a * x + b * y + c])
    }

    /// A value that is the same for two origins only if they are the same.
    pub(crate) fn key(self) -> u64 {
        u64::from(self.x.to_bits()) << 32 | u64::from(self.y.to_bits())
    }
}

/// The 2D projective map that a 4x4 transform applies to points with z = 0.
pub(crate) struct Projection {
    pub(crate) local_to_target: Matrix3,
    pub(crate) target_to_local: Matrix3,
}

impl Projection {
    /// Returns None if the map is not invertible. Such a transform squashes the shape to a line or a point.
    pub(crate) fn new(transform: &Transform) -> Option<Self> {
        let m = transform.elements.map(|row| row.map(f64::from));
        let local_to_target = [
            [m[0][0], m[0][1], m[0][3]],
            [m[1][0], m[1][1], m[1][3]],
            [m[3][0], m[3][1], m[3][3]],
        ];
        let target_to_local = invert(&local_to_target)?;
        Some(Self {
            local_to_target,
            target_to_local,
        })
    }

    pub(crate) fn to_clip(&self, target: &Target) -> [[f32; 3]; 3] {
        let [x, y, w] = self.local_to_target;
        let [scale_x, scale_y] = target.pixel_to_clip;
        let [origin_x, origin_y] = target.clip_origin;
        // Clip x and clip y as `Target::clip_x()` and `Target::clip_y()` give them, both multiplied by w.
        let clip_x: [f64; 3] = std::array::from_fn(|i| scale_x * x[i] + origin_x * w[i]);
        let clip_y: [f64; 3] = std::array::from_fn(|i| origin_y * w[i] - scale_y * y[i]);
        rows_to_f32(&[clip_x, clip_y, w])
    }

    /// Moves the edges out, in local units, so that the quad reaches at least one pixel past the shape in the target.
    /// The pixels that an antialiased edge touches lie within 0.71 pixels of it. Returns None if no corner is in front
    /// of the viewer.
    pub(crate) fn antialias_quad(&self, edges: [f32; 4]) -> Option<[f32; 4]> {
        let h = &self.local_to_target;
        let mut outset: Option<(f64, f64)> = None;
        for (x, y) in [(0, 1), (2, 1), (2, 3), (0, 3)] {
            let local = [f64::from(edges[x]), f64::from(edges[y]), 1.0];
            let [target_x, target_y, w] = apply(h, local);
            if w.is_nan() || w <= 1e-9 {
                continue;
            }
            // The Jacobian of the target position with respect to the local position.
            let w2 = w * w;
            let a = (h[0][0] * w - target_x * h[2][0]) / w2;
            let b = (h[0][1] * w - target_x * h[2][1]) / w2;
            let c = (h[1][0] * w - target_y * h[2][0]) / w2;
            let d = (h[1][1] * w - target_y * h[2][1]) / w2;
            let determinant = (a * d - b * c).abs();
            // The rows of the inverse Jacobian are (d, -b) and (-c, a) over the determinant. The length of a row is
            // the number of local units that one target pixel spans across the edges of that axis.
            let units_x = (d * d + b * b).sqrt() / determinant;
            let units_y = (c * c + a * a).sqrt() / determinant;
            if !(units_x.is_finite() && units_y.is_finite()) {
                continue;
            }
            let (max_x, max_y) = outset.unwrap_or((0.0, 0.0));
            outset = Some((max_x.max(units_x), max_y.max(units_y)));
        }
        let (x, y) = outset.map(|(x, y)| (x as f32, y as f32))?;
        Some([edges[0] - x, edges[1] - y, edges[2] + x, edges[3] + y])
    }

    /// An instance of the fill pipelines under this projection, with its quad and rect in local space.
    #[inline]
    fn instance(
        &self,
        target: &Target,
        (quad, rect): ([f32; 4], [f32; 4]),
        (radii_x, radii_y): ([f32; 4], [f32; 4]),
        color: [f32; 4],
        flags: u32,
    ) -> Instance {
        Instance {
            to_clip: self.to_clip(target),
            to_local: rows_to_f32(&self.target_to_local),
            quad,
            rect,
            radii_x,
            radii_y,
            color,
            flags,
            draw_clip: target.clip,
        }
    }

    /// The parts of an instance, each with its quad, cut to the target. Empty quads and parts outside the scissor rect
    /// give None.
    fn cut_parts<const N: usize>(
        &self,
        target: &Target,
        quads: impl IntoIterator<Item = ([f32; 4], Instance)>,
    ) -> [Option<Fitted<Instance>>; N] {
        let mut parts = [None; N];
        for (part, (quad, instance)) in parts.iter_mut().zip(quads) {
            if quad[0] < quad[2] && quad[1] < quad[3] {
                *part = self.cut(quad, target).map(|(quad, needs_scissor)| Fitted {
                    instance: Instance { quad, ..instance },
                    needs_scissor,
                });
            }
        }
        parts
    }

    /// The rect of whole target pixels that holds a rect in local space, as (left, top, right, bottom), under a
    /// transform that only scales and translates. None for other transforms, or for edges far outside any target.
    fn target_bounds(&self, rect: [f32; 4]) -> Option<Edges> {
        let [x, y, w] = &self.local_to_target;
        if x[1] != 0.0 || y[0] != 0.0 || w[0] != 0.0 || w[1] != 0.0 || w[2] != 1.0 {
            return None;
        }
        let (x0, x1) = (x[0] * f64::from(rect[0]) + x[2], x[0] * f64::from(rect[2]) + x[2]);
        let (y0, y1) = (y[1] * f64::from(rect[1]) + y[2], y[1] * f64::from(rect[3]) + y[2]);
        let bounds = [
            floor(x0.min(x1)),
            floor(y0.min(y1)),
            -floor(-x0.max(x1)),
            -floor(-y0.max(y1)),
        ];
        bounds
            .iter()
            .all(|edge| edge.abs() < 1e9)
            .then(|| bounds.map(|edge| edge as i64))
    }

    /// Maps a rect of target pixels into local space, under a transform that only scales and translates, and cuts it to
    /// `quad`. Returns None for other transforms, or if nothing is left.
    fn local_hole(&self, hole: Edges, quad: [f32; 4]) -> Option<[f32; 4]> {
        let [x, y, w] = &self.local_to_target;
        let empty = hole[0] >= hole[2] || hole[1] >= hole[3];
        if empty || x[1] != 0.0 || y[0] != 0.0 || w[0] != 0.0 || w[1] != 0.0 || w[2] != 1.0 {
            return None;
        }
        // Each axis maps as target = scale * local + offset, and the scales are not zero, as the map is invertible.
        let local_x = |edge: i64| ((edge as f64 - x[2]) / x[0]) as f32;
        let local_y = |edge: i64| ((edge as f64 - y[2]) / y[1]) as f32;
        let (left, right) = (local_x(hole[0]), local_x(hole[2]));
        let (top, bottom) = (local_y(hole[1]), local_y(hole[3]));
        let local = [
            left.min(right).max(quad[0]),
            top.min(bottom).max(quad[1]),
            left.max(right).min(quad[2]),
            top.max(bottom).min(quad[3]),
        ];
        (local[0] < local[2] && local[1] < local[3]).then_some(local)
    }

    /// Moves the edges of a quad that is drawn without antialiasing to whole pixels, as Skia rounds them: each edge goes
    /// to the whole number at or below its place in the target plus one half. The quad then covers the same pixel
    /// centers as before, except for a center that lies exactly on an edge: Skia draws it at the right and bottom
    /// edges and not at the left and top edges, and the GPU has it the other way round. Only under a transform that
    /// scales and translates. Under other transforms, the quad stays as it is.
    #[inline(always)]
    pub(crate) fn snapped(&self, quad: [f32; 4]) -> [f32; 4] {
        let [x, y, w] = &self.local_to_target;
        if x[1] != 0.0 || y[0] != 0.0 || w[0] != 0.0 || w[1] != 0.0 || w[2] != 1.0 {
            return quad;
        }
        // Edges at whole numbers that a transform moves by whole pixels are at whole pixels already, as those of most
        // rects and images of a page are.
        let moves_by_whole_pixels =
            x[0] == 1.0 && y[1] == 1.0 && nearest_whole(x[2]) == x[2] && nearest_whole(y[2]) == y[2];
        // As nearest_whole(), for the 24 bits of an f32. The sign plays no role in the test.
        let is_whole = |edge: f32| (edge.abs() + 8_388_608.0) - 8_388_608.0 == edge.abs();
        if moves_by_whole_pixels && is_whole(quad[0]) && is_whole(quad[1]) && is_whole(quad[2]) && is_whole(quad[3]) {
            return quad;
        }
        // Each axis maps as target = scale * local + offset, and the scales are not zero, as the map is invertible.
        let snap = |local: f32, scale: f64, offset: f64| {
            let target = floor(scale * f64::from(local) + offset + 0.5);
            ((target - offset) / scale) as f32
        };
        [
            snap(quad[0], x[0], x[2]),
            snap(quad[1], y[1], y[2]),
            snap(quad[2], x[0], x[2]),
            snap(quad[3], y[1], y[2]),
        ]
    }

    /// Cuts `quad`, (left, top, right, bottom) in local space, to the scissor rect of the target, under a transform
    /// that only scales and translates. Returns the quad, and true where the GPU must still apply the scissor rect: for
    /// other transforms, if the quad reaches past it. Returns None if the quad has no pixel inside the scissor rect. A
    /// target without a scissor rect to cut to leaves the quad as it is.
    #[inline]
    pub(crate) fn cut(&self, quad: [f32; 4], target: &Target) -> Option<([f32; 4], bool)> {
        match target.scissor {
            None => Some((quad, false)),
            Some(scissor) => self.cut_to(quad, scissor),
        }
    }

    fn cut_to(&self, quad: [f32; 4], scissor: Edges) -> Option<([f32; 4], bool)> {
        let [x, y, w] = &self.local_to_target;
        let scissor = scissor.map(|edge| edge as f64);
        if x[1] != 0.0 || y[0] != 0.0 || w[0] != 0.0 || w[1] != 0.0 {
            return self.check_inside(quad, scissor);
        }
        // Each axis maps as target = scale * local + offset.
        let (scale, offset) = if w[2] == 1.0 {
            ([x[0], y[1]], [x[2], y[2]])
        } else {
            ([x[0] / w[2], y[1] / w[2]], [x[2] / w[2], y[2] / w[2]])
        };
        let to_target = |axis: usize, local: f32| scale[axis] * f64::from(local) + offset[axis];
        let (left, right) = (to_target(0, quad[0]), to_target(0, quad[2]));
        let (top, bottom) = (to_target(1, quad[1]), to_target(1, quad[3]));
        let target_quad = [left.min(right), top.min(bottom), left.max(right), top.max(bottom)];
        if !(target_quad[2] > scissor[0]
            && target_quad[0] < scissor[2]
            && target_quad[3] > scissor[1]
            && target_quad[1] < scissor[3])
        {
            return None;
        }
        // Most quads lie inside their scissor rect.
        let reaches_past = [
            target_quad[0] < scissor[0],
            target_quad[1] < scissor[1],
            target_quad[2] > scissor[2],
            target_quad[3] > scissor[3],
        ];
        if !reaches_past.contains(&true) {
            return Some((quad, false));
        }
        if !(offset[0].abs() < MAX_CUT_TRANSLATION && offset[1].abs() < MAX_CUT_TRANSLATION) {
            return Some((quad, true));
        }
        let mut cut = quad;
        for (index, past) in reaches_past.into_iter().enumerate() {
            if past {
                let axis = index % 2;
                // With a negative scale, the low edge in the target is the high edge in local space.
                let low_edge_in_target = index < 2;
                let edge = if (scale[axis] > 0.0) == low_edge_in_target {
                    axis
                } else {
                    axis + 2
                };
                cut[edge] = ((scissor[index] - offset[axis]) / scale[axis]) as f32;
            }
        }
        Some((cut, false))
    }

    /// For a quad that cannot be cut: returns the quad, and whether it reaches past the scissor rect, or None if it
    /// has no pixel inside it.
    fn check_inside(&self, quad: [f32; 4], scissor: [f64; 4]) -> Option<([f32; 4], bool)> {
        let [left, top, right, bottom] = quad.map(f64::from);
        let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
        for (x, y) in [(left, top), (right, top), (right, bottom), (left, bottom)] {
            let [target_x, target_y, w] = apply(&self.local_to_target, [x, y, 1.0]);
            // Part of the quad is behind the viewer, where the bounds of the corners do not hold.
            if w.is_nan() || w <= 1e-9 {
                return Some((quad, true));
            }
            bounds = [
                bounds[0].min(target_x / w),
                bounds[1].min(target_y / w),
                bounds[2].max(target_x / w),
                bounds[3].max(target_y / w),
            ];
        }
        if !bounds.iter().all(|value| value.is_finite()) {
            return Some((quad, true));
        }
        if bounds[2] <= scissor[0] || bounds[0] >= scissor[2] || bounds[3] <= scissor[1] || bounds[1] >= scissor[3] {
            return None;
        }
        let inside =
            bounds[0] >= scissor[0] && bounds[1] >= scissor[1] && bounds[2] <= scissor[2] && bounds[3] <= scissor[3];
        Some((quad, !inside))
    }
}

/// The projection of the transform and the antialiased quad of the rect, or None where nothing would be drawn.
fn antialiased(rect: Rect, transform: &Transform) -> Option<(Projection, [f32; 4])> {
    if rect.is_empty_or_invalid() {
        return None;
    }
    let projection = Projection::new(transform)?;
    let quad = projection.antialias_quad(rect.edges())?;
    Some((projection, quad))
}

/// Makes the instance of a fill. `radii` must be clamped already. `paint` is 0, or the first texel of a gradient in
/// the gradient texture plus 1. Returns None if nothing would be drawn.
pub(crate) fn fill(
    rect: Rect,
    radii: Option<([f32; 4], [f32; 4])>,
    transform: &Transform,
    color: [f32; 4],
    paint: u32,
    antialias: bool,
    target: &Target,
) -> Option<Fitted<Instance>> {
    if rect.is_empty_or_invalid() {
        return None;
    }
    let projection = Projection::new(transform)?;
    let edges = rect.edges();
    let quad = if antialias {
        projection.antialias_quad(edges)?
    } else {
        projection.snapped(edges)
    };
    let (quad, needs_scissor) = projection.cut(quad, target)?;
    let antialias_flag = if antialias { FILTERED_OR_ANTIALIASED } else { 0 };
    let flags = antialias_flag | paint << PAINT_SHIFT;
    let instance = projection.instance(target, (quad, edges), radii.unwrap_or_default(), color, flags);
    Some(Fitted {
        instance,
        needs_scissor,
    })
}

/// Makes the instances of a shadow that the fill pipelines draw from the cache of shadows: `quad` in local space, and
/// the rounded rect of its clip in local space, if it has one, with radii that `clamped_radii()` gave. The fill of that
/// rounded rect, antialiased, is then the shape of the instances. The data of the shadow starts at texel `data` of the
/// data texture, see primitives.wgsl. A shadow outside its clip draws nothing at the pixels that the clip covers
/// fully: `holes` are those of `clip::covered_pixels()`, around which the quad is cut into parts, as for `ring()`. Such
/// a shadow is also cut at the pixels 1 pixel past the bounds of its clip: past them, the clip leaves each pixel
/// whole, so the parts there take no coverage of the clip, which costs the most. Returns the instances that have pixels
/// inside the scissor rect.
pub(crate) fn shadow(
    quad: [f32; 4],
    (clip, holes): (Option<ClampedRoundedRect>, Option<[Edges; 2]>),
    transform: &Transform,
    color: [f32; 4],
    data: u32,
    target: &Target,
) -> [Option<Fitted<Instance>>; 12] {
    let Some(projection) = Projection::new(transform) else {
        return [None; 12];
    };
    let (rect, (radii_x, radii_y)) = clip.map_or(([0.0; 4], ([0.0; 4], [0.0; 4])), |(rect, radii)| {
        (rect.edges(), radii.unwrap_or_default())
    });
    let flags = SHADOW | data << PAINT_SHIFT | if clip.is_some() { FILTERED_OR_ANTIALIASED } else { 0 };
    let instance = projection.instance(target, (quad, rect), (radii_x, radii_y), color, flags);
    let empty = [0.0; 4];
    // The box of whole pixels 1 pixel past the bounds of the clip, for a clip outside a rounded rect.
    let near = holes
        .and_then(|_| projection.target_bounds(rect))
        .map(|bounds| [bounds[0] - 1, bounds[1] - 1, bounds[2] + 1, bounds[3] + 1]);
    let (near, far) = match near.map(|near| projection.local_hole(near, quad)) {
        Some(Some(near)) => (
            near,
            [
                [quad[0], quad[1], quad[2], near[1]],
                [quad[0], near[3], quad[2], quad[3]],
                [quad[0], near[1], near[0], near[3]],
                [near[2], near[1], quad[2], near[3]],
            ],
        ),
        Some(None) => (empty, [quad, empty, empty, empty]),
        None => (quad, [empty; 4]),
    };
    let far_instance = Instance {
        flags: instance.flags & !FILTERED_OR_ANTIALIASED,
        ..instance
    };
    let quads = parts_around(&projection, near, holes)
        .into_iter()
        .map(|quad| (quad, instance))
        .chain(far.into_iter().map(|quad| (quad, far_instance)));
    projection.cut_parts(target, quads)
}

/// Makes the instances of a shadow that the fill pipelines compute, see `shadow::plan_analytic()`: one for each part of
/// `parts` with an area, each a quad in local space with whether it takes the coverage of the rounded rect of the clip.
/// `quad` holds all parts. The data of the shadow starts at texel `data` of the data texture. Calls `push` with each
/// instance that has pixels inside the scissor rect.
pub(crate) fn analytic_shadow(
    (quad, parts): ([f32; 4], &[([f32; 4], bool)]),
    clip: Option<ClampedRoundedRect>,
    transform: &Transform,
    (color, data): ([f32; 4], u32),
    target: &Target,
    mut push: impl FnMut(&Fitted<Instance>),
) {
    let Some(projection) = Projection::new(transform) else {
        return;
    };
    // Only where the parts reach past the scissor rect is each part cut, or left out, on its own.
    let Some((_, needs_scissor)) = projection.cut(quad, target) else {
        return;
    };
    let (rect, (radii_x, radii_y)) = clip.map_or(([0.0; 4], ([0.0; 4], [0.0; 4])), |(rect, radii)| {
        (rect.edges(), radii.unwrap_or_default())
    });
    let flags = SHADOW | data << PAINT_SHIFT;
    let far = projection.instance(target, (quad, rect), (radii_x, radii_y), color, flags);
    let near = Instance {
        flags: flags | FILTERED_OR_ANTIALIASED,
        ..far
    };
    for &(part, clipped) in parts {
        if !(part[0] < part[2] && part[1] < part[3]) {
            continue;
        }
        let instance = if clipped && clip.is_some() { near } else { far };
        let fitted = if needs_scissor {
            projection.cut(part, target).map(|(part, needs_scissor)| Fitted {
                instance: Instance { quad: part, ..instance },
                needs_scissor,
            })
        } else {
            Some(Fitted {
                instance: Instance { quad: part, ..instance },
                needs_scissor: false,
            })
        };
        if let Some(fitted) = fitted {
            push(&fitted);
        }
    }
}

/// Makes the instance of a fill whose quad covers `region` of the target, (left, top, right, bottom) in pixels, in place
/// of the shape alone: a fill that the list composites as a layer, see `Draw::Layered`, which also changes the pixels
/// around its shape. The GPU must apply the scissor rect to it. Returns None if the fill covers no pixel: the rect is
/// empty, or the transform cannot be inverted. Also None where a corner of the region maps behind the viewer.
pub(crate) fn fill_over(
    rect: Rect,
    radii: Option<([f32; 4], [f32; 4])>,
    transform: &Transform,
    (color, paint): ([f32; 4], u32),
    antialias: bool,
    target: &Target,
    region: Edges,
) -> Option<Instance> {
    if rect.is_empty_or_invalid() {
        return None;
    }
    let projection = Projection::new(transform)?;
    let mut quad = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for (x, y) in [(0, 1), (2, 1), (2, 3), (0, 3)] {
        let [local_x, local_y, w] = apply(&projection.target_to_local, [region[x] as f64, region[y] as f64, 1.0]);
        if w.is_nan() || w <= 1e-9 {
            return None;
        }
        quad = [
            quad[0].min(local_x / w),
            quad[1].min(local_y / w),
            quad[2].max(local_x / w),
            quad[3].max(local_y / w),
        ];
    }
    let antialias_flag = if antialias { FILTERED_OR_ANTIALIASED } else { 0 };
    let quads = (quad.map(|value| value as f32), rect.edges());
    let flags = antialias_flag | paint << PAINT_SHIFT;
    Some(projection.instance(target, quads, radii.unwrap_or_default(), color, flags))
}

/// Makes the instances of a ring: fills of the outer rounded rect, whose shader takes away the inner rounded rect. The
/// data of the inner one starts at texel `inner` of the data texture. `radii` must be clamped already, and the color is
/// the paint.
///
/// `holes` are the two rects of target pixels of `clip::covered_pixels()`, the rows and the columns of the inner
/// rounded rect between its corners, as (left, top, right, bottom). The inner rounded rect covers their pixel centers
/// fully, so the ring has no coverage there. Under a transform that only scales and translates, the ring then gets up
/// to eight quads around them, see `cheapest_holes()`, so that the shader does not run over the inside of the ring. The
/// edges of the holes are whole numbers, half a pixel away from the pixel centers, so these quads cover the same pixel
/// centers as the quad of `fill()`, less those of the holes. Returns the instances that have pixels inside the scissor
/// rect.
pub(crate) fn ring(
    rect: Rect,
    radii: Option<([f32; 4], [f32; 4])>,
    transform: &Transform,
    color: [f32; 4],
    inner: u32,
    holes: Option<[Edges; 2]>,
    target: &Target,
) -> [Option<Fitted<Instance>>; 8] {
    let Some((projection, quad)) = antialiased(rect, transform) else {
        return [None; 8];
    };
    let flags = FILTERED_OR_ANTIALIASED | RING | (inner + 1) << PAINT_SHIFT;
    let instance = projection.instance(target, (quad, rect.edges()), radii.unwrap_or_default(), color, flags);
    let quads = parts_around(&projection, quad, holes).map(|quad| (quad, instance));
    projection.cut_parts(target, quads)
}

/// The GPU time of one more quad of an antialiased fill is about that of its shader on this many pixels, and a pixel
/// that a fill draws without antialiasing costs about this share of one that it draws with it, on radv. See
/// `fill_parts()`.
const FILL_PART_COST: f32 = 32.0;
const PLAIN_PIXEL_SHARE: f32 = 0.4;

/// The fewest target pixels of the quad of an antialiased fill that `fill_parts()` cuts into parts. Smaller fills keep
/// one quad, which costs less on the CPU.
pub(crate) const MIN_PARTS_PIXELS: f32 = 4096.0;

/// Makes the instances of an antialiased fill in parts. `holes` are the two rects of target pixels of
/// `clip::covered_pixels()` of its shape, whose pixels the shape covers fully. The parts around the holes are
/// antialiased, and the holes are drawn without antialiasing, which gives the same pixels at a lower cost: there, the
/// shader gives a coverage of exactly 1. See `cheapest_fill_holes()` for which holes it takes. The quads cover the same
/// pixel centers as the quad of `fill()`, as those of `ring()` do. `radii` must be clamped already. Returns the
/// instances that have pixels inside the scissor rect.
pub(crate) fn fill_parts(
    rect: Rect,
    radii: Option<([f32; 4], [f32; 4])>,
    transform: &Transform,
    (color, paint): ([f32; 4], u32),
    holes: [Edges; 2],
    target: &Target,
) -> [Option<Fitted<Instance>>; 11] {
    let Some((projection, quad)) = antialiased(rect, transform) else {
        return [None; 11];
    };
    let flags = FILTERED_OR_ANTIALIASED | paint << PAINT_SHIFT;
    let instance = projection.instance(target, (quad, rect.edges()), radii.unwrap_or_default(), color, flags);
    let (around, plain) = parts_of_fill(&projection, quad, holes);
    let plain_instance = Instance {
        flags: instance.flags & !FILTERED_OR_ANTIALIASED,
        ..instance
    };
    let quads = around
        .into_iter()
        .map(|quad| (quad, instance))
        .chain(plain.into_iter().map(|quad| (quad, plain_instance)));
    projection.cut_parts(target, quads)
}

/// The parts of the quad of an antialiased fill or image draw, in local space, that `fill_parts()` makes: up to eight
/// around the holes, which keep antialiasing, and up to three that cover the holes, which do not need it. `holes` are
/// the rects of target pixels of `clip::covered_pixels()`. A part that is empty has its right edge at its left one.
pub(crate) fn parts_of_fill(
    projection: &Projection,
    quad: [f32; 4],
    holes: [Edges; 2],
) -> ([[f32; 4]; 8], [[f32; 4]; 3]) {
    let [rows, columns] = holes;
    let holes = [projection.local_hole(rows, quad), projection.local_hole(columns, quad)];
    let [x, y, _] = &projection.local_to_target;
    let costs = [1.0, 5.0, 11.0].map(|parts| parts * FILL_PART_COST);
    let holes = cheapest_holes(
        holes,
        quad,
        (x[0] * y[1]).abs() as f32,
        (1.0 - PLAIN_PIXEL_SHARE, costs),
    );
    let empty = [0.0; 4];
    // The holes themselves, which cover what parts_around_holes() leaves out.
    let plain = match holes {
        [Some(r), Some(c)] => [r, [c[0], c[1], c[2], r[1]], [c[0], r[3], c[2], c[3]]],
        [Some(h), None] | [None, Some(h)] => [h, empty, empty],
        [None, None] => [empty; 3],
    };
    (parts_around_holes(quad, holes), plain)
}

/// True if the larger of the holes of `clip::covered_pixels()` saves more than the quads that a cut around it adds cost,
/// see `cheapest_fill_holes()`, which then may cut there. A cheap test before the cut, in target pixels.
pub(crate) fn holes_worth_parts(holes: &[Edges; 2]) -> bool {
    let area = |hole: &Edges| ((hole[2] - hole[0]).max(0) as f32) * ((hole[3] - hole[1]).max(0) as f32);
    (1.0 - PLAIN_PIXEL_SHARE) * area(&holes[0]).max(area(&holes[1])) > 4.0 * FILL_PART_COST
}

/// The quads of `quad` around the holes, rects of target pixels, as `ring()` takes them: up to eight, or the quad
/// alone. A quad that is empty has its right edge at its left one.
fn parts_around(projection: &Projection, quad: [f32; 4], holes: Option<[Edges; 2]>) -> [[f32; 4]; 8] {
    let holes = holes.map(|[rows, columns]| [projection.local_hole(rows, quad), projection.local_hole(columns, quad)]);
    let [x, y, _] = &projection.local_to_target;
    let pixels_per_unit = (x[0] * y[1]).abs() as f32;
    let costs = [1.0, 4.0, 8.0].map(|parts| parts * RING_PART_COST);
    let holes = holes.map_or([None, None], |holes| {
        cheapest_holes(holes, quad, pixels_per_unit, (1.0, costs))
    });
    parts_around_holes(quad, holes)
}

/// The quads of `quad` around holes in local space: up to eight, or the quad alone. Where both holes are there, the
/// first one holds the rows and the second the columns, which reach further up and down.
fn parts_around_holes(quad: [f32; 4], holes: [Option<[f32; 4]>; 2]) -> [[f32; 4]; 8] {
    let empty = [0.0; 4];
    match holes {
        // The holes cross: the rows reach further left and right, and the columns further up and down. The parts are
        // above and below the columns, and left and right of the holes in three bands: beside the columns above the
        // rows, beside the rows, and beside the columns below the rows.
        [Some(r), Some(c)] => [
            [quad[0], quad[1], quad[2], c[1]],
            [quad[0], c[3], quad[2], quad[3]],
            [quad[0], c[1], c[0], r[1]],
            [quad[0], r[1], r[0], r[3]],
            [quad[0], r[3], c[0], c[3]],
            [c[2], c[1], quad[2], r[1]],
            [r[2], r[1], quad[2], r[3]],
            [c[2], r[3], quad[2], c[3]],
        ],
        // One hole: the parts above and below it, and those left and right of it.
        [Some(h), None] | [None, Some(h)] => [
            [quad[0], quad[1], quad[2], h[1]],
            [quad[0], h[3], quad[2], quad[3]],
            [quad[0], h[1], h[0], h[3]],
            [h[2], h[1], quad[2], h[3]],
            empty,
            empty,
            empty,
            empty,
        ],
        [None, None] => [quad, empty, empty, empty, empty, empty, empty, empty],
    }
}

/// Picks the holes of a quad around which parts go: none, the larger one, or both, whichever costs the least. A pixel of
/// a hole saves `saved` of the cost of a pixel of the quad, and the three choices add the costs of their parts, in
/// pixels. `holes` and `quad` are in local space, where a unit of area covers `pixels_per_unit` target pixels. A ring
/// saves the whole pixel and takes 1, 4 or 8 parts; `fill_parts()` draws its holes without antialiasing, at
/// `PLAIN_PIXEL_SHARE` of the cost, and takes 1, 5 or 11 parts.
fn cheapest_holes(
    holes: [Option<[f32; 4]>; 2],
    quad: [f32; 4],
    pixels_per_unit: f32,
    (saved, costs): (f32, [f32; 3]),
) -> [Option<[f32; 4]>; 2] {
    let area = |rect: Option<[f32; 4]>| rect.map_or(0.0, |r| (r[2] - r[0]) * (r[3] - r[1]) * pixels_per_unit);
    let overlap = match holes {
        [Some(a), Some(b)] => area(Some([a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])])),
        _ => 0.0,
    };
    let (first, second) = (area(holes[0]), area(holes[1]));
    let larger = if first >= second {
        [holes[0], None]
    } else {
        [None, holes[1]]
    };
    let pixels = area(Some(quad));
    let choices = [
        (pixels + costs[0], [None, None]),
        (pixels - saved * first.max(second) + costs[1], larger),
        (pixels - saved * (first + second - overlap) + costs[2], holes),
    ];
    choices
        .iter()
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map_or([None, None], |choice| choice.1)
}

/// Makes the instance of a fill of a quad of whole target pixels, as `QuadInstance::new()` makes the quad: the fill
/// pipelines draw it with the quad pipeline's computation, so that fills and quads share a draw call. The instance maps
/// target pixels to themselves. Its rect holds the target pixel at the top-left corner of the quad and the source of
/// its coverage, as floats that hold them exactly: a column of the alpha texture, or the texel of the top-left corner
/// of the region in its mask page. The quad covers the pixels of `rect` inside the scissor rect, or None if there are
/// none.
pub(crate) fn quad(
    rect: IntRect,
    kind: QuadKind,
    source: u32,
    color: [f32; 4],
    paint: u32,
    target: &Target,
    inside: bool,
) -> Option<Instance> {
    let drawn = cut_quad(rect, target, inside)?;
    let source = match kind {
        QuadKind::Mask | QuadKind::LcdMask | QuadKind::ColorMask => [source & 0xffff, source >> 16],
        QuadKind::Solid | QuadKind::AlphaColumns => [source, 0],
    };
    let quad_flags = match kind {
        QuadKind::LcdMask => (QuadKind::Mask as u32 + 1) << QUAD_SHIFT | LCD_QUAD,
        QuadKind::ColorMask => (QuadKind::Mask as u32 + 1) << QUAD_SHIFT | COLOR_QUAD,
        _ => (kind as u32 + 1) << QUAD_SHIFT,
    };
    let [scale_x, scale_y] = target.pixel_to_clip;
    Some(Instance {
        to_clip: [
            [scale_x as f32, 0.0, target.clip_x(0.0) as f32],
            [0.0, -scale_y as f32, target.clip_y(0.0) as f32],
            [0.0, 0.0, 1.0],
        ],
        to_local: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        quad: drawn.map(|edge| edge as f32),
        rect: [rect.x as f32, rect.y as f32, source[0] as f32, source[1] as f32],
        radii_x: [0.0; 4],
        radii_y: [0.0; 4],
        color,
        flags: quad_flags | paint << PAINT_SHIFT,
        draw_clip: target.clip,
    })
}

/// The edges of a quad of whole target pixels, cut to the scissor rect of the target unless it lies `inside` it, or
/// None if nothing is left.
#[inline]
fn cut_quad(rect: IntRect, target: &Target, inside: bool) -> Option<Edges> {
    let (left, top) = (i64::from(rect.x), i64::from(rect.y));
    let edges = [left, top, left + i64::from(rect.width), top + i64::from(rect.height)];
    match target.scissor {
        Some(scissor) if !inside => intersect(edges, scissor),
        _ => Some(edges),
    }
}

/// Makes the instance of a texture draw. Returns None if nothing would be drawn.
pub(crate) fn texture(
    source: Rect,
    destination: Rect,
    transform: &Transform,
    filter: Filter,
    opacity: f32,
    target: &Target,
) -> Option<Fitted<Instance>> {
    if source.is_empty_or_invalid() || destination.is_empty_or_invalid() {
        return None;
    }
    let projection = Projection::new(transform)?;
    let (quad, needs_scissor) = projection.cut(destination.edges(), target)?;
    // The map from the destination rect in local space to the source rect in texels.
    let scale_x = f64::from(source.width) / f64::from(destination.width);
    let scale_y = f64::from(source.height) / f64::from(destination.height);
    let local_to_texel = [
        [scale_x, 0.0, f64::from(source.x) - f64::from(destination.x) * scale_x],
        [0.0, scale_y, f64::from(source.y) - f64::from(destination.y) * scale_y],
        [0.0, 0.0, 1.0],
    ];
    let target_to_texel = multiply(&local_to_texel, &projection.target_to_local);
    let opacity = if opacity.is_nan() { 0.0 } else { opacity.clamp(0.0, 1.0) };
    // The opacity is rounded to 8 bits, as for images.
    let opacity_255 = (opacity * 255.0 + 0.5).floor();
    let instance = Instance {
        to_clip: projection.to_clip(target),
        to_local: rows_to_f32(&target_to_texel),
        quad,
        rect: source.edges(),
        radii_x: [0.0; 4],
        radii_y: [0.0; 4],
        color: [opacity_255 / 255.0; 4],
        flags: if filter != Filter::Nearest {
            FILTERED_OR_ANTIALIASED
        } else {
            0
        },
        draw_clip: target.clip,
    };
    Some(Fitted {
        instance,
        needs_scissor,
    })
}

/// Returns the horizontal and vertical radii in the order top-left, top-right, bottom-right, bottom-left, or None if
/// all corners are square. The sums are taken in f64, as radii near the largest f32 overflow when added in f32.
///
/// A corner with a radius of zero or less (or NaN) is square. If the radii on a side add up to more than the length
/// of that side, all radii shrink by the same factor until no side overflows. This is the rule of CSS border-radius.
pub(crate) fn clamped_radii(radii: CornerRadii, rect: Rect) -> Option<([f32; 4], [f32; 4])> {
    let corners = [radii.top_left, radii.top_right, radii.bottom_right, radii.bottom_left];
    let mut radii_x = [0.0; 4];
    let mut radii_y = [0.0; 4];
    for (index, corner) in corners.iter().enumerate() {
        if corner.horizontal > 0.0 && corner.vertical > 0.0 {
            radii_x[index] = corner.horizontal;
            radii_y[index] = corner.vertical;
        }
    }
    if radii_x.iter().all(|radius| *radius == 0.0) {
        return None;
    }
    let mut scale = 1.0f64;
    let sum = |a: f32, b: f32| f64::from(a) + f64::from(b);
    for (length, sum) in [
        (rect.width, sum(radii_x[0], radii_x[1])),
        (rect.width, sum(radii_x[3], radii_x[2])),
        (rect.height, sum(radii_y[0], radii_y[3])),
        (rect.height, sum(radii_y[1], radii_y[2])),
    ] {
        let length = f64::from(length);
        if sum > length {
            scale = scale.min(length / sum);
        }
    }
    Some((
        radii_x.map(|radius| (f64::from(radius) * scale) as f32),
        radii_y.map(|radius| (f64::from(radius) * scale) as f32),
    ))
}

/// From 2^52 on, every f64 is a whole number, and the sum of a smaller value that is not negative and 2^52 is rounded
/// to a whole number.
const WHOLE_FROM: f64 = 4_503_599_627_370_496.0;

/// The whole number nearest to `value`, where `value` is below 2^52 in size. Other values give a value that can
/// differ from them, and NaN gives NaN. Unlike a conversion to an integer and back, this checks no range.
#[inline(always)]
fn nearest_whole(value: f64) -> f64 {
    ((value.abs() + WHOLE_FROM) - WHOLE_FROM).copysign(value)
}

/// The whole number at or below `value`, as `f64::floor()` gives it. That function is a call into the C library on
/// x86-64 without SSE4.1, which each rect and image without antialiasing would make four times.
#[inline(always)]
fn floor(value: f64) -> f64 {
    // A value from 2^52 on is a whole number, and so is an infinity. NaN stays NaN.
    if value.abs() >= WHOLE_FROM || value.is_nan() {
        return value;
    }
    let nearest = nearest_whole(value);
    if nearest > value { nearest - 1.0 } else { nearest }
}

pub(crate) fn rows_to_f32(m: &Matrix3) -> [[f32; 3]; 3] {
    m.map(|row| row.map(|value| value as f32))
}
