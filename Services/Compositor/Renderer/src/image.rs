/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The instances of image draws, and how `Draw::DrawImage` and `Draw::DrawImageRepeated` turn into them.
//!
//! An image draw samples its texels in the shader with loads, not with a sampler, so that it can read only the texels
//! that the draw allows, wrap the taps of a filter at the seams of repeated copies, and mix the mip levels with the
//! weights that Skia uses. Its coverage comes from the same functions and the same values as that of a fill of the
//! same rect or rounded rect, so that both cover the same pixels.

use crate::draw::{AlphaType, Filter, Rect, RoundedRect, SourceConstraint, Tiling, Transform};
use crate::geometry::{Matrix3, apply, multiply};
use crate::instance::{self, Fitted, Projection, Target, clamped_radii, rows_to_f32};
use ak::math::{hypot, log2};
use bytemuck::{Pod, Zeroable};

/// One image draw. The shaders read it as a vertex buffer that steps once per instance, so it must fit the vertex
/// limits of WebGL 2 class devices: at most 16 attributes and a stride of at most 255 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(crate) struct ImageInstance {
    /// Rows of the map from a local point (x, y, 1) to clip space (x, y, w).
    to_clip: [[f32; 3]; 3],
    /// Rows of the map from a target pixel position (x, y, 1) to a local point in homogeneous form.
    to_local: [[f32; 3]; 3],
    /// The map from a local point to texel space: texel = local * (x, y) + (z, w). Texel space is the space of the
    /// texture for `DrawImage`, and the space of the copy at the tile for `DrawImageRepeated`, with the first texel of
    /// the source at (0, 0).
    to_texel: [f32; 4],
    /// The quad to rasterize, as (left, top, right, bottom) in local space.
    quad: [f32; 4],
    /// The edges that get antialiasing, in local space.
    shape: [f32; 4],
    /// The texels that the draw reads, as (left, top, right, bottom) in texels of the texture. Whole numbers.
    source: [f32; 4],
    /// The rounded rect that limits the draw, in local space, and its radii in the order top-left, top-right,
    /// bottom-right, bottom-left.
    clip: [f32; 4],
    clip_radii_x: [f32; 4],
    clip_radii_y: [f32; 4],
    /// The distance from one copy to the next in texels along x and y; the first mip level to read plus
    /// `OPACITY_STEP` times the opacity of the draw in levels; and the weight of the level after it.
    sampling: [f32; 4],
    flags: u32,
    /// The clip of the draw, see clip.wgsl.
    draw_clip: u32,
}

/// Flags of `ImageInstance`. images.wgsl has the same values.
const BILINEAR: u32 = 1;
const MIPMAPS: u32 = 1 << 1;
const ALPHA_SHIFT: u32 = 2;
const ANTIALIAS: u32 = 1 << 4;
const CLIP: u32 = 1 << 5;
/// How each axis reads past the source: two bits for x from here, then two bits for y.
const MODE_SHIFT: u32 = 6;
/// The output is the coverage in every channel. The first half of a draw with `BlendMode::Source` and antialiasing.
const ERASE: u32 = 1 << 10;
/// The bits from here on hold the first texel of the data of the conversion of the texels to sRGB in the data texture,
/// plus 1, see images_converted.wgsl, or 0 for texels in sRGB.
pub(crate) const CONVERSION_SHIFT: u32 = 12;

/// The opacity of a draw in levels, 0 to 255, is stored times this value next to its first mip level, which is below
/// this value. Both are whole numbers, which a float holds exactly. images.wgsl has the same values.
const OPACITY_STEP: f32 = 16.0;

/// The variants of the image pipelines, see SIMPLE_ONLY and SIMPLE_MIPMAPS in images.wgsl. A variant draws the draws of
/// those before it too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ImageVariant {
    Simple,
    SimpleMipmaps,
    General,
}

/// How an axis of an image draw reads texels past the edge of its source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxisMode {
    /// The filter repeats the edge texels. Texel space is the space of the texture.
    Clamp = 0,
    /// The copies touch, and the filter reads the texels of the next copy.
    Repeat = 1,
    /// The copies have gaps between them, and the filter reads transparent texels past each copy.
    RepeatWithGaps = 2,
    /// One copy, and transparent texels around it.
    Decal = 3,
}

