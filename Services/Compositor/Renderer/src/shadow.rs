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
use crate::draw::{IntRect, MaskPlacement, Rect, Shadow, ShadowClip, ShadowShape, Transform};
use crate::instance::{self, Projection, clamped_radii, rows_to_f32};
use ak::math::hypot;
use bytemuck::{Pod, Zeroable};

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
    /// region depends on more, such as a region that cuts the shape.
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
        if m[3][0] != 0.0 || m[3][1] != 0.0 || m[3][3] != 1.0 {
            return None;
        }
        let kernel = self.kernel.map_or(u64::MAX, |kernel| {
            u64::from(kernel.first_texel) << 32 | u64::from(kernel.radius)
        });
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

/// The instance of a shadow, and the jobs whose regions it reads, if any.
pub(crate) struct Planned<'a> {
    pub(crate) instance: ShadowInstance,
    pub(crate) jobs: [Option<ShadowJob<'a>>; 2],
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
    pub(crate) target_size: (u32, u32),
    /// The largest side of a region at its level.
    pub(crate) max_region_side: u32,
}

impl Limits {
    pub(crate) fn new(scissor: (u32, u32, u32, u32), target_size: (u32, u32), max_region_side: u32) -> Self {
        let (x, y, width, height) = scissor;
        let (x, y) = (i64::from(x), i64::from(y));
        Self {
            scissor: [x, y, x + i64::from(width), y + i64::from(height)],
            target_size,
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
    let (width, height) = (f64::from(limits.target_size.0), f64::from(limits.target_size.1));
    let clip_x = |x: i64| (2.0 * x as f64 / width - 1.0) as f32;
    let clip_y = |y: i64| (1.0 - 2.0 * y as f64 / height) as f32;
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

    if let Some(rect) = closed_form {
        instance.shape = rect.map(|value| value as f32);
        instance.params = [
            KIND_RECT | clip_kind << CLIP_SHIFT,
            (sigma as f32).to_bits(),
            instance.params[2],
            instance.params[3],
        ];
        return Ok(Some(Planned { instance, jobs }));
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
    Ok(Some(Planned { instance, jobs }))
}
