/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Blurred shadows: how `Draw::Shadow` turns into the regions that the passes before a draw list blur, and into the
//! instances that draw them in the list.
//!
//! A shadow either has a closed form, or it is a job. The closed form covers a rect whose sides stay parallel to the
//! target, as Skia draws it: its blurred coverage is the product of one profile along x and one along y, and the
//! profile is the distribution function of the sum of three uniform variables of variance sigma^2 / 3, a piecewise
//! cubic. A job draws the shape into a region of a texture of the pool, blurs the region along x and then along y, and
//! the draw list reads the region where the shadow is in its paint order.

use crate::atlas::{Atlas, AtlasFormat};
use crate::blur::{self, KernelRef, KernelStyle, KernelTable};
use crate::coverage::Coverage;
use crate::draw::{IntRect, MaskPlacement, Rect, RoundedRect, Shadow, ShadowClip, ShadowShape, Transform};
use crate::geometry::{Edges, apply, intersect, outset, to_int_rect, union};
use crate::instance::{self, LocalOrigin, Projection, Target, clamped_radii, rows_to_f32};
use crate::shadow_cache::CacheKey;
use ak::math::hypot;
use bytemuck::{Pod, Zeroable};
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;

/// A region of at most this many texels at its level is made whole, even where the drawn pixels need only a part.
const SMALL_REGION_TEXELS: i64 = 256 * 256;

/// One shadow drawn in a draw list. The shaders read it as a vertex buffer that steps once per instance.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct ShadowInstance {
    /// The quad to draw, in clip space, as (left, top, right, bottom).
    clip_rect: [f32; 4],
    /// The target pixel at the top-left corner of the quad.
    origin: [i32; 2],
    /// Added to the position of a pixel from `origin`, gives the position from the top-left corner of the region of
    /// the job, in target pixels.
    mask_offset: [i32; 2],
    /// The region of the job in its page, in texels of its level, as (left, top, right, bottom).
    mask_rect: [i32; 4],
    /// Rows of the map from a target pixel position to a local point of the clip, in homogeneous form.
    to_local: [[f32; 3]; 3],
    /// A rounded rect clip: its rect as (left, top, right, bottom) in local space. A clip by coverage: its region in
    /// its page.
    clip: [f32; 4],
    clip_radii_x: [f32; 4],
    clip_radii_y: [f32; 4],
    /// The closed form: the rect in target pixels, as (left, top, right, bottom).
    shape: [f32; 4],
    /// Premultiplied RGBA.
    color: [f32; 4],
    /// The flags; the scale of the level of the job, or for the closed form the bits of sigma; and for a clip by
    /// coverage the offset from a target pixel to its texel in the page of the clip.
    params: [u32; 4],
    /// The clip of the draw, see clip.wgsl.
    draw_clip: u32,
}

/// The kinds of `ShadowInstance`, in the low bits of its flags. shadow.wgsl has the same values.
const KIND_MASK: u32 = 0;
const KIND_RECT: u32 = 1;
/// The clips, in the bits from CLIP_SHIFT up.
const CLIP_SHIFT: u32 = 2;
const CLIP_INSIDE_ROUNDED_RECT: u32 = 1;
const CLIP_OUTSIDE_ROUNDED_RECT: u32 = 2;
const CLIP_INSIDE_COVERAGE: u32 = 3;
const CLIP_OUTSIDE_COVERAGE: u32 = 4;

impl ShadowInstance {
    /// The attributes in field order. Their shader locations must match `ShadowInput` in shadow.wgsl.
    const ATTRIBUTES: [wgpu::VertexAttribute; 14] = wgpu::vertex_attr_array![
        0 => Float32x4,
        1 => Sint32x2,
        2 => Sint32x2,
        3 => Sint32x4,
        4 => Float32x3,
        5 => Float32x3,
        6 => Float32x3,
        7 => Float32x4,
        8 => Float32x4,
        9 => Float32x4,
        10 => Float32x4,
        11 => Float32x4,
        12 => Uint32x4,
        instance::CLIP_LOCATION => Uint32,
    ];

    pub(crate) const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &Self::ATTRIBUTES,
    };

    /// Sets where the region of the job of the instance is.
    pub(crate) fn set_mask_place(&mut self, place: IntRect) {
        self.mask_rect = [place.x, place.y, place.x + place.width, place.y + place.height];
    }

    /// Sets where the region of the clip by coverage of the instance is.
    pub(crate) fn set_clip_place(&mut self, clip_region: IntRect, place: IntRect) {
        self.clip = [
            place.x as f32,
            place.y as f32,
            (place.x + place.width) as f32,
            (place.y + place.height) as f32,
        ];
        self.params[2] = (place.x - clip_region.x) as u32;
        self.params[3] = (place.y - clip_region.y) as u32;
    }

    pub(crate) fn set_draw_clip(&mut self, clip: u32) {
        self.draw_clip = clip;
    }

    /// Makes the instance draw nothing, for a job that did not fit.
    pub(crate) fn hide(&mut self) {
        self.color = [0.0; 4];
    }

    /// Takes the places of the regions, and the color, of the instance of which this one is a part.
    pub(crate) fn follow(&mut self, main: &ShadowInstance) {
        self.mask_rect = main.mask_rect;
        self.clip = main.clip;
        self.params[2] = main.params[2];
        self.params[3] = main.params[3];
        self.color = main.color;
    }

    /// The same instance over the target pixels of `edges`, which lie inside its quad. Without `clipped`, it leaves out
    /// its clip, which must give 1 at those pixels.
    fn part(&self, edges: Edges, target: &Target, clipped: bool) -> Self {
        let clip_x = |x: i64| target.clip_x(x as f64) as f32;
        let clip_y = |y: i64| target.clip_y(y as f64) as f32;
        let mut part = *self;
        part.clip_rect = [clip_x(edges[0]), clip_y(edges[1]), clip_x(edges[2]), clip_y(edges[3])];
        if !clipped {
            part.params[0] &= (1 << CLIP_SHIFT) - 1;
        }
        part
    }
}

/// The most parts of a shadow outside a rounded rect, see `parts_outside()`.
pub(crate) const MAX_PARTS: usize = 16;

/// The parts of a shadow outside a rounded rect: rects of target pixels, and for each whether it takes the coverage of
/// the clip. A shadow whose quad is `drawn` draws nothing where the rounded rect covers pixels fully, `holes` of
/// `clip::covered_pixels()`, so the parts leave those out. Past `near`, the pixels of the rounded rect with 1 pixel
/// around them, the clip leaves each pixel whole, so the parts there take no coverage of the clip, which costs the
/// most. The rects do not overlap and hold all other pixels of `drawn`.
fn parts_outside(drawn: Edges, near: Edges, holes: [Edges; 2]) -> ([Option<(Edges, bool)>; MAX_PARTS], usize) {
    let mut parts = [None; MAX_PARTS];
    let mut count = 0;
    let mut add = |edges: Edges, clipped: bool| {
        if let Some(edges) = intersect(edges, drawn)
            && count < MAX_PARTS
        {
            parts[count] = Some((edges, clipped));
            count += 1;
        }
    };
    // The bands of `drawn` around `near`.
    add([drawn[0], drawn[1], drawn[2], near[1]], false);
    add([drawn[0], near[3], drawn[2], drawn[3]], false);
    add([drawn[0], near[1], near[0], near[3]], false);
    add([near[2], near[1], drawn[2], near[3]], false);
    // `near` without the holes, in rows between the edges of the holes, each row in spans between them.
    let Some(near) = intersect(near, drawn) else {
        return (parts, count);
    };
    let holes = holes.map(|hole| intersect(hole, near));
    let mut rows = [near[1], near[3], near[3], near[3], near[3], near[3]];
    for (index, hole) in holes.iter().enumerate() {
        if let Some(hole) = hole {
            rows[2 + 2 * index] = hole[1];
            rows[3 + 2 * index] = hole[3];
        }
    }
    rows.sort_unstable();
    for row in rows.windows(2) {
        let (top, bottom) = (row[0], row[1]);
        if top == bottom {
            continue;
        }
        let mut covered = holes.map(|hole| {
            hole.filter(|hole| hole[1] <= top && hole[3] >= bottom)
                .map(|hole| [hole[0], hole[2]])
        });
        if covered[1] < covered[0] {
            covered.swap(0, 1);
        }
        let mut left = near[0];
        for [start, end] in covered.into_iter().flatten() {
            if start > left {
                add([left, top, start, bottom], true);
            }
            left = left.max(end);
        }
        if left < near[2] {
            add([left, top, near[2], bottom], true);
        }
    }
    (parts, count)
}

// The attributes must cover the struct exactly, the struct must fit the vertex limits of every device, and the
// locations must stay below the one of the clip.
const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(ShadowInstance::ATTRIBUTES[13].offset == std::mem::offset_of!(ShadowInstance, draw_clip) as u64);
    assert!(size_of::<ShadowInstance>() == std::mem::offset_of!(ShadowInstance, draw_clip) + size_of::<u32>());
    assert!(size_of::<ShadowInstance>() as u32 <= limits.max_vertex_buffer_array_stride);
    assert!(ShadowInstance::ATTRIBUTES.len() as u32 - 1 <= instance::CLIP_LOCATION);
    // The shader passes 13 values on to the fragment stage.
    assert!(13 <= limits.max_inter_stage_shader_variables);
};

/// A rect and the radii that `clamped_radii()` gives for it.
pub(crate) type ClampedRoundedRect = (Rect, Option<([f32; 4], [f32; 4])>);

