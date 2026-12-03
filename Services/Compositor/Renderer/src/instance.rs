/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The per-quad data that the shaders read, and how draws turn into it.

use crate::draw::{CornerRadii, Filter, IntRect, MaskKind, Rect, Transform};
use crate::shadow::{Edges, intersect};
use bytemuck::{Pod, Zeroable};

/// The location of the clip of a draw in the instances of every pipeline that draws: a u32, the last field of the
/// instance. See clip.wgsl for its value. The other attributes of an instance have the locations below it.
pub(crate) const CLIP_LOCATION: u32 = 15;

const _: () = assert!(CLIP_LOCATION < wgpu::Limits::downlevel_webgl2_defaults().max_vertex_attributes);

/// The target of a draw: its size, the scissor rect that the renderer cuts the quad of the draw to, as edges inside the
/// target, and the clip of the draw, see clip.wgsl. The scissor rect is None where the scissor rect of the GPU is the
/// one of the draw, which needs no cut then.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
    pub(crate) size: (u32, u32),
    pub(crate) scissor: Option<Edges>,
    pub(crate) clip: u32,
}

impl Target {
    /// The target without a cut and without a clip.
    pub(crate) fn whole(size: (u32, u32)) -> Self {
        Self {
            size,
            scissor: None,
            clip: 0,
        }
    }
}

/// An instance whose quad is cut to the scissor rect where the renderer can cut it, and whether the GPU must still
/// apply the scissor rect to it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fitted<T> {
    pub(crate) instance: T,
    pub(crate) needs_scissor: bool,
}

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
    /// Bit 0: an antialiased fill, or a bilinear texture draw. Bit 1: a texture draw with an opacity below 1. Bit 2: a
    /// texture draw from a mask, which multiplies the color by the red channel of the texel, or a masked texture draw
    /// by the luminance of its mask. The bits from `PAINT_SHIFT` up hold the paint.
    flags: u32,
    /// The clip of the draw, see clip.wgsl.
    draw_clip: u32,
}

/// Flags of `Instance`.
const FILTERED_OR_ANTIALIASED: u32 = 1;
const OPACITY_BELOW_ONE: u32 = 2;
const MASK: u32 = 4;
const LUMINANCE: u32 = 4;

/// The flags of `Instance` and the kind of `QuadInstance` hold the paint in the bits from here up: 0 for the color of
/// the instance, or the first texel of a gradient in the gradient texture plus 1. The shaders have the same value.
pub(crate) const PAINT_SHIFT: u32 = 3;

