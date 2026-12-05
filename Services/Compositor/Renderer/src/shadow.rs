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
use crate::instance::{self, Projection, Target, clamped_radii, rows_to_f32};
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
    /// the region, so that the same shape at another whole-pixel position gives the same key. Under a transform with
    /// perspective, the key holds the whole transform and the place of the region, so only the same shadow at the same
    /// place shares, as the parts of a shape that a 3D context splits draw it. None for a job whose region depends on
    /// more, such as a region that cuts the shape.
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
        if m[3][0] != 0.0 || m[3][1] != 0.0 || m[3][3] != 1.0 {
            let mut key = vec![
                u64::MAX - 1,
                u64::from(self.scale),
                kernel,
                self.region.x as u64,
                self.region.y as u64,
                self.region.width as u64,
                self.region.height as u64,
            ];
            key.extend(
                transform
                    .elements
                    .iter()
                    .flatten()
                    .map(|value| u64::from(value.to_bits())),
            );
            for (rect, radii) in rounded_rects {
                key.extend([rect.x, rect.y, rect.width, rect.height].map(|value| u64::from(value.to_bits())));
                let (radii_x, radii_y) = radii.unwrap_or_default();
                key.extend(radii_x.iter().chain(&radii_y).map(|value| u64::from(value.to_bits())));
            }
            return Some(key);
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

/// Edges of a rect of pixels as (left, top, right, bottom). Wide, so that outsets do not overflow.
pub(crate) type Edges = [i64; 4];

pub(crate) fn intersect(a: Edges, b: Edges) -> Option<Edges> {
    let edges = [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])];
    (edges[0] < edges[2] && edges[1] < edges[3]).then_some(edges)
}

fn outset(edges: Edges, distance: i64) -> Edges {
    [
        edges[0] - distance,
        edges[1] - distance,
        edges[2] + distance,
        edges[3] + distance,
    ]
}

