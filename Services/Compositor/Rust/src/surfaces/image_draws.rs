/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The image draws of the GPU painter, and the geometry of each image command as the Skia player draws it, see
//! `play_command()` in DisplayListPlayerSkia.cpp:
//!
//! - DrawScaledDecodedImageFrame: Skia draws an image rect with antialiasing, from the source rect with the strict
//!   constraint, or from the whole image with the fast constraint where the command has no source rect.
//! - DrawRepeatedDecodedImageFrame: Skia fills the whole clip with an image shader. The shader puts one copy of the
//!   image at the destination rect, and repeats it on each axis that repeats. The rest is transparent.
//! - DrawTiledDecodedImageFrame: Skia draws the source rect into a raster of one tile, and repeats the raster with a
//!   shader. Where the copies land on whole pixels at whole steps, each pixel of the raster lands on one pixel of the
//!   target, and the shader reads it as it is. Then one draw of each copy from the source rect with the strict
//!   constraint gives the same pixels. Elsewhere, Skia filters the pixels twice, which the GPU does not.
//! - DrawCanvas: Skia draws an image rect of the whole canvas with antialiasing and the strict constraint.
//!
//! The painter draws the surfaces of the Compositor as images too, where the matrix does more than scale by positive
//! factors and translate, see `draw_tile_image_rect()` and `draw_composited_context()` in the Skia player:
//!
//! - draw_surface, with filtering: Skia fills the pixels whose centers lie inside the target rect, without
//!   antialiasing, and filters bilinearly from any texel of the surface (the fast constraint). The tiles of one layer
//!   share their edges, so each pixel along a seam belongs to one tile, and the filter of a tile reads the texels past
//!   its source rect from the border of its surface, which holds the pixels of the next tile.
//! - draw_composited_context: Skia draws an image rect with antialiasing and the strict constraint, as for DrawCanvas.
//!
//! Under rotation, skew and perspective, with the filter of the command, the inside of these draws was measured within
//! one level of Skia's, but for a few translucent pixels that differ by two. Skia picks the same mip level under
//! rotation, and reads the base level under perspective, as the renderer does.
//!
//! Skia and the GPU find the place that a pixel samples in floats, which round apart. A filter hides that, but a draw
//! without filtering can pick another texel where two texels meet. So such a draw is only made where each pixel samples
//! the center of a texel.

use crate::raster_host::FfiCanvasState;
use crate::surfaces::gpu_painter::LeafFallback;
use compositor_renderer::{BlendMode, Draw, Filter, Rect, SourceConstraint, Texture, Tiling, Transform};
use libcompositing_rust::display_list::commands::DrawTiledDecodedImageFrame;
use libgfx_rust::{CompositingAndBlendingOperator, FloatMatrix4x4, FloatRect, IntRect, ScalingMode};

/// The most copies that one tiled image draws on the GPU. Above that, Skia draws it.
const MOST_TILE_COPIES: i64 = 1024;

/// How far from a whole pixel a place can be and still count as one. Skia reads the raster of a tile one to one then.
const WHOLE_PIXEL_TOLERANCE: f64 = 1.0 / 1024.0;

/// The largest raster of a tile that Skia makes at the scale of the target, in pixels. A larger one is made smaller.
const LARGEST_TILE_RASTER_AREA: f32 = 2048.0 * 2048.0;

/// One draw of the renderer from an image, which holds the texture that it reads.
#[derive(Clone)]
pub struct ImageDraw {
    pub texture: Texture,
    pub shape: ImageShape,
    pub transform: Transform,
    pub filter: Filter,
    pub antialias: bool,
    pub blend_mode: BlendMode,
}

#[derive(Clone, Copy)]
pub enum ImageShape {
    /// `Draw::DrawImage`.
    Rect {
        source: Rect,
        destination: Rect,
        constraint: SourceConstraint,
    },
    /// `Draw::DrawImageRepeated`.
    Repeated { source: Rect, tiling: Tiling, area: Rect },
}

