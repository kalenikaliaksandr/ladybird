/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The calls of the raster painter as values. The GPU painter takes each call as one value, so that it can classify
//! the call in one place and hand it on to a Skia painter unchanged.

use libcompositing_rust::display_list::commands::{
    ClipMode, CommandStructVisitor, DisplayListCommand, DisplayListCommandType, ReplayClip, ReplayLayer, ReplayMask,
    visit_command_struct,
};
use libcompositing_rust::host::{
    CompositedContextDraw, FfiRasterPainter, IsolatedGroup, PresentedScrollbar, ResolvedFillRect,
    ResolvedFillRectWithRoundedCorners, SurfaceDraw, TileRaster, VectorImagePlacement, VectorImageReplay,
};
use libgfx_rust::path::ffi::PathGeometryData;
use libgfx_rust::{AffineTransform, FloatMatrix4x4, FloatVector3, IntRect, MaskKind, WindingRule};
use std::ffi::c_void;

/// One call of the raster painter, with what it was given.
#[derive(Clone, Copy)]
pub enum Call<'a> {
    CanvasMatrix,
    SetMatrix(&'a FloatMatrix4x4),
    WouldBeFullyClippedByPainter(IntRect),
    DeviceClipBounds,
    PushClip(&'a ReplayClip),
    PushClipPath {
        path: &'a PathGeometryData,
        identity: u64,
        winding_rule: WindingRule,
    },
    PushLayer(&'a ReplayLayer),
    PushMask {
        mask: &'a ReplayMask,
        backdrop: Option<&'a ReplayLayer>,
    },
    BeginMaskContent(&'a ReplayMask),
    PopMask,
    Pop,
    PushDeviceSpacePlaneClip(&'a [FloatVector3]),
    PushTransform(&'a AffineTransform),
    PushClipPathBytes {
        bytes: &'a [u8],
        winding_rule: WindingRule,
        mode: ClipMode,
    },
    /// `command` is the command struct, which the painter reads from that pointer. `payload` holds what the spans of
    /// the command point into.
    PlayCommand {
        command_type: DisplayListCommandType,
        command: *const u8,
        payload: &'a [u8],
    },
    FillRect(&'a ResolvedFillRect),
    FillRectWithRoundedCorners(&'a ResolvedFillRectWithRoundedCorners),
    PaintScrollbar(&'a PresentedScrollbar),
    DrawCompositedContext(&'a CompositedContextDraw),
    BeginIsolatedGroup(&'a IsolatedGroup),
    BeginIsolatedGroupMask(MaskKind),
    EndIsolatedGroupMask,
    EndIsolatedGroup,
    BeginTileRaster(&'a TileRaster),
    EndTileRaster,
    BeginVectorImage {
        placement: &'a VectorImagePlacement,
        requires_direct_replay: bool,
    },
    EndVectorImage,
    DrawSurface(&'a SurfaceDraw),
}

/// What a painter answers to a call. Most calls get no answer.
#[derive(Clone, Copy, Debug)]
pub enum Answer {
    Nothing,
    Matrix(FloatMatrix4x4),
    Bool(bool),
    Rect(IntRect),
    VectorImage(VectorImageReplay),
}

/// The entry points of the raster painter, in the order of `Entry::ALL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    CanvasMatrix,
    SetMatrix,
    WouldBeFullyClippedByPainter,
    DeviceClipBounds,
    PushClip,
    PushClipPath,
    PushLayer,
    PushMask,
    BeginMaskContent,
    PopMask,
    Pop,
    PushDeviceSpacePlaneClip,
    PushTransform,
    PushClipPathBytes,
    PlayCommand,
    FillRect,
    FillRectWithRoundedCorners,
    PaintScrollbar,
    DrawCompositedContext,
    BeginIsolatedGroup,
    BeginIsolatedGroupMask,
    EndIsolatedGroupMask,
    EndIsolatedGroup,
    BeginTileRaster,
    EndTileRaster,
    BeginVectorImage,
    EndVectorImage,
    DrawSurface,
}

impl Entry {
    pub const COUNT: usize = Self::DrawSurface as usize + 1;

    pub fn name(self) -> &'static str {
        match self {
            Self::CanvasMatrix => "canvas_matrix",
            Self::SetMatrix => "set_matrix",
            Self::WouldBeFullyClippedByPainter => "would_be_fully_clipped_by_painter",
            Self::DeviceClipBounds => "device_clip_bounds",
            Self::PushClip => "push_clip",
            Self::PushClipPath => "push_clip_path",
            Self::PushLayer => "push_layer",
            Self::PushMask => "push_mask",
            Self::BeginMaskContent => "begin_mask_content",
            Self::PopMask => "pop_mask",
            Self::Pop => "pop",
            Self::PushDeviceSpacePlaneClip => "push_device_space_plane_clip",
            Self::PushTransform => "push_transform",
            Self::PushClipPathBytes => "push_clip_path_bytes",
            Self::PlayCommand => "play_command",
            Self::FillRect => "fill_rect",
            Self::FillRectWithRoundedCorners => "fill_rect_with_rounded_corners",
            Self::PaintScrollbar => "paint_scrollbar",
            Self::DrawCompositedContext => "draw_composited_context",
            Self::BeginIsolatedGroup => "begin_isolated_group",
            Self::BeginIsolatedGroupMask => "begin_isolated_group_mask",
            Self::EndIsolatedGroupMask => "end_isolated_group_mask",
            Self::EndIsolatedGroup => "end_isolated_group",
            Self::BeginTileRaster => "begin_tile_raster",
            Self::EndTileRaster => "end_tile_raster",
            Self::BeginVectorImage => "begin_vector_image",
            Self::EndVectorImage => "end_vector_image",
            Self::DrawSurface => "draw_surface",
        }
    }
}

/// The number of rows that tell calls apart in the counters: one for each entry point, and one for each command type
/// that `play_command` plays.
pub const CALL_ROW_COUNT: usize =
    Entry::COUNT + libcompositing_rust::display_list::commands::DISPLAY_LIST_COMMAND_TYPE_COUNT;

/// The name of a row of `Call::row()`.
pub fn row_name(row: usize) -> String {
    if row < Entry::COUNT {
        return Entry::ALL[row].name().to_string();
    }
    DisplayListCommandType::from_u8((row - Entry::COUNT) as u8).map_or_else(
        || "unknown_command".to_string(),
        |command_type| format!("{command_type:?}"),
    )
}

impl Entry {
    const ALL: [Self; Self::COUNT] = [
        Self::CanvasMatrix,
        Self::SetMatrix,
        Self::WouldBeFullyClippedByPainter,
        Self::DeviceClipBounds,
        Self::PushClip,
        Self::PushClipPath,
        Self::PushLayer,
        Self::PushMask,
        Self::BeginMaskContent,
        Self::PopMask,
        Self::Pop,
        Self::PushDeviceSpacePlaneClip,
        Self::PushTransform,
        Self::PushClipPathBytes,
        Self::PlayCommand,
        Self::FillRect,
        Self::FillRectWithRoundedCorners,
        Self::PaintScrollbar,
        Self::DrawCompositedContext,
        Self::BeginIsolatedGroup,
        Self::BeginIsolatedGroupMask,
        Self::EndIsolatedGroupMask,
        Self::EndIsolatedGroup,
        Self::BeginTileRaster,
        Self::EndTileRaster,
        Self::BeginVectorImage,
        Self::EndVectorImage,
        Self::DrawSurface,
    ];
}

impl Call<'_> {
    pub fn entry(&self) -> Entry {
        match self {
            Self::CanvasMatrix => Entry::CanvasMatrix,
            Self::SetMatrix(_) => Entry::SetMatrix,
            Self::WouldBeFullyClippedByPainter(_) => Entry::WouldBeFullyClippedByPainter,
            Self::DeviceClipBounds => Entry::DeviceClipBounds,
            Self::PushClip(_) => Entry::PushClip,
            Self::PushClipPath { .. } => Entry::PushClipPath,
            Self::PushLayer(_) => Entry::PushLayer,
            Self::PushMask { .. } => Entry::PushMask,
            Self::BeginMaskContent(_) => Entry::BeginMaskContent,
            Self::PopMask => Entry::PopMask,
            Self::Pop => Entry::Pop,
            Self::PushDeviceSpacePlaneClip(_) => Entry::PushDeviceSpacePlaneClip,
            Self::PushTransform(_) => Entry::PushTransform,
            Self::PushClipPathBytes { .. } => Entry::PushClipPathBytes,
            Self::PlayCommand { .. } => Entry::PlayCommand,
            Self::FillRect(_) => Entry::FillRect,
            Self::FillRectWithRoundedCorners(_) => Entry::FillRectWithRoundedCorners,
            Self::PaintScrollbar(_) => Entry::PaintScrollbar,
            Self::DrawCompositedContext(_) => Entry::DrawCompositedContext,
            Self::BeginIsolatedGroup(_) => Entry::BeginIsolatedGroup,
            Self::BeginIsolatedGroupMask(_) => Entry::BeginIsolatedGroupMask,
            Self::EndIsolatedGroupMask => Entry::EndIsolatedGroupMask,
            Self::EndIsolatedGroup => Entry::EndIsolatedGroup,
            Self::BeginTileRaster(_) => Entry::BeginTileRaster,
            Self::EndTileRaster => Entry::EndTileRaster,
            Self::BeginVectorImage { .. } => Entry::BeginVectorImage,
            Self::EndVectorImage => Entry::EndVectorImage,
            Self::DrawSurface(_) => Entry::DrawSurface,
        }
    }

    /// The row of the call in the counters: the command type for `play_command`, else the entry point.
    pub fn row(&self) -> usize {
        match self {
            Self::PlayCommand { command_type, .. } => Entry::COUNT + *command_type as usize,
            _ => self.entry() as usize,
        }
    }

    /// Where the call opens something that a later call closes: whether that is a layer of its own, or another surface,
    /// so that what is drawn inside does not reach what lies below. None for a call that opens nothing.
    pub fn opens(&self, answer: Answer) -> Option<Isolation> {
        match (self, answer) {
            (
                Self::PushClip(_)
                | Self::PushClipPath { .. }
                | Self::PushClipPathBytes { .. }
                | Self::PushDeviceSpacePlaneClip(_)
                | Self::PushTransform(_),
                _,
            ) => Some(Isolation::None),
            (Self::PushLayer(_) | Self::PushMask { .. } | Self::BeginIsolatedGroup(_), _) => Some(Isolation::Layer),
            (Self::BeginTileRaster(_), Answer::Bool(true)) => Some(Isolation::Layer),
            (Self::BeginVectorImage { .. }, Answer::VectorImage(VectorImageReplay::IntoRaster)) => {
                Some(Isolation::Layer)
            }
            (Self::BeginVectorImage { .. }, Answer::VectorImage(VectorImageReplay::Directly)) => Some(Isolation::None),
            _ => None,
        }
    }

    /// Whether the call closes what the innermost call that opened something opened.
    pub fn closes(&self) -> bool {
        matches!(
            self,
            Self::Pop | Self::PopMask | Self::EndIsolatedGroup | Self::EndTileRaster | Self::EndVectorImage
        )
    }

    /// The command struct of a `play_command` call, where it is of type `C`.
    pub fn command<C: DisplayListCommand>(&self) -> Option<C> {
        let Self::PlayCommand {
            command_type, command, ..
        } = *self
        else {
            return None;
        };
        if command_type != C::COMMAND_TYPE {
            return None;
        }
        // SAFETY: The painter reads a whole command struct of the type from the pointer, so it holds one.
        Some(unsafe { std::ptr::read_unaligned(command.cast::<C>()) })
    }

    /// The bytes of the command struct of a `play_command` call.
    pub fn command_bytes(&self) -> Option<&[u8]> {
        struct SizeOf;
        impl CommandStructVisitor for SizeOf {
            type Output = usize;
            fn visit<C: DisplayListCommand>(self) -> usize {
                size_of::<C>()
            }
        }
        let Self::PlayCommand {
            command_type, command, ..
        } = *self
        else {
            return None;
        };
        // SAFETY: The painter reads a whole command struct of the type from the pointer, so it holds one.
        Some(unsafe { ak::slice_from_raw_parts(command, visit_command_struct(command_type, SizeOf)) })
    }
}

/// Whether what is drawn inside something that a call opened reaches what lies below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    /// A clip, a transform, or a vector image drawn in place: draws inside land on what lies below.
    None,
    /// A layer, or a raster of its own: draws inside land there first.
    Layer,
}

/// Hands the call to a C++ painter and returns its answer.
pub fn forward(painter: &FfiRasterPainter, call: Call<'_>) -> Answer {
    let context = painter.context;
    // SAFETY: The C++ painter answers synchronously, and reads what it is given during the call. The replay keeps the
    //         paths, filters and surfaces that the arguments point to alive.
    unsafe {
        match call {
            Call::CanvasMatrix => Answer::Matrix((painter.canvas_matrix)(context)),
            Call::SetMatrix(matrix) => {
                (painter.set_matrix)(context, matrix);
                Answer::Nothing
            }
            Call::WouldBeFullyClippedByPainter(rect) => {
                Answer::Bool((painter.would_be_fully_clipped_by_painter)(context, rect))
            }
            Call::DeviceClipBounds => Answer::Rect((painter.device_clip_bounds)(context)),
            Call::PushClip(clip) => {
                (painter.push_clip)(context, clip);
                Answer::Nothing
            }
            Call::PushClipPath {
                path,
                identity,
                winding_rule,
            } => {
                (painter.push_clip_path)(context, path, identity, winding_rule);
                Answer::Nothing
            }
            Call::PushLayer(layer) => {
                (painter.push_layer)(context, layer);
                Answer::Nothing
            }
            Call::PushMask { mask, backdrop } => {
                (painter.push_mask)(context, mask, backdrop.map_or(std::ptr::null(), std::ptr::from_ref));
                Answer::Nothing
            }
            Call::BeginMaskContent(mask) => {
                (painter.begin_mask_content)(context, mask);
                Answer::Nothing
            }
            Call::PopMask => {
                (painter.pop_mask)(context);
                Answer::Nothing
            }
            Call::Pop => {
                (painter.pop)(context);
                Answer::Nothing
            }
            Call::PushDeviceSpacePlaneClip(vertices) => {
                (painter.push_device_space_plane_clip)(context, vertices.as_ptr(), vertices.len());
                Answer::Nothing
            }
            Call::PushTransform(transform) => {
                (painter.push_transform)(context, transform);
                Answer::Nothing
            }
            Call::PushClipPathBytes {
                bytes,
                winding_rule,
                mode,
            } => {
                (painter.push_clip_path_bytes)(context, bytes.as_ptr(), bytes.len(), winding_rule, mode);
                Answer::Nothing
            }
            Call::PlayCommand {
                command_type,
                command,
                payload,
            } => {
                (painter.play_command)(context, command_type, command, payload.as_ptr(), payload.len());
                Answer::Nothing
            }
            Call::FillRect(fill) => {
                (painter.fill_rect)(context, fill);
                Answer::Nothing
            }
            Call::FillRectWithRoundedCorners(fill) => {
                (painter.fill_rect_with_rounded_corners)(context, fill);
                Answer::Nothing
            }
            Call::PaintScrollbar(scrollbar) => {
                (painter.paint_scrollbar)(context, scrollbar);
                Answer::Nothing
            }
            Call::DrawCompositedContext(draw) => {
                (painter.draw_composited_context)(context, draw);
                Answer::Nothing
            }
            Call::BeginIsolatedGroup(group) => {
                (painter.begin_isolated_group)(context, group);
                Answer::Nothing
            }
            Call::BeginIsolatedGroupMask(kind) => {
                (painter.begin_isolated_group_mask)(context, kind);
                Answer::Nothing
            }
            Call::EndIsolatedGroupMask => {
                (painter.end_isolated_group_mask)(context);
                Answer::Nothing
            }
            Call::EndIsolatedGroup => {
                (painter.end_isolated_group)(context);
                Answer::Nothing
            }
            Call::BeginTileRaster(tile) => Answer::Bool((painter.begin_tile_raster)(context, tile)),
            Call::EndTileRaster => {
                (painter.end_tile_raster)(context);
                Answer::Nothing
            }
            Call::BeginVectorImage {
                placement,
                requires_direct_replay,
            } => Answer::VectorImage((painter.begin_vector_image)(context, placement, requires_direct_replay)),
            Call::EndVectorImage => {
                (painter.end_vector_image)(context);
                Answer::Nothing
            }
            Call::DrawSurface(draw) => {
                (painter.draw_surface)(context, draw);
                Answer::Nothing
            }
        }
    }
}

/// What takes the calls of a painter that `painter_for()` made.
pub trait CallHandler {
    fn handle(&mut self, call: Call<'_>) -> Answer;
}

/// A painter whose every call goes to `handler`, which must outlive the painter and not move while it is used.
pub fn painter_for<H: CallHandler>(handler: &mut H) -> FfiRasterPainter {
    FfiRasterPainter {
        context: std::ptr::from_mut(handler).cast(),
        canvas_matrix: canvas_matrix::<H>,
        set_matrix: set_matrix::<H>,
        would_be_fully_clipped_by_painter: would_be_fully_clipped_by_painter::<H>,
        device_clip_bounds: device_clip_bounds::<H>,
        push_clip: push_clip::<H>,
        push_clip_path: push_clip_path::<H>,
        push_layer: push_layer::<H>,
        push_mask: push_mask::<H>,
        begin_mask_content: begin_mask_content::<H>,
        pop_mask: pop_mask::<H>,
        pop: pop::<H>,
        push_device_space_plane_clip: push_device_space_plane_clip::<H>,
        push_transform: push_transform::<H>,
        push_clip_path_bytes: push_clip_path_bytes::<H>,
        play_command: play_command::<H>,
        fill_rect: fill_rect::<H>,
        fill_rect_with_rounded_corners: fill_rect_with_rounded_corners::<H>,
        paint_scrollbar: paint_scrollbar::<H>,
        draw_composited_context: draw_composited_context::<H>,
        begin_isolated_group: begin_isolated_group::<H>,
        begin_isolated_group_mask: begin_isolated_group_mask::<H>,
        end_isolated_group_mask: end_isolated_group_mask::<H>,
        end_isolated_group: end_isolated_group::<H>,
        begin_tile_raster: begin_tile_raster::<H>,
        end_tile_raster: end_tile_raster::<H>,
        begin_vector_image: begin_vector_image::<H>,
        end_vector_image: end_vector_image::<H>,
        draw_surface: draw_surface::<H>,
    }
}

/// # Safety
///
/// `context` must be the handler that `painter_for()` was given, and nothing else may use it during the call.
unsafe fn handle<H: CallHandler>(context: *mut c_void, call: Call<'_>) -> Answer {
    // SAFETY: Guaranteed by the caller.
    unsafe { &mut *context.cast::<H>() }.handle(call)
}

// The entry points. The replay calls them with valid pointers that stay valid during the call.

unsafe extern "C" fn canvas_matrix<H: CallHandler>(context: *mut c_void) -> FloatMatrix4x4 {
    // SAFETY: See above.
    match unsafe { handle::<H>(context, Call::CanvasMatrix) } {
        Answer::Matrix(matrix) => matrix,
        _ => unreachable!("a painter answers canvas_matrix with a matrix"),
    }
}

unsafe extern "C" fn set_matrix<H: CallHandler>(context: *mut c_void, matrix: *const FloatMatrix4x4) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::SetMatrix(&*matrix)) };
}

unsafe extern "C" fn would_be_fully_clipped_by_painter<H: CallHandler>(context: *mut c_void, rect: IntRect) -> bool {
    // SAFETY: See above.
    match unsafe { handle::<H>(context, Call::WouldBeFullyClippedByPainter(rect)) } {
        Answer::Bool(clipped) => clipped,
        _ => unreachable!("a painter answers would_be_fully_clipped_by_painter with a bool"),
    }
}

unsafe extern "C" fn device_clip_bounds<H: CallHandler>(context: *mut c_void) -> IntRect {
    // SAFETY: See above.
    match unsafe { handle::<H>(context, Call::DeviceClipBounds) } {
        Answer::Rect(rect) => rect,
        _ => unreachable!("a painter answers device_clip_bounds with a rect"),
    }
}

unsafe extern "C" fn push_clip<H: CallHandler>(context: *mut c_void, clip: *const ReplayClip) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::PushClip(&*clip)) };
}

unsafe extern "C" fn push_clip_path<H: CallHandler>(
    context: *mut c_void,
    path: *const PathGeometryData,
    identity: u64,
    winding_rule: WindingRule,
) {
    // SAFETY: See above.
    unsafe {
        handle::<H>(
            context,
            Call::PushClipPath {
                path: &*path,
                identity,
                winding_rule,
            },
        )
    };
}

unsafe extern "C" fn push_layer<H: CallHandler>(context: *mut c_void, layer: *const ReplayLayer) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::PushLayer(&*layer)) };
}