/// What a job draws into its region.
#[derive(Clone, Copy, Debug)]
pub(crate) enum JobShape<'a> {
    /// A rounded rect, with radii that `clamped_radii()` gave, under a transform to target pixels.
    RoundedRect {
        rect: Rect,
        radii: Option<([f32; 4], [f32; 4])>,
        transform: Transform,
    },
    /// The first rounded rect minus the second one.
    Ring {
        outer: ClampedRoundedRect,
        inner: ClampedRoundedRect,
        transform: Transform,
    },
    Coverage(&'a Coverage),
    Masks {
        atlas: &'a Atlas,
        masks: &'a [MaskPlacement],
    },
}

/// A region that the passes before a draw list make: the coverage of a shape, blurred unless the kernel is None.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShadowJob<'a> {
    pub(crate) shape: JobShape<'a>,
    /// The region in target pixels.
    pub(crate) region: IntRect,
    /// The level of the blur, see blur.rs. Rounded rects and rings are drawn at the level. Coverage and masks are drawn
    /// at full resolution into a region of their own, which a prepare pass averages down to the level.
    pub(crate) scale: u32,
    pub(crate) kernel: Option<KernelRef>,
    /// True if the draws of the shape can reach past the region, so that they need a scissor rect.
    pub(crate) needs_scissor: bool,
    /// The index of the instance that reads the region.
    pub(crate) instance: u32,
    /// True if the region is the clip of the instance rather than its shadow.
    pub(crate) is_clip: bool,
}

impl ShadowJob<'_> {
    /// The size of the region at its level.
    pub(crate) fn level_size(&self) -> (u32, u32) {
        let scale = self.scale as i32;
        (
            (self.region.width + scale - 1) as u32 / self.scale,
            (self.region.height + scale - 1) as u32 / self.scale,
        )
    }

    /// True if the shape is drawn at full resolution and then averaged down to the level.
    pub(crate) fn needs_staging(&self) -> bool {
        self.scale > 1 && matches!(self.shape, JobShape::Coverage(_) | JobShape::Masks { .. })
    }

    /// The bits of all that the region of the job holds, with the position of the shape taken from the corner of
    /// the region, so that the same shape at another whole-pixel position gives the same key. None for a job whose
    /// region depends on more, such as a region that cuts the shape, and under perspective.
    pub(crate) fn sharing_key(&self) -> Option<Vec<u64>> {
        if self.needs_scissor || self.is_clip {
            return None;
        }
        let (shapes, count, transform) = match self.shape {
            JobShape::RoundedRect { rect, radii, transform } => ([(rect, radii); 2], 1, transform),
            JobShape::Ring {
                outer,
                inner,
                transform,
            } => ([outer, inner], 2, transform),
            JobShape::Coverage(_) | JobShape::Masks { .. } => return None,
        };
        let rounded_rects = &shapes[..count];
        let m = transform.elements.map(|row| row.map(f64::from));
        let kernel = self.kernel.map_or(u64::MAX, |kernel| {
            u64::from(kernel.first_texel) << 32 | u64::from(kernel.radius)
        });
        // Under perspective, the shadows of rounded rects are analytic, see `plan_analytic()`.
        if !transform.is_affine() {
            return None;
        }
        let mut key = vec![
            u64::from(self.scale),
            kernel,
            self.region.width as u64,
            self.region.height as u64,
        ];
        // The linear part of the transform, and where the corner of the first rect lands from the corner of the
        // region.
        key.extend([m[0][0], m[0][1], m[1][0], m[1][1]].map(f64::to_bits));
        let origin = rounded_rects[0].0;
        let (x, y) = (f64::from(origin.x), f64::from(origin.y));
        key.push((m[0][0] * x + m[0][1] * y + m[0][3] - f64::from(self.region.x)).to_bits());
        key.push((m[1][0] * x + m[1][1] * y + m[1][3] - f64::from(self.region.y)).to_bits());
        for (rect, radii) in rounded_rects {
            key.push(rounded_rects.len() as u64);
            key.extend([f64::from(rect.x) - x, f64::from(rect.y) - y].map(f64::to_bits));
            key.extend([rect.width, rect.height].map(|value| u64::from(value.to_bits())));
            let (radii_x, radii_y) = radii.unwrap_or_default();
            key.extend(radii_x.iter().chain(&radii_y).map(|value| u64::from(value.to_bits())));
        }
        Some(key)
    }
}

/// The instance of a shadow, and the jobs whose regions it reads, if any. A shadow outside a rounded rect can be drawn
/// in parts, see `Outside::parts()`: the first part takes the place of the instance, and the others follow it, see
/// `ShadowInstance::follow()`.
pub(crate) struct Planned<'a> {
    pub(crate) instance: ShadowInstance,
    pub(crate) jobs: [Option<ShadowJob<'a>>; 2],
    pub(crate) outside: Option<Outside>,
}

/// The pixels of a shadow outside a rounded rect: those that it draws, those of the rounded rect with 1 pixel around
/// them, and those that the rounded rect covers fully.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Outside {
    drawn: Edges,
    near: Edges,
    holes: [Edges; 2],
}

impl Outside {
    /// The parts of the last instance of `instances`, see `parts_outside()`: the first in its place, and the others
    /// after it. Returns the number of others.
    pub(crate) fn parts(&self, instances: &mut Vec<ShadowInstance>, target: &Target) -> usize {
        let (rects, count) = parts_outside(self.drawn, self.near, self.holes);
        let Some(&main) = instances.last() else {
            return 0;
        };
        for (index, (edges, clipped)) in rects[..count].iter().flatten().enumerate() {
            let part = main.part(*edges, target, *clipped);
            if index == 0 {
                *instances.last_mut().expect("the instance") = part;
            } else {
                instances.push(part);
            }
        }
        count.saturating_sub(1)
    }
}

/// A shadow that does not fit: its kernel or its region is too large.
pub(crate) struct Dropped;

/// The pixels that a rect under the transform touches, with one more pixel around them for antialiasing, cut to
/// `limit`. A rect with a corner behind the viewer touches all of `limit`.
pub(crate) fn device_bounds(rect: Rect, transform: &Transform, limit: Edges) -> Option<Edges> {
    bounds_with_margin(rect, transform, limit, 1)
}

/// The pixels that a rect under the transform covers in part or in whole, as `device_bounds()` without the margin.
pub(crate) fn pixel_bounds(rect: Rect, transform: &Transform, limit: Edges) -> Option<Edges> {
    bounds_with_margin(rect, transform, limit, 0)
}

fn bounds_with_margin(rect: Rect, transform: &Transform, limit: Edges, margin: i64) -> Option<Edges> {
    if rect.is_empty_or_invalid() {
        return None;
    }
    let m = transform.elements.map(|row| row.map(f64::from));
    let [left, top, right, bottom] = rect.edges().map(f64::from);
    let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for (x, y) in [(left, top), (right, top), (right, bottom), (left, bottom)] {
        let w = m[3][0] * x + m[3][1] * y + m[3][3];
        if w.is_nan() || w <= 1e-9 {
            return Some(limit);
        }
        let target_x = (m[0][0] * x + m[0][1] * y + m[0][3]) / w;
        let target_y = (m[1][0] * x + m[1][1] * y + m[1][3]) / w;
        bounds = [
            bounds[0].min(target_x),
            bounds[1].min(target_y),
            bounds[2].max(target_x),
            bounds[3].max(target_y),
        ];
    }
    if !bounds.iter().all(|value| value.is_finite()) {
        return None;
    }
    // Beyond the limit, values only need to stay outside it, which also keeps them in range of i64.
    let clamp = |value: f64| value.clamp(limit[0].min(limit[1]) as f64 - 1e9, limit[2].max(limit[3]) as f64 + 1e9);
    let edges = [
        clamp(bounds[0]).floor() as i64 - margin,
        clamp(bounds[1]).floor() as i64 - margin,
        clamp(bounds[2]).ceil() as i64 + margin,
        clamp(bounds[3]).ceil() as i64 + margin,
    ];
    Some(edges)
}

/// The sigma of a blur in target pixels for a sigma in local units, as Skia's mask filter scales it: by the geometric
/// mean of the lengths that the transform gives to the local x and y units. Under a transform with perspective, the
/// lengths are those at `middle`.
pub(crate) fn device_sigma(transform: &Transform, sigma: f32, middle: (f64, f64)) -> f64 {
    let (unit_x, unit_y) = unit_lengths(transform, middle);
    f64::from(sigma) * (unit_x * unit_y).sqrt()
}

/// The lengths in target pixels that the transform gives to the local x and y units: at the origin, or at `middle` under
/// a transform with perspective.
fn unit_lengths(transform: &Transform, middle: (f64, f64)) -> (f64, f64) {
    let has_perspective = transform.elements[3][0] != 0.0 || transform.elements[3][1] != 0.0;
    let [a, b, c, d] = jacobian(transform, if has_perspective { middle } else { (0.0, 0.0) });
    (hypot(a, c), hypot(b, d))
}

/// The Jacobian of the target position with respect to the local position at a local point, as the rows (a, b) and
/// (c, d).
fn jacobian(transform: &Transform, (x, y): (f64, f64)) -> [f64; 4] {
    let m = transform.elements.map(|row| row.map(f64::from));
    let w = m[3][0] * x + m[3][1] * y + m[3][3];
    let target_x = m[0][0] * x + m[0][1] * y + m[0][3];
    let target_y = m[1][0] * x + m[1][1] * y + m[1][3];
    let w2 = w * w;
    [
        (m[0][0] * w - target_x * m[3][0]) / w2,
        (m[0][1] * w - target_x * m[3][1]) / w2,
        (m[1][0] * w - target_y * m[3][0]) / w2,
        (m[1][1] * w - target_y * m[3][1]) / w2,
    ]
}