impl ImageInstance {
    /// The attributes in field order. Their shader locations must match `ImageInput` in images.wgsl.
    const ATTRIBUTES: [wgpu::VertexAttribute; 16] = wgpu::vertex_attr_array![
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
        11 => Float32x4,
        12 => Float32x4,
        13 => Float32x4,
        14 => Uint32,
        instance::CLIP_LOCATION => Uint32,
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

    /// The same draw, with the coverage as its output in every channel.
    pub(crate) fn erasing(mut self) -> Self {
        self.flags |= ERASE;
        self
    }

    /// The deepest mip level that the draw reads, or 0 if it reads only the base level.
    pub(crate) fn deepest_mip_level(&self) -> u32 {
        if self.flags & MIPMAPS == 0 {
            return 0;
        }
        (self.sampling[2] % OPACITY_STEP) as u32 + u32::from(self.sampling[3] > 0.0)
    }

    /// The same draw with an opacity, which is rounded to 8 bits. Returns the opacity in levels with it.
    pub(crate) fn with_opacity(mut self, opacity: f32) -> (Self, u32) {
        let opacity = if opacity.is_nan() { 0.0 } else { opacity.clamp(0.0, 1.0) };
        let levels = (opacity * 255.0 + 0.5).floor();
        self.sampling[2] = self.sampling[2] % OPACITY_STEP + OPACITY_STEP * levels;
        (self, levels as u32)
    }

    /// Changes the edges that get antialiasing, in local space. The quad stays as it is.
    pub(crate) fn widen_shape(&mut self, widen: impl FnOnce(Rect) -> Rect) {
        let [left, top, right, bottom] = self.shape;
        self.shape = widen(Rect::new(left, top, right - left, bottom - top)).edges();
    }

    /// The variant of the image pipelines that can draw it: a simple one, see SIMPLE_ONLY in images.wgsl, for a draw
    /// read with the clamp mode on both axes, without a conversion, under a map without perspective, without a rounded
    /// rect of its own, not erasing, and antialiased only under a map that keeps the axes; the one of them that also
    /// reads mip levels for a draw that does; else the general one.
    pub(crate) fn variant(&self) -> ImageVariant {
        let modes = (self.flags >> MODE_SHIFT) & 15;
        let [x, y, w] = self.to_local;
        let keeps_axes = x[0] * x[1] == 0.0 && y[0] * y[1] == 0.0;
        let simple = w == [0.0, 0.0, 1.0]
            && modes == AxisMode::Clamp as u32
            && self.flags & (CLIP | ERASE) == 0
            && (self.flags & ANTIALIAS == 0 || keeps_axes)
            && self.flags >> CONVERSION_SHIFT == 0;
        match (simple, self.flags & MIPMAPS != 0) {
            (false, _) => ImageVariant::General,
            (true, false) => ImageVariant::Simple,
            (true, true) => ImageVariant::SimpleMipmaps,
        }
    }

    /// The same draw in the parts of its quad that `instance::parts_of_fill()` makes, under a transform that only
    /// scales and translates: without antialiasing and without its rounded rect in the parts over the pixels that its
    /// destination and that rounded rect cover fully, where both give a coverage of 1. None for a draw without either,
    /// for one whose quad covers fewer than `instance::MIN_PARTS_PIXELS`, or where the quad stays whole.
    pub(crate) fn parts(&self, transform: &Transform, target: &Target) -> Option<[Option<Self>; 11]> {
        let pixels = self.pixel_area(target);
        if self.flags & (ANTIALIAS | CLIP) == 0 || pixels.is_nan() || pixels < instance::MIN_PARTS_PIXELS {
            return None;
        }
        let rect = |[left, top, right, bottom]: [f32; 4]| Rect::new(left, top, right - left, bottom - top);
        let mut holes = if self.flags & CLIP != 0 {
            crate::clip::covered_pixels(rect(self.clip), self.clip_radii_x, self.clip_radii_y, transform)?
        } else {
            let all = [i64::MIN, i64::MIN, i64::MAX, i64::MAX];
            [all, all]
        };
        if self.flags & ANTIALIAS != 0 {
            let [inside, _] = crate::clip::covered_pixels(rect(self.shape), [0.0; 4], [0.0; 4], transform)?;
            for hole in &mut holes {
                *hole = [
                    hole[0].max(inside[0]),
                    hole[1].max(inside[1]),
                    hole[2].min(inside[2]),
                    hole[3].min(inside[3]),
                ];
            }
        }
        if !instance::holes_worth_parts(&holes) {
            return None;
        }
        let projection = Projection::new(transform)?;
        let (around, plain) = instance::parts_of_fill(&projection, self.quad, holes);
        if plain[0][0] >= plain[0][2] {
            return None;
        }
        let plain_draw = Self {
            flags: self.flags & !(ANTIALIAS | CLIP),
            ..*self
        };
        let mut parts = [None; 11];
        let quads = around
            .into_iter()
            .map(|quad| (quad, self))
            .chain(plain.into_iter().map(|quad| (quad, &plain_draw)));
        for (part, (quad, draw)) in parts.iter_mut().zip(quads) {
            if quad[0] < quad[2] && quad[1] < quad[3] {
                *part = Some(Self { quad, ..*draw });
            }
        }
        Some(parts)
    }

    /// About how many target pixels the quad covers: exact under a transform without perspective, and infinite under
    /// one with perspective, as `Instance::pixel_area()` gives it.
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

    /// True if the draw has edges with partial coverage: antialiasing or a clip.
    pub(crate) fn has_partial_coverage(&self) -> bool {
        self.flags & (ANTIALIAS | CLIP) != 0
    }

    /// The same draw, which converts the texels with the data that starts at texel `header` of the data texture.
    pub(crate) fn converting(mut self, header: u32) -> Self {
        self.flags |= (header + 1) << CONVERSION_SHIFT;
        self
    }
}

// The attributes must cover the struct exactly, the struct must fit the vertex limits of every device, and the
// locations must stay below the one of the clip. The shader passes 15 values on to the fragment stage.
const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(ImageInstance::ATTRIBUTES[15].offset == std::mem::offset_of!(ImageInstance, draw_clip) as u64);
    assert!(size_of::<ImageInstance>() == std::mem::offset_of!(ImageInstance, draw_clip) + size_of::<u32>());
    assert!(size_of::<ImageInstance>() as u32 <= limits.max_vertex_buffer_array_stride);
    assert!(ImageInstance::ATTRIBUTES.len() as u32 <= limits.max_vertex_attributes);
    assert!(ImageInstance::ATTRIBUTES.len() as u32 - 1 <= instance::CLIP_LOCATION);
    assert!(15 <= limits.max_inter_stage_shader_variables);
    // The mip levels of the largest texture stay below OPACITY_STEP.
    assert!(limits.max_texture_dimension_2d.ilog2() < OPACITY_STEP as u32);
};

