/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Layers that the GPU painter draws once for all parts of a shape that a 3D context splits.
//!
//! The replay sorts the planes of a 3D context and splits a plane that another plane cuts. Each part pushes its polygon
//! as a clip, sets the matrix of the plane, and replays all the records of the plane again. Where the plane is a layer,
//! each part draws the whole layer, with all the layers inside, and only the composite of the layer into the target
//! cuts it to the part. So a plane that is split in three draws its layers three times.
//!
//! The painter draws such a layer once. A layer that the replay pushes right on top of the polygon of a part, without a
//! filter or a backdrop filter, has bounds that do not depend on the polygon: the content bounds of the layer under its
//! matrix, which can have perspective, within the clip below the polygon. While the layer is open, the painter hashes
//! every call that it takes, with the parameters, the matrix and the bounds of the layer, see `CallHasher`, and the
//! renders of the lists inside wait, see `GpuComposition::begin_deferral()`. When the layer closes:
//!
//! 1. Where an earlier part of this paint kept a layer with the same hash, the waiting renders are dropped, and the
//!    texture of that layer goes into the target through the polygon of this part.
//! 2. Else the waiting renders run in their order, the layer closes as any other layer, and the painter keeps its
//!    texture for the rest of the paint, within `MOST_KEPT_LAYER_BYTES` for all kept textures.
//!
//! A layer with a call that the hash cannot tell apart from others, as a draw of a surface whose pixels can change, is
//! not kept: its renders run when it closes. A call that needs the GPU work of the paint so far, as a flush, ends the
//! wait: the renders run at once, and the layer is not kept.

use crate::surfaces::painter_calls::Call;
use libcompositing_rust::display_list::commands::{
    CommandStructVisitor, DisplayListCommand, ReplayLayer, visit_command_struct,
};
use libcompositing_rust::display_list::ffi_bytes::FfiBytes;
use libgfx_rust::FloatMatrix4x4;
use std::hash::{DefaultHasher, Hasher};

/// A hash of 128 bits of what a layer draws, from two hashers that start apart.
pub struct CallHasher {
    low: DefaultHasher,
    high: DefaultHasher,
    /// Set by a call whose pixels the hash does not tell apart.
    unknown: bool,
}

impl Default for CallHasher {
    fn default() -> Self {
        let mut high = DefaultHasher::new();
        high.write_u64(0x9e37_79b9_7f4a_7c15);
        Self {
            low: DefaultHasher::new(),
            high,
            unknown: false,
        }
    }
}

impl CallHasher {
    pub fn write_u64(&mut self, value: u64) {
        self.low.write_u64(value);
        self.high.write_u64(value);
    }

    pub fn write_u32(&mut self, value: u32) {
        self.low.write_u32(value);
        self.high.write_u32(value);
    }

    pub fn write_f32(&mut self, value: f32) {
        self.write_u32(value.to_bits());
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.write_u64(bytes.len() as u64);
        self.low.write(bytes);
        self.high.write(bytes);
    }

    pub fn write_matrix(&mut self, matrix: &FloatMatrix4x4) {
        matrix
            .elements
            .iter()
            .flatten()
            .for_each(|value| self.write_f32(*value));
    }

    fn write_ffi<T: FfiBytes>(&mut self, value: &T) {
        self.write_bytes(&value.to_ffi_bytes());
    }

    /// Whether every call so far was one that the hash tells apart.
    pub fn knows_all(&self) -> bool {
        !self.unknown
    }

    pub fn finish(&self) -> u128 {
        (u128::from(self.high.finish()) << 64) | u128::from(self.low.finish())
    }

    pub fn write_layer(&mut self, layer: &ReplayLayer) {
        self.write_f32(layer.opacity);
        self.write_u32(layer.blend_mode as i32 as u32);
        self.write_u32(u32::from(layer.can_draw_directly_for_lcd_text));
        // SAFETY: The replay keeps the bytes of the filters alive during the call.
        unsafe {
            self.write_bytes(ak::slice_from_raw_parts(layer.filter_bytes, layer.filter_bytes_size));
            self.write_bytes(ak::slice_from_raw_parts(
                layer.backdrop_filter_bytes,
                layer.backdrop_filter_bytes_size,
            ));
        }
        self.write_ffi(&layer.backdrop_region);
        self.write_ffi(&layer.backdrop_corner_radii);
        self.write_u32(layer.backdrop_base_color.0);
        self.write_u32(u32::from(layer.backdrop_blur_edge.has_value));
        self.write_ffi(&layer.backdrop_blur_edge.value);
        self.write_u32(u32::from(layer.content_bounds.has_value));
        self.write_ffi(&layer.content_bounds.value);
    }