/// How far in local units along x and along y a distance in target pixels across the edges of a rect reaches: the
/// distance times the length of the gradient of local x, and of local y, by target position, see primitives.wgsl.
/// Under perspective the lengths change over the plane, so this takes the longest ones at the middle and the corners of
/// the rect, and at the corners of the rect grown by twice the reach at its middle. Points behind the viewer are left
/// out. None if the lengths are not finite.
fn local_reach(transform: &Transform, edges: [f64; 4], distance: f64) -> Option<(f64, f64)> {
    let m = &transform.elements;
    let gradients = |x: f64, y: f64| {
        let w = f64::from(m[3][0]) * x + f64::from(m[3][1]) * y + f64::from(m[3][3]);
        let [a, b, c, d] = jacobian(transform, (x, y));
        let determinant = (a * d - b * c).abs();
        (w > 0.0).then(|| (hypot(b, d) / determinant, hypot(a, c) / determinant))
    };
    let middle = (0.5 * (edges[0] + edges[2]), 0.5 * (edges[1] + edges[3]));
    let (mut longest_x, mut longest_y) = gradients(middle.0, middle.1)?;
    if transform.elements[3][0] != 0.0 || transform.elements[3][1] != 0.0 {
        let (grow_x, grow_y) = (2.0 * distance * longest_x, 2.0 * distance * longest_y);
        let grown = [
            edges[0] - grow_x,
            edges[1] - grow_y,
            edges[2] + grow_x,
            edges[3] + grow_y,
        ];
        for rect in [edges, grown] {
            for (x, y) in [
                (rect[0], rect[1]),
                (rect[2], rect[1]),
                (rect[2], rect[3]),
                (rect[0], rect[3]),
            ] {
                if let Some((gradient_x, gradient_y)) = gradients(x, y) {
                    longest_x = longest_x.max(gradient_x);
                    longest_y = longest_y.max(gradient_y);
                }
            }
        }
    }
    let reach = (distance * longest_x, distance * longest_y);
    (reach.0.is_finite() && reach.1.is_finite()).then_some(reach)
}

/// True if Skia draws the blurred rect of this size in target pixels with its closed form, rather than by blurring
/// its coverage: when both sides are at least 2 * ceil(3 * sigma) + 1 pixels.
fn has_closed_form(width: f64, height: f64, sigma: f64) -> bool {
    let smallest = 2.0 * (3.0 * sigma).ceil() + 1.0;
    width >= smallest && height >= smallest
}

/// The rect in target pixels if the transform keeps the sides of the rect parallel to the target: a scale and a
/// translation.
fn axis_aligned(rect: Rect, transform: &Transform) -> Option<[f64; 4]> {
    let m = transform.elements.map(|row| row.map(f64::from));
    if !transform.scales_and_translates() {
        return None;
    }
    let [left, top, right, bottom] = rect.edges().map(f64::from);
    let (x0, x1) = (m[0][0] * left + m[0][3], m[0][0] * right + m[0][3]);
    let (y0, y1) = (m[1][1] * top + m[1][3], m[1][1] * bottom + m[1][3]);
    let edges = [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
    edges.iter().all(|value| value.is_finite()).then_some(edges)
}

/// The rect of target pixels of the regions of a mask atlas, or None if no region is inside a page.
fn masks_bounds(atlas: &Atlas, masks: &[MaskPlacement]) -> Option<Edges> {
    masks
        .iter()
        .filter(|mask| atlas.texture_for(mask.location).is_some())
        .map(|mask| {
            let (x, y) = (i64::from(mask.x), i64::from(mask.y));
            let size = mask.location.rect;
            [x, y, x + i64::from(size.width), y + i64::from(size.height)]
        })
        .reduce(union)
}

/// The rect of target pixels of the quads of a coverage, or None if it has none.
pub(crate) fn coverage_bounds(coverage: &Coverage) -> Option<Edges> {
    let clip = coverage.clip();
    let origin = (i64::from(clip.x), i64::from(clip.y));
    coverage
        .quads()
        .map(|quad| {
            let (x, y) = (origin.0 + i64::from(quad.x), origin.1 + i64::from(quad.y));
            [x, y, x + i64::from(quad.width), y + i64::from(quad.height)]
        })
        .reduce(union)
}

/// Applies `then` to the target positions that the transform gives: x' = x * scale + offset_x, and the same for y.
pub(crate) fn then_scale_and_translate(transform: &Transform, scale: f32, offset_x: f32, offset_y: f32) -> Transform {
    let mut result = *transform;
    for column in 0..4 {
        let w = transform.elements[3][column];
        result.elements[0][column] = transform.elements[0][column] * scale + offset_x * w;
        result.elements[1][column] = transform.elements[1][column] * scale + offset_y * w;
    }
    result
}

/// The limits that a draw list gives to the shadows that it plans.
pub(crate) struct Limits {
    /// The scissor rect, as edges.
    pub(crate) scissor: Edges,
    /// The space of the draws of the list, which maps target pixels to clip space.
    pub(crate) target: Target,
    /// The largest side of a region at its level.
    pub(crate) max_region_side: u32,
}

impl Limits {
    pub(crate) fn new(scissor: Edges, space: Edges, max_region_side: u32) -> Self {
        Self {
            scissor,
            target: Target::of_space(space),
            max_region_side,
        }
    }
}

/// Plans one shadow: its instance, and the jobs whose regions the instance reads. Returns None if the shadow draws
/// nothing.
pub(crate) fn plan<'a>(
    shadow: &'a Shadow<'a>,
    limits: &Limits,
    kernels: &mut KernelTable,
) -> Result<Option<Planned<'a>>, Dropped> {
    let color = shadow.color.premultiplied();
    if color[3] <= 0.0 {
        return Ok(None);
    }
    if Projection::new(&shadow.transform).is_none() {
        return Ok(None);
    }
    let target = limits.scissor;
    let (shape_bounds, style, middle) = match shadow.shape {
        ShadowShape::RoundedRect(rounded) | ShadowShape::Ring { outer: rounded, .. } => {
            let Some(bounds) = device_bounds(rounded.rect, &shadow.transform, target) else {
                return Ok(None);
            };
            let [left, top, right, bottom] = rounded.rect.edges().map(f64::from);
            (bounds, KernelStyle::Mask, (0.5 * (left + right), 0.5 * (top + bottom)))
        }
        ShadowShape::Coverage(coverage) => {
            let Some(bounds) = coverage_bounds(coverage) else {
                return Ok(None);
            };
            let middle = (
                0.5 * (bounds[0] + bounds[2]) as f64,
                0.5 * (bounds[1] + bounds[3]) as f64,
            );
            (bounds, KernelStyle::Mask, middle)
        }
        ShadowShape::Masks { atlas, masks } => {
            if atlas.format() != AtlasFormat::Mask {
                return Ok(None);
            }
            let Some(bounds) = masks_bounds(atlas, masks) else {
                return Ok(None);
            };
            let middle = (
                0.5 * (bounds[0] + bounds[2]) as f64,
                0.5 * (bounds[1] + bounds[3]) as f64,
            );
            (bounds, KernelStyle::Image, middle)
        }
    };
    let sigma = blur::applied_sigma(device_sigma(&shadow.transform, shadow.sigma, middle), style);
    let scale = blur::level_scale(sigma);
    // A rect whose sides stay parallel to the target has a closed form, whose profile reaches 3 sigma. Other shapes
    // are blurred with a kernel.
    let closed_form = match shadow.shape {
        ShadowShape::RoundedRect(rounded) if sigma > 0.0 && clamped_radii(rounded.radii, rounded.rect).is_none() => {
            axis_aligned(rounded.rect, &shadow.transform)
                .filter(|rect| has_closed_form(rect[2] - rect[0], rect[3] - rect[1], sigma))
        }
        _ => None,
    };
    let kernel = if sigma > 0.0 && closed_form.is_none() {
        Some(kernels.kernel(sigma, scale).ok_or(Dropped)?)
    } else {
        None
    };
    let reach = match (closed_form, kernel) {
        (Some(_), _) => (3.0 * sigma).ceil() as i64 + 1,
        (None, Some(kernel)) => i64::from(blur::reach(kernel, scale)),
        (None, None) => 0,
    };

    // The pixels that the instance draws.
    let Some(mut drawn) = intersect(outset(shape_bounds, reach, reach), target) else {
        return Ok(None);
    };
    let mut instance = ShadowInstance::zeroed();
    instance.color = color;
    let mut clip_kind = 0;
    let mut clip_coverage = None;
    // For a clip outside a rounded rect: the pixels around it, and those that it covers fully.
    let mut outside = None;
    match shadow.clip {
        ShadowClip::None => {}
        ShadowClip::InsideRoundedRect(rounded) | ShadowClip::OutsideRoundedRect(rounded) => {
            let inside = matches!(shadow.clip, ShadowClip::InsideRoundedRect(_));
            if !rounded.rect.is_empty_or_invalid() {
                if inside {
                    let Some(bounds) = device_bounds(rounded.rect, &shadow.transform, target) else {
                        return Ok(None);
                    };
                    let Some(inside_drawn) = intersect(drawn, bounds) else {
                        return Ok(None);
                    };
                    drawn = inside_drawn;
                }
                clip_kind = if inside {
                    CLIP_INSIDE_ROUNDED_RECT
                } else {
                    CLIP_OUTSIDE_ROUNDED_RECT
                };
                let origin = LocalOrigin::of(rounded.rect, &shadow.transform);
                let Some(projection) = Projection::new(&origin.transform(&shadow.transform)) else {
                    return Ok(None);
                };
                instance.to_local = rows_to_f32(&projection.target_to_local);
                instance.clip = origin.rect(rounded.rect).edges();
                let (radii_x, radii_y) = clamped_radii(rounded.radii, rounded.rect).unwrap_or_default();
                instance.clip_radii_x = radii_x;
                instance.clip_radii_y = radii_y;
                if !inside {
                    outside = device_bounds(rounded.rect, &shadow.transform, NO_LIMIT).zip(
                        crate::clip::covered_pixels(rounded.rect, radii_x, radii_y, &shadow.transform),
                    );
                }
            } else if inside {
                return Ok(None);
            }
        }
        ShadowClip::InsideCoverage(coverage) | ShadowClip::OutsideCoverage(coverage) => {
            let inside = matches!(shadow.clip, ShadowClip::InsideCoverage(_));
            match coverage_bounds(coverage).and_then(|bounds| intersect(drawn, bounds)) {
                Some(clip_drawn) => {
                    if inside {
                        drawn = clip_drawn;
                    }
                    clip_kind = if inside {
                        CLIP_INSIDE_COVERAGE
                    } else {
                        CLIP_OUTSIDE_COVERAGE
                    };
                    clip_coverage = Some((coverage, clip_drawn));
                }
                None if inside => return Ok(None),
                None => {}
            }
        }
    }
    let drawn_rect = to_int_rect(drawn);
    let clip_x = |x: i64| limits.target.clip_x(x as f64) as f32;
    let clip_y = |y: i64| limits.target.clip_y(y as f64) as f32;
    instance.clip_rect = [clip_x(drawn[0]), clip_y(drawn[1]), clip_x(drawn[2]), clip_y(drawn[3])];
    instance.origin = [drawn_rect.x, drawn_rect.y];

    let mut jobs = [None, None];
    if let Some((coverage, clip_drawn)) = clip_coverage {
        let region = to_int_rect(clip_drawn);
        if region.width as u32 > limits.max_region_side || region.height as u32 > limits.max_region_side {
            return Err(Dropped);
        }
        jobs[1] = Some(ShadowJob {
            shape: JobShape::Coverage(coverage),
            region,
            scale: 1,
            kernel: None,
            needs_scissor: coverage_bounds(coverage) != Some(clip_drawn),
            instance: 0,
            is_clip: true,
        });
    }

    let outside = outside.map(|(near, holes)| Outside { drawn, near, holes });
    if let Some(rect) = closed_form {
        instance.shape = rect.map(|value| value as f32);
        instance.params = [
            KIND_RECT | clip_kind << CLIP_SHIFT,
            (sigma as f32).to_bits(),
            instance.params[2],
            instance.params[3],
        ];
        return Ok(Some(Planned {
            instance,
            jobs,
            outside,
        }));
    }

    // The job blurs the shape where it can reach the drawn pixels, and keeps the result for the drawn pixels. A shape
    // that the drawn pixels cut gets its whole region all the same while that costs little, so that the region does
    // not depend on where the shape is, and the same shape elsewhere can share it.
    let Some(input) = intersect(shape_bounds, outset(drawn, reach, reach)) else {
        return Ok(None);
    };
    let whole = outset(shape_bounds, reach, reach);
    let cut = union(drawn, input);
    let area = |edges: Edges| (edges[2] - edges[0]) * (edges[3] - edges[1]);
    let whole_is_cheap = area(whole) <= 2 * area(cut) || area(whole) <= SMALL_REGION_TEXELS * i64::from(scale * scale);
    let in_range = whole.iter().all(|edge| i32::try_from(*edge).is_ok());
    let (region, input) = if whole_is_cheap && in_range {
        (whole, shape_bounds)
    } else {
        (cut, input)
    };
    let region = to_int_rect(region);
    let (shape, needs_scissor) = match shadow.shape {
        ShadowShape::RoundedRect(rounded) => (
            JobShape::RoundedRect {
                rect: rounded.rect,
                radii: clamped_radii(rounded.radii, rounded.rect),
                transform: shadow.transform,
            },
            input != shape_bounds,
        ),
        ShadowShape::Ring { outer, inner } => (
            JobShape::Ring {
                outer: (outer.rect, clamped_radii(outer.radii, outer.rect)),
                inner: (inner.rect, clamped_radii(inner.radii, inner.rect)),
                transform: shadow.transform,
            },
            input != shape_bounds,
        ),
        ShadowShape::Coverage(coverage) => (JobShape::Coverage(coverage), input != shape_bounds),
        ShadowShape::Masks { atlas, masks } => (JobShape::Masks { atlas, masks }, input != shape_bounds),
    };
    let job = ShadowJob {
        shape,
        region,
        scale,
        kernel,
        needs_scissor,
        instance: 0,
        is_clip: false,
    };
    let (level_width, level_height) = job.level_size();
    let staging_too_large = job.needs_staging()
        && (region.width as u32 > limits.max_region_side || region.height as u32 > limits.max_region_side);
    if level_width > limits.max_region_side || level_height > limits.max_region_side || staging_too_large {
        return Err(Dropped);
    }
    instance.mask_offset = [drawn_rect.x - region.x, drawn_rect.y - region.y];
    instance.params = [
        KIND_MASK | clip_kind << CLIP_SHIFT,
        scale,
        instance.params[2],
        instance.params[3],
    ];
    jobs[0] = Some(job);
    Ok(Some(Planned {
        instance,
        jobs,
        outside,
    }))
}