/// The texture that a draw reads, as the instance builders need it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SourceTexture {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) alpha: AlphaType,
    /// The texels are in another color space than sRGB. Skia filters such texels in floats and does not round the
    /// filtered color to 8 bits.
    pub(crate) converted: bool,
}

impl SourceTexture {
    fn rect(&self) -> [f64; 4] {
        [0.0, 0.0, f64::from(self.width), f64::from(self.height)]
    }
}

/// The parts of an image draw that both kinds share.
#[derive(Clone, Copy)]
pub(crate) struct Common<'a> {
    pub(crate) transform: &'a Transform,
    pub(crate) filter: Filter,
    pub(crate) antialias: bool,
    pub(crate) clip: Option<&'a RoundedRect>,
    pub(crate) target: Target,
}

/// Makes the instance of `Draw::DrawImage`. Returns None if nothing would be drawn.
pub(crate) fn image(
    texture: SourceTexture,
    source: Rect,
    destination: Rect,
    constraint: SourceConstraint,
    common: &Common<'_>,
) -> Option<Fitted<ImageInstance>> {
    if source.is_empty_or_invalid() || destination.is_empty_or_invalid() {
        return None;
    }
    // Skia keeps a rect as its edges in floats, and a strict source reads the texels that those edges touch.
    let strict_edges = intersection(source.edges().map(f64::from), texture.rect());
    let uncut = to_f64(source);
    let destination = to_f64(destination);
    let scale = [
        (destination[2] - destination[0]) / (uncut[2] - uncut[0]),
        (destination[3] - destination[1]) / (uncut[3] - uncut[1]),
    ];
    // A source that reaches past the texture is cut to it, and the destination with it, as Skia does. So no pixel
    // maps to a place past the texture.
    let source = intersection(uncut, texture.rect())?;
    let to_destination = |texel: f64, axis: usize| destination[axis] + (texel - uncut[axis]) * scale[axis];
    let destination = [
        to_destination(source[0], 0),
        to_destination(source[1], 1),
        to_destination(source[2], 0),
        to_destination(source[3], 1),
    ];
    let readable = match constraint {
        SourceConstraint::Strict => {
            let edges = strict_edges?;
            [edges[0].floor(), edges[1].floor(), edges[2].ceil(), edges[3].ceil()]
        }
        SourceConstraint::Fast => texture.rect(),
    };
    // The map from local space to texel space.
    let local_to_texel = [
        [1.0 / scale[0], 0.0, source[0] - destination[0] / scale[0]],
        [0.0, 1.0 / scale[1], source[1] - destination[1] / scale[1]],
        [0.0, 0.0, 1.0],
    ];
    // As Skia does, a strict source is drawn without mipmaps, whose levels would mix in texels past its edge.
    let common = match (constraint, common.filter) {
        (SourceConstraint::Strict, Filter::BilinearMipmap) => &Common {
            filter: Filter::Bilinear,
            ..*common
        },
        _ => common,
    };
    let modes = (AxisMode::Clamp, AxisMode::Clamp);
    build(
        texture,
        destination,
        readable,
        &local_to_texel,
        [0.0, 0.0],
        modes,
        common,
    )
}

