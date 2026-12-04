/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The class of each call of the GPU painter. gpu_painter.rs tells what the painter does with each class:
//!
//! 1. State: the matrix, the clip and queries. The painter keeps the save stack itself, see canvas_state.rs.
//! 2. Native leaf: a draw that the GPU does as Skia does, up to the antialiasing of edges that are not on whole pixels.
//! 3. Native layer: a layer, a mask or an isolated group, with an opacity, a blend mode, a filter or a backdrop filter.
//!    The GPU draws its content into a texture of its own, or draws the backdrop filter in place. The raster of a tile
//!    is of this class too: a painter of the GPU paints it into a surface of its own.
//! 4. A call that goes on with a mask, a group or the raster of a tile that an earlier call opened.
//! 5. A call that the GPU does not draw, which gives the paint up.
//!
//! A native leaf or layer also gives the paint up where the state of the canvas does not let the GPU draw it. To make a
//! draw native, give it `Class::NativeLeaf` here and draw it in `GpuPainter::native_draw()`.

use crate::surfaces::painter_calls::Call;
use libcompositing_rust::display_list::commands::DisplayListCommandType;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Class 1.
    State,
    /// Class 2.
    NativeLeaf,
    /// Class 3.
    NativeLayer,
    /// Class 4.
    GoesOn,
    /// Class 5.
    NotNative,
}

/// The table. A call that it does not name is not native.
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
        // The painter replays the records of the image in place, clipped to its rect, as levels of its save stack.
        Call::BeginVectorImage { .. } | Call::EndVectorImage => Class::State,

        Call::FillRect(_)
        | Call::FillRectWithRoundedCorners(_)
        | Call::DrawSurface(_)
        | Call::DrawCompositedContext(_)
        | Call::PaintScrollbar(_) => Class::NativeLeaf,
        Call::PlayCommand { command_type, .. } => class_of_command(command_type),

        // The records of the tile go into a raster of their own, which a painter of the GPU paints, see tile_rasters.rs.
        // The command that comes next draws that raster.
        Call::PushLayer(_) | Call::PushMask { .. } | Call::BeginIsolatedGroup(_) | Call::BeginTileRaster(_) => {
            Class::NativeLayer
        }

        Call::BeginMaskContent(_)
        | Call::PopMask
        | Call::BeginIsolatedGroupMask(_)
        | Call::EndIsolatedGroupMask
        | Call::EndIsolatedGroup
        | Call::EndTileRaster => Class::GoesOn,
    }
}

fn class_of_command(command_type: DisplayListCommandType) -> Class {
    use DisplayListCommandType as T;
    match command_type {
        T::PaintCaret
        | T::DrawGlyphRun
        | T::DrawCanvas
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
        | T::DrawVideoFrame
        | T::FillPath
        | T::PaintLinearGradient
        | T::PaintRadialGradient
        | T::PaintConicGradient
        | T::DrawRepeatedTile
        | T::DrawScaledDecodedImageFrame
        | T::DrawRepeatedDecodedImageFrame => Class::NativeLeaf,
        // The layer of the effect draws the backdrop filter. The command draws nothing.
        T::BackdropFilterRegion => Class::NativeLeaf,
        _ => Class::NotNative,
    }
}