fn union(a: Edges, b: Edges) -> Edges {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

/// Edges inside the target, so their values fit i32.
fn to_int_rect(edges: Edges) -> IntRect {
    IntRect::new(
        edges[0] as i32,
        edges[1] as i32,
        (edges[2] - edges[0]) as i32,
        (edges[3] - edges[1]) as i32,
    )
}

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
    let m = transform.elements.map(|row| row.map(f64::from));
    let (x, y) = middle;
    let has_perspective = m[3][0] != 0.0 || m[3][1] != 0.0;
    let (x, y) = if has_perspective { (x, y) } else { (0.0, 0.0) };
    let w = m[3][0] * x + m[3][1] * y + m[3][3];
    let target_x = m[0][0] * x + m[0][1] * y + m[0][3];
    let target_y = m[1][0] * x + m[1][1] * y + m[1][3];
    // The Jacobian of the target position with respect to the local position.
    let w2 = w * w;
    let a = (m[0][0] * w - target_x * m[3][0]) / w2;
    let b = (m[0][1] * w - target_x * m[3][1]) / w2;
    let c = (m[1][0] * w - target_y * m[3][0]) / w2;
    let d = (m[1][1] * w - target_y * m[3][1]) / w2;
    let scale = (hypot(a, c) * hypot(b, d)).sqrt();
    f64::from(sigma) * scale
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
    if m[0][1] != 0.0 || m[1][0] != 0.0 || m[3][0] != 0.0 || m[3][1] != 0.0 || m[3][3] != 1.0 {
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
    let Some(projection) = Projection::new(&shadow.transform) else {
        return Ok(None);
    };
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
    let Some(mut drawn) = intersect(outset(shape_bounds, reach), target) else {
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
                instance.to_local = rows_to_f32(&projection.target_to_local);
                instance.clip = rounded.rect.edges();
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
    let Some(input) = intersect(shape_bounds, outset(drawn, reach)) else {
        return Ok(None);
    };
    let whole = outset(shape_bounds, reach);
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

/// The mode of a shadow from the cache, in its data. primitives.wgsl has the same values. The value of the region is
/// taken from 1: an inner shadow.
const MODE_INVERTED: u32 = 1;
/// The region is read at whole texels, without filtering.
const MODE_EXACT: u32 = 2;
/// The clip, as CLIP_* above, in the bits from here up.
const MODE_CLIP_SHIFT: u32 = 2;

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

/// A rounded rect under a rotation is drawn from the cache only from this sigma in target pixels on, and only where its
/// region is at full resolution, below sigma 12. The region of the turned frame is blurred along the axes of the shape
/// and filtered between its texels, where the region of a list is blurred along the axes of the target. Against those,
/// cards, bars and circles turned by 5 to 135 degrees, also scaled by 1.5 and by 2 x 1, gave up to 12 levels at sigma
/// 2, and up to 3 levels in at most 3 pixels of a shadow from 3 to 8. At a level, from sigma 12 on, the filtering of
/// both regions gave up to 3 levels in up to 1.2 percent of the pixels on radv, and 4 on llvmpipe. Skia blurs in
/// target pixels; the turned frame is within 4 levels of it at sigma 3 and 4, and 3 at 6 and 8, away from the edge of
/// the clip. See shadow_cache_scenes.rs.
const MIN_ROTATED_SIGMA: f64 = 3.0;

/// Edges that hold every value that a region can have, so that `device_bounds()` does not cut a shape.
const NO_LIMIT: Edges = [-(1 << 40), -(1 << 40), 1 << 40, 1 << 40];

/// A rounded rect in a frame of target pixels in which its sides are parallel to the axes, see `in_frame()`.
struct FrameShape {
    /// The rows of the map from a target pixel position to the frame.
    to_frame: [[f64; 3]; 2],
    /// True if the frame is the target. Else it is the target turned with the shape, whose pixel grid is not the one
    /// of the target.
    axis_aligned: bool,
    /// The edges in the frame, and the radii in the order top-left, top-right, bottom-right, bottom-left.
    edges: [f64; 4],
    radii_x: [f32; 4],
    radii_y: [f32; 4],
    /// The pixels of the frame per local unit along x and along y.
    scale: (f64, f64),
}

/// The rounded rect in a frame where its sides are parallel to the axes: the target, where the transform only scales
/// and translates, or the target turned with the shape, where it turns, scales and translates. None for other
/// transforms, such as a skew or a perspective.
fn in_frame(rect: Rect, radii: Option<([f32; 4], [f32; 4])>, transform: &Transform) -> Option<FrameShape> {
    let m = transform.elements.map(|row| row.map(f64::from));
    if m[3][0] != 0.0 || m[3][1] != 0.0 || m[3][3] != 1.0 || rect.is_empty_or_invalid() {
        return None;
    }
    let (radii_x, radii_y) = radii.unwrap_or_default();
    let [left, top, right, bottom] = rect.edges().map(f64::from);
    if m[0][1] == 0.0 && m[1][0] == 0.0 {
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
        return edges.iter().all(|edge| edge.is_finite()).then(|| FrameShape {
            to_frame: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            axis_aligned: true,
            edges,
            radii_x: std::array::from_fn(|index| (f64::from(radii_x[corner(index)]) * scale_x.abs()) as f32),
            radii_y: std::array::from_fn(|index| (f64::from(radii_y[corner(index)]) * scale_y.abs()) as f32),
            scale: (scale_x.abs(), scale_y.abs()),
        });
    }
    // The columns of the linear part must be at right angles: then local x runs along the first one and local y along
    // the second one.
    let (first, second) = ([m[0][0], m[1][0]], [m[0][1], m[1][1]]);
    // The lengths come to multiples of 2^-20, so that a rotation by another angle gives the same shape in the frame,
    // and the same key of its region: the rounding of the elements of a rotation changes them by about 1e-7.
    let quantized = |length: f64| (length * f64::from(1 << 20)).round() / f64::from(1 << 20);
    let (first_length, second_length) = (hypot(first[0], first[1]), hypot(second[0], second[1]));
    let dot = first[0] * second[0] + first[1] * second[1];
    if !(first_length > 0.0 && second_length > 0.0) || dot.abs() > 1e-6 * first_length * second_length {
        return None;
    }
    let (u, v) = (
        first.map(|value| value / first_length),
        second.map(|value| value / second_length),
    );
    let (first_length, second_length) = (quantized(first_length), quantized(second_length));
    let (tx, ty) = (m[0][3], m[1][3]);
    let edges = [
        left * first_length,
        top * second_length,
        right * first_length,
        bottom * second_length,
    ];
    let to_frame = [
        [u[0], u[1], -(u[0] * tx + u[1] * ty)],
        [v[0], v[1], -(v[0] * tx + v[1] * ty)],
    ];
    (edges
        .iter()
        .chain(to_frame.iter().flatten())
        .all(|value| value.is_finite()))
    .then(|| FrameShape {
        to_frame,
        axis_aligned: false,
        edges,
        radii_x: radii_x.map(|radius| (f64::from(radius) * first_length) as f32),
        radii_y: radii_y.map(|radius| (f64::from(radius) * second_length) as f32),
        scale: (first_length, second_length),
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
    let region = outset(bounds, reach);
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
/// that keep their sides at right angles, and coverage and masks, with any clip. Returns None for the shadows that the
/// cache does not serve, and those that draw nothing, which `plan()` plans as before.
///
/// A rounded rect gets the region of the job of `plan()` for a shape of the same corners and sub-pixel phase, whose
/// straight sides are as short as `stretch()` allows. An inner shadow, a ring whose outer rounded rect reaches past the
/// blur of every pixel that it draws, is 1 minus the blurred coverage of its inner rounded rect, so it reads the region
/// of that rounded rect. Under a rotation, the region is the one of the shape in the turned frame, read with filtering;
/// Skia blurs in target pixels, which gives the same pixels within the measured levels, see blur_scenes.rs. Coverage and
/// masks get the region of their job, keyed by a hash of their texels.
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
    // Where the quad is the drawn pixels in local space. A rounded rect in a turned frame has its quad in local space.
    let mut quad_from_drawn = true;
    let (shape, mut drawn, mut quad) = match shadow.shape {
        ShadowShape::RoundedRect(rounded) | ShadowShape::Ring { inner: rounded, .. } => {
            let inner_shadow = matches!(shadow.shape, ShadowShape::Ring { .. });
            // An inner shadow needs its clip inside the box, which keeps it away from the outer rounded rect.
            if inner_shadow && !matches!(shadow.clip, ShadowClip::InsideRoundedRect(_)) {
                return None;
            }
            let radii = clamped_radii(rounded.radii, rounded.rect);
            let frame = in_frame(rounded.rect, radii, &transform)?;
            // As `device_sigma()`: the geometric mean of the lengths of the local units, which in a turned frame are the
            // lengths of the frame, so that the sigma does not change with the angle either.
            let lengths = (frame.scale.0 * frame.scale.1).sqrt();
            let sigma = blur::applied_sigma(f64::from(shadow.sigma) * lengths, KernelStyle::Mask);
            let turned_out_of_range = sigma < MIN_ROTATED_SIGMA || blur::level_scale(sigma) > 1;
            if sigma <= 0.0 || (!frame.axis_aligned && turned_out_of_range) {
                return None;
            }
            // A rect whose closed form applies has no region.
            let [frame_left, frame_top, frame_right, frame_bottom] = frame.edges;
            let closed = !inner_shadow
                && radii.is_none()
                && frame.axis_aligned
                && has_closed_form(frame_right - frame_left, frame_bottom - frame_top, sigma);
            if closed {
                return None;
            }
            let scale = blur::level_scale(sigma);
            let kernel = kernels.kernel(sigma, scale)?;
            let reach = i64::from(blur::reach(kernel, scale));
            let reach_f = reach as f64;
            // The region starts 1 + reach pixels before the whole pixel at or before the shape, as the region of
            // `plan()` does. In a turned frame, it starts 1 + reach pixels before the shape.
            let base = |edge: f64| if frame.axis_aligned { edge.floor() } else { edge };
            let (base_x, base_y) = (base(frame_left), base(frame_top));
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
            let region = outset(device_bounds(small_rect, &Transform::IDENTITY, NO_LIMIT)?, reach);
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
            let [row_x, row_y] = frame.to_frame;
            data[1] = [row_x[0], row_x[1], row_x[2] - origin.0, f64::from(scale)].map(|value| value as f32);
            data[2] = [row_y[0], row_y[1], row_y[2] - origin.1, 0.0].map(|value| value as f32);
            data[3] = [anchor_x, anchor_y, shift_x, shift_y].map(|value| value as f32);
            if frame.axis_aligned && scale == 1 {
                mode |= MODE_EXACT;
            }
            // The pixels that the shadow draws. An inner shadow draws inside its box only.
            let outer = match shadow.shape {
                ShadowShape::Ring { outer, .. } => outer,
                _ => rounded,
            };
            let shape_bounds = device_bounds(outer.rect, &transform, scissor)?;
            let (drawn, quad) = if frame.axis_aligned {
                (intersect(outset(shape_bounds, reach), scissor)?, [0.0; 4])
            } else {
                quad_from_drawn = false;
                // The blur reaches along the axes of the frame, which are not those of the target.
                let (reach_x, reach_y) = ((reach_f + 1.0) / frame.scale.0, (reach_f + 1.0) / frame.scale.1);
                let [left, top, right, bottom] = outer.rect.edges().map(f64::from);
                let quad = [left - reach_x, top - reach_y, right + reach_x, bottom + reach_y].map(|edge| edge as f32);
                let drawn = intersect(pixel_bounds(rect_of(quad), &transform, scissor)?, scissor)?;
                (drawn, quad)
            };
            if inner_shadow {
                mode |= MODE_INVERTED;
            }
            (CacheRequest { key, job }, drawn, quad)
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
            let drawn = intersect(outset(bounds, reach), scissor)?;
            (request, drawn, [0.0; 4])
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
            let drawn = intersect(outset(bounds, reach), scissor)?;
            (request, drawn, [0.0; 4])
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
                    in_frame(rounded.rect, None, &transform).filter(|frame| frame.axis_aligned)?;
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
    if quad_from_drawn {
        quad = local_rect(drawn, &instance_transform)?;
    } else if let Some((clip_rect, _)) = clip_shape.filter(|_| clip_kind == CLIP_INSIDE_ROUNDED_RECT) {
        // Under a rotation, an inner clip limits the quad too, with the pixel of antialiasing around it.
        let frame = in_frame(clip_rect, None, &transform)?;
        let (aa_x, aa_y) = (1.0 / frame.scale.0, 1.0 / frame.scale.1);
        let edges = clip_rect.edges().map(f64::from);
        let limit = [edges[0] - aa_x, edges[1] - aa_y, edges[2] + aa_x, edges[3] + aa_y].map(|edge| edge as f32);
        quad = [
            quad[0].max(limit[0]),
            quad[1].max(limit[1]),
            quad[2].min(limit[2]),
            quad[3].min(limit[3]),
        ];
        if !(quad[0] < quad[2] && quad[1] < quad[3]) {
            return None;
        }
    }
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
        transform: instance_transform,
        quad,
        clip_shape,
        holes,
        color,
        data,
    })
}

/// The rect of a quad given as edges.
fn rect_of(edges: [f32; 4]) -> Rect {
    Rect::new(edges[0], edges[1], edges[2] - edges[0], edges[3] - edges[1])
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
/// the blurred coverage of the ring is 1 minus that of the inner rounded rect. Checked in the frame of the shape, with a
/// pixel to spare.
fn outer_covers_blur(outer: RoundedRect, transform: &Transform, drawn: Edges, job: &ShadowJob) -> bool {
    let Some(kernel) = job.kernel else {
        return false;
    };
    let reach = f64::from(blur::reach(kernel, job.scale)) + 1.0;
    let radii = clamped_radii(outer.radii, outer.rect);
    let Some(frame) = in_frame(outer.rect, radii, transform) else {
        return false;
    };
    // The drawn pixels in the frame: the corners of their rect, mapped.
    let [row_x, row_y] = frame.to_frame;
    let corners = [
        (drawn[0], drawn[1]),
        (drawn[2], drawn[1]),
        (drawn[2], drawn[3]),
        (drawn[0], drawn[3]),
    ];
    let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for (x, y) in corners {
        let (x, y) = (x as f64, y as f64);
        let (frame_x, frame_y) = (
            row_x[0] * x + row_x[1] * y + row_x[2],
            row_y[0] * x + row_y[1] * y + row_y[2],
        );
        bounds = [
            bounds[0].min(frame_x),
            bounds[1].min(frame_y),
            bounds[2].max(frame_x),
            bounds[3].max(frame_y),
        ];
    }
    let [left, top, right, bottom] = frame.edges;
    let (radii_x, radii_y) = (frame.radii_x.map(f64::from), frame.radii_y.map(f64::from));
    let solid = [
        left + radii_x[0].max(radii_x[3]),
        top + radii_y[0].max(radii_y[1]),
        right - radii_x[1].max(radii_x[2]),
        bottom - radii_y[3].max(radii_y[2]),
    ];
    bounds[0] - reach >= solid[0]
        && bounds[1] - reach >= solid[1]
        && bounds[2] + reach <= solid[2]
        && bounds[3] + reach <= solid[3]
}