unsafe extern "C" fn push_mask<H: CallHandler>(
    context: *mut c_void,
    mask: *const ReplayMask,
    backdrop: *const ReplayLayer,
) {
    // SAFETY: See above. The backdrop is null or valid.
    unsafe {
        handle::<H>(
            context,
            Call::PushMask {
                mask: &*mask,
                backdrop: backdrop.as_ref(),
            },
        )
    };
}

unsafe extern "C" fn begin_mask_content<H: CallHandler>(context: *mut c_void, mask: *const ReplayMask) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::BeginMaskContent(&*mask)) };
}

unsafe extern "C" fn pop_mask<H: CallHandler>(context: *mut c_void) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::PopMask) };
}

unsafe extern "C" fn pop<H: CallHandler>(context: *mut c_void) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::Pop) };
}

unsafe extern "C" fn push_device_space_plane_clip<H: CallHandler>(
    context: *mut c_void,
    vertices: *const FloatVector3,
    count: usize,
) {
    // SAFETY: See above.
    unsafe {
        handle::<H>(
            context,
            Call::PushDeviceSpacePlaneClip(ak::slice_from_raw_parts(vertices, count)),
        )
    };
}

unsafe extern "C" fn push_transform<H: CallHandler>(context: *mut c_void, transform: *const AffineTransform) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::PushTransform(&*transform)) };
}

