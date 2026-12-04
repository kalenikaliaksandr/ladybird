/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The class of each call of the GPU painter. gpu_painter.rs tells what the painter does with each class:
//!
//! 1. State: the matrix, the clip and queries. The painter keeps the save stack itself, see canvas_state.rs.
//! 2. Native leaf: a draw that the GPU does as Skia does, up to the antialiasing of edges that are not on whole pixels.
//! 3. Self-contained fallback: Skia draws it into the transparent scratch, and the scratch is cut into the target later.
//! 4. Destination-reading fallback: Skia draws it over the pixels of the target, which are read back first.
//! 5. Native layer: a layer, a mask or an isolated group, with an opacity, a blend mode, a filter or a backdrop filter.
//!    The GPU draws its content into a texture of its own, or draws the backdrop filter in place. The raster of a tile
//!    is of this class too: a painter of the GPU paints it into a surface of its own.
//!
//! A call that can be native falls back to class 3 or 4 where the state of the canvas does not let the GPU draw it.
//! To make a draw native, give it `Class::NativeLeaf` here and draw it in `GpuPainter::native_draw()`.

use crate::surfaces::painter_calls::Call;
use libcompositing_rust::display_list::commands::{
    DisplayListCommandType, DrawGlyphRun, DrawRepeatedDecodedImageFrame, DrawRepeatedTile, DrawScaledDecodedImageFrame,
    FillPath, PaintConicGradient, PaintLinearGradient, PaintRadialGradient, ReplayLayer,
    command_bounding_rect_computed_from_payload,
};
use libgfx_rust::{CompositingAndBlendingOperator, FloatRect};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Class {
    /// Class 1.
    State,
    /// Class 2 where the canvas lets the GPU draw it, else the fallback.
    NativeLeaf(Fallback),
    /// Class 5 where the canvas and the effects of the layer let the GPU draw it, else a range of the fallback.
    NativeLayer(Fallback),
    /// Class 3 or 4.
    Fallback(Fallback),
    /// A call that is only right inside a range that an earlier call opened, where the class of the range holds, or
    /// inside a mask or a group that the GPU draws, which the call goes on with.
    InsideRange,
}

/// What a call is where Skia draws it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fallback {
    /// Class 3. What Skia draws lies within the bound.
    SelfContained(Bound),
    /// Class 4. What Skia changes lies within `writes`. With `reads_around`, it also reads pixels outside of that, as
    /// a backdrop filter does.
    ReadsDestination { writes: Bound, reads_around: bool },
}

/// Where a call draws, in pixels of the target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bound {
    /// It draws nothing into the target.
    Nothing,
    /// Within the clip.
    Clip,
    /// Within the clip that the call itself sets.
    ClipAfterCall,
    /// Within the clip, and within this rect under the matrix of the canvas, grown for antialiasing.
    Local(FloatRect),
}

const READS_DESTINATION_IN_CLIP: Fallback = Fallback::ReadsDestination {
    writes: Bound::Clip,
    reads_around: false,
};