/// A shadow whose value the fill pipelines compute, see `plan_analytic()`.
pub(crate) struct AnalyticShadow {
    /// Maps the quads and the rounded rect of the clip to target pixels.
    pub(crate) transform: Transform,
    /// The quad that holds the parts, in local space.
    pub(crate) quad: [f32; 4],
    /// The quads to draw in local space, each with whether it takes the coverage of the clip; see `plan_analytic()`.
    /// Empty ones draw nothing.
    pub(crate) parts: [([f32; 4], bool); MAX_ANALYTIC_PARTS],
    /// The rounded rect of a clip, in local space.
    pub(crate) clip_shape: Option<ClampedRoundedRect>,
    /// Premultiplied RGBA.
    pub(crate) color: [f32; 4],
    /// The data of the shadow, see SHADOW_ANALYTIC in primitives.wgsl.
    pub(crate) data: [[f32; 4]; 4],
}

/// Plans a shadow whose value the fill pipelines compute at each pixel, with no region and no pass: a rounded rect with
/// any radii, with no clip or with a rounded rect as its clip, and an inner shadow, a ring whose outer rounded rect
/// covers the blur of every pixel inside the clip, as 1 minus the value of its inner rounded rect. Only under a
/// transform that is not a scale and a translation: such a transform changes the pixels of a shadow with each angle,
/// so a region would be made again in each frame. Under a scale and a translation, a region of the cache, made once,
/// costs less to draw. Returns None for the other shadows, and for those that draw nothing.
///
/// The blur is applied in local space along the local axes. At each pixel, the sigma of each axis is the one that gives
/// the sigma in target pixels of `plan()` across the edges of that axis, see primitives.wgsl. Under a transform that
/// turns and scales alike along both axes, this is the blur in target pixels. Under a skew or perspective, the profile
/// across each edge is the one in target pixels, and a corner is blurred as in its own plane. The kernel is three boxes
/// of continuous width: Skia's closed form for a rect large enough for it, and else the boxes with the variance of
/// Skia's kernel applied to the coverage of the pixels.
///
/// The quad is cut into parts so that only pixels within the reach of a pixel from the edge of the clip take its
/// coverage, and the pixels that a clip outside a rounded rect covers fully take none.
pub(crate) fn plan_analytic(shadow: &Shadow<'_>) -> Option<AnalyticShadow> {
    let transform = shadow.transform;
    let color = shadow.color.premultiplied();
    if transform.scales_and_translates() || color[3] <= 0.0 {
        return None;
    }
    let (shape, outer) = match shadow.shape {
        ShadowShape::RoundedRect(rounded) => (rounded, None),
        ShadowShape::Ring { outer, inner } => (inner, Some(outer)),
        ShadowShape::Coverage(_) | ShadowShape::Masks { .. } => return None,
    };
    let clip = match shadow.clip {
        ShadowClip::None => None,
        ShadowClip::InsideRoundedRect(rounded) | ShadowClip::OutsideRoundedRect(rounded)
            if rounded.rect.is_empty_or_invalid() =>
        {
            matches!(shadow.clip, ShadowClip::OutsideRoundedRect(_)).then_some(())?;
            None
        }
        ShadowClip::InsideRoundedRect(rounded) => Some((rounded, true)),
        ShadowClip::OutsideRoundedRect(rounded) => Some((rounded, false)),
        ShadowClip::InsideCoverage(_) | ShadowClip::OutsideCoverage(_) => return None,
    };
    // An inner shadow needs its clip inside the box, which keeps it away from the outer rounded rect.
    if shape.rect.is_empty_or_invalid() || (outer.is_some() && !matches!(clip, Some((_, true)))) {
        return None;
    }
    let origin = LocalOrigin::of(shape.rect, &transform);
    let transform = origin.transform(&transform);
    let (shape, outer) = (origin.rounded(shape), outer.map(|outer| origin.rounded(outer)));
    let clip = clip.map(|(rounded, inside)| (origin.rounded(rounded), inside));
    let projection = Projection::new(&transform)?;
    let [left, top, right, bottom] = outer.unwrap_or(shape).rect.edges().map(f64::from);
    let (unit_x, unit_y) = unit_lengths(&transform, (0.5 * (left + right), 0.5 * (top + bottom)));
    let sigma = blur::applied_sigma(f64::from(shadow.sigma) * (unit_x * unit_y).sqrt(), KernelStyle::Mask);
    if sigma <= 0.0 {
        return None;
    }
    // A rect large enough for Skia's closed form under a scale and a translation keeps the sigma of that closed form,
    // so that its shadow does not change when the rect starts to turn.
    let width = f64::from(shape.rect.width) * unit_x;
    let height = f64::from(shape.rect.height) * unit_y;
    let closed_form =
        outer.is_none() && clamped_radii(shape.radii, shape.rect).is_none() && has_closed_form(width, height, sigma);
    let continuous = if closed_form {
        sigma
    } else {
        blur::coverage_sigma(sigma)
    };
    // The pixels that the blur in target pixels reaches are those around the shape, or for an inner shadow around its
    // clip, which holds the drawn pixels.
    let drawn = match (outer, clip) {
        (Some(_), Some((rounded, _))) => rounded.rect,
        _ => shape.rect,
    };
    let extents = (shape.rect.edges().map(f64::from), drawn.edges().map(f64::from));
    if !close_to_affine(&projection, extents, (3.0 * sigma).ceil() + 1.0) {
        return None;
    }
    // The blur reaches 3 sigma.
    let edges = shape.rect.edges().map(f64::from);
    let (reach_x, reach_y) = local_reach(&transform, edges, 3.0 * continuous)?;
    let mut quad = [
        edges[0] - reach_x,
        edges[1] - reach_y,
        edges[2] + reach_x,
        edges[3] + reach_y,
    ];
    // The rect of the clip grown by the reach of a pixel, past which the clip leaves each pixel whole, and the box
    // inside it where it covers each pixel fully.
    let mut near = None;
    let mut inside = None;
    if let Some((rounded, is_inside)) = clip {
        let (radii_x, radii_y) = clamped_radii(rounded.radii, rounded.rect).unwrap_or_default();
        let clip_edges = rounded.rect.edges().map(f64::from);
        let (pixel_x, pixel_y) = local_reach(&transform, clip_edges, PIXEL_REACH)?;
        let grown = [
            clip_edges[0] - pixel_x,
            clip_edges[1] - pixel_y,
            clip_edges[2] + pixel_x,
            clip_edges[3] + pixel_y,
        ];
        if is_inside {
            quad = if outer.is_some() {
                grown
            } else {
                intersect_f64(quad, grown)?
            };
        }
        near = Some(grown);
        inside = inside_boxes(rounded.rect, radii_x, radii_y, &transform);
    }
    if !quad.iter().all(|edge| edge.is_finite()) || !(quad[0] < quad[2] && quad[1] < quad[3]) {
        return None;
    }
    if let Some(outer) = outer {
        // The outer rounded rect must cover the blur of each pixel of the quad: the quad grown by the reach. Both are
        // convex, so the corners of the grown quad must lie inside the outer rounded rect.
        let (radii_x, radii_y) = clamped_radii(outer.radii, outer.rect).unwrap_or_default();
        let [left, top, right, bottom] = outer.rect.edges().map(f64::from);
        let grown = [
            quad[0] - reach_x,
            quad[1] - reach_y,
            quad[2] + reach_x,
            quad[3] + reach_y,
        ];
        let corners = [
            (grown[0], grown[1]),
            (grown[2], grown[1]),
            (grown[2], grown[3]),
            (grown[0], grown[3]),
        ];
        let covers = corners.iter().enumerate().all(|(corner, &(x, y))| {
            let (rx, ry) = (f64::from(radii_x[corner]), f64::from(radii_y[corner]));
            // The middle of the arc of the corner, and how far the point lies past it toward the corner.
            let middle_x = if corner == 0 || corner == 3 {
                left + rx
            } else {
                right - rx
            };
            let middle_y = if corner < 2 { top + ry } else { bottom - ry };
            let past_x = if corner == 0 || corner == 3 {
                middle_x - x
            } else {
                x - middle_x
            };
            let past_y = if corner < 2 { middle_y - y } else { y - middle_y };
            let in_arc = past_x <= 0.0 || past_y <= 0.0 || (past_x / rx).powi(2) + (past_y / ry).powi(2) <= 1.0;
            x >= left && x <= right && y >= top && y <= bottom && in_arc
        });
        if !covers {
            return None;
        }
    }
    // The quad is cut along every edge of the rect of the clip grown by the reach of a pixel, and of the boxes inside
    // it, into a grid. Neighbor cells share whole edges, which the GPU then rasterizes without gaps or overlaps, also
    // under perspective. A cell past the grown rect takes no coverage of the clip, and one inside a box takes none, or
    // for a clip outside the box, is not drawn.
    let holes = inside.unwrap_or([None, None]);
    let mut columns = [quad[0]; 8];
    let mut rows = [quad[1]; 8];
    (columns[1], rows[1]) = (quad[2], quad[3]);
    let mut count = 2;
    for edges in [near].into_iter().chain(holes).flatten() {
        columns[count..count + 2].copy_from_slice(&[edges[0], edges[2]]);
        rows[count..count + 2].copy_from_slice(&[edges[1], edges[3]]);
        count += 2;
    }
    for (values, low, high) in [(&mut columns, quad[0], quad[2]), (&mut rows, quad[1], quad[3])] {
        for value in &mut values[..count] {
            *value = value.clamp(low, high);
        }
        values[..count].sort_by(f64::total_cmp);
    }
    let inside_holes = |x: f64, y: f64| {
        holes
            .iter()
            .flatten()
            .any(|hole| x > hole[0] && x < hole[2] && y > hole[1] && y < hole[3])
    };
    let mut parts = [([0.0; 4], false); MAX_ANALYTIC_PARTS];
    let mut part = 0;
    for column in columns[..count].windows(2) {
        for row in rows[..count].windows(2) {
            if !(column[0] < column[1] && row[0] < row[1]) {
                continue;
            }
            let (x, y) = (0.5 * (column[0] + column[1]), 0.5 * (row[0] + row[1]));
            let in_hole = inside_holes(x, y);
            let clipped = match (clip, near) {
                (Some((_, true)), _) => !in_hole,
                (Some((_, false)), Some(_)) if in_hole => continue,
                (Some((_, false)), Some(near)) => x > near[0] && x < near[2] && y > near[1] && y < near[3],
                _ => false,
            };
            parts[part] = ([column[0], row[0], column[1], row[1]].map(|edge| edge as f32), clipped);
            part += 1;
        }
    }
    let radii = clamped_radii(shape.radii, shape.rect);
    let (radii_x, radii_y) = radii.unwrap_or_default();
    let clip_kind = match clip {
        Some((_, true)) => CLIP_INSIDE_ROUNDED_RECT,
        Some((_, false)) => CLIP_OUTSIDE_ROUNDED_RECT,
        None => 0,
    };
    let mode = MODE_ANALYTIC | if outer.is_some() { MODE_INVERTED } else { 0 } | clip_kind << MODE_CLIP_SHIFT;
    let data = [
        shape.rect.edges(),
        radii_x,
        [(1.0 / continuous) as f32, 0.0, 0.0, mode as f32],
        radii_y,
    ];
    Some(AnalyticShadow {
        transform,
        quad: quad.map(|edge| edge as f32),
        parts,
        clip_shape: clip.map(|(rounded, _)| (rounded.rect, clamped_radii(rounded.radii, rounded.rect))),
        color,
        data,
    })
}