/// Makes the instance of `Draw::DrawImageRepeated`. Returns None if nothing would be drawn.
pub(crate) fn repeated(
    texture: SourceTexture,
    source: Rect,
    tiling: &Tiling,
    area: Rect,
    common: &Common<'_>,
) -> Option<Fitted<ImageInstance>> {
    if source.is_empty_or_invalid() || tiling.tile.is_empty_or_invalid() || area.is_empty_or_invalid() {
        return None;
    }
    let source = to_f64(source);
    // The copies are made of whole texels of the texture.
    if source.iter().any(|edge| edge.fract() != 0.0) || intersection(source, texture.rect()) != Some(source) {
        return None;
    }
    let tile = to_f64(tiling.tile);
    let texels_per_unit = [
        (source[2] - source[0]) / (tile[2] - tile[0]),
        (source[3] - source[1]) / (tile[3] - tile[1]),
    ];
    let step = [f64::from(tiling.step_x), f64::from(tiling.step_y)];
    if !step.iter().all(|step| step.is_finite()) {
        return None;
    }
    let mut period = [0.0; 2];
    let mut modes = [AxisMode::Decal; 2];
    for axis in 0..2 {
        let size = source[axis + 2] - source[axis];
        period[axis] = (step[axis] * texels_per_unit[axis]).max(size);
        let repeats = if axis == 0 { tiling.repeat_x } else { tiling.repeat_y };
        modes[axis] = match (repeats, period[axis] > size) {
            (false, _) => AxisMode::Decal,
            (true, false) => AxisMode::Repeat,
            (true, true) => AxisMode::RepeatWithGaps,
        };
    }
    // Texel space has the first texel of the copy at the tile at (0, 0).
    let local_to_texel = [
        [texels_per_unit[0], 0.0, -tile[0] * texels_per_unit[0]],
        [0.0, texels_per_unit[1], -tile[1] * texels_per_unit[1]],
        [0.0, 0.0, 1.0],
    ];
    build(
        texture,
        to_f64(area),
        source,
        &local_to_texel,
        period,
        (modes[0], modes[1]),
        common,
    )
}