impl ImageDraw {
    pub fn as_draw(&self) -> Draw<'_> {
        match self.shape {
            ImageShape::Rect {
                source,
                destination,
                constraint,
            } => Draw::DrawImage {
                texture: &self.texture,
                source,
                destination,
                transform: self.transform,
                filter: self.filter,
                constraint,
                antialias: self.antialias,
                clip: None,
                opacity: 1.0,
                blend_mode: self.blend_mode,
            },
            ImageShape::Repeated { source, tiling, area } => Draw::DrawImageRepeated {
                texture: &self.texture,
                source,
                tiling,
                area,
                transform: self.transform,
                filter: self.filter,
                antialias: self.antialias,
                clip: None,
                blend_mode: self.blend_mode,
            },
        }
    }

    /// The rect that the draw fills, in local space, before the clip. A source that reaches past the texture is cut to
    /// it, and the destination with it, as the renderer and Skia do.
    pub fn local_rect(&self) -> Option<Rect> {
        let (source, destination) = match self.shape {
            ImageShape::Rect {
                source, destination, ..
            } => (source, destination),
            ImageShape::Repeated { area, .. } => return Some(area),
        };
        let edges = |rect: Rect| [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height].map(f64::from);
        let [left, top, right, bottom] = edges(source);
        let (width, height) = (f64::from(self.texture.width()), f64::from(self.texture.height()));
        let cut = [left.max(0.0), top.max(0.0), right.min(width), bottom.min(height)];
        if !(cut[0] < cut[2] && cut[1] < cut[3]) || !(right > left && bottom > top) {
            return None;
        }
        let [x, y, ..] = edges(destination);
        let scale_x = f64::from(destination.width) / (right - left);
        let scale_y = f64::from(destination.height) / (bottom - top);
        Some(Rect::new(
            (x + (cut[0] - left) * scale_x) as f32,
            (y + (cut[1] - top) * scale_y) as f32,
            ((cut[2] - cut[0]) * scale_x) as f32,
            ((cut[3] - cut[1]) * scale_y) as f32,
        ))
    }

    /// Whether every pixel samples the center of a texel, as a draw of whole texels at their own size at whole pixels
    /// of the target does. Skia picks the texel to the left of a place where two texels meet, and the floats of Skia
    /// and of the GPU can put a place on either side of it, so a draw without filtering only matches Skia there.
    pub fn samples_texel_centers(&self) -> bool {
        let whole = |rect: Rect| {
            [rect.x, rect.y, rect.width, rect.height]
                .iter()
                .all(|value| value.fract() == 0.0)
        };
        let (source, destination) = match self.shape {
            ImageShape::Rect {
                source, destination, ..
            } => (source, destination),
            ImageShape::Repeated { source, tiling, .. } => (source, tiling.tile),
        };
        self.transform == Transform::IDENTITY
            && whole(source)
            && whole(destination)
            && source.width == destination.width
            && source.height == destination.height
    }

    /// What the check against Skia logs of the draw.
    pub fn describe(&self) -> String {
        let shape = match self.shape {
            ImageShape::Rect {
                source,
                destination,
                constraint,
            } => format!("rect {source:?} to {destination:?} {constraint:?}"),
            ImageShape::Repeated { source, tiling, area } => format!("repeated {source:?} {tiling:?} in {area:?}"),
        };
        format!(
            "[{shape} of a {}x{} {:?} texture, {:?}, antialias {}, {:?}, matrix {:?}]",
            self.texture.width(),
            self.texture.height(),
            self.texture.alpha_type(),
            self.filter,
            self.antialias,
            self.blend_mode,
            self.transform.elements,
        )
    }
}

/// The filter of the renderer that samples as Skia samples for the scaling mode, see `to_skia_sampling_options()`.
pub fn filter_of(scaling_mode: ScalingMode) -> Filter {
    match scaling_mode {
        ScalingMode::None | ScalingMode::NearestNeighbor => Filter::Nearest,
        ScalingMode::Bilinear => Filter::Bilinear,
        ScalingMode::BilinearMipmap => Filter::BilinearMipmap,
    }
}

/// The blend mode of the renderer that blends as the operator of an image command does in Skia.
pub(super) fn blend_mode_of(operator: CompositingAndBlendingOperator) -> Result<BlendMode, LeafFallback> {
    match operator {
        CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver => {
            Ok(BlendMode::SourceOver)
        }
        CompositingAndBlendingOperator::Copy => Ok(BlendMode::Source),
        _ => Err(LeafFallback::ImageOperator),
    }
}