/// The levels, at full opacity, by which a computed shadow may differ from its blur in target pixels by the estimate of
/// `close_to_affine()`. The scenes of steep perspective in primitives-check measure at most 5 levels for the shadows
/// that this keeps computed, and no pixel past the reach of that blur.
const MAX_ESTIMATED_LEVELS: f64 = 4.0;

/// The levels that the estimate counts for a correlation of 1 and for a change of scale of 1 over the reach. A blur
/// with correlation c gives a quadrant past a sharp corner a share of asin(c) / (2 pi) more, about 41 levels times c.
/// The scenes measure the levels of the change of scale.
const LEVELS_OF_CORRELATION: f64 = 40.0;
const LEVELS_OF_SCALE_CHANGE: f64 = 20.0;

/// True if the computed value of a shadow is close to its blur in target pixels: if LEVELS_OF_CORRELATION times the
/// largest correlation of the local axes over the shape, plus LEVELS_OF_SCALE_CHANGE times the change of scale over the
/// reach of the blur, stays within MAX_ESTIMATED_LEVELS, and all pixels that the blur reaches lie in front of the viewer.
/// Other shadows take the regions of `plan()`, which blur in target pixels.
///
/// The shader blurs each pixel in local space, along local x and y apart, with the sigmas that the size of that pixel in
/// local units gives. That leaves out the correlation of the two axes, the cosine of the angle between the gradients of
/// local x and local y by target position, which a skew or a tilt about two axes gives; this takes the largest one at
/// the corners and the middle of the shape. And it holds only while the size of a pixel changes little over the reach
/// of the blur, which perspective changes as 1 / w of the map from target pixels to local space; this takes the change
/// of that w over `reach`, at the pixel where it is smallest over the target bounds of `drawn` grown by `reach`, as a
/// share of it.
fn close_to_affine(projection: &Projection, (shape, drawn): ([f64; 4], [f64; 4]), reach: f64) -> bool {
    let to_target = &projection.local_to_target;
    let to_local = &projection.target_to_local;
    let corners = |edges: [f64; 4]| {
        [
            (edges[0], edges[1]),
            (edges[2], edges[1]),
            (edges[2], edges[3]),
            (edges[0], edges[3]),
        ]
    };
    // The cosine of the angle between the gradients of local x and local y at the target point of local (x, y). The
    // gradients are the rows of the map to local space less the local point times its row of w, over w, which the
    // cosine leaves out.
    let correlation = |local_x: f64, local_y: f64| {
        let gradient_x = (
            to_local[0][0] - local_x * to_local[2][0],
            to_local[0][1] - local_x * to_local[2][1],
        );
        let gradient_y = (
            to_local[1][0] - local_y * to_local[2][0],
            to_local[1][1] - local_y * to_local[2][1],
        );
        let dot = gradient_x.0 * gradient_y.0 + gradient_x.1 * gradient_y.1;
        let lengths = (gradient_x.0 * gradient_x.0 + gradient_x.1 * gradient_x.1)
            * (gradient_y.0 * gradient_y.0 + gradient_y.1 * gradient_y.1);
        dot.abs() / lengths.sqrt()
    };
    let has_perspective = to_local[2][0] != 0.0 || to_local[2][1] != 0.0;
    if !has_perspective {
        // Without perspective, the gradients are the same everywhere.
        return LEVELS_OF_CORRELATION * correlation(0.0, 0.0) <= MAX_ESTIMATED_LEVELS;
    }
    let middle = (0.5 * (shape[0] + shape[2]), 0.5 * (shape[1] + shape[3]));
    let mut largest_correlation: f64 = 0.0;
    for (x, y) in corners(shape).into_iter().chain([middle]) {
        let w = apply(to_target, [x, y, 1.0])[2];
        if w.is_nan() || w <= 1e-9 {
            return false;
        }
        largest_correlation = largest_correlation.max(correlation(x, y));
    }
    let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for (x, y) in corners(drawn) {
        let [target_x, target_y, w] = apply(to_target, [x, y, 1.0]);
        if w.is_nan() || w <= 1e-9 {
            return false;
        }
        let (x, y) = (target_x / w, target_y / w);
        bounds = [bounds[0].min(x), bounds[1].min(y), bounds[2].max(x), bounds[3].max(y)];
    }
    let grown = [
        bounds[0] - reach,
        bounds[1] - reach,
        bounds[2] + reach,
        bounds[3] + reach,
    ];
    // The w of the map from target pixels to local space is 1 over the w of the local point, and changes along the
    // target as its first two entries say.
    let w = corners(grown).map(|(x, y)| to_local[2][0] * x + to_local[2][1] * y + to_local[2][2]);
    if !w.iter().all(|w| *w > 0.0) {
        return false;
    }
    let smallest = w.into_iter().fold(f64::INFINITY, f64::min);
    let scale_change = reach * hypot(to_local[2][0], to_local[2][1]) / smallest;
    // NaN fails the test.
    LEVELS_OF_CORRELATION * largest_correlation + LEVELS_OF_SCALE_CHANGE * scale_change <= MAX_ESTIMATED_LEVELS
}