/// Bits 1 and 2 of the flags of a fill: 0 for a fill of a shape, or the `QuadKind` of a quad of whole pixels plus 1,
/// see primitives.wgsl.
const QUAD_SHIFT: u32 = 1;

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

    /// The same quad drawn in opaque white, without a gradient. Its alpha output is the coverage of each pixel.
    pub(crate) fn with_white_color(mut self) -> Self {
        self.color = [1.0; 4];
        self.flags &= (1 << PAINT_SHIFT) - 1;
        self
    }

    /// The same texture draw, with its texels scaled by the opacity, without the blending of Skia's blitter for
    /// source-over, which only that blending gives.
    pub(crate) fn without_blitter_opacity(mut self) -> Self {
        self.flags &= !OPACITY_BELOW_ONE;
        self
    }

    /// The same texture draw, from a mask in the premultiplied color.
    pub(crate) fn with_mask_color(mut self, color: [f32; 4]) -> Self {
        self.color = color;
        self.flags |= MASK;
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
    // The shaders pass 9 values on to the fragment stage.
    assert!(9 <= limits.max_inter_stage_shader_variables);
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
    /// quad covers the pixels of `rect` inside the scissor rect, or None if there are none.
    pub(crate) fn new(
        rect: IntRect,
        kind: QuadKind,
        source: u32,
        color: [f32; 4],
        paint: u32,
        target: &Target,
    ) -> Option<Self> {
        let (left, top) = (i64::from(rect.x), i64::from(rect.y));
        let edges = [left, top, left + i64::from(rect.width), top + i64::from(rect.height)];
        let drawn = target
            .scissor
            .map_or(Some(edges), |scissor| intersect(edges, scissor))?;
        let (width, height) = (f64::from(target.size.0), f64::from(target.size.1));
        let clip_x = |x: i64| (2.0 * x as f64 / width - 1.0) as f32;
        let clip_y = |y: i64| (1.0 - 2.0 * y as f64 / height) as f32;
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

pub(crate) type Matrix3 = [[f64; 3]; 3];

/// The 2D projective map that a 4x4 transform applies to points with z = 0.
pub(crate) struct Projection {
    local_to_target: Matrix3,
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

    pub(crate) fn to_clip(&self, target_size: (u32, u32)) -> [[f32; 3]; 3] {
        let [x, y, w] = self.local_to_target;
        let width = f64::from(target_size.0);
        let height = f64::from(target_size.1);
        // Clip x is 2 * x / width - 1 and clip y is 1 - 2 * y / height, both multiplied by w.
        let clip_x: [f64; 3] = std::array::from_fn(|i| 2.0 / width * x[i] - w[i]);
        let clip_y: [f64; 3] = std::array::from_fn(|i| w[i] - 2.0 / height * y[i]);
        rows_to_f32(&[clip_x, clip_y, w])
    }

    /// Returns how far the edges of `edges` must move out, in local units along x and along y, so that the quad
    /// reaches at least one pixel past the shape in the target. The pixels that an antialiased edge touches lie
    /// within 0.71 pixels of it. Returns None if no corner is in front of the viewer.
    pub(crate) fn antialias_outset(&self, edges: [f32; 4]) -> Option<(f32, f32)> {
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
        outset.map(|(x, y)| (x as f32, y as f32))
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
    let mut quad = edges;
    if antialias {
        let (outset_x, outset_y) = projection.antialias_outset(edges)?;
        quad = [
            edges[0] - outset_x,
            edges[1] - outset_y,
            edges[2] + outset_x,
            edges[3] + outset_y,
        ];
    }
    let (quad, needs_scissor) = projection.cut(quad, target)?;
    let (radii_x, radii_y) = radii.unwrap_or_default();
    let antialias_flag = if antialias { FILTERED_OR_ANTIALIASED } else { 0 };
    let instance = Instance {
        to_clip: projection.to_clip(target.size),
        to_local: rows_to_f32(&projection.target_to_local),
        quad,
        rect: edges,
        radii_x,
        radii_y,
        color,
        flags: antialias_flag | paint << PAINT_SHIFT,
        draw_clip: target.clip,
    };
    Some(Fitted {
        instance,
        needs_scissor,
    })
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
) -> Option<Instance> {
    let (left, top) = (i64::from(rect.x), i64::from(rect.y));
    let edges = [left, top, left + i64::from(rect.width), top + i64::from(rect.height)];
    let drawn = target
        .scissor
        .map_or(Some(edges), |scissor| intersect(edges, scissor))?;
    let source = match kind {
        QuadKind::Mask => [source & 0xffff, source >> 16],
        QuadKind::Solid | QuadKind::AlphaColumns => [source, 0],
    };
    let (width, height) = (f64::from(target.size.0), f64::from(target.size.1));
    Some(Instance {
        to_clip: [
            [(2.0 / width) as f32, 0.0, -1.0],
            [0.0, (-2.0 / height) as f32, 1.0],
            [0.0, 0.0, 1.0],
        ],
        to_local: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        quad: drawn.map(|edge| edge as f32),
        rect: [rect.x as f32, rect.y as f32, source[0] as f32, source[1] as f32],
        radii_x: [0.0; 4],
        radii_y: [0.0; 4],
        color,
        flags: (kind as u32 + 1) << QUAD_SHIFT | paint << PAINT_SHIFT,
        draw_clip: target.clip,
    })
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
    // Skia rounds the opacity of a paint to 8 bits.
    let opacity_255 = (opacity * 255.0 + 0.5).floor();
    let scales_like_skia = opacity_255 < 255.0;
    let instance = Instance {
        to_clip: projection.to_clip(target.size),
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
        } | if scales_like_skia { OPACITY_BELOW_ONE } else { 0 },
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

fn apply(m: &Matrix3, v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|row| m[row][0] * v[0] + m[row][1] * v[1] + m[row][2] * v[2])
}

pub(crate) fn multiply(a: &Matrix3, b: &Matrix3) -> Matrix3 {
    std::array::from_fn(|row| std::array::from_fn(|column| (0..3).map(|i| a[row][i] * b[i][column]).sum()))
}

fn invert(m: &Matrix3) -> Option<Matrix3> {
    let cofactor = |row: usize, column: usize| {
        let (r0, r1) = ((row + 1) % 3, (row + 2) % 3);
        let (c0, c1) = ((column + 1) % 3, (column + 2) % 3);
        m[r0][c0] * m[r1][c1] - m[r0][c1] * m[r1][c0]
    };
    let determinant = m[0][0] * cofactor(0, 0) + m[0][1] * cofactor(0, 1) + m[0][2] * cofactor(0, 2);
    if determinant == 0.0 || !determinant.is_finite() {
        return None;
    }
    // The inverse is the transposed cofactor matrix over the determinant.
    let inverse: Matrix3 = std::array::from_fn(|row| std::array::from_fn(|column| cofactor(column, row) / determinant));
    inverse
        .iter()
        .flatten()
        .all(|value| value.is_finite())
        .then_some(inverse)
}

pub(crate) fn rows_to_f32(m: &Matrix3) -> [[f32; 3]; 3] {
    m.map(|row| row.map(|value| value as f32))
}