/// The table. A call that it does not name reads the destination, which is always right.
pub fn class_of(call: &Call<'_>) -> Class {
    match *call {
        Call::CanvasMatrix
        | Call::SetMatrix(_)
        | Call::WouldBeFullyClippedByPainter(_)
        | Call::DeviceClipBounds
        | Call::PushClip(_)
        | Call::PushClipPath { .. }
        | Call::PushClipPathBytes { .. }
        | Call::PushDeviceSpacePlaneClip(_)
        | Call::PushTransform(_)
        | Call::Pop => Class::State,

        Call::FillRect(fill) => {
            let bound = Bound::Local(fill.rect.to_float());
            if is_source_over(fill.compositing_and_blending_operator) {
                Class::NativeLeaf(Fallback::SelfContained(bound))
            } else {
                // Skia blends with what lies below, so where Skia draws it, it reads the destination.
                Class::NativeLeaf(Fallback::ReadsDestination {
                    writes: bound,
                    reads_around: false,
                })
            }
        }
        Call::FillRectWithRoundedCorners(fill) => {
            Class::NativeLeaf(Fallback::SelfContained(Bound::Local(fill.rect.to_float())))
        }
        Call::DrawSurface(draw) => {
            Class::NativeLeaf(Fallback::SelfContained(Bound::Local(draw.target_rect.to_float())))
        }
        Call::DrawCompositedContext(draw) => Class::NativeLeaf(Fallback::SelfContained(Bound::Local(draw.dst_rect))),
        Call::PaintScrollbar(scrollbar) => {
            // The outline of the thumb is a stroke of one pixel, half of which lies outside the thumb.
            let bound = scrollbar.gutter_rect.united(scrollbar.thumb_rect.inflated(2.0, 2.0));
            Class::NativeLeaf(Fallback::SelfContained(Bound::Local(bound)))
        }
        Call::PlayCommand { command_type, .. } => class_of_command(call, command_type),

        Call::PushLayer(layer) => Class::NativeLayer(layer_fallback(layer)),
        Call::PushMask {
            backdrop: Some(backdrop),
            ..
        } if backdrop.backdrop_filter_bytes_size != 0 => Class::NativeLayer(Fallback::ReadsDestination {
            writes: Bound::Clip,
            reads_around: true,
        }),
        Call::PushMask { .. } => Class::NativeLayer(Fallback::SelfContained(Bound::ClipAfterCall)),
        Call::BeginIsolatedGroup(group) if is_source_over(group.compositing_and_blending_operator) => {
            Class::NativeLayer(Fallback::SelfContained(Bound::ClipAfterCall))
        }
        Call::BeginIsolatedGroup(_) => Class::NativeLayer(READS_DESTINATION_IN_CLIP),
        // The records of the tile go into a raster of its own, which a painter of the GPU paints, see tile_rasters.rs.
        // The command that comes next draws that raster.
        Call::BeginTileRaster(_) => Class::NativeLayer(Fallback::SelfContained(Bound::Nothing)),
        // The painter replays the records of the image in place, clipped to its rect, as levels of its save stack.
        Call::BeginVectorImage { .. } | Call::EndVectorImage => Class::State,

        Call::BeginMaskContent(_)
        | Call::PopMask
        | Call::BeginIsolatedGroupMask(_)
        | Call::EndIsolatedGroupMask
        | Call::EndIsolatedGroup
        | Call::EndTileRaster => Class::InsideRange,
    }
}

/// What a layer is where Skia draws it.
fn layer_fallback(layer: &ReplayLayer) -> Fallback {
    if layer.backdrop_filter_bytes_size != 0 {
        // A backdrop filter, such as a blur, reads pixels around where it writes.
        Fallback::ReadsDestination {
            writes: Bound::Clip,
            reads_around: true,
        }
    } else if !is_source_over(layer.blend_mode) {
        READS_DESTINATION_IN_CLIP
    } else {
        // A filter can draw past the bounds of the content, as a blur does.
        Fallback::SelfContained(Bound::Clip)
    }
}