/// The most parts of an analytic shadow: the cells of a grid of 7 by 7, see `plan_analytic()`.
pub(crate) const MAX_ANALYTIC_PARTS: usize = 49;

/// Half of the extent of a pixel along a local axis, at most 1 / sqrt(2) of the length of the gradient of that local
/// coordinate by target position, in target pixels, with a margin.
const PIXEL_REACH: f64 = 0.75;

/// The two boxes of a rounded rect between its corners, see `clip::inside_boxes()`, the rows and the columns, in local
/// space, less the reach of a pixel along each axis: a pixel whose center is inside one is inside the rounded rect. None
/// for a box that nothing is left of.
fn inside_boxes(
    rect: Rect,
    radii_x: [f32; 4],
    radii_y: [f32; 4],
    transform: &Transform,
) -> Option<[Option<[f64; 4]>; 2]> {
    let [rx, ry] = [radii_x, radii_y].map(|radii| radii.map(f64::from));
    let [left, top, right, bottom] = rect.edges().map(f64::from);
    let (reach_x, reach_y) = local_reach(transform, [left, top, right, bottom], PIXEL_REACH)?;
    let shrunk = |edges: [f64; 4]| {
        let hole = [
            edges[0] + reach_x,
            edges[1] + reach_y,
            edges[2] - reach_x,
            edges[3] - reach_y,
        ];
        (hole[0] < hole[2] && hole[1] < hole[3]).then_some(hole)
    };
    Some([
        shrunk([left, top + ry[0].max(ry[1]), right, bottom - ry[2].max(ry[3])]),
        shrunk([left + rx[0].max(rx[3]), top, right - rx[1].max(rx[2]), bottom]),
    ])
}

/// The intersection of two rects as edges, or None if it is empty.
fn intersect_f64(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let edges = [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])];
    (edges[0] < edges[2] && edges[1] < edges[3]).then_some(edges)
}

// The shadows that the cache of regions serves, see shadow_cache.rs.

/// A region of the cache that a shadow reads: its key, and the job that makes it where the cache does not hold it. The
/// job makes the whole region of its shape, at the place of the job's region.
pub(crate) struct CacheRequest<'a> {
    pub(crate) key: CacheKey,
    pub(crate) job: ShadowJob<'a>,
}

/// The kinds of shapes in the keys of regions.
const KEY_ROUNDED_RECT: u64 = 1;
const KEY_COVERAGE: u64 = 2;
const KEY_MASKS: u64 = 3;
/// The coverage of a clip, without a blur.
const KEY_CLIP: u64 = 4;

/// The mode of a shadow that the fill pipelines draw, in its data. primitives.wgsl has the same values. The value is
/// taken from 1: an inner shadow.
const MODE_INVERTED: u32 = 1;
/// The region is read at whole texels, without filtering.
const MODE_EXACT: u32 = 2;
/// The shader computes the value, see `plan_analytic()`, and reads no region.
const MODE_ANALYTIC: u32 = 4;
/// The clip, as CLIP_* above, in the bits from here up.
const MODE_CLIP_SHIFT: u32 = 3;

/// The texels of the data of a shadow from the cache, see primitives.wgsl: 4, and 2 more for a clip by coverage.
pub(crate) type CachedData = [[f32; 4]; 6];

/// A shadow that the fill pipelines draw from regions of the cache.
pub(crate) struct CachedShadow<'a> {
    pub(crate) shape: CacheRequest<'a>,
    /// For a clip by coverage: the coverage, as a region of its own.
    pub(crate) clip: Option<CacheRequest<'a>>,
    /// Maps the quad and the rounded rect of the clip to target pixels.
    pub(crate) transform: Transform,
    /// The quad to draw, in local space, and the rounded rect of a clip in local space.
    pub(crate) quad: [f32; 4],
    pub(crate) clip_shape: Option<ClampedRoundedRect>,
    /// For a clip outside a rounded rect: the pixels that it covers fully, see `instance::shadow()`.
    pub(crate) holes: Option<[Edges; 2]>,
    /// Premultiplied RGBA.
    pub(crate) color: [f32; 4],
    /// The data of the shadow, without the places of its regions in the page, which the cache gives.
    pub(crate) data: CachedData,
}

/// Edges that hold every value that a region can have, so that `device_bounds()` does not cut a shape.
const NO_LIMIT: Edges = [-(1 << 40), -(1 << 40), 1 << 40, 1 << 40];

/// A rounded rect in target pixels, see `in_target()`.
struct TargetShape {
    /// The edges, and the radii in the order top-left, top-right, bottom-right, bottom-left.
    edges: [f64; 4],
    radii_x: [f32; 4],
    radii_y: [f32; 4],
    /// The target pixels per local unit along x and along y.
    scale: (f64, f64),
}