/// Makes the instance of an image draw that fills `edges` in local space and reads the texels of `readable`.
fn build(
    texture: SourceTexture,
    edges: [f64; 4],
    readable: [f64; 4],
    local_to_texel: &Matrix3,
    period: [f64; 2],
    modes: (AxisMode, AxisMode),
    common: &Common<'_>,
) -> Option<Fitted<ImageInstance>> {
    let readable = intersection(readable, texture.rect())?;
    let projection = Projection::new(common.transform)?;
    let target_to_texel = multiply(local_to_texel, &projection.target_to_local);

    let alpha = match texture.alpha {
        AlphaType::Premultiplied => 0,
        AlphaType::Unpremultiplied => 1,
        AlphaType::Opaque => 2,
    };
    let mut flags = alpha << ALPHA_SHIFT | (modes.0 as u32) << MODE_SHIFT | (modes.1 as u32) << (MODE_SHIFT + 2);
    let mut quad = edges;
    let mut clip = [0.0; 4];
    let mut clip_radii = ([0.0; 4], [0.0; 4]);
    if let Some(rounded) = common.clip {
        if rounded.rect.is_empty_or_invalid() {
            return None;
        }
        quad = intersection(quad, to_f64(rounded.rect))?;
        clip = rounded.rect.edges();
        clip_radii = clamped_radii(rounded.radii, rounded.rect).unwrap_or_default();
        flags |= CLIP;
    }
    // Edges on whole pixels cover each pixel fully or not at all, with antialiasing or without it.
    let shape = edges.map(|value| value as f32);
    let shape_rect = Rect::new(shape[0], shape[1], shape[2] - shape[0], shape[3] - shape[1]);
    let antialias = common.antialias && crate::clip::whole_pixel_rect(shape_rect, common.transform).is_none();
    if antialias {
        flags |= ANTIALIAS;
    }
    let mut quad = quad.map(|value| value as f32);
    if antialias || common.clip.is_some() {
        quad = projection.antialias_quad(quad)?;
        // Without antialiasing, the pixels whose centers are inside the destination are drawn.
        if !antialias {
            let edges = edges.map(|value| value as f32);
            quad = [
                quad[0].max(edges[0]),
                quad[1].max(edges[1]),
                quad[2].min(edges[2]),
                quad[3].min(edges[3]),
            ];
        }
    } else {
        quad = projection.snapped(quad);
    }
    let (quad, needs_scissor) = projection.cut(quad, &common.target)?;

    // A draw is opaque unless `ImageInstance::with_opacity()` says otherwise.
    let mut sampling = [period[0] as f32, period[1] as f32, OPACITY_STEP * 255.0, 0.0];
    // A map that puts each pixel center on a texel center makes every filter read that texel alone: the weights of the
    // other taps are 0, and a texel rounds to itself. The nearest filter reads it with one load.
    let filter = if modes == (AxisMode::Clamp, AxisMode::Clamp) && on_texel_centers(&target_to_texel) {
        Filter::Nearest
    } else {
        common.filter
    };
    match filter {
        Filter::Nearest => {}
        Filter::Bilinear => flags |= BILINEAR,
        Filter::BilinearMipmap => {
            flags |= BILINEAR;
            // Mip levels mix in the texels next to a source that is not the whole texture.
            let whole_texture = readable == texture.rect();
            if whole_texture && let Some((level, weight)) = mip_level(&target_to_texel, texture) {
                flags |= MIPMAPS;
                sampling[2] += level as f32;
                sampling[3] = weight;
            } else if whole_texture && has_perspective(&target_to_texel) {
                // Under perspective, the shader chooses the level for each pixel, down to the deepest one.
                let deepest = deepest_mip_level_of_quad(&projection, &target_to_texel, quad, texture);
                if deepest > 0 {
                    flags |= MIPMAPS;
                    sampling[2] += deepest as f32;
                }
            }
        }
    }

    let instance = ImageInstance {
        to_clip: projection.to_clip(&common.target),
        to_local: rows_to_f32(&projection.target_to_local),
        to_texel: [
            local_to_texel[0][0],
            local_to_texel[1][1],
            local_to_texel[0][2],
            local_to_texel[1][2],
        ]
        .map(|value| value as f32),
        quad,
        shape,
        source: [readable[0], readable[1], readable[2], readable[3]].map(|value| value as f32),
        clip,
        clip_radii_x: clip_radii.0,
        clip_radii_y: clip_radii.1,
        sampling,
        flags,
        draw_clip: common.target.clip,
    };
    Some(Fitted {
        instance,
        needs_scissor,
    })
}

/// True if the map from target pixels to texels puts each pixel center on a texel center: it moves by whole texels and
/// turns or mirrors at most, along the axes, and the f32 values of the shaders keep that exactly.
fn on_texel_centers(target_to_texel: &Matrix3) -> bool {
    let [x, y, w] = target_to_texel;
    let unit = |value: f64| value.abs() == 1.0;
    let whole = |value: f64| value.fract() == 0.0 && value.abs() < f64::from(1u32 << 23);
    let along_axes = (unit(x[0]) && x[1] == 0.0 && y[0] == 0.0 && unit(y[1]))
        || (x[0] == 0.0 && unit(x[1]) && unit(y[0]) && y[1] == 0.0);
    *w == [0.0, 0.0, 1.0] && along_axes && whole(x[2]) && whole(y[2])
}