fn class_of_command(call: &Call<'_>, command_type: DisplayListCommandType) -> Class {
    use DisplayListCommandType as T;
    let bound = command_bound(call);
    let self_contained = Class::Fallback(Fallback::SelfContained(bound));
    let reads_destination = Class::Fallback(Fallback::ReadsDestination {
        writes: bound,
        reads_around: false,
    });
    let by_operator = |operator| {
        if is_source_over(operator) {
            self_contained
        } else {
            reads_destination
        }
    };
    // The GPU tries these itself. Where it cannot draw one, the call has the class that it has without the GPU.
    let native = |class| match class {
        Class::Fallback(fallback) => Class::NativeLeaf(fallback),
        class => class,
    };
    match command_type {
        // Where Skia draws them, glyph runs are gray, as the shadow draws no LCD text, so they draw with source-over.
        T::PaintCaret | T::DrawGlyphRun => Class::NativeLeaf(Fallback::SelfContained(bound)),
        // These draw with source-over, and so do text shadows, which are gray.
        T::DrawCanvas
        | T::DrawTiledDecodedImageFrame
        | T::FillRoundedRectRing
        | T::StrokePath
        | T::DrawEllipse
        | T::DrawLine
        | T::DrawRect
        | T::PaintOuterBoxShadow
        | T::PaintInnerBoxShadow
        | T::PaintPathBoxShadow
        | T::PaintTextShadow
        | T::DrawVideoFrame => Class::NativeLeaf(Fallback::SelfContained(bound)),
        // The layer of the effect draws the backdrop filter. The command draws nothing.
        T::BackdropFilterRegion => Class::NativeLeaf(Fallback::SelfContained(Bound::Nothing)),
        T::FillPath => native(by_operator(
            call.command::<FillPath>().map(|c| c.compositing_and_blending_operator),
        )),
        T::PaintLinearGradient => native(by_operator(
            call.command::<PaintLinearGradient>()
                .map(|c| c.compositing_and_blending_operator),
        )),
        T::PaintRadialGradient => native(by_operator(
            call.command::<PaintRadialGradient>()
                .map(|c| c.compositing_and_blending_operator),
        )),
        T::PaintConicGradient => native(by_operator(
            call.command::<PaintConicGradient>()
                .map(|c| c.compositing_and_blending_operator),
        )),
        T::DrawRepeatedTile => native(by_operator(
            call.command::<DrawRepeatedTile>()
                .map(|c| c.compositing_and_blending_operator),
        )),
        // With a backdrop color, the image is blended with that color, and the result is drawn with source-over.
        T::DrawScaledDecodedImageFrame => native(by_operator(call.command::<DrawScaledDecodedImageFrame>().map(|c| {
            if c.isolated_backdrop_color.has_value {
                CompositingAndBlendingOperator::Normal
            } else {
                c.compositing_and_blending_operator
            }
        }))),
        T::DrawRepeatedDecodedImageFrame => {
            native(by_operator(call.command::<DrawRepeatedDecodedImageFrame>().map(|c| {
                if c.isolated_backdrop_color.has_value {
                    CompositingAndBlendingOperator::Normal
                } else {
                    c.compositing_and_blending_operator
                }
            })))
        }
        _ => reads_destination,
    }
}

/// Where a `play_command` call draws. Skia fills the whole clip for an image repeated by a shader, so its bound is the
/// clip, which the replay sets to the rect of the command.
fn command_bound(call: &Call<'_>) -> Bound {
    let Call::PlayCommand { command_type, .. } = *call else {
        return Bound::Clip;
    };
    match command_type {
        DisplayListCommandType::BackdropFilterRegion => Bound::Nothing,
        DisplayListCommandType::DrawRepeatedTile | DisplayListCommandType::DrawRepeatedDecodedImageFrame => Bound::Clip,
        // CoreText draws the bitmaps of the color glyphs of an installed font, as emoji, lower than the bounds of the
        // glyphs say, but within the line box of the run, and up to a few pixels past its ends.
        DisplayListCommandType::DrawGlyphRun => call.command::<DrawGlyphRun>().map_or(Bound::Clip, |run| {
            let line_box = run.rect;
            let bound = run.glyph_bounding_rect.united(line_box.inflated(line_box.height, 0));
            Bound::Local(bound.to_float())
        }),
        _ => call
            .command_bytes()
            .and_then(|bytes| command_bounding_rect_computed_from_payload(command_type, bytes))
            .map_or(Bound::Clip, |rect| Bound::Local(rect.to_float())),
    }
}

fn is_source_over(operator: impl Into<Option<CompositingAndBlendingOperator>>) -> bool {
    matches!(
        operator.into(),
        Some(CompositingAndBlendingOperator::Normal | CompositingAndBlendingOperator::SourceOver)
    )
}