/// The draw of `source_rect` of a surface into `target_rect`, with filtering, under the transform, as
/// `draw_tile_image_rect()` draws it, see the module comment.
pub fn filtered_surface(
    texture: Texture,
    source_rect: IntRect,
    target_rect: IntRect,
    transform: Transform,
) -> ImageDraw {
    let rect = |rect: IntRect| Rect::new(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32);
    ImageDraw {
        texture,
        shape: ImageShape::Rect {
            source: rect(source_rect),
            destination: rect(target_rect),
            constraint: SourceConstraint::Fast,
        },
        transform,
        filter: Filter::Bilinear,
        antialias: false,
        blend_mode: BlendMode::SourceOver,
    }
}

/// The matrix of a canvas that only scales and translates.
pub fn scale_translate_transform(state: &FfiCanvasState) -> Transform {
    let mut transform = Transform::translation(state.translate_x, state.translate_y);
    transform.elements[0][0] = state.scale_x;
    transform.elements[1][1] = state.scale_y;
    transform
}

/// Whether a rect drawn under a matrix that only scales and translates lands outside the clip.
pub fn is_outside_clip(state: &FfiCanvasState, rect: FloatRect, clip: IntRect) -> bool {
    let x0 = f64::from(rect.x) * f64::from(state.scale_x) + f64::from(state.translate_x);
    let x1 = f64::from(rect.x + rect.width) * f64::from(state.scale_x) + f64::from(state.translate_x);
    let y0 = f64::from(rect.y) * f64::from(state.scale_y) + f64::from(state.translate_y);
    let y1 = f64::from(rect.y + rect.height) * f64::from(state.scale_y) + f64::from(state.translate_y);
    // One pixel of margin keeps the antialiased edges.
    x0.max(x1) < f64::from(clip.x) - 1.0
        || x0.min(x1) > f64::from(clip.right()) + 1.0
        || y0.max(y1) < f64::from(clip.y) - 1.0
        || y0.min(y1) > f64::from(clip.bottom()) + 1.0
}

/// A rect in pixels of the target, under a matrix that only scales by positive factors and translates, mapped in
/// floats as Skia maps it: `SkMatrix::mapRect()`.
pub fn map_to_pixels(state: &FfiCanvasState, rect: FloatRect) -> Rect {
    let left = rect.x * state.scale_x + state.translate_x;
    let top = rect.y * state.scale_y + state.translate_y;
    let right = (rect.x + rect.width) * state.scale_x + state.translate_x;
    let bottom = (rect.y + rect.height) * state.scale_y + state.translate_y;
    Rect::new(left, top, right - left, bottom - top)
}

/// The rect in local space that covers the pixels of `clip` and a pixel around them under the matrix: the bounds of the
/// corners mapped back. None where a corner maps back to nothing in front of the viewer, or where a part of the bounds
/// lies behind the viewer.
pub fn local_area_of_clip(matrix: &FloatMatrix4x4, clip: IntRect) -> Option<Rect> {
    let m = matrix.elements.map(|row| row.map(f64::from));
    // The map of points with z = 0, as rows of a 3x3 matrix.
    let forward = [
        [m[0][0], m[0][1], m[0][3]],
        [m[1][0], m[1][1], m[1][3]],
        [m[3][0], m[3][1], m[3][3]],
    ];
    let cofactor = |row: usize, column: usize| {
        let (r0, r1) = ((row + 1) % 3, (row + 2) % 3);
        let (c0, c1) = ((column + 1) % 3, (column + 2) % 3);
        forward[r0][c0] * forward[r1][c1] - forward[r0][c1] * forward[r1][c0]
    };
    let determinant: f64 = (0..3).map(|column| forward[0][column] * cofactor(0, column)).sum();
    if determinant == 0.0 || !determinant.is_finite() {
        return None;
    }
    let apply = |m: &[[f64; 3]; 3], x: f64, y: f64| m.map(|row| row[0] * x + row[1] * y + row[2]);
    let backward: [[f64; 3]; 3] =
        std::array::from_fn(|row| std::array::from_fn(|column| cofactor(column, row) / determinant));
    let (left, top) = (f64::from(clip.x) - 1.0, f64::from(clip.y) - 1.0);
    let (right, bottom) = (f64::from(clip.right()) + 1.0, f64::from(clip.bottom()) + 1.0);
    let mut bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
        let [x, y, w] = apply(&backward, x, y);
        if w.is_nan() || w <= 0.0 {
            return None;
        }
        bounds = [
            bounds[0].min(x / w),
            bounds[1].min(y / w),
            bounds[2].max(x / w),
            bounds[3].max(y / w),
        ];
    }
    // The map of w is a plane, so the bounds are in front of the viewer where their corners are.
    let in_front = [
        (bounds[0], bounds[1]),
        (bounds[2], bounds[1]),
        (bounds[0], bounds[3]),
        (bounds[2], bounds[3]),
    ]
    .iter()
    .all(|(x, y)| apply(&forward, *x, *y)[2] > 0.0);
    let area = Rect::new(
        bounds[0] as f32,
        bounds[1] as f32,
        (bounds[2] - bounds[0]) as f32,
        (bounds[3] - bounds[1]) as f32,
    );
    let finite = [area.x, area.y, area.width, area.height]
        .iter()
        .all(|value| value.is_finite());
    (in_front && finite).then_some(area)
}