unsafe extern "C" fn push_clip_path_bytes<H: CallHandler>(
    context: *mut c_void,
    bytes: *const u8,
    size: usize,
    winding_rule: WindingRule,
    mode: ClipMode,
) {
    // SAFETY: See above.
    unsafe {
        handle::<H>(
            context,
            Call::PushClipPathBytes {
                bytes: ak::slice_from_raw_parts(bytes, size),
                winding_rule,
                mode,
            },
        )
    };
}

unsafe extern "C" fn play_command<H: CallHandler>(
    context: *mut c_void,
    command_type: DisplayListCommandType,
    command: *const u8,
    payload: *const u8,
    payload_size: usize,
) {
    // SAFETY: See above.
    unsafe {
        handle::<H>(
            context,
            Call::PlayCommand {
                command_type,
                command,
                payload: ak::slice_from_raw_parts(payload, payload_size),
            },
        )
    };
}

unsafe extern "C" fn fill_rect<H: CallHandler>(context: *mut c_void, fill: *const ResolvedFillRect) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::FillRect(&*fill)) };
}

unsafe extern "C" fn fill_rect_with_rounded_corners<H: CallHandler>(
    context: *mut c_void,
    fill: *const ResolvedFillRectWithRoundedCorners,
) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::FillRectWithRoundedCorners(&*fill)) };
}