/// The rounded rect in target pixels, where the transform only scales and translates. None for other transforms.
fn in_target(rect: Rect, radii: Option<([f32; 4], [f32; 4])>, transform: &Transform) -> Option<TargetShape> {
    let m = transform.elements.map(|row| row.map(f64::from));
    if !transform.scales_and_translates() || rect.is_empty_or_invalid() {
        return None;
    }
    let (radii_x, radii_y) = radii.unwrap_or_default();
    let [left, top, right, bottom] = rect.edges().map(f64::from);
    let (scale_x, scale_y) = (m[0][0], m[1][1]);
    if scale_x == 0.0 || scale_y == 0.0 {
        return None;
    }
    let (x0, x1) = (scale_x * left + m[0][3], scale_x * right + m[0][3]);
    let (y0, y1) = (scale_y * top + m[1][3], scale_y * bottom + m[1][3]);
    // A negative scale flips the shape, which moves its corners.
    let corner = |index: usize| {
        let flip_x = [1, 0, 3, 2];
        let flip_y = [3, 2, 1, 0];
        let index = if scale_x < 0.0 { flip_x[index] } else { index };
        if scale_y < 0.0 { flip_y[index] } else { index }
    };
    let edges = [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
    edges.iter().all(|edge| edge.is_finite()).then(|| TargetShape {
        edges,
        radii_x: std::array::from_fn(|index| (f64::from(radii_x[corner(index)]) * scale_x.abs()) as f32),
        radii_y: std::array::from_fn(|index| (f64::from(radii_y[corner(index)]) * scale_y.abs()) as f32),
        scale: (scale_x.abs(), scale_y.abs()),
    })
}

/// How the region of a rounded rect stretches along one axis. Far enough from the corners, the blurred coverage of a
/// rounded rect is the same along each straight side, so the region of a shorter shape with the same corners holds all
/// of it: the region keeps `keep` texels of that middle, and the shadow reads the middle where its shape is longer.
///
/// The shape spans `low` to `high` along the axis, in pixels from the start of the region, and its corners take
/// `corners` pixels at each end. The level has `scale` pixels per texel, and its kernel reaches `radius` texels on
/// either side. A texel of the level is straight if it lies a texel or more away from the corners, which the fill of
/// the shape then does not reach into, and it stays straight in the blur if all texels that its kernel reads are. The
/// region keeps one straight texel at full resolution, which a load reads, and two at a level, which the filtering
/// reads. Returns the position from which a longer shape reads the kept middle, and how many pixels shorter the shape
/// of the region is: a multiple of the scale, so that the texels of the level stay where they are. (0, 0) if the shape
/// is too short to be shorter.
fn stretch(low: f64, high: f64, corners: (f64, f64), scale: u32, radius: u32) -> (f64, f64) {
    let scale_f = f64::from(scale);
    let first_straight = ((low + corners.0 + scale_f) / scale_f).ceil();
    let last_straight = ((high - corners.1 - scale_f) / scale_f).floor() - 1.0;
    let (first, last) = (first_straight + f64::from(radius), last_straight - f64::from(radius));
    let keep = if scale == 1 { 1.0 } else { 2.0 };
    let straight = last - first + 1.0;
    if straight.is_nan() || straight <= keep || !first.is_finite() {
        return (0.0, 0.0);
    }
    let shift = (straight - keep) * scale_f;
    // At full resolution, the center of the first straight texel. At a level, the point between the two kept texels.
    let anchor = if scale == 1 {
        first + 0.5
    } else {
        (first + 1.0) * scale_f
    };
    (anchor, shift)
}

/// Two 32-bit values in one number of a key.
fn pack(high: f32, low: f32) -> u64 {
    u64::from(high.to_bits()) << 32 | u64::from(low.to_bits())
}

/// The request of the region of a coverage or of masks, and the map of target pixels to the region.
fn content_request<'a>(
    shape: JobShape<'a>,
    bounds: Edges,
    sigma: f64,
    kind: u64,
    kernels: &mut KernelTable,
    hasher: impl Hasher,
) -> Option<(CacheRequest<'a>, i64)> {
    let scale = blur::level_scale(sigma);
    let kernel = kernels.kernel(sigma, scale)?;
    let reach = i64::from(blur::reach(kernel, scale));
    let region = outset(bounds, reach, reach);
    if !region.iter().all(|edge| i32::try_from(*edge).is_ok()) {
        return None;
    }
    let (hash, length) = content_hash(&shape, bounds, hasher);
    let key = [kind | u64::from(scale) << 8, sigma.to_bits(), hash, length, 0, 0, 0, 0];
    let job = ShadowJob {
        shape,
        region: to_int_rect(region),
        scale,
        kernel: Some(kernel),
        needs_scissor: false,
        instance: 0,
        is_clip: false,
    };
    Some((CacheRequest { key, job }, reach))
}

/// A hash of the texels of a coverage or of masks, relative to the top-left corner of their bounds, and the number of
/// bytes that went into it.
fn content_hash(shape: &JobShape<'_>, bounds: Edges, mut hasher: impl Hasher) -> (u64, u64) {
    let mut length = 0u64;
    match *shape {
        JobShape::Coverage(coverage) => {
            let clip = coverage.clip();
            let origin = (i64::from(clip.x) - bounds[0], i64::from(clip.y) - bounds[1]);
            hasher.write_i64(origin.0);
            hasher.write_i64(origin.1);
            for quad in coverage.quads() {
                hasher.write_u16(quad.x);
                hasher.write_u16(quad.y);
                hasher.write_u16(quad.width);
                hasher.write_u16(quad.height);
                match quad.alpha_column {
                    Some(column) => {
                        let start = column as usize * 4;
                        let bytes = coverage
                            .alphas()
                            .get(start..start + usize::from(quad.width) * 4)
                            .unwrap_or(&[]);
                        hasher.write(bytes);
                        length += bytes.len() as u64 + 8;
                    }
                    None => {
                        hasher.write_u8(255);
                        length += 9;
                    }
                }
            }
        }
        JobShape::Masks { atlas, masks } => {
            for mask in masks {
                let size = mask.location.rect;
                let read = atlas.read_rows(mask.location, |row| {
                    hasher.write(row);
                    length += row.len() as u64;
                });
                if read {
                    hasher.write_i64(i64::from(mask.x) - bounds[0]);
                    hasher.write_i64(i64::from(mask.y) - bounds[1]);
                    hasher.write_i32(size.width);
                    hasher.write_i32(size.height);
                    length += 24;
                }
            }
        }
        JobShape::RoundedRect { .. } | JobShape::Ring { .. } => {}
    }
    (hasher.finish(), length)
}