/// The copy of a repeated tile that is nearest to the origin of the target, on each axis that repeats. The GPU finds the
/// texel of a pixel from its distance to the tile in floats, which round apart for two tiles of the same copies. So
/// commands that draw the same copies from other tiles, as for other clips, draw the same pixels.
pub fn first_copy_from_origin(tile: Rect, repeat_x: bool, repeat_y: bool) -> Rect {
    let first = |start: f32, step: f32, repeats: bool| {
        let (start, step) = (f64::from(start), f64::from(step));
        if !repeats || step <= 0.0 {
            return start as f32;
        }
        (start - (start / step).floor() * step) as f32
    };
    Rect::new(
        first(tile.x, tile.width, repeat_x),
        first(tile.y, tile.height, repeat_y),
        tile.width,
        tile.height,
    )
}

/// Where the copies of a tiled image land on the target, all on whole pixels.
pub struct TileCopies {
    /// The pixels that the copies are drawn within: the pattern of the command on the target, and the clip.
    pub scissor: IntRect,
    /// The first copy that lies within the scissor, the distance from one copy to the next, and the size of a copy, in
    /// pixels of the target.
    pub first: (i64, i64),
    pub step: (i64, i64),
    pub size: (i64, i64),
    pub count: (i64, i64),
}

impl TileCopies {
    /// The rect of each copy, in pixels of the target.
    pub fn rects(&self) -> impl Iterator<Item = Rect> + '_ {
        (0..self.count.1).flat_map(move |row| {
            (0..self.count.0).map(move |column| {
                Rect::new(
                    (self.first.0 + column * self.step.0) as f32,
                    (self.first.1 + row * self.step.1) as f32,
                    self.size.0 as f32,
                    self.size.1 as f32,
                )
            })
        })
    }
}

/// One axis of a tiled image, see `tile_copies()`.
struct TileAxis {
    tile_start: f32,
    tile_length: f32,
    source_length: f32,
    step: f32,
    count: Option<u32>,
    clip_start: i32,
    clip_end: i32,
    scale: f32,
    translate: f32,
}

/// One axis of the copies: the place of the first copy, the step and the length, and the pattern, in pixels.
struct AxisCopies {
    origin: i64,
    step: i64,
    length: i64,
    pattern: (i64, i64),
    single: bool,
}