unsafe extern "C" fn paint_scrollbar<H: CallHandler>(context: *mut c_void, scrollbar: *const PresentedScrollbar) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::PaintScrollbar(&*scrollbar)) };
}

unsafe extern "C" fn draw_composited_context<H: CallHandler>(context: *mut c_void, draw: *const CompositedContextDraw) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::DrawCompositedContext(&*draw)) };
}

unsafe extern "C" fn begin_isolated_group<H: CallHandler>(context: *mut c_void, group: *const IsolatedGroup) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::BeginIsolatedGroup(&*group)) };
}

unsafe extern "C" fn begin_isolated_group_mask<H: CallHandler>(context: *mut c_void, kind: MaskKind) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::BeginIsolatedGroupMask(kind)) };
}

unsafe extern "C" fn end_isolated_group_mask<H: CallHandler>(context: *mut c_void) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::EndIsolatedGroupMask) };
}

unsafe extern "C" fn end_isolated_group<H: CallHandler>(context: *mut c_void) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::EndIsolatedGroup) };
}

unsafe extern "C" fn begin_tile_raster<H: CallHandler>(context: *mut c_void, tile: *const TileRaster) -> bool {
    // SAFETY: See above.
    match unsafe { handle::<H>(context, Call::BeginTileRaster(&*tile)) } {
        Answer::Bool(replays) => replays,
        _ => unreachable!("a painter answers begin_tile_raster with a bool"),
    }
}

unsafe extern "C" fn end_tile_raster<H: CallHandler>(context: *mut c_void) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::EndTileRaster) };
}

unsafe extern "C" fn begin_vector_image<H: CallHandler>(
    context: *mut c_void,
    placement: *const VectorImagePlacement,
    requires_direct_replay: bool,
) -> VectorImageReplay {
    // SAFETY: See above.
    let answer = unsafe {
        handle::<H>(
            context,
            Call::BeginVectorImage {
                placement: &*placement,
                requires_direct_replay,
            },
        )
    };
    match answer {
        Answer::VectorImage(replay) => replay,
        _ => unreachable!("a painter answers begin_vector_image with how it replays the image"),
    }
}

unsafe extern "C" fn end_vector_image<H: CallHandler>(context: *mut c_void) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::EndVectorImage) };
}

unsafe extern "C" fn draw_surface<H: CallHandler>(context: *mut c_void, draw: *const SurfaceDraw) {
    // SAFETY: See above.
    unsafe { handle::<H>(context, Call::DrawSurface(&*draw)) };
}
