/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Which fields of a command say where in its space it draws, as opposed to sizes, offsets and places in an image.

use super::builder::PendingInlineClip;
use super::commands::*;
use crate::painting::visual_context::space_origin::HoldsPositions;
use libgfx_rust::IntPoint;

impl HoldsPositions for PendingInlineClip {
    fn move_by(&mut self, offset: IntPoint) {
        *self = self.translated(offset.x as f32, offset.y as f32);
    }
}

impl HoldsPositions for DisplayListPaintStyle {
    // Points of a gradient and tiles of a pattern are placed through its transform.
    fn move_by(&mut self, offset: IntPoint) {
        let transform = match self.paint_style_type {
            DisplayListPaintStyleType::None => return,
            DisplayListPaintStyleType::LinearGradient | DisplayListPaintStyleType::RadialGradient => {
                &mut self.gradient.gradient_transform
            }
            DisplayListPaintStyleType::Pattern => &mut self.pattern_transform,
        };
        let mut moved = transform.get().unwrap_or_default();
        moved.values[4] += offset.x as f32;
        moved.values[5] += offset.y as f32;
        *transform = OptionalAffineTransform::some(moved);
    }
}

macro_rules! positions_of_commands {
    ($($command:ident { $($field:ident),+ })+) => {
        $(impl HoldsPositions for $command {
            fn move_by(&mut self, offset: IntPoint) {
                $(self.$field.move_by(offset);)+
            }
        })+
    };
}

positions_of_commands! {
    DrawGlyphRun { rect, glyph_bounding_rect, translation }
    FillRect { rect }
    PaintCaret { rect }
    DrawScaledDecodedImageFrame { dst_rect }
    DrawRepeatedDecodedImageFrame { dst_rect, clip_rect }
    DrawRepeatedTile { dst_rect, clip_rect }
    DrawTiledDecodedImageFrame { tile_rect, clip_rect }
    DrawCompositedContext { dst_rect }
    DrawCanvas { dst_rect }
    DrawVideoFrame { dst_rect }
    PaintLinearGradient { gradient_rect }
    PaintRadialGradient { rect }
    PaintConicGradient { rect }
    PaintOuterBoxShadow { device_content_rect, shadow_rect }
    PaintInnerBoxShadow { device_content_rect, outer_shadow_rect, inner_shadow_rect }
    PaintPathBoxShadow { shape_path_bounding_rect }
    PaintTextShadow { shadows_bounding_rect, rect, translation }
    FillRectWithRoundedCorners { rect }
    FillRoundedRectRing { rect }
    FillPath { path_bounding_rect, paint_style }
    StrokePath { path_bounding_rect, paint_style }
    DrawEllipse { rect }
    DrawLine { from, to }
    BackdropFilterRegion { rect }
    DrawRect { rect }
    PaintVectorImage { rect }
    DrawIsolatedGroup { clip_rect }
    DeclareMaskContent { rect }
    CompositorWheelHitTestTarget { rect }
    CompositorWheelHitTestTargetWithCornerRadii { rect }
    CompositorMainThreadWheelEventRegion { rect }
    CompositorScrollbar { thumb_rect, track_rect, expanded_gutter_rect, expanded_thumb_rect }
    CompositorBlockingWheelEventRegion { rect }
    PaintScrollBar { gutter_rect, thumb_rect, track_rect, expanded_gutter_rect }
    CompositorNestedContextWheelRegion { rect }
}