/// Where the copies of a tiled image land, where Skia reads its raster of a tile one to one, see the module comment.
/// None where nothing is drawn.
pub(super) fn tile_copies(
    command: &DrawTiledDecodedImageFrame,
    state: &FfiCanvasState,
    clip: IntRect,
) -> Result<Option<TileCopies>, LeafFallback> {
    if !(state.scale_x > 0.0 && state.scale_y > 0.0) {
        return Err(LeafFallback::Matrix);
    }
    let axis = |vertical: bool| {
        let pick = |x: f32, y: f32| if vertical { y } else { x };
        TileAxis {
            tile_start: pick(command.tile_rect.x, command.tile_rect.y),
            tile_length: pick(command.tile_rect.width, command.tile_rect.height),
            source_length: pick(command.src_rect.width, command.src_rect.height),
            step: pick(command.tile_step.width, command.tile_step.height),
            count: if vertical {
                command.tile_count_y.get()
            } else {
                command.tile_count_x.get()
            },
            clip_start: if vertical {
                command.clip_rect.y
            } else {
                command.clip_rect.x
            },
            clip_end: if vertical {
                command.clip_rect.bottom()
            } else {
                command.clip_rect.right()
            },
            scale: pick(state.scale_x, state.scale_y),
            translate: pick(state.translate_x, state.translate_y),
        }
    };
    let (horizontal, vertical) = (axis(false), axis(true));
    // The size of the raster of a tile, as Skia finds it in floats: SkPictureShader::CachedImageInfo::Make().
    let raster_length = |axis: &TileAxis| {
        let scale = axis.tile_length / axis.source_length;
        let bounds = axis.step / scale;
        (axis.scale * scale).abs() * bounds
    };
    let raster = (raster_length(&horizontal), raster_length(&vertical));
    if !(raster.0 > 0.0 && raster.1 > 0.0) || raster.0 * raster.1 > LARGEST_TILE_RASTER_AREA {
        return Err(LeafFallback::ImageFractionalTiles);
    }
    let x = axis_copies(&horizontal, raster.0.ceil())?;
    let y = axis_copies(&vertical, raster.1.ceil())?;
    let pattern = IntRect::new(
        x.pattern.0 as i32,
        y.pattern.0 as i32,
        (x.pattern.1 - x.pattern.0) as i32,
        (y.pattern.1 - y.pattern.0) as i32,
    );
    let scissor = pattern.intersected(clip);
    if scissor.is_empty() {
        return Ok(None);
    }
    // The copies whose pixels lie within the scissor.
    let range = |axis: &AxisCopies, start: i32, end: i32| {
        if axis.single {
            let inside = axis.origin < i64::from(end) && axis.origin + axis.length > i64::from(start);
            return (axis.origin, i64::from(inside));
        }
        let first = (i64::from(start) - axis.origin - axis.length).div_euclid(axis.step) + 1;
        let last = (i64::from(end) - 1 - axis.origin).div_euclid(axis.step);
        (axis.origin + first * axis.step, (last - first + 1).max(0))
    };
    let (first_x, columns) = range(&x, scissor.x, scissor.right());
    let (first_y, rows) = range(&y, scissor.y, scissor.bottom());
    if columns == 0 || rows == 0 {
        return Ok(None);
    }
    if columns.saturating_mul(rows) > MOST_TILE_COPIES {
        return Err(LeafFallback::ImageTileCount);
    }
    Ok(Some(TileCopies {
        scissor,
        first: (first_x, first_y),
        step: (x.step, y.step),
        size: (x.length, y.length),
        count: (columns, rows),
    }))
}

/// One axis of the copies of a tiled image, where every place is on a whole pixel and the raster of a tile has one
/// pixel for each pixel of the target. `raster_pixels` is the length of that raster, as Skia rounds it.
fn axis_copies(axis: &TileAxis, raster_pixels: f32) -> Result<AxisCopies, LeafFallback> {
    let whole = |value: f64| {
        let rounded = value.round();
        ((value - rounded).abs() <= WHOLE_PIXEL_TOLERANCE && rounded.abs() < 1e9).then_some(rounded as i64)
    };
    let scale = f64::from(axis.scale);
    let fractional = LeafFallback::ImageFractionalTiles;
    // NB: Skia adds the translation of the canvas to the place of the tile in floats: SkMatrix::setConcat().
    let origin = whole(f64::from(axis.scale * axis.tile_start + axis.translate)).ok_or(fractional)?;
    let step = whole(scale * f64::from(axis.step)).ok_or(fractional)?;
    let length = whole(scale * f64::from(axis.tile_length)).ok_or(fractional)?;
    // A raster of another size than the step is scaled, and a tile longer than the step is cut.
    if step != i64::from(raster_pixels as i32) || step <= 0 || length <= 0 || length > step {
        return Err(fractional);
    }
    let clip_start = whole(scale * f64::from(axis.clip_start) + f64::from(axis.translate)).ok_or(fractional)?;
    let clip_end = whole(scale * f64::from(axis.clip_end) + f64::from(axis.translate)).ok_or(fractional)?;
    // The copies fill the pattern, which is the clip rect of the command on an axis without a count of tiles.
    let single = axis.count == Some(1);
    let pattern = match axis.count {
        Some(count) => (
            origin.max(clip_start),
            (origin + (i64::from(count) - 1) * step + length).min(clip_end),
        ),
        None => (clip_start, clip_end),
    };
    if pattern.1 - pattern.0 > i64::from(i32::MAX / 2) || pattern.0.abs() > i64::from(i32::MAX / 4) {
        return Err(fractional);
    }
    Ok(AxisCopies {
        origin,
        step,
        length,
        pattern: (pattern.0, pattern.1.max(pattern.0)),
        single,
    })
}