/// Plans a shadow that the fill pipelines draw from regions of the cache: rounded rects and rings under transforms
/// that only scale and translate, and coverage and masks, with any clip. Returns None for the shadows that the cache
/// does not serve, and those that draw nothing, which `plan()` plans as before.
///
/// A rounded rect gets the region of the job of `plan()` for a shape of the same corners and sub-pixel phase, whose
/// straight sides are as short as `stretch()` allows. An inner shadow, a ring whose outer rounded rect reaches past the
/// blur of every pixel that it draws, is 1 minus the blurred coverage of its inner rounded rect, so it reads the region
/// of that rounded rect. Coverage and masks get the region of their job, keyed by a hash of their texels.
pub(crate) fn plan_cached<'a>(
    shadow: &'a Shadow<'a>,
    limits: &Limits,
    kernels: &mut KernelTable,
    hasher: impl Fn() -> DefaultHasher,
) -> Option<CachedShadow<'a>> {
    let color = shadow.color.premultiplied();
    if color[3] <= 0.0 {
        return None;
    }
    let transform = shadow.transform;
    let scissor = limits.scissor;
    let mut data: CachedData = [[0.0; 4]; 6];
    let mut mode = 0;
    let (shape, mut drawn) = match shadow.shape {
        ShadowShape::RoundedRect(rounded) | ShadowShape::Ring { inner: rounded, .. } => {
            let inner_shadow = matches!(shadow.shape, ShadowShape::Ring { .. });
            // An inner shadow needs its clip inside the box, which keeps it away from the outer rounded rect.
            if inner_shadow && !matches!(shadow.clip, ShadowClip::InsideRoundedRect(_)) {
                return None;
            }
            let radii = clamped_radii(rounded.radii, rounded.rect);
            let frame = in_target(rounded.rect, radii, &transform)?;
            // As `device_sigma()`: the geometric mean of the lengths of the local units.
            let lengths = (frame.scale.0 * frame.scale.1).sqrt();
            let sigma = blur::applied_sigma(f64::from(shadow.sigma) * lengths, KernelStyle::Mask);
            if sigma <= 0.0 {
                return None;
            }
            // A rect whose closed form applies has no region.
            let [frame_left, frame_top, frame_right, frame_bottom] = frame.edges;
            let closed = !inner_shadow
                && radii.is_none()
                && has_closed_form(frame_right - frame_left, frame_bottom - frame_top, sigma);
            if closed {
                return None;
            }
            let scale = blur::level_scale(sigma);
            let kernel = kernels.kernel(sigma, scale)?;
            let reach = i64::from(blur::reach(kernel, scale));
            let reach_f = reach as f64;
            // The region starts 1 + reach pixels before the whole pixel at or before the shape, as the region of
            // `plan()` does.
            let (base_x, base_y) = (frame_left.floor(), frame_top.floor());
            let origin = (base_x - 1.0 - reach_f, base_y - 1.0 - reach_f);
            let corners_x = (
                f64::from(frame.radii_x[0].max(frame.radii_x[3])),
                f64::from(frame.radii_x[1].max(frame.radii_x[2])),
            );
            let corners_y = (
                f64::from(frame.radii_y[0].max(frame.radii_y[1])),
                f64::from(frame.radii_y[3].max(frame.radii_y[2])),
            );
            let (anchor_x, shift_x) = stretch(
                frame_left - origin.0,
                frame_right - origin.0,
                corners_x,
                scale,
                kernel.radius,
            );
            let (anchor_y, shift_y) = stretch(
                frame_top - origin.1,
                frame_bottom - origin.1,
                corners_y,
                scale,
                kernel.radius,
            );
            // The shape of the region, with its top-left corner in the pixel at (0, 0).
            let small = [
                (frame_left - base_x) as f32,
                (frame_top - base_y) as f32,
                (frame_right - base_x - shift_x) as f32,
                (frame_bottom - base_y - shift_y) as f32,
            ];
            let small_rect = Rect::new(small[0], small[1], small[2] - small[0], small[3] - small[1]);
            let small_radii = radii.map(|_| (frame.radii_x, frame.radii_y));
            let region = outset(device_bounds(small_rect, &Transform::IDENTITY, NO_LIMIT)?, reach, reach);
            let key = [
                KEY_ROUNDED_RECT | u64::from(scale) << 8,
                sigma.to_bits(),
                pack(small[0], small[1]),
                pack(small_rect.width, small_rect.height),
                pack(frame.radii_x[0], frame.radii_x[1]),
                pack(frame.radii_x[2], frame.radii_x[3]),
                pack(frame.radii_y[0], frame.radii_y[1]),
                pack(frame.radii_y[2], frame.radii_y[3]),
            ];
            let job = ShadowJob {
                shape: JobShape::RoundedRect {
                    rect: small_rect,
                    radii: small_radii,
                    transform: Transform::IDENTITY,
                },
                region: to_int_rect(region),
                scale,
                kernel: Some(kernel),
                needs_scissor: false,
                instance: 0,
                is_clip: false,
            };
            data[1] = [1.0, 0.0, -origin.0, f64::from(scale)].map(|value| value as f32);
            data[2] = [0.0, 1.0, -origin.1, 0.0].map(|value| value as f32);
            data[3] = [anchor_x, anchor_y, shift_x, shift_y].map(|value| value as f32);
            if scale == 1 {
                mode |= MODE_EXACT;
            }
            // The pixels that the shadow draws. An inner shadow draws inside its box only.
            let outer = match shadow.shape {
                ShadowShape::Ring { outer, .. } => outer,
                _ => rounded,
            };
            let shape_bounds = device_bounds(outer.rect, &transform, scissor)?;
            let drawn = intersect(outset(shape_bounds, reach, reach), scissor)?;
            if inner_shadow {
                mode |= MODE_INVERTED;
            }
            (CacheRequest { key, job }, drawn)
        }
        ShadowShape::Coverage(coverage) => {
            let bounds = coverage_bounds(coverage)?;
            let middle = (
                0.5 * (bounds[0] + bounds[2]) as f64,
                0.5 * (bounds[1] + bounds[3]) as f64,
            );
            let sigma = blur::applied_sigma(device_sigma(&transform, shadow.sigma, middle), KernelStyle::Mask);
            let (request, reach) = content_request(
                JobShape::Coverage(coverage),
                bounds,
                sigma,
                KEY_COVERAGE,
                kernels,
                hasher(),
            )?;
            let drawn = intersect(outset(bounds, reach, reach), scissor)?;
            (request, drawn)
        }
        ShadowShape::Masks { atlas, masks } => {
            if atlas.format() != AtlasFormat::Mask {
                return None;
            }
            let bounds = masks_bounds(atlas, masks)?;
            let middle = (
                0.5 * (bounds[0] + bounds[2]) as f64,
                0.5 * (bounds[1] + bounds[3]) as f64,
            );
            let sigma = blur::applied_sigma(device_sigma(&transform, shadow.sigma, middle), KernelStyle::Image);
            let shape = JobShape::Masks { atlas, masks };
            let (request, reach) = content_request(shape, bounds, sigma, KEY_MASKS, kernels, hasher())?;
            let drawn = intersect(outset(bounds, reach, reach), scissor)?;
            (request, drawn)
        }
    };
    let is_rounded_rect = matches!(shadow.shape, ShadowShape::RoundedRect(_) | ShadowShape::Ring { .. });
    if !is_rounded_rect {
        // Coverage and masks are in target pixels, and read their region at whole pixels unless it is at a level.
        let region = shape.job.region;
        data[1] = [1.0, 0.0, -region.x as f32, shape.job.scale as f32];
        data[2] = [0.0, 1.0, -region.y as f32, 0.0];
        if shape.job.scale == 1 {
            mode |= MODE_EXACT;
        }
    }
    // The instance of a shape in target pixels is in target pixels too, unless a rounded rect clips it.
    let mut instance_transform = if is_rounded_rect {
        transform
    } else {
        Transform::IDENTITY
    };
    let mut clip_shape = None;
    let mut clip = None;
    let clip_kind = match shadow.clip {
        ShadowClip::None => 0,
        ShadowClip::InsideRoundedRect(rounded) | ShadowClip::OutsideRoundedRect(rounded) => {
            let inside = matches!(shadow.clip, ShadowClip::InsideRoundedRect(_));
            if rounded.rect.is_empty_or_invalid() {
                if inside {
                    return None;
                }
                0
            } else {
                if inside {
                    drawn = intersect(drawn, device_bounds(rounded.rect, &transform, scissor)?)?;
                }
                if !is_rounded_rect {
                    // The quad is in the local space of the clip: the drawn pixels under a transform that only scales
                    // and translates.
                    in_target(rounded.rect, None, &transform)?;
                    instance_transform = transform;
                }
                clip_shape = Some((rounded.rect, clamped_radii(rounded.radii, rounded.rect)));
                if inside {
                    CLIP_INSIDE_ROUNDED_RECT
                } else {
                    CLIP_OUTSIDE_ROUNDED_RECT
                }
            }
        }
        ShadowClip::InsideCoverage(coverage) | ShadowClip::OutsideCoverage(coverage) => {
            let inside = matches!(shadow.clip, ShadowClip::InsideCoverage(_));
            match coverage_bounds(coverage) {
                Some(bounds) => {
                    if inside {
                        drawn = intersect(drawn, bounds)?;
                    }
                    if !bounds.iter().all(|edge| i32::try_from(*edge).is_ok()) {
                        return None;
                    }
                    let (hash, length) = content_hash(&JobShape::Coverage(coverage), bounds, hasher());
                    let job = ShadowJob {
                        shape: JobShape::Coverage(coverage),
                        region: to_int_rect(bounds),
                        scale: 1,
                        kernel: Some(kernels.kernel(0.0, 1)?),
                        needs_scissor: false,
                        instance: 0,
                        is_clip: false,
                    };
                    let key = [KEY_CLIP, 0, hash, length, 0, 0, 0, 0];
                    clip = Some(CacheRequest { key, job });
                    if inside {
                        CLIP_INSIDE_COVERAGE
                    } else {
                        CLIP_OUTSIDE_COVERAGE
                    }
                }
                None if inside => return None,
                None => 0,
            }
        }
    };
    // An inner shadow must lie where the outer rounded rect covers the whole kernel of every drawn pixel.
    if let ShadowShape::Ring { outer, .. } = shadow.shape
        && !outer_covers_blur(outer, &transform, drawn, &shape.job)
    {
        return None;
    }
    // The instance is in the local space of its clip, or else of its shape, near either.
    let origin = match (clip_shape, shadow.shape) {
        (Some((rect, _)), _) => LocalOrigin::of(rect, &instance_transform),
        (None, ShadowShape::RoundedRect(rounded) | ShadowShape::Ring { outer: rounded, .. }) => {
            LocalOrigin::of(rounded.rect, &instance_transform)
        }
        (None, _) => LocalOrigin::ZERO,
    };
    let moved_transform = origin.transform(&instance_transform);
    let quad = local_rect(drawn, &moved_transform)?;
    data[2][3] = (mode | clip_kind << MODE_CLIP_SHIFT) as f32;
    let holes = clip_shape
        .filter(|_| clip_kind == CLIP_OUTSIDE_ROUNDED_RECT)
        .and_then(|(rect, radii)| {
            let (radii_x, radii_y) = radii.unwrap_or_default();
            crate::clip::covered_pixels(rect, radii_x, radii_y, &instance_transform)
        });
    Some(CachedShadow {
        shape,
        clip,
        transform: moved_transform,
        quad,
        clip_shape: clip_shape.map(|(rect, radii)| (origin.rect(rect), radii)),
        holes,
        color,
        data,
    })
}

/// The rect in local space that the transform, which only scales and translates, maps to the pixels of `edges`.
fn local_rect(edges: Edges, transform: &Transform) -> Option<[f32; 4]> {
    let m = transform.elements.map(|row| row.map(f64::from));
    let (scale_x, scale_y) = (m[0][0], m[1][1]);
    if m[0][1] != 0.0 || m[1][0] != 0.0 || scale_x == 0.0 || scale_y == 0.0 {
        return None;
    }
    let x = |edge: i64| (edge as f64 - m[0][3]) / scale_x;
    let y = |edge: i64| (edge as f64 - m[1][3]) / scale_y;
    let (x0, x1, y0, y1) = (x(edges[0]), x(edges[2]), y(edges[1]), y(edges[3]));
    let rect = [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)].map(|edge| edge as f32);
    rect.iter().all(|edge| edge.is_finite()).then_some(rect)
}

/// True if the outer rounded rect of a ring covers all pixels that the kernel of the job reads for the drawn pixels: then
/// the blurred coverage of the ring is 1 minus that of the inner rounded rect. Checked in target pixels, with a pixel to
/// spare.
fn outer_covers_blur(outer: RoundedRect, transform: &Transform, drawn: Edges, job: &ShadowJob) -> bool {
    let Some(kernel) = job.kernel else {
        return false;
    };
    let reach = f64::from(blur::reach(kernel, job.scale)) + 1.0;
    let radii = clamped_radii(outer.radii, outer.rect);
    let Some(target) = in_target(outer.rect, radii, transform) else {
        return false;
    };
    let [left, top, right, bottom] = target.edges;
    let (radii_x, radii_y) = (target.radii_x.map(f64::from), target.radii_y.map(f64::from));
    let solid = [
        left + radii_x[0].max(radii_x[3]),
        top + radii_y[0].max(radii_y[1]),
        right - radii_x[1].max(radii_x[2]),
        bottom - radii_y[3].max(radii_y[2]),
    ];
    let drawn = drawn.map(|edge| edge as f64);
    drawn[0] - reach >= solid[0]
        && drawn[1] - reach >= solid[1]
        && drawn[2] + reach <= solid[2]
        && drawn[3] + reach <= solid[3]
}