    /// Adds a call of the replay. A call that draws what can differ between two calls with the same values, as a
    /// surface, a tile raster or a vector image that the painter keeps, makes the hash unknown.
    pub fn write_call(&mut self, call: &Call<'_>) {
        self.write_u64(call.row() as u64);
        match *call {
            Call::SetMatrix(matrix) => self.write_matrix(matrix),
            Call::PushClip(clip) => {
                self.write_ffi(&clip.rect);
                self.write_ffi(&clip.corner_radii);
                self.write_u32(clip.mode as u8 as u32);
            }
            Call::PushClipPath {
                path,
                identity,
                winding_rule,
            } => {
                self.write_u64(identity);
                self.write_u32(winding_rule as i32 as u32);
                self.write_u32(u32::from(path.fill_rule));
                // SAFETY: The replay lends the contours of the path for the call.
                unsafe {
                    self.write_bytes(ak::slice_from_raw_parts(path.verbs, path.verb_count));
                    let points = ak::slice_from_raw_parts(path.points, path.point_count);
                    points.iter().for_each(|point| {
                        self.write_f32(point.x);
                        self.write_f32(point.y);
                    });
                    let weights = ak::slice_from_raw_parts(path.conic_weights, path.conic_weight_count);
                    weights.iter().for_each(|weight| self.write_f32(*weight));
                }
            }
            Call::PushLayer(layer) => self.write_layer(layer),
            Call::PushMask { mask, backdrop } => {
                self.write_ffi(&mask.rect);
                self.write_u32(mask.kind as i32 as u32);
                self.write_u32(u32::from(backdrop.is_some()));
                if let Some(backdrop) = backdrop {
                    self.write_layer(backdrop);
                }
            }
            Call::BeginMaskContent(mask) => {
                self.write_ffi(&mask.rect);
                self.write_u32(mask.kind as i32 as u32);
            }
            Call::PopMask | Call::Pop | Call::EndIsolatedGroupMask | Call::EndIsolatedGroup => {}
            Call::PushDeviceSpacePlaneClip(vertices) => vertices.iter().for_each(|vertex| {
                self.write_f32(vertex.x);
                self.write_f32(vertex.y);
                self.write_f32(vertex.z);
            }),
            Call::PushTransform(transform) => self.write_ffi(transform),
            Call::PushClipPathBytes {
                bytes,
                winding_rule,
                mode,
            } => {
                self.write_bytes(bytes);
                self.write_u32(winding_rule as i32 as u32);
                self.write_u32(mode as u8 as u32);
            }
            Call::PlayCommand {
                command_type,
                command,
                payload,
            } => {
                struct StructBytes(*const u8);
                impl CommandStructVisitor for StructBytes {
                    type Output = Vec<u8>;
                    fn visit<C: DisplayListCommand>(self) -> Vec<u8> {
                        // SAFETY: The painter takes a whole command struct of the type from the pointer.
                        unsafe { std::ptr::read_unaligned(self.0.cast::<C>()) }.to_ffi_bytes()
                    }
                }
                self.write_bytes(&visit_command_struct(command_type, StructBytes(command)));
                self.write_bytes(payload);
            }
            Call::FillRect(fill) => {
                self.write_ffi(&fill.rect);
                self.write_u32(fill.color.0);
                self.write_u32(fill.compositing_and_blending_operator as i32 as u32);
            }
            Call::FillRectWithRoundedCorners(fill) => {
                self.write_ffi(&fill.rect);
                self.write_u32(fill.color.0);
                self.write_ffi(&fill.corner_radii);
            }
            Call::BeginIsolatedGroup(group) => {
                self.write_ffi(&group.clip_rect);
                self.write_f32(group.opacity);
                self.write_u32(group.compositing_and_blending_operator as i32 as u32);
                // SAFETY: The replay keeps the bytes of the filter alive during the call.
                self.write_bytes(unsafe { ak::slice_from_raw_parts(group.filter_bytes, group.filter_bytes_size) });
            }
            Call::BeginIsolatedGroupMask(kind) => self.write_u32(kind as i32 as u32),
            Call::PaintScrollbar(_)
            | Call::DrawCompositedContext(_)
            | Call::BeginTileRaster(_)
            | Call::EndTileRaster
            | Call::BeginVectorImage { .. }
            | Call::EndVectorImage
            | Call::DrawSurface(_) => self.unknown = true,
        }
    }
}