/// The deepest mip level that a draw under perspective reads: that of the longest distance in texels that a pixel spans
/// at a corner of its quad in front of the viewer, see `mip_level()`, where the spans are longest, as they grow with the
/// distance from the viewer. 0 where it reads only the base level.
fn deepest_mip_level_of_quad(
    projection: &Projection,
    target_to_texel: &Matrix3,
    quad: [f32; 4],
    texture: SourceTexture,
) -> u32 {
    let m = target_to_texel;
    let mut longest: f64 = 0.0;
    for (x, y) in [(0, 1), (2, 1), (2, 3), (0, 3)] {
        let local = [f64::from(quad[x]), f64::from(quad[y]), 1.0];
        let [target_x, target_y, w] = apply(&projection.local_to_target, local);
        if w.is_nan() || w <= 1e-9 {
            continue;
        }
        let (target_x, target_y) = (target_x / w, target_y / w);
        let [texel_x, texel_y, q] = apply(m, [target_x, target_y, 1.0]);
        let (texel_x, texel_y) = (texel_x / q, texel_y / q);
        // The distances in texels along x and along y of the pixel: the columns of the Jacobian of the map.
        let along_x = hypot((m[0][0] - texel_x * m[2][0]) / q, (m[1][0] - texel_y * m[2][0]) / q);
        let along_y = hypot((m[0][1] - texel_x * m[2][1]) / q, (m[1][1] - texel_y * m[2][1]) / q);
        longest = longest.max(along_x).max(along_y);
    }
    // As `mip_level_of_span()`, but a span past the coarsest level reads that level.
    let level = log2(longest) - 0.5;
    let count = mip_level_count(texture.width, texture.height);
    if level.is_nan() || level <= 0.0 {
        0
    } else if level >= f64::from(count) {
        count
    } else {
        level.ceil() as u32
    }
}

fn has_perspective(target_to_texel: &Matrix3) -> bool {
    target_to_texel[2][0] != 0.0 || target_to_texel[2][1] != 0.0
}

/// The number of mip levels below the base level of a texture: the base level halves, rounded down, until its longer
/// side is 1.
pub(crate) fn mip_level_count(width: u32, height: u32) -> u32 {
    width.max(height).max(1).ilog2()
}

/// Returns the first mip level to read and the weight of the level after it, or None if the draw reads only the base
/// level. This is the choice of Skia's CPU raster backend: one level for the whole draw, from the longer of the two
/// distances in texels that one pixel spans along x and along y, half a level finer than log2 of that distance. Under a
/// transform with perspective, these distances change over the draw, and the shader chooses for each pixel, see
/// footprint_color() in images.wgsl.
fn mip_level(target_to_texel: &Matrix3, texture: SourceTexture) -> Option<(u32, f32)> {
    let m = target_to_texel;
    if has_perspective(m) || m[2][2] == 0.0 {
        return None;
    }
    let w = m[2][2];
    let span_x = hypot(m[0][0] / w, m[1][0] / w);
    let span_y = hypot(m[0][1] / w, m[1][1] / w);
    mip_level_of_span(span_x.max(span_y), texture.width, texture.height)
}

/// As `mip_level()`, from the longer of the two distances in texels that one pixel spans, for a texture of the size.
pub(crate) fn mip_level_of_span(span: f64, width: u32, height: u32) -> Option<(u32, f32)> {
    let level = log2(span) - 0.5;
    if level.is_nan() || level <= 0.0 || level.is_infinite() {
        return None;
    }
    let first = level.floor();
    let count = f64::from(mip_level_count(width, height));
    if first > count {
        // Skia has no level this coarse, and reads the base level.
        return None;
    }
    let weight = if first == count { 0.0 } else { level - first };
    Some((first as u32, weight as f32))
}

fn to_f64(rect: Rect) -> [f64; 4] {
    let x = f64::from(rect.x);
    let y = f64::from(rect.y);
    [x, y, x + f64::from(rect.width), y + f64::from(rect.height)]
}

/// The intersection of two rects given as edges, or None if it is empty.
fn intersection(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let rect = [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])];
    (rect[0] < rect[2] && rect[1] < rect[3]).then_some(rect)
}
