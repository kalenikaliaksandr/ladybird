/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Layout, hit testing and the producers of a recording place everything in the coordinates of the page as it is laid
//! out. The nodes of the visual context tree and the records of a display list hold positions relative to the origin of
//! the space they are in instead, which a box with a transform puts at its own corner. So such a box moves with
//! everything in it by the position of its transform node alone.

use super::{SpatialData, SpatialNodeIndex, TransformDataRole, VISUAL_VIEWPORT_NODE_INDEX, VisualContextTree};
use libgfx_rust::{FloatPoint, FloatRect, IntPoint, IntRect};

/// Where the space of `spatial` has its origin, in device pixels of the layout.
pub(crate) fn origin_of_space(tree: &VisualContextTree, spatial: SpatialNodeIndex) -> IntPoint {
    let mut origin = IntPoint::default();
    let mut current = spatial;
    while current != VISUAL_VIEWPORT_NODE_INDEX {
        let node = &tree.spatial_nodes[current.0 as usize];
        match &node.data {
            // The user space of an SVG viewport is what its content is laid out in.
            SpatialData::Transform(transform) if transform.role == TransformDataRole::SvgViewportTransform => break,
            SpatialData::Transform(transform) => {
                origin.x += transform.position.x;
                origin.y += transform.position.y;
            }
            SpatialData::Dead => break,
            _ => {}
        }
        current = node.parent;
    }
    origin
}

pub(crate) trait HoldsPositions {
    fn move_by(&mut self, offset: IntPoint);
}

impl HoldsPositions for IntPoint {
    fn move_by(&mut self, offset: IntPoint) {
        self.x = self.x.saturating_add(offset.x);
        self.y = self.y.saturating_add(offset.y);
    }
}

impl HoldsPositions for FloatPoint {
    fn move_by(&mut self, offset: IntPoint) {
        self.x += offset.x as f32;
        self.y += offset.y as f32;
    }
}

impl HoldsPositions for IntRect {
    fn move_by(&mut self, offset: IntPoint) {
        self.x = self.x.saturating_add(offset.x);
        self.y = self.y.saturating_add(offset.y);
    }
}

impl HoldsPositions for FloatRect {
    fn move_by(&mut self, offset: IntPoint) {
        self.x += offset.x as f32;
        self.y += offset.y as f32;
    }
}

/// What the layout places at `value`, relative to `origin`, the origin of the space it is in.
pub(crate) fn in_space_at<T: HoldsPositions>(mut value: T, origin: IntPoint) -> T {
    if origin != IntPoint::default() {
        value.move_by(IntPoint {
            x: -origin.x,
            y: -origin.y,
        });
    }
    value
}
