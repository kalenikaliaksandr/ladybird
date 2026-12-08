/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The mechanism that presenting a frame drives in the C++ around the core: Skia surfaces and the painter, the backing
//! stores of each context, the surfaces the window server shows, the media that live content comes from, GPU
//! submission, and the display ticks. None of these calls comes back into the core before it returns.

use crate::backing_stores::{
    FfiNewStore, FfiRendererImage, NewStore, Publication, RendererImage, SharedImageToPublish, StoreKind,
};
use crate::cpp_object::{CppObject, FfiCppObject};
use crate::host::WebContentClientId;
use crate::surfaces::gpu_composition::GpuComposition;
use crate::surfaces::painting_surface::{PaintingSurface, PixelRange};
use crate::surfaces::presentable_surface::PresentableSurface;
use crate::surfaces::shared_texture::{self, SharedTextures};
use crate::webgl::host::{
    ContextOptions, DefaultBuffers, ImageConversion, ImageConversionOutcome, PresentOutcome, VideoFrameCopy, WebGLHost,
};
use crate::window_server::{VideoColorMetadata, VideoFrameForWindowServer};
use compositor_renderer::device::GpuDevice;
use libcompositing_rust::display_list::commands::VideoSinkHandle;
use libcompositing_rust::display_list::commands::{CanvasId, CompositorContextId, DisplayListCommandType};
use libcompositing_rust::display_list::paint_source::{PaintSource, play_paint_source};
use libcompositing_rust::display_list::storage::{
    ListChunk, PackedChunkSize, receive_packed_chunks_from_shared_memory,
};
use libcompositing_rust::host::FfiRasterPainter;
use libcompositing_rust::ipc_types::{Core_AnonymousBuffer, Gfx_AlphaType, Web_Bindings_PredefinedColorSpace};
use libcompositing_rust::time::MonotonicTime;
use libcompositing_rust::webgl::ImageSource;
use libgfx_rust::{Color, FloatPoint, FloatRect, IntPoint, IntRect, IntSize};
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::ptr::NonNull;
use std::rc::Rc;

/// How a surface is drawn into another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SurfaceBlend {
    /// Replaces what the target holds.
    Source,
    SourceOver,
}

/// How a surface drawn into another is sampled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SurfaceSampling {
    /// For a surface drawn at whole pixels of the target, at its own size.
    Nearest,
    /// For a surface drawn scaled, or at a fraction of a pixel of the target.
    Linear,
}

/// Whose resources a painting draws with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PaintingResources {
    Page,
    Overlays,
}

/// When a frame can be handed to whoever shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameHandOff {
    OnceGpuWorkIsScheduled,
    OnceGpuWorkIsFinished,
}

#[repr(C)]
pub struct FfiCanvasContent {
    pub id: u64,
    pub content_generation: u64,
    /// The surface the canvas presents from, lent for the call, or null where it has none.
    pub presentable_surface: *const PresentableSurface,
}

#[repr(C)]
pub struct FfiVideoSinkContent {
    pub handle: u64,
    pub frame_id: u64,
    /// Whether the frame is in a surface the window server can show as it is.
    pub frame_has_surface: bool,
    /// The frame, handed over, or null without a frame.
    pub frame: FfiCppObject,
    /// The surface of the frame that the window server reads, an IOSurface on macOS, which lives as long as the frame,
    /// or null.
    pub frame_surface: *mut c_void,
    pub frame_visible_size: IntSize,
    pub frame_color: FfiVideoColorMetadata,
}

/// SMPTE ST 2086 mastering display color volume, with chromaticities as x and y, and luminances in cd/m².
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
pub struct MasteringDisplayColorVolume {
    pub red: [f32; 2],
    pub green: [f32; 2],
    pub blue: [f32; 2],
    pub white_point: [f32; 2],
    pub maximum_luminance: f32,
    pub minimum_luminance: f32,
}

/// CTA-861.3 content light level information, in cd/m². A value of zero is unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ContentLightLevelInformation {
    pub maximum_content_light_level: u16,
    pub maximum_frame_average_light_level: u16,
}

#[repr(C)]
pub struct FfiVideoColorMetadata {
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub has_mastering_display_color_volume: bool,
    pub mastering_display_color_volume: MasteringDisplayColorVolume,
    pub has_content_light_level_information: bool,
    pub content_light_level_information: ContentLightLevelInformation,
}

impl FfiVideoColorMetadata {
    fn metadata(&self) -> VideoColorMetadata {
        VideoColorMetadata {
            color_primaries: self.color_primaries,
            transfer_characteristics: self.transfer_characteristics,
            matrix_coefficients: self.matrix_coefficients,
            mastering_display_color_volume: self
                .has_mastering_display_color_volume
                .then_some(self.mastering_display_color_volume),
            content_light_level_information: self
                .has_content_light_level_information
                .then_some(self.content_light_level_information),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
pub struct FfiImageFrameContent {
    pub id: u64,
    pub pixel_generation: u64,
    /// How many times brighter than SDR white the image gets with its gain map on a display with room for it. At most
    /// 1 for an image without a gain map.
    pub gain_map_headroom: f32,
}

/// The live content of a context as it is now: the canvases asked about, every video sink the context draws and every
/// image frame its resources hold.
#[repr(C)]
pub struct FfiLiveContent<'a> {
    pub canvases: ak::Span<'a, FfiCanvasContent>,
    pub video_sinks: ak::Span<'a, FfiVideoSinkContent>,
    pub image_frames: ak::Span<'a, FfiImageFrameContent>,
}

#[derive(Clone, Debug)]
pub struct CanvasContent {
    pub content_generation: u64,
    /// The surface the canvas presents from, which the window server can show as it is where it is one the window
    /// server can show.
    pub presentable_surface: Option<Rc<PresentableSurface>>,
}

#[derive(Clone, Debug)]
pub struct VideoSinkContent {
    pub handle: u64,
    pub frame_id: u64,
    /// Whether the frame is in a surface the window server can show as it is.
    pub frame_has_surface: bool,
    pub frame: Option<Rc<VideoFrameForWindowServer>>,
}

/// The live content of a context as it is now: the canvases asked about by ID, every video sink the context draws by
/// its handle, and the pixel generation of every image frame by ID.
#[derive(Clone, Default, Debug)]
pub struct LiveContent {
    pub canvases: HashMap<u64, CanvasContent>,
    pub video_sinks: HashMap<u64, VideoSinkContent>,
    pub image_frames: HashMap<u64, FfiImageFrameContent>,
}

/// What the display list and the visual context tree of a context draw, by their IDs: the fonts and the image frames,
/// which the host keeps for the context, the video sinks, the SVG images, whose rasters the host keeps, the identities
/// of the paths that the clips of the tree clip to, and the keys of the layers of the tree that hold a filter or a
/// backdrop filter, whose clip paths and layer filters the host keeps. Lent for the call it is handed to.
#[repr(C)]
pub struct FfiDrawnResources<'a> {
    pub font_ids: ak::Span<'a, u64>,
    pub image_frame_ids: ak::Span<'a, u64>,
    pub video_sink_handles: ak::Span<'a, u64>,
    pub vector_image_ids: ak::Span<'a, u64>,
    pub clip_path_identities: ak::Span<'a, u64>,
    pub layer_filter_cache_keys: ak::Span<'a, u64>,
}

/// The GPU that the main thread's Skia context paints with on Direct3D 12: its `IDXGIAdapter1`, its
/// `ID3D12CommandQueue`, and the Skia backend context, which tells the surfaces it paints apart from others. Each lives
/// for as long as the process.
#[repr(C)]
pub struct FfiWindowServerGpuDevice {
    pub adapter: *mut c_void,
    pub queue: *mut c_void,
    pub backend_context: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfiCanvas2DPainter {
    pub player: *mut c_void,
    /// Plays a command, whose payload is lent for the call.
    pub play_command: unsafe extern "C" fn(*mut c_void, DisplayListCommandType, ak::Span<'_, u8>),
    /// The surface that the player draws into, lent for the painting.
    pub surface: *const PaintingSurface,
    /// Writes the bounds of what a command draws where only the player knows them, and answers whether it does: the
    /// glyphs of glyph runs, in the coordinates of the canvas before its matrix, and the pixels that an image frame is
    /// put into, in pixels of the canvas. The payload is lent for the call.
    pub bounds_of_command:
        unsafe extern "C" fn(*mut c_void, DisplayListCommandType, ak::Span<'_, u8>, *mut FloatRect) -> bool,
    /// Answers the surface of a canvas that the commands draw, lent for the painting, or null.
    pub canvas_surface: unsafe extern "C" fn(*mut c_void, u64) -> *const PaintingSurface,
    /// Arguments: an image frame that the commands draw, the identity of the pixels of the frame that the caller holds,
    /// or 0, and a receiver. As `lend_image_frame_pixels` of the host.
    pub lend_image_frame_pixels: unsafe extern "C" fn(
        *mut c_void,
        u64,
        u64,
        *mut c_void,
        unsafe extern "C" fn(*mut c_void, *const FfiImageFramePixels),
    ) -> u64,
}

#[cfg(unix)]
pub type NativeHandle = std::os::fd::RawFd;
#[cfg(windows)]
pub type NativeHandle = std::os::windows::io::RawHandle;

/// Where the pixels of a surface are in memory, as the host writes it.
#[repr(C)]
pub struct FfiSurfacePixels {
    pub data: *mut u8,
    /// Bytes per row.
    pub stride: usize,
    /// Whether the surface has no alpha, as a 2D canvas without alpha. Skia then reads the alpha of each pixel as 1.
    pub opaque: bool,
    pub color_space: FfiColorSpace,
}

/// The matrix and the clip of the Skia canvas of a surface, as the host writes them.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FfiCanvasState {
    /// Whether the matrix only scales and translates, by the values below.
    pub is_scale_translate: bool,
    pub scale_x: f32,
    pub scale_y: f32,
    pub translate_x: f32,
    pub translate_y: f32,
    /// Whether the clip is one rect, or empty.
    pub clip_is_rect: bool,
    /// The bounds of the clip, in pixels of the surface.
    pub device_clip: IntRect,
    /// Whether Skia can draw LCD text into the surface, where a painting allows it.
    pub draws_lcd_text: bool,
}

/// Calls `call` with a receiver and its function, which run `on_lent` with what the host lends, and answers what `call`
/// answers.
///
/// # Safety
///
/// `call` must hand them to a host that calls the function only during `call`, with the receiver and a valid `T`.
pub unsafe fn lend<T, F: FnMut(&T)>(
    mut on_lent: F,
    call: impl FnOnce(*mut c_void, unsafe extern "C" fn(*mut c_void, *const T)) -> u64,
) -> u64 {
    unsafe extern "C" fn receive<T, F: FnMut(&T)>(receiver: *mut c_void, lent: *const T) {
        // SAFETY: The receiver is the `on_lent` of `lend()`, and the host lends `lent` for the call.
        unsafe { (*receiver.cast::<F>())(&*lent) };
    }
    call((&raw mut on_lent).cast(), receive::<T, F>)
}

/// A glyph run that the GPU painter draws, with what the host needs to find its font and how to draw it.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct FfiGlyphRun {
    pub context_id: u64,
    pub resources: PaintingResources,
    pub font_id: u64,
    /// The scale and the font smoothing of the command.
    pub scale: f32,
    pub font_smoothing: u8,
    /// The linear part of the canvas matrix, which has no perspective: x' = scale_x * x + skew_x * y and
    /// y' = skew_y * x + scale_y * y. Where the skews are 0, the scales are positive.
    pub matrix_scale_x: f32,
    pub matrix_scale_y: f32,
    pub matrix_skew_x: f32,
    pub matrix_skew_y: f32,
    /// For `glyph_run_font`: whether the run asks for LCD masks, as it is drawn into a surface that draws LCD text,
    /// which the host gives where the font draws LCD text. For `make_glyph_masks`: whether the font answered LCD
    /// masks.
    pub lcd: bool,
    /// Whether the run is text of a 2D canvas, which is drawn without hinting and without a snap to the baseline, at
    /// a scale of 1. The context is then the WebContent of the canvas, whose canvas host holds the font.
    pub canvas_text: bool,
}

impl FfiGlyphRun {
    /// A run under the identity matrix, without LCD masks.
    pub fn new(
        context_id: u64,
        resources: PaintingResources,
        font_id: u64,
        scale: f32,
        font_smoothing: u8,
        canvas_text: bool,
    ) -> Self {
        Self {
            context_id,
            resources,
            font_id,
            scale,
            font_smoothing,
            matrix_scale_x: 1.0,
            matrix_scale_y: 1.0,
            matrix_skew_x: 0.0,
            matrix_skew_y: 0.0,
            lcd: false,
            canvas_text,
        }
    }

    pub fn with_matrix(self, scale_x: f32, scale_y: f32, skew_x: f32, skew_y: f32) -> Self {
        Self {
            matrix_scale_x: scale_x,
            matrix_scale_y: scale_y,
            matrix_skew_x: skew_x,
            matrix_skew_y: skew_y,
            ..self
        }
    }
}

/// How the glyphs of a run are drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum GlyphRunDrawing {
    /// Each glyph from a mask of coverage, which `make_glyph_masks` makes.
    Masks,
    /// Nothing is drawn, as for an invisible font.
    #[default]
    Nothing,
    /// The host does not hold the font.
    UnknownFont,
    /// The font has glyphs in color, and the matrix turns, skews or flips, where masks in color are not drawn.
    ColorGlyphs,
    /// As paths, as the glyphs are too large for masks.
    Paths,
    /// With LCD antialiasing that no mask is made for: on macOS, text with subpixel antialiased font smoothing.
    SubpixelAntialiasing,
    /// At places that were not measured: on Windows, under a matrix that turns, skews or flips, where Skia makes the
    /// masks.
    UnmeasuredPlacement,
}

/// What the masks of the glyphs of a run hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum GlyphMaskFormat {
    /// One byte of coverage per pixel.
    #[default]
    Coverage,
    /// Three bytes of coverage per pixel, for the red, the green and the blue part of the pixel in this order, for LCD
    /// text.
    Lcd,
    /// Four bytes per pixel: the glyph in its own colors, premultiplied BGRA, as for emoji.
    Color,
}

/// What of the color of a run the masks of its glyphs depend on, apart from LCD masks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum GlyphMaskColorKey {
    /// The red, the green and the blue of the color.
    #[default]
    Rgb,
    /// The luminance class of the color, see `luminance_class()` of the glyph masks.
    Luminance,
    /// The top 2 bits of each of the red, the green and the blue.
    TopTwoBitsOfChannels,
}

/// How the pixels of an image frame are stored, for the GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ImageFramePixelFormat {
    /// 8-bit BGRA with premultiplied alpha.
    Bgra8888Premultiplied,
    /// 8-bit BGRA with alpha apart from color.
    Bgra8888Unpremultiplied,
    /// 8-bit BGR, and a fourth byte that does not count: every pixel is opaque.
    Bgrx8888,
    /// 8-bit RGBA with premultiplied alpha.
    Rgba8888Premultiplied,
    /// 8-bit RGBA with alpha apart from color.
    Rgba8888Unpremultiplied,
    /// 8-bit RGB, and a fourth byte that does not count: every pixel is opaque.
    Rgbx8888,
    /// Any other layout, which the GPU does not take.
    Other,
}

/// The pixels of an image frame, which the host lends for one call.
#[repr(C)]
pub struct FfiImageFramePixels {
    /// The identity of these pixels. No other pixels ever have it, and it is never 0.
    pub id: u64,
    pub data: *const u8,
    /// Bytes per row.
    pub stride: usize,
    pub size: IntSize,
    pub format: ImageFramePixelFormat,
    /// The color space that the pixels are converted from when they are drawn into an sRGB target.
    pub color_space: FfiColorSpace,
}

/// The kind of description of a color space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ColorSpaceKind {
    /// The pixels are drawn into an sRGB target as they are.
    #[default]
    Srgb,
    /// The parametric curve of ICC.1, section 10.18.
    Parametric,
    /// SMPTE ST 2084.
    Pq,
    /// ARIB STD-B67.
    Hlg,
    /// A color space that has no description here.
    Other,
    /// The bytes of an ICC profile.
    Icc,
}

/// A color space from the host. For ICC, the host lends the bytes only for the call that passes this value.
/// The receiver resolves them into owned data during that call.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct FfiColorSpace {
    pub kind: ColorSpaceKind,
    /// Rows of the map from linear light to XYZ D50.
    pub to_xyz_d50: [[f32; 3]; 3],
    /// g, a, b, c, d, e and f of the parametric curve. For PQ, a is the luminance in cd/m² that maps to 1. For HLG, a
    /// is that luminance, b is the luminance of the peak, and c is the system gamma.
    pub transfer: [f32; 7],
    pub icc_data: *const u8,
    pub icc_size: usize,
}

/// A plane of a video frame in memory: row r starts at `data + r * stride`.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct FfiVideoPlane {
    pub data: *const u8,
    /// Bytes per row.
    pub stride: usize,
    /// Bytes of the plane.
    pub size: usize,
}

/// A frame that a video sink shows, which the host lends for one call.
#[repr(C)]
pub struct FfiVideoFramePlanes {
    /// The identity of the frame. No other frame ever has it, and it is never 0.
    pub frame_id: u64,
    pub size: IntSize,
    pub bit_depth: u8,
    /// Whether the chroma planes have half the samples along x, and along y.
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    /// Whether the planes are in memory. Where a decoder holds the frame in a surface of its own, they are not.
    pub in_memory: bool,
    /// The planes of Y, U and V. A sample of more than 8 bits takes two bytes, with the value in the low bits.
    pub planes: [FfiVideoPlane; 3],
    /// The MatrixCoefficients of ITU-T H.273.
    pub matrix_coefficients: u8,
    pub full_range: bool,
    /// The color space of the R'G'B' values.
    pub color_space: FfiColorSpace,
    /// For PQ and HLG, the luminance of the brightest light of the content in cd/m² that the frame tells, or 0.
    pub peak_luminance: f32,
    /// For a frame in a surface of a hardware decoder: textures over its planes on the device of the renderer, as
    /// `VideoPlanes::BiplanarTextures` of the renderer takes them, for samples of `bit_depth` bits. Each holds the
    /// frame, so that the decoder does not decode into the surface again, until it is given up. The receiver takes both
    /// over. Null where the host has none.
    pub surface_planes: [FfiRendererImage; 2],
}

/// The number of words that tell strikes apart.
pub const STRIKE_WORDS: usize = 11;

/// The context that a staged rasterization is painted as, which no context has. The host lends the resources that were
/// staged for the rasterization as those of its page, see `RasterHost::rasterize_staged()`.
pub const STAGED_RASTERIZATION_CONTEXT_ID: u64 = 0x2000_0000_0000_0000;

/// How the host draws the glyphs of a run.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FfiGlyphRunFont {
    pub drawing: GlyphRunDrawing,
    /// The ascent of the font, which the run adds to the y of each glyph.
    pub ascent: f32,
    /// What of the color the masks depend on.
    pub mask_color_key: GlyphMaskColorKey,
    /// What the masks hold. LCD masks depend on the color through the top 3 bits of each channel.
    pub mask_format: GlyphMaskFormat,
    /// Everything else that the masks depend on: the typeface and its variations, the size and style of the font, and
    /// the linear part of the matrix. The text settings are the same for all surfaces. Equal words name the same masks.
    pub strike: [u32; STRIKE_WORDS],
}

/// A glyph mask to make: the glyph, placed at a whole pixel plus `subpixel_x` quarters of a pixel along x and
/// `subpixel_y` quarters along y.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FfiGlyphMaskRequest {
    pub glyph_id: u16,
    pub subpixel_x: u8,
    pub subpixel_y: u8,
}

/// The entry points of the mechanism the core drives, and the object they are called on:
/// `Compositor::RustFFI::FfiRasterHost`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfiRasterHost {
    pub host: *mut c_void,

    /// A new surface with one reference that the caller takes over, or null where it could not be made. The surface is
    /// made like the one given, or for the GPU the compositor renders with where none is given. It can also inherit
    /// LCD text for pixel-aligned copies.
    pub create_surface:
        unsafe extern "C" fn(*mut c_void, IntSize, *const PaintingSurface, bool, PixelRange) -> *const PaintingSurface,
    pub surface_save: unsafe extern "C" fn(*const PaintingSurface) -> i32,
    pub surface_restore_to_count: unsafe extern "C" fn(*const PaintingSurface, i32),
    pub surface_translate: unsafe extern "C" fn(*const PaintingSurface, f32, f32),
    pub surface_scale: unsafe extern "C" fn(*const PaintingSurface, f32, f32),
    pub surface_clip_rect: unsafe extern "C" fn(*const PaintingSurface, IntRect),
    pub surface_clear: unsafe extern "C" fn(*const PaintingSurface, Color),
    /// Arguments: the target, the source, the rect of the source drawn, the rect of the target it is drawn into, how
    /// it is blended, and how it is sampled. Answers false where no snapshot of the source could be taken, which then
    /// draws nothing.
    pub surface_draw_surface: unsafe extern "C" fn(
        *const PaintingSurface,
        *const PaintingSurface,
        IntRect,
        IntRect,
        SurfaceBlend,
        SurfaceSampling,
    ) -> bool,
    pub flush_surface: unsafe extern "C" fn(*const PaintingSurface),
    /// Writes where the pixels of the surface are in memory, where Skia paints them on the CPU in 8-bit BGRA with
    /// premultiplied alpha in sRGB, and answers false for any other surface. Where the second argument is set, Skia is
    /// told first that the pixels change.
    /// Any ICC bytes are lent only during this call. The caller requires a predefined color space.
    pub surface_pixels: unsafe extern "C" fn(*const PaintingSurface, bool, *mut FfiSurfacePixels) -> bool,
    /// Writes the matrix and the clip that draws into the surface go through.
    pub surface_canvas_state: unsafe extern "C" fn(*const PaintingSurface, *mut FfiCanvasState),
    /// Gives the memory of the pixels of a surface made with discardable pixels back to the system, after which they
    /// read as transparent. Answers false, and does nothing, for other surfaces.
    pub discard_surface_pixels: unsafe extern "C" fn(*const PaintingSurface) -> bool,

    /// Arguments: the host, the context, the surface, whose resources it draws with, whether it allows LCD text,
    /// the gain map headroom (1.0 where it is disabled), and where the painter is written. The painting lasts until `end_painting`, and paintings nest.
    pub begin_painting: unsafe extern "C" fn(
        *mut c_void,
        u64,
        *const PaintingSurface,
        PaintingResources,
        bool,
        f32,
        *mut FfiRasterPainter,
    ),
    pub end_painting: unsafe extern "C" fn(*mut c_void),
    /// Writes how Skia draws the glyphs of the run.
    pub glyph_run_font: unsafe extern "C" fn(*mut c_void, *const FfiGlyphRun, *mut FfiGlyphRunFont),
    /// Answers the `Gfx::Font` that the run draws with, lent for the call, or null where the host holds none.
    pub glyph_run_gfx_font: unsafe extern "C" fn(*mut c_void, *const FfiGlyphRun) -> *const c_void,
    /// Makes the masks of glyphs of a run that Skia draws from masks, as Skia draws each glyph alone in the color,
    /// which is opaque except for LCD masks: with FreeType on Linux, CoreText on macOS and DirectWrite on Windows, with
    /// HarfBuzz for glyphs in color on Linux and Windows, and with Skia elsewhere.
    /// Hands each mask to the receiver with the index of its request, the rect it covers next to the pixel that the
    /// glyph is placed at, and its pixels row after row, with the bytes per pixel of the format that `glyph_run_font`
    /// answered. A mask of one byte per pixel can also stand for an LCD mask, as gray coverage. A rect with a negative
    /// width tells that no mask could be made.
    pub make_glyph_masks: unsafe extern "C" fn(
        *mut c_void,
        *const FfiGlyphRun,
        Color,
        ak::Span<'_, FfiGlyphMaskRequest>,
        *mut c_void,
        unsafe extern "C" fn(*mut c_void, usize, IntRect, ak::Span<'_, u8>),
    ),

    /// Makes a store of the context, writing what it made. Answers false where none could be made.
    /// Arguments: the context, the kind and size of the store, and where the store is written.
    pub create_store: unsafe extern "C" fn(*mut c_void, u64, StoreKind, IntSize, *mut FfiNewStore) -> bool,
    /// Arguments: the presentation, the context, whether the stores were added to those it has rather than replacing
    /// them, and the stores with their images, which it takes over.
    pub publish_stores: unsafe extern "C" fn(*mut c_void, u64, u64, bool, ak::Span<'_, i32>, ak::Span<'_, *mut c_void>),
    /// Arguments: the presentation, the context, and the stores that it no longer has.
    pub retire_published_stores: unsafe extern "C" fn(*mut c_void, u64, u64, ak::Span<'_, i32>),

    /// A new surface of the size, made like the one given, with one reference that the caller takes over, or null
    /// where none could be made. Where the renderer that draws through wgpu draws the surface through an image over the
    /// memory that the window server shows, the host also writes that image, which the caller takes over.
    pub create_presentable_surface: unsafe extern "C" fn(
        *mut c_void,
        IntSize,
        *const PaintingSurface,
        PixelRange,
        *mut FfiRendererImage,
    ) -> *const PresentableSurface,

    pub set_iosurface_content_headroom: unsafe extern "C" fn(*mut c_void, f32),

    pub live_content: unsafe extern "C" fn(
        *mut c_void,
        u64,
        ak::Span<'_, u64>,
        *mut c_void,
        unsafe extern "C" fn(*mut c_void, *const FfiLiveContent<'_>),
    ),

    /// Submits the GPU work drawn into the surface, or into the surfaces the window server shows where it is null,
    /// answering a token that `compositor_core_gpu_work_finished` hands back once it is done, on a later turn. The
    /// fourth argument tells that the frame is in a texture of the renderer, whose GPU work the core submitted through
    /// wgpu. The last one is a sync file that becomes readable once the GPU is done with that work, which the host takes
    /// over and closes, or -1 where the host is to poll the device of the renderer instead.
    pub submit_frame: unsafe extern "C" fn(*mut c_void, u64, *const PaintingSurface, bool, i32) -> u64,
    /// Calls `compositor_core_frame_ready_for_hand_off` with the token on a later turn, once the work is scheduled.
    pub hand_off_once_gpu_work_is_scheduled: unsafe extern "C" fn(*mut c_void, u64),
    /// Writes the GPU that the main thread's Skia context paints with, where it paints with Direct3D 12, which the
    /// window server of Windows shows the surfaces of that context on. Answers false otherwise.
    pub window_server_gpu_device: unsafe extern "C" fn(*mut c_void, *mut FfiWindowServerGpuDevice) -> bool,
    /// A surface over a buffer of a swap chain, an `ID3D12Resource` of the size, with one reference that the caller
    /// takes over, or null where it could not be made.
    pub wrap_d3d12_resource_as_surface:
        unsafe extern "C" fn(*mut c_void, *mut c_void, IntSize) -> *const PaintingSurface,
    /// Flushes what was drawn into the surface, which a swap chain then presents.
    pub flush_surface_for_presentation: unsafe extern "C" fn(*const PaintingSurface),
    /// Waits until the GPU is done with every work submitted to it.
    pub finish_gpu_work: unsafe extern "C" fn(*mut c_void),
    pub log_presented_frame: unsafe extern "C" fn(*mut c_void, u64, IntRect),
    /// Answers whether the process has a stats log, which takes the events of `log_stats_event`.
    pub has_stats_log: unsafe extern "C" fn(*mut c_void) -> bool,
    /// Arguments: the host, the name of an event, and its data as a JSON object. Writes the event to the stats log of
    /// the process, where it has one.
    pub log_stats_event: unsafe extern "C" fn(*mut c_void, ak::Span<'_, u8>, ak::Span<'_, u8>),
    /// Calls `compositor_core_presented_store_released` on a later turn.
    pub release_store_later: unsafe extern "C" fn(*mut c_void, u64, i32),

    /// Arguments: whether the display is known, the display, and its refresh rate.
    pub request_vsync: unsafe extern "C" fn(*mut c_void, bool, u64, f64),
    pub most_recent_tick_time: unsafe extern "C" fn(*mut c_void, bool, u64, i64, f64, *mut i64) -> bool,
    /// Updates every video sink, and hands the receiver the contexts that draw a sink with a new frame.
    pub update_video_sinks:
        unsafe extern "C" fn(*mut c_void, *mut c_void, unsafe extern "C" fn(*mut c_void, ak::Span<'_, u64>)),
    pub context_video_sinks_require_updates: unsafe extern "C" fn(*mut c_void, u64) -> bool,
    pub set_maximum_display_refresh_rate: unsafe extern "C" fn(*mut c_void, f64),

    /// Maps the shared memory of the descriptor, which it takes over, answering a mapping that `unmap_shared_memory`
    /// drops, or null where the descriptor does not hold that much. Writes where the memory is and its size.
    pub map_shared_memory:
        unsafe extern "C" fn(*mut c_void, NativeHandle, u64, *mut *mut u8, *mut usize) -> *mut c_void,
    pub unmap_shared_memory: unsafe extern "C" fn(*mut c_void),
    /// Arguments: the context, and the ids of the image frames that a display list or a visual context tree draws.
    /// Has the context hold those it lacks of the image frames its client registered, and answers whether it then
    /// holds all of them.
    pub take_registered_image_frames: unsafe extern "C" fn(*mut c_void, u64, ak::Span<'_, u64>) -> bool,
    /// Arguments: the context, and what it draws. The host lets go of what it kept for the context that it no longer
    /// draws.
    pub set_drawn_resources: unsafe extern "C" fn(*mut c_void, u64, *const FfiDrawnResources<'_>),
    /// Arguments: the context, and the ids of the fonts that a display list draws. Answers whether the host holds all
    /// of them for the context.
    pub context_holds_fonts: unsafe extern "C" fn(*mut c_void, u64, ak::Span<'_, u64>) -> bool,
    /// Arguments: the context, an image frame that its page draws, the identity of the pixels of the frame that the
    /// caller holds, or 0, and a receiver. Answers the identity of the pixels that the frame has now, or 0 where the
    /// context holds no such frame. Where that identity differs from the one given, hands the receiver the pixels,
    /// which stay valid only until the receiver returns. This includes the bytes of an ICC profile.
    pub lend_image_frame_pixels: unsafe extern "C" fn(
        *mut c_void,
        u64,
        u64,
        u64,
        *mut c_void,
        unsafe extern "C" fn(*mut c_void, *const FfiImageFramePixels),
    ) -> u64,
    /// Arguments: the context and an image frame that its page draws. Answers whether force dark filters the image, as
    /// the Skia player asks the frame.
    pub image_frame_should_force_dark: unsafe extern "C" fn(*mut c_void, u64, u64) -> bool,
    /// Arguments: the context, a video sink that its page draws, the identity of the frame that the caller holds, or 0,
    /// and a receiver. Answers the identity of the frame that the sink shows now, or 0 where it shows none. Where that
    /// identity differs from the one given, hands the receiver the frame, which stays valid only until the receiver
    /// returns. This includes any ICC bytes.
    pub lend_video_frame_planes: unsafe extern "C" fn(
        *mut c_void,
        u64,
        u64,
        u64,
        *mut c_void,
        unsafe extern "C" fn(*mut c_void, *const FfiVideoFramePlanes),
    ) -> u64,
    /// Arguments: the client, a video sink, the generation of the frame of the sink that the 2D canvases of the client
    /// hold, the identity of the frame that the caller holds, or 0, and a receiver. As `lend_video_frame_planes`, for
    /// that frame.
    pub lend_held_video_frame_planes: unsafe extern "C" fn(
        *mut c_void,
        u64,
        u64,
        u64,
        u64,
        *mut c_void,
        unsafe extern "C" fn(*mut c_void, *const FfiVideoFramePlanes),
    ) -> u64,
    /// Arguments: the context and a canvas. Answers the surface of the canvas that the page of the context draws, lent
    /// for the call, or null where there is none.
    pub canvas_surface: unsafe extern "C" fn(*mut c_void, u64, u64) -> *const PaintingSurface,
    /// Arguments: the client, the token it staged the rasterization under, and the fonts and image frames the display
    /// list draws. Answers whether the rasterization is staged with all of them. A staged rasterization draws no video
    /// frames, so the sinks are not asked about.
    pub staged_rasterization_has_resources:
        unsafe extern "C" fn(*mut c_void, u64, u64, ak::Span<'_, u64>, ak::Span<'_, u64>) -> bool,
    /// Answers a surface over the target of the staged rasterization, lent until `finish_staged_rasterization`, or null
    /// for a target that cannot be painted into. Until then, the host lends the resources that were staged for it as
    /// those of the page of `STAGED_RASTERIZATION_CONTEXT_ID`.
    pub begin_staged_rasterization: unsafe extern "C" fn(*mut c_void, u64, u64) -> *const PaintingSurface,
    /// Drops what was staged.
    pub finish_staged_rasterization: unsafe extern "C" fn(*mut c_void, u64, u64),

    /// Reserves canvas IDs that name nothing else, as many as asked for, and answers the first of them.
    pub reserve_canvas_ids: unsafe extern "C" fn(*mut c_void, u64) -> u64,
    /// Arguments: the client, the canvas, the size of the context, whether it has alpha, whether it will be read
    /// frequently, and the color space of its pixels. Answers whether the context could be made.
    pub create_canvas_2d_context: unsafe extern "C" fn(
        *mut c_void,
        u64,
        CanvasId,
        IntSize,
        bool,
        bool,
        Web_Bindings_PredefinedColorSpace,
    ) -> bool,
    pub destroy_canvas_2d_context: unsafe extern "C" fn(*mut c_void, u64, CanvasId),
    /// Arguments: the client, the canvas, the rect, the alpha type and the color space of the pixels, where they go,
    /// how many bytes fit there, and where the size of what was read is written.
    pub read_back_canvas_2d_pixels: unsafe extern "C" fn(
        *mut c_void,
        u64,
        CanvasId,
        IntRect,
        u8,
        Web_Bindings_PredefinedColorSpace,
        *mut u8,
        usize,
        *mut IntSize,
    ) -> bool,
    /// Arguments: the client, the canvas of a context it made, and where the painter is written. The painting lasts
    /// until `end_canvas_2d_painting`.
    pub begin_canvas_2d_painting: unsafe extern "C" fn(*mut c_void, u64, CanvasId, *mut FfiCanvas2DPainter),
    /// Answers whether the painting sampled a frame of a video on the GPU.
    pub end_canvas_2d_painting: unsafe extern "C" fn(*mut c_void) -> bool,
    /// Arguments: the client and the canvas. Makes what the context drew the content the canvas shows, and answers
    /// whether it could.
    pub present_canvas_2d_context: unsafe extern "C" fn(*mut c_void, u64, CanvasId) -> bool,
    /// Arguments: the client and canvases of its contexts. Submits the GPU work drawn into their surfaces.
    pub flush_canvas_2d_contexts: unsafe extern "C" fn(*mut c_void, u64, ak::Span<'_, CanvasId>),

    /// Answers the address of the GL function of the name, or null.
    pub gl_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *const c_void,
    /// Arguments: the client, the canvas, and what its context is made with. Answers whether a GL context with a
    /// drawing buffer could be made.
    pub create_webgl_context: unsafe extern "C" fn(*mut c_void, u64, CanvasId, ContextOptions) -> bool,
    pub destroy_webgl_context: unsafe extern "C" fn(*mut c_void, u64, CanvasId),
    /// Makes the GL context of the client's canvas current, and writes its default framebuffer and renderbuffer.
    pub make_webgl_context_current: unsafe extern "C" fn(*mut c_void, u64, CanvasId, *mut DefaultBuffers),
    pub set_webgl_drawing_buffer_size: unsafe extern "C" fn(*mut c_void, u64, CanvasId, IntSize),
    /// Arguments: the client, the canvas, whether the drawing buffer is preserved, and whether the frame presented last
    /// goes on being shown where there is one.
    pub present_webgl_context: unsafe extern "C" fn(*mut c_void, u64, CanvasId, bool, bool) -> PresentOutcome,
    /// Arguments: the client, the canvas, whether the frame presented last is read rather than the drawing buffer, the
    /// rect, where the pixels go, how many bytes fit there, and where the size of what was read is written.
    pub read_back_webgl_drawing_buffer:
        unsafe extern "C" fn(*mut c_void, u64, CanvasId, bool, IntRect, *mut u8, usize, *mut IntSize) -> bool,
    pub webgl_can_copy_images_into_textures: unsafe extern "C" fn(*mut c_void, u64, CanvasId) -> bool,
    /// Arguments: the client, the sink of the video, the generation of its frame, and where the frame and its size are
    /// written. Answers whether the client holds that frame.
    pub held_video_frame: unsafe extern "C" fn(*mut c_void, u64, u64, u64, *mut FfiCppObject, *mut IntSize) -> bool,
    /// Writes an image of the frame on the GPU, which is null where there cannot be one.
    pub video_frame_image: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut FfiCppObject),
    pub copy_video_frame_image_into_bound_texture:
        unsafe extern "C" fn(*mut c_void, u64, CanvasId, *mut c_void, VideoFrameCopy) -> bool,
    pub convert_image_source_for_webgl: unsafe extern "C" fn(
        *mut c_void,
        u64,
        FfiImageSource,
        FfiImageConversion,
        *mut FfiConvertedPixels,
    ) -> FfiImageConversionOutcome,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfiImageSource {
    pub is_held_video_frame: bool,
    pub id: u64,
    pub generation: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfiImageConversion {
    /// A `Gfx::ExportFormat`.
    pub export_format: u8,
    pub flip_y: bool,
    pub premultiply_alpha: bool,
    pub has_target_size: bool,
    pub target_size: IntSize,
}

#[repr(C)]
pub struct FfiConvertedPixels {
    pub pixels: FfiCppObject,
    pub data: *const u8,
    pub size: usize,
    pub width: i32,
    pub height: i32,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FfiImageConversionOutcome {
    Converted,
    UnknownImageFrame,
    Failed,
}

pub struct ConvertedPixels {
    _owner: CppObject,
    data: *const u8,
    size: usize,
}

impl AsRef<[u8]> for ConvertedPixels {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: The owner keeps the bytes for as long as this lives, and nothing writes them.
        unsafe { ak::slice_from_raw_parts(self.data, self.size) }
    }
}

/// Shared memory that WebContent sent, mapped until this is dropped.
pub struct SharedMemory {
    mapping: NonNull<c_void>,
    data: *mut u8,
    len: usize,
    unmap: unsafe extern "C" fn(*mut c_void),
}

impl SharedMemory {
    pub fn as_ptr(&self) -> *mut u8 {
        self.data
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        // SAFETY: The mapping came from the host, and nothing uses it after this.
        unsafe { (self.unmap)(self.mapping.as_ptr()) };
    }
}

/// The entry points, and the renderer that composites surfaces through wgpu where the Compositor has a wgpu device.
#[derive(Clone)]
pub struct RasterHost(
    FfiRasterHost,
    Option<Rc<GpuComposition>>,
    Option<(Rc<PaintingSurface>, FfiCanvasState)>,
);

impl RasterHost {
    /// # Safety
    ///
    /// `ffi.host` must outlive the `RasterHost`, and none of its entry points may call back into the core.
    pub unsafe fn new(ffi: FfiRasterHost) -> Self {
        Self(ffi, None, None)
    }

    /// Has clears and draws of a surface into another go through wgpu on the device where they can, and with
    /// `shared_textures`, stores that the presentation shares be textures of the device.
    pub fn compositing_through(self, device: &GpuDevice, shared_textures: Option<SharedTextures>) -> Self {
        let composition = Rc::new(GpuComposition::new(device, shared_textures, self.0));
        crate::surfaces::gpu_composition::set_main_composition(&composition);
        Self(self.0, Some(composition), None)
    }

    pub fn composition(&self) -> Option<&Rc<GpuComposition>> {
        self.1.as_ref()
    }

    /// The longest side of a surface that the GPU draws into, or None where Skia draws into surfaces of any size.
    pub fn largest_surface_side(&self) -> Option<i32> {
        self.1
            .as_ref()
            .map(|composition| composition.max_texture_side().min(i32::MAX as u32) as i32)
    }

    fn host(&self) -> *mut c_void {
        self.0.host
    }

    pub fn create_surface(
        &self,
        size: IntSize,
        like: Option<&Rc<PaintingSurface>>,
        inherits_lcd_text: bool,
        pixel_range: PixelRange,
    ) -> Option<Rc<PaintingSurface>> {
        let like = like.map_or(std::ptr::null(), Rc::as_ptr);
        // SAFETY: The host outlives this, and hands over a new surface or null.
        unsafe {
            PaintingSurface::adopted_from_ffi((self.0.create_surface)(
                self.host(),
                size,
                like,
                inherits_lcd_text,
                pixel_range,
            ))
        }
    }

    pub fn save(&self, surface: &Rc<PaintingSurface>) -> i32 {
        // SAFETY: The surface is live.
        unsafe { (self.0.surface_save)(Rc::as_ptr(surface)) }
    }

    pub fn restore_to_count(&self, surface: &Rc<PaintingSurface>, count: i32) {
        // SAFETY: The surface is live.
        unsafe { (self.0.surface_restore_to_count)(Rc::as_ptr(surface), count) };
    }

    pub fn translate(&self, surface: &Rc<PaintingSurface>, x: f32, y: f32) {
        // SAFETY: The surface is live.
        unsafe { (self.0.surface_translate)(Rc::as_ptr(surface), x, y) };
    }

    pub fn scale(&self, surface: &Rc<PaintingSurface>, x: f32, y: f32) {
        // SAFETY: The surface is live.
        unsafe { (self.0.surface_scale)(Rc::as_ptr(surface), x, y) };
    }

    pub fn clip_rect(&self, surface: &Rc<PaintingSurface>, rect: IntRect) {
        // SAFETY: The surface is live.
        unsafe { (self.0.surface_clip_rect)(Rc::as_ptr(surface), rect) };
    }

    pub(crate) fn with_canvas_clip<T>(
        &self,
        surface: &Rc<PaintingSurface>,
        clip: IntRect,
        paint: impl FnOnce() -> T,
    ) -> T {
        let save_count = self.save(surface);
        self.clip_rect(surface, clip);
        let result = paint();
        self.restore_to_count(surface, save_count);
        result
    }

    /// Carries a clip of an untransformed surface in device pixels. A fallback applies it to the canvas.
    pub(crate) fn with_composite_clip<T>(
        &self,
        surface: &Rc<PaintingSurface>,
        clip: IntRect,
        paint: impl FnOnce(&Self) -> T,
    ) -> T {
        if let Some(composition) = &self.1 {
            let mut state = self
                .composite_state(surface)
                .unwrap_or_else(|| composition.canvas_state(surface));
            if state.is_scale_translate
                && state.clip_is_rect
                && state.scale_x == 1.0
                && state.scale_y == 1.0
                && state.translate_x == 0.0
                && state.translate_y == 0.0
            {
                state.device_clip = state.device_clip.intersected(clip);
                return paint(&Self(self.0, self.1.clone(), Some((surface.clone(), state))));
            }
        }
        self.with_canvas_clip(surface, clip, || paint(self))
    }

    pub(crate) fn composite_state(&self, surface: &Rc<PaintingSurface>) -> Option<FfiCanvasState> {
        self.2
            .as_ref()
            .filter(|(target, _)| Rc::ptr_eq(target, surface))
            .map(|(_, state)| *state)
    }

    pub(crate) fn with_composite_clip_on_canvas<T>(
        &self,
        surface: &Rc<PaintingSurface>,
        paint: impl FnOnce() -> T,
    ) -> T {
        match self.composite_state(surface) {
            Some(state) => self.with_canvas_clip(surface, state.device_clip, paint),
            None => paint(),
        }
    }

    pub fn clear(&self, surface: &Rc<PaintingSurface>, color: Color) {
        let skia_clear = || {
            self.with_composite_clip_on_canvas(surface, || {
                // SAFETY: The surface is live.
                unsafe { (self.0.surface_clear)(Rc::as_ptr(surface), color) };
            });
        };
        match &self.1 {
            Some(composition) => composition.clear(surface, color, self.composite_state(surface), skia_clear),
            None => skia_clear(),
        }
    }

    pub fn draw_surface(
        &self,
        target: &Rc<PaintingSurface>,
        source: &Rc<PaintingSurface>,
        source_rect: IntRect,
        target_rect: IntRect,
        blend: SurfaceBlend,
        sampling: SurfaceSampling,
    ) -> bool {
        let skia_draw = || {
            self.with_composite_clip_on_canvas(target, || {
                // SAFETY: Both surfaces are live.
                unsafe {
                    (self.0.surface_draw_surface)(
                        Rc::as_ptr(target),
                        Rc::as_ptr(source),
                        source_rect,
                        target_rect,
                        blend,
                        sampling,
                    )
                }
            })
        };
        match &self.1 {
            Some(composition) => composition.draw_surface(
                target,
                source,
                source_rect,
                target_rect,
                blend,
                sampling,
                self.composite_state(target),
                skia_draw,
            ),
            None => skia_draw(),
        }
    }

    /// Copies the pixels of `source_rect` of the source into the target at `at`, as they are. Only where the GPU draws,
    /// for a target larger than it draws into, see `largest_surface_side()`.
    pub fn copy_pixels(
        &self,
        target: &Rc<PaintingSurface>,
        source: &Rc<PaintingSurface>,
        source_rect: IntRect,
        at: IntPoint,
    ) {
        if let Some(composition) = &self.1 {
            composition.copy_pixels(target, source, source_rect, at);
        }
    }

    pub fn flush(&self, surface: &Rc<PaintingSurface>) {
        if let Some(composition) = &self.1 {
            composition.make_pixels_current_to_present(surface, false);
        }
        // SAFETY: The surface is live.
        unsafe { (self.0.flush_surface)(Rc::as_ptr(surface)) };
        if let Some(composition) = &self.1 {
            composition.end_frame("flush");
        }
    }

    /// Flushes the surface that holds the frame of a context that its parent draws. The parent reads the surface as any
    /// other source: a GPU draw reads the texture, and Skia reads memory, which rule 2 of gpu_composition.rs makes
    /// current then. So with wgpu painting, no pixels move here, and the work goes to the GPU with the frame of the
    /// parent.
    pub fn flush_surface_drawn_by_parent(&self, surface: &Rc<PaintingSurface>) {
        // SAFETY: The surface is live.
        unsafe { (self.0.flush_surface)(Rc::as_ptr(surface)) };
        if let Some(composition) = &self.1 {
            composition.end_frame("flush");
        }
    }

    /// Paints the source into the surface. `content` names what the paint draws, where the caller has a name for it,
    /// see `GpuComposition::paint()`. Answers whether a painter of the GPU painted it.
    pub fn paint(
        &self,
        context_id: CompositorContextId,
        surface: &Rc<PaintingSurface>,
        resources: PaintingResources,
        allows_lcd_text: bool,
        content: Option<u128>,
        source: &PaintSource<'_>,
    ) -> bool {
        match &self.1 {
            Some(composition) => {
                composition.paint(context_id.0, surface, resources, allows_lcd_text, content, source, self)
            }
            None => {
                paint_through_host(&self.0, context_id.0, surface, resources, allows_lcd_text, source);
                false
            }
        }
    }

    pub fn create_store(&self, context_id: CompositorContextId, kind: StoreKind, size: IntSize) -> Option<NewStore> {
        let makes_gpu_images = self
            .1
            .as_ref()
            .is_some_and(|composition| composition.makes_shared_gpu_images());
        if kind == StoreKind::SharedGpuImage && self.1.is_some() && !makes_gpu_images {
            return None;
        }
        let mut store = FfiNewStore::default();
        // SAFETY: The host outlives this, and writes the store it made.
        if !unsafe { (self.0.create_store)(self.host(), context_id.0, kind, size, &raw mut store) } {
            // The host logged why, once. Stores are shared bitmaps from now on.
            if kind == StoreKind::SharedGpuImage
                && let Some(composition) = &self.1
            {
                composition.stop_sharing_textures();
            }
            return None;
        }
        // SAFETY: The host handed the image of the store over with it, if it made one.
        let renderer_image = unsafe { RendererImage::adopt(std::mem::take(&mut store.renderer_image)) };
        // SAFETY: The host handed the store over.
        let store = unsafe { NewStore::adopt(store) }?;
        if let Some(image) = renderer_image {
            let is_shown_from_texture = self
                .1
                .as_ref()
                .is_some_and(|composition| composition.show_from_texture(&store.surface, image));
            // A store of another kind than a shared GPU image also holds its pixels where whoever shows it reads them.
            if !is_shown_from_texture && kind == StoreKind::SharedGpuImage {
                return None;
            }
        }
        Some(store)
    }

    pub fn publish_stores(
        &self,
        presentation_id: u64,
        context_id: CompositorContextId,
        added: bool,
        publication: Publication,
    ) {
        let shared_images: Vec<*mut c_void> = publication
            .shared_images
            .into_iter()
            .map(SharedImageToPublish::into_raw)
            .collect();
        // SAFETY: The host outlives this, and takes the images over.
        unsafe {
            (self.0.publish_stores)(
                self.host(),
                presentation_id,
                context_id.0,
                added,
                ak::Span::new(&publication.bitmap_ids),
                ak::Span::new(&shared_images),
            );
        }
    }

    pub fn retire_published_stores(&self, presentation_id: u64, context_id: CompositorContextId, bitmap_ids: &[i32]) {
        // SAFETY: The host outlives this.
        unsafe {
            (self.0.retire_published_stores)(self.host(), presentation_id, context_id.0, ak::Span::new(bitmap_ids));
        }
    }

    pub fn create_presentable_surface(
        &self,
        size: IntSize,
        like: &Rc<PaintingSurface>,
        pixel_range: PixelRange,
    ) -> Option<Rc<PresentableSurface>> {
        let mut image = FfiRendererImage::default();
        // SAFETY: The host outlives this, and hands over a new surface or null, with the image that it writes.
        let (surface, image) = unsafe {
            let surface = PresentableSurface::adopted_from_ffi((self.0.create_presentable_surface)(
                self.host(),
                size,
                Rc::as_ptr(like),
                pixel_range,
                &raw mut image,
            ));
            (surface, RendererImage::adopt(image))
        };
        let Some(image) = image else {
            return surface;
        };
        // The window server shows the memory that the image is over, so the surface is of no use where the renderer
        // cannot draw into the image.
        let surface = surface?;
        self.1
            .as_ref()
            .is_some_and(|composition| composition.show_from_texture(surface.painting_surface(), image))
            .then_some(surface)
    }

    pub fn set_surface_content_headroom(&self, surface: &PresentableSurface, headroom: f32) {
        #[cfg(target_os = "macos")]
        if let Some(io_surface) = surface.io_surface() {
            // SAFETY: The presentable surface keeps the IOSurface alive.
            unsafe { (self.0.set_iosurface_content_headroom)(io_surface, headroom) };
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (surface, headroom);
    }

    pub fn live_content(&self, context_id: CompositorContextId, canvas_ids: &[u64]) -> LiveContent {
        unsafe extern "C" fn receive(receiver: *mut c_void, content: *const FfiLiveContent<'_>) {
            // SAFETY: The receiver is the content below, and the host lends what it found for the call.
            let (receiver, content) = unsafe { (&mut *receiver.cast::<LiveContent>(), &*content) };
            receiver.canvases = content
                .canvases
                .as_slice()
                .iter()
                .map(|canvas| {
                    let content = CanvasContent {
                        content_generation: canvas.content_generation,
                        // SAFETY: The host lends a live surface, of which this takes a reference of its own.
                        presentable_surface: unsafe {
                            PresentableSurface::retained_from_ffi(canvas.presentable_surface)
                        },
                    };
                    (canvas.id, content)
                })
                .collect();
            receiver.video_sinks = content
                .video_sinks
                .as_slice()
                .iter()
                .map(|sink| {
                    let frame = FfiCppObject {
                        object: sink.frame.object,
                        destroy: sink.frame.destroy,
                    };
                    let content = VideoSinkContent {
                        handle: sink.handle,
                        frame_id: sink.frame_id,
                        frame_has_surface: sink.frame_has_surface,
                        // SAFETY: The host hands the frame over, with the surface it is in, which lives as long as it does.
                        frame: unsafe { CppObject::adopt(frame) }.map(|frame| unsafe {
                            Rc::new(VideoFrameForWindowServer::new(
                                frame,
                                sink.frame_id,
                                sink.frame_surface,
                                sink.frame_visible_size,
                                sink.frame_color.metadata(),
                            ))
                        }),
                    };
                    (sink.handle, content)
                })
                .collect();
            receiver.image_frames = content
                .image_frames
                .as_slice()
                .iter()
                .map(|image| (image.id, *image))
                .collect();
        }
        let mut content = LiveContent::default();
        // SAFETY: The host outlives this, and answers synchronously.
        unsafe {
            (self.0.live_content)(
                self.host(),
                context_id.0,
                ak::Span::new(canvas_ids),
                (&raw mut content).cast(),
                receive,
            );
        }
        content
    }

    /// When a frame shown through the presentation can be handed to it.
    pub fn frame_hand_off_through_presentation() -> FrameHandOff {
        if cfg!(target_os = "macos") {
            FrameHandOff::OnceGpuWorkIsScheduled
        } else {
            FrameHandOff::OnceGpuWorkIsFinished
        }
    }

    pub fn submit_frame(&self, context_id: CompositorContextId, surface: Option<&Rc<PaintingSurface>>) -> u64 {
        let (is_shown_from_texture, work_done) = match (&self.1, surface) {
            (Some(composition), Some(surface)) => composition.make_pixels_current_to_present(surface, true),
            (Some(composition), None) => {
                composition.submit_waiting_work();
                (false, None)
            }
            (None, _) => (false, None),
        };
        let surface = surface.map_or(std::ptr::null(), Rc::as_ptr);
        let work_done = shared_texture::into_raw_file_descriptor(work_done);
        // SAFETY: The host outlives this, and the surface is live. The host takes the file over.
        let token =
            unsafe { (self.0.submit_frame)(self.host(), context_id.0, surface, is_shown_from_texture, work_done) };
        if let Some(composition) = &self.1 {
            composition.end_frame("submit_frame");
        }
        token
    }

    pub fn hand_off_once_gpu_work_is_scheduled(&self, token: u64) {
        // SAFETY: The host outlives this.
        unsafe { (self.0.hand_off_once_gpu_work_is_scheduled)(self.host(), token) };
    }

    pub fn log_presented_frame(&self, page_id: u64, damage_rect: IntRect) {
        // SAFETY: The host outlives this.
        unsafe { (self.0.log_presented_frame)(self.host(), page_id, damage_rect) };
    }

    pub fn release_store_later(&self, context_id: CompositorContextId, bitmap_id: i32) {
        // SAFETY: The host outlives this.
        unsafe { (self.0.release_store_later)(self.host(), context_id.0, bitmap_id) };
    }

    pub fn request_vsync(&self, display_id: Option<u64>, refresh_rate: f64) {
        // SAFETY: The host outlives this.
        unsafe {
            (self.0.request_vsync)(
                self.host(),
                display_id.is_some(),
                display_id.unwrap_or_default(),
                refresh_rate,
            );
        }
    }

    pub fn most_recent_tick_time(
        &self,
        display_id: Option<u64>,
        now: MonotonicTime,
        refresh_rate: f64,
    ) -> Option<MonotonicTime> {
        let mut tick_time = 0;
        // SAFETY: The host outlives this.
        let has_tick = unsafe {
            (self.0.most_recent_tick_time)(
                self.host(),
                display_id.is_some(),
                display_id.unwrap_or_default(),
                now.nanoseconds(),
                refresh_rate,
                &raw mut tick_time,
            )
        };
        has_tick.then(|| MonotonicTime::from_nanoseconds(tick_time))
    }

    /// Answers the contexts that draw a video sink with a new frame.
    pub fn update_video_sinks(&self) -> Vec<CompositorContextId> {
        unsafe extern "C" fn receive(receiver: *mut c_void, context_ids: ak::Span<'_, u64>) {
            // SAFETY: The receiver is the list below, and the host lends the IDs for the call.
            let receiver = unsafe { &mut *receiver.cast::<Vec<CompositorContextId>>() };
            receiver.extend(context_ids.as_slice().iter().map(|id| CompositorContextId(*id)));
        }
        let mut context_ids = Vec::new();
        // SAFETY: The host outlives this, and answers synchronously.
        unsafe { (self.0.update_video_sinks)(self.host(), (&raw mut context_ids).cast(), receive) };
        context_ids
    }

    pub fn context_video_sinks_require_updates(&self, context_id: CompositorContextId) -> bool {
        // SAFETY: The host outlives this.
        unsafe { (self.0.context_video_sinks_require_updates)(self.host(), context_id.0) }
    }

    pub fn set_maximum_display_refresh_rate(&self, refresh_rate: f64) {
        // SAFETY: The host outlives this.
        unsafe { (self.0.set_maximum_display_refresh_rate)(self.host(), refresh_rate) };
    }

    /// Copies the chunks packed in the shared memory they were sent in, whose sizes `sizes` lists, out, checks each copy
    /// and names it by what it holds.
    pub fn receive_display_list_chunks(
        &self,
        buffer: Core_AnonymousBuffer,
        sizes: &[PackedChunkSize],
    ) -> Result<Vec<ListChunk>, &'static str> {
        let Some(memory) = self.map_shared_memory(buffer) else {
            return Err("Display list buffer is smaller than it claims");
        };
        let Some(memory) = memory else {
            // SAFETY: Nothing is read from an empty buffer.
            return unsafe { receive_packed_chunks_from_shared_memory(std::ptr::null(), 0, sizes) };
        };
        // SAFETY: The mapping holds as many readable bytes until it is dropped, after the chunks are copied out.
        unsafe { receive_packed_chunks_from_shared_memory(memory.as_ptr(), memory.len(), sizes) }
    }

    /// Maps shared memory that WebContent sent, which is empty where the buffer holds nothing. None where the buffer
    /// does not hold as much memory as it claims.
    pub fn map_shared_memory(&self, buffer: Core_AnonymousBuffer) -> Option<Option<SharedMemory>> {
        let Some((size, file)) = buffer.shared_memory else {
            return Some(None);
        };
        #[cfg(unix)]
        let descriptor = std::os::fd::IntoRawFd::into_raw_fd(file.0);
        #[cfg(windows)]
        let descriptor = std::os::windows::io::IntoRawHandle::into_raw_handle(std::fs::File::from(file.0));
        let mut data = std::ptr::null_mut();
        let mut mapped_size = 0;
        // SAFETY: The host outlives this, and takes the descriptor over.
        let mapping =
            unsafe { (self.0.map_shared_memory)(self.host(), descriptor, size, &raw mut data, &raw mut mapped_size) };
        let mut memory = SharedMemory {
            mapping: NonNull::new(mapping)?,
            data,
            len: mapped_size,
            unmap: self.0.unmap_shared_memory,
        };
        memory.len = usize::try_from(size).ok().filter(|&size| size <= mapped_size)?;
        Some(Some(memory))
    }

    pub fn take_registered_image_frames(&self, context_id: CompositorContextId, image_frame_ids: &[u64]) -> bool {
        // SAFETY: The host outlives this, and reads the ids during the call.
        unsafe { (self.0.take_registered_image_frames)(self.host(), context_id.0, ak::Span::new(image_frame_ids)) }
    }

    pub fn set_drawn_resources(&self, context_id: CompositorContextId, resources: &FfiDrawnResources<'_>) {
        if let Some(composition) = &self.1 {
            composition.keep_only_glyphs_of_fonts(context_id.0, Some(resources.font_ids.as_slice()));
            composition.keep_only_image_frames(context_id.0, Some(resources.image_frame_ids.as_slice()));
            composition.keep_only_video_sinks(context_id.0, Some(resources.video_sink_handles.as_slice()));
        }
        // SAFETY: The host outlives this, and reads the IDs during the call.
        unsafe { (self.0.set_drawn_resources)(self.host(), context_id.0, resources) };
    }

    /// Lets go of what the GPU kept for the context, which is gone.
    pub fn context_destroyed(&self, context_id: CompositorContextId) {
        if let Some(composition) = &self.1 {
            composition.keep_only_glyphs_of_fonts(context_id.0, None);
            composition.keep_only_image_frames(context_id.0, None);
            composition.keep_only_video_sinks(context_id.0, None);
            composition.forget_context(context_id.0);
        }
    }

    pub fn context_holds_fonts(&self, context_id: CompositorContextId, font_ids: &[u64]) -> bool {
        // SAFETY: The host outlives this, and reads the ids during the call.
        unsafe { (self.0.context_holds_fonts)(self.host(), context_id.0, ak::Span::new(font_ids)) }
    }

    pub fn staged_rasterization_has_resources(
        &self,
        client: u64,
        token: u64,
        font_ids: &[u64],
        image_frame_ids: &[u64],
    ) -> bool {
        // SAFETY: The host outlives this, and reads the IDs during the call.
        unsafe {
            (self.0.staged_rasterization_has_resources)(
                self.host(),
                client,
                token,
                ak::Span::new(font_ids),
                ak::Span::new(image_frame_ids),
            )
        }
    }

    /// Drops what the client staged under the token, without painting it.
    pub fn discard_staged_rasterization(&self, client: u64, token: u64) {
        // SAFETY: The host outlives this.
        unsafe { (self.0.finish_staged_rasterization)(self.host(), client, token) };
    }

    /// Paints the source into the target of a staged rasterization, with `origin` of the source at the top left of the
    /// target, and drops what was staged. The target is painted as the page of `STAGED_RASTERIZATION_CONTEXT_ID`, as
    /// `paint()` paints, and the GPU keeps nothing of that context after. Answers whether the target was painted.
    pub fn rasterize_staged(&self, client: u64, token: u64, origin: FloatPoint, source: &PaintSource<'_>) -> bool {
        // SAFETY: The host outlives this, and lends a surface until the rasterization finishes, or answers null.
        let target = unsafe { (self.0.begin_staged_rasterization)(self.host(), client, token) };
        let painted = !target.is_null();
        if painted {
            // SAFETY: The host lends a live surface.
            let target = unsafe { PaintingSurface::retained_from_ffi(target) };
            match self.largest_surface_side() {
                Some(side) if target.size().width > side || target.size().height > side => {
                    self.paint_staged_in_parts(&target, origin, source, side);
                }
                _ => self.paint_staged(&target, origin, source),
            }
            if let Some(composition) = &self.1 {
                composition.make_pixels_current_to_present(&target, false);
            }
        }
        // SAFETY: The host outlives this.
        unsafe { (self.0.finish_staged_rasterization)(self.host(), client, token) };
        // The finish drops the target, so the end of the frame keeps its texture as a spare.
        if let Some(composition) = self.1.as_ref().filter(|_| painted) {
            self.context_destroyed(CompositorContextId(STAGED_RASTERIZATION_CONTEXT_ID));
            composition.end_frame("staged rasterization");
        }
        painted
    }

    /// Paints a staged rasterization into a surface, which it clears first.
    fn paint_staged(&self, surface: &Rc<PaintingSurface>, origin: FloatPoint, source: &PaintSource<'_>) {
        self.clear(surface, Color::TRANSPARENT);
        self.translate(surface, -origin.x, -origin.y);
        let on_gpu = self.paint(
            CompositorContextId(STAGED_RASTERIZATION_CONTEXT_ID),
            surface,
            PaintingResources::Page,
            false,
            None,
            source,
        );
        if let Some(composition) = &self.1 {
            composition.count_staged_rasterization(on_gpu);
        }
    }

    /// Paints a staged rasterization whose target is larger than the GPU draws into in parts, see `parts_on_axis()`, and
    /// copies each part into the target, as a screenshot is painted.
    fn paint_staged_in_parts(
        &self,
        target: &Rc<PaintingSurface>,
        origin: FloatPoint,
        source: &PaintSource<'_>,
        part_side: i32,
    ) {
        // Where a part cannot be made, the target stays transparent.
        self.clear(target, Color::TRANSPARENT);
        let size = target.size();
        let rows = parts_on_axis(size.height, part_side);
        for (x, width, painted_x, painted_width) in parts_on_axis(size.width, part_side) {
            for &(y, height, painted_y, painted_height) in &rows {
                let painted_size = IntSize {
                    width: painted_width,
                    height: painted_height,
                };
                let Some(painted) = self.create_surface(painted_size, Some(target), false, target.pixel_range()) else {
                    continue;
                };
                let painted_origin = FloatPoint {
                    x: origin.x + painted_x as f32,
                    y: origin.y + painted_y as f32,
                };
                self.paint_staged(&painted, painted_origin, source);
                self.copy_pixels(
                    target,
                    &painted,
                    IntRect::new(x - painted_x, y - painted_y, width, height),
                    IntPoint { x, y },
                );
            }
        }
    }

    pub fn reserve_canvas_ids(&self, count: u64) -> u64 {
        // SAFETY: The host outlives this.
        unsafe { (self.0.reserve_canvas_ids)(self.host(), count) }
    }

    pub fn create_canvas_2d_context(
        &self,
        client: u64,
        canvas_id: CanvasId,
        size: IntSize,
        alpha: bool,
        will_read_frequently: bool,
        color_space: Web_Bindings_PredefinedColorSpace,
    ) -> bool {
        // SAFETY: The host outlives this.
        unsafe {
            (self.0.create_canvas_2d_context)(
                self.host(),
                client,
                canvas_id,
                size,
                alpha,
                will_read_frequently,
                color_space,
            )
        }
    }

    pub fn destroy_canvas_2d_context(&self, client: u64, canvas_id: CanvasId) {
        // SAFETY: The host outlives this.
        unsafe { (self.0.destroy_canvas_2d_context)(self.host(), client, canvas_id) };
    }

    pub fn read_back_canvas_2d_pixels(
        &self,
        client: u64,
        canvas_id: CanvasId,
        rect: IntRect,
        alpha_type: Gfx_AlphaType,
        color_space: Web_Bindings_PredefinedColorSpace,
        pixels: &SharedMemory,
    ) -> Option<IntSize> {
        let mut size = IntSize::default();
        // SAFETY: The host outlives this, the mapping holds as many writable bytes, and the host writes the size.
        unsafe {
            (self.0.read_back_canvas_2d_pixels)(
                self.host(),
                client,
                canvas_id,
                rect,
                alpha_type as u8,
                color_space,
                pixels.as_ptr(),
                pixels.len(),
                &raw mut size,
            )
        }
        .then_some(size)
    }

    pub fn begin_canvas_2d_painting(&self, client: u64, canvas_id: CanvasId) -> Canvas2DPainting<'_> {
        let mut painter = std::mem::MaybeUninit::<FfiCanvas2DPainter>::uninit();
        // SAFETY: The host outlives this, and writes the painter.
        unsafe { (self.0.begin_canvas_2d_painting)(self.host(), client, canvas_id, painter.as_mut_ptr()) };
        Canvas2DPainting {
            raster: self,
            // SAFETY: The host wrote the painter.
            painter: unsafe { painter.assume_init() },
        }
    }

    pub fn try_present_canvas_2d_context(&self, client: u64, canvas_id: CanvasId) -> bool {
        // SAFETY: The host outlives this.
        unsafe { (self.0.present_canvas_2d_context)(self.host(), client, canvas_id) }
    }

    pub fn flush_canvas_2d_contexts(&self, client: u64, canvas_ids: &[CanvasId]) {
        // SAFETY: The host outlives this, and reads the IDs during the call.
        unsafe { (self.0.flush_canvas_2d_contexts)(self.host(), client, ak::Span::new(canvas_ids)) };
    }
}

/// The parts of a length that a target is painted in, each painted with at most `part_side` pixels, and with an overlap on
/// each side within the target, as effects near the edge of a part read past it. Answers where each part starts and its
/// length, and the same of what is painted for it.
pub(crate) fn parts_on_axis(length: i32, part_side: i32) -> Vec<(i32, i32, i32, i32)> {
    if length <= part_side {
        return vec![(0, length, 0, length)];
    }
    let overlap = part_side / 8;
    let step = part_side - 2 * overlap;
    (0..length)
        .step_by(step as usize)
        .map(|start| {
            let end = (start + step).min(length);
            let painted_start = (start - overlap).max(0);
            let painted_end = (end + overlap).min(length);
            (start, end - start, painted_start, painted_end - painted_start)
        })
        .collect()
}

/// Paints the source into the surface through the Skia painter of the host.
pub fn paint_through_host(
    host: &FfiRasterHost,
    context_id: u64,
    surface: &Rc<PaintingSurface>,
    resources: PaintingResources,
    allows_lcd_text: bool,
    source: &PaintSource<'_>,
) {
    let mut painter = std::mem::MaybeUninit::<FfiRasterPainter>::uninit();
    // SAFETY: The host outlives this, the surface is live, and the host writes the painter.
    let mut painter = unsafe {
        (host.begin_painting)(
            host.host,
            context_id,
            Rc::as_ptr(surface),
            resources,
            allows_lcd_text,
            source.gain_map_headroom().unwrap_or(1.0),
            painter.as_mut_ptr(),
        );
        painter.assume_init()
    };
    play_paint_source(source, painter.start, &mut painter);
    // SAFETY: The host outlives this, and the painting began above.
    unsafe { (host.end_painting)(host.host) };
}

impl WebGLHost for RasterHost {
    type Pixels = ConvertedPixels;
    type VideoFrame = CppObject;
    type VideoFrameImage = CppObject;

    fn gl_proc_address(&self, name: &CStr) -> *const c_void {
        // SAFETY: The host outlives this, and reads the name during the call.
        unsafe { (self.0.gl_proc_address)(self.host(), name.as_ptr()) }
    }

    fn allocate_canvas_id(&self) -> CanvasId {
        CanvasId(self.reserve_canvas_ids(1))
    }

    fn create_webgl_context(&self, client: WebContentClientId, canvas_id: CanvasId, options: ContextOptions) -> bool {
        // SAFETY: The host outlives this.
        unsafe { (self.0.create_webgl_context)(self.host(), client.0, canvas_id, options) }
    }

    fn destroy_webgl_context(&self, client: WebContentClientId, canvas_id: CanvasId) {
        // SAFETY: The host outlives this.
        unsafe { (self.0.destroy_webgl_context)(self.host(), client.0, canvas_id) };
    }

    fn make_webgl_context_current(&self, client: WebContentClientId, canvas_id: CanvasId) -> DefaultBuffers {
        let mut defaults = DefaultBuffers::default();
        // SAFETY: The host outlives this, and writes the default buffers.
        unsafe { (self.0.make_webgl_context_current)(self.host(), client.0, canvas_id, &raw mut defaults) };
        defaults
    }

    fn set_webgl_drawing_buffer_size(&self, client: WebContentClientId, canvas_id: CanvasId, size: IntSize) {
        // SAFETY: The host outlives this.
        unsafe { (self.0.set_webgl_drawing_buffer_size)(self.host(), client.0, canvas_id, size) };
    }

    fn present_webgl_context(
        &self,
        client: WebContentClientId,
        canvas_id: CanvasId,
        preserve_drawing_buffer: bool,
        show_presented_frame: bool,
    ) -> PresentOutcome {
        // SAFETY: The host outlives this.
        unsafe {
            (self.0.present_webgl_context)(
                self.host(),
                client.0,
                canvas_id,
                preserve_drawing_buffer,
                show_presented_frame,
            )
        }
    }

    unsafe fn read_back_webgl_drawing_buffer(
        &self,
        client: WebContentClientId,
        canvas_id: CanvasId,
        from_presented_frame: bool,
        rect: IntRect,
        pixels: *mut u8,
        pixels_size: usize,
    ) -> Option<IntSize> {
        let mut size = IntSize::default();
        // SAFETY: The host outlives this, the caller passes as many writable bytes, and the host writes the size.
        unsafe {
            (self.0.read_back_webgl_drawing_buffer)(
                self.host(),
                client.0,
                canvas_id,
                from_presented_frame,
                rect,
                pixels,
                pixels_size,
                &raw mut size,
            )
        }
        .then_some(size)
    }

    fn webgl_can_copy_images_into_textures(&self, client: WebContentClientId, canvas_id: CanvasId) -> bool {
        // SAFETY: The host outlives this.
        unsafe { (self.0.webgl_can_copy_images_into_textures)(self.host(), client.0, canvas_id) }
    }

    fn held_video_frame(
        &self,
        client: WebContentClientId,
        sink_handle: VideoSinkHandle,
        generation: u64,
    ) -> Option<(CppObject, IntSize)> {
        let mut frame = FfiCppObject::default();
        let mut size = IntSize::default();
        // SAFETY: The host outlives this, and writes the frame and its size where it answers true.
        let held = unsafe {
            (self.0.held_video_frame)(
                self.host(),
                client.0,
                sink_handle.0,
                generation,
                &raw mut frame,
                &raw mut size,
            )
        };
        if !held {
            return None;
        }
        // SAFETY: The host handed the frame over.
        unsafe { CppObject::adopt(frame) }.map(|frame| (frame, size))
    }

    fn video_frame_image(&self, frame: &CppObject) -> Option<CppObject> {
        let mut image = FfiCppObject::default();
        // SAFETY: The host outlives this, the frame is one it made, and it writes an image or null.
        unsafe { (self.0.video_frame_image)(self.host(), frame.as_ptr(), &raw mut image) };
        // SAFETY: The host handed the image over, if there is one.
        unsafe { CppObject::adopt(image) }
    }

    fn copy_video_frame_image_into_bound_texture(
        &self,
        client: WebContentClientId,
        canvas_id: CanvasId,
        image: &CppObject,
        copy: VideoFrameCopy,
    ) -> bool {
        // SAFETY: The host outlives this, and the image is one it made.
        unsafe {
            (self.0.copy_video_frame_image_into_bound_texture)(self.host(), client.0, canvas_id, image.as_ptr(), copy)
        }
    }

    fn convert_image_source(
        &self,
        client: WebContentClientId,
        source: ImageSource,
        conversion: ImageConversion,
    ) -> ImageConversionOutcome<ConvertedPixels> {
        let source = match source {
            ImageSource::RegisteredImageFrame(id) => FfiImageSource {
                is_held_video_frame: false,
                id: id.0,
                generation: 0,
            },
            ImageSource::HeldVideoFrame {
                sink_handle,
                generation,
            } => FfiImageSource {
                is_held_video_frame: true,
                id: sink_handle.0,
                generation,
            },
        };
        let conversion = FfiImageConversion {
            export_format: conversion.export_format as u8,
            flip_y: conversion.flip_y,
            premultiply_alpha: conversion.premultiply_alpha,
            has_target_size: conversion.target_size.is_some(),
            target_size: conversion.target_size.unwrap_or_default(),
        };
        let mut converted = FfiConvertedPixels {
            pixels: FfiCppObject::default(),
            data: std::ptr::null(),
            size: 0,
            width: 0,
            height: 0,
        };
        // SAFETY: The host outlives this, and writes the converted pixels where it answers that it converted them.
        let outcome = unsafe {
            (self.0.convert_image_source_for_webgl)(self.host(), client.0, source, conversion, &raw mut converted)
        };
        match outcome {
            FfiImageConversionOutcome::Converted => {
                // SAFETY: The host handed the pixels over.
                let owner = unsafe { CppObject::adopt(converted.pixels) }.expect("converted pixels have an owner");
                ImageConversionOutcome::Converted {
                    pixels: ConvertedPixels {
                        _owner: owner,
                        data: converted.data,
                        size: converted.size,
                    },
                    width: converted.width,
                    height: converted.height,
                }
            }
            FfiImageConversionOutcome::UnknownImageFrame => ImageConversionOutcome::UnknownImageFrame,
            FfiImageConversionOutcome::Failed => ImageConversionOutcome::Failed,
        }
    }
}

pub struct Canvas2DPainting<'a> {
    raster: &'a RasterHost,
    painter: FfiCanvas2DPainter,
}

impl Canvas2DPainting<'_> {
    pub fn play_command(&self, command_type: DisplayListCommandType, payload: &[u8]) {
        // SAFETY: The painting has not ended, and the player reads the payload during the call.
        unsafe { (self.painter.play_command)(self.painter.player, command_type, ak::Span::new(payload)) };
    }

    pub fn surface(&self) -> Option<Rc<PaintingSurface>> {
        // SAFETY: The host lends a live surface, or null.
        (!self.painter.surface.is_null()).then(|| unsafe { PaintingSurface::retained_from_ffi(self.painter.surface) })
    }

    /// See `FfiCanvas2DPainter::bounds_of_command`.
    pub fn bounds_of_command(&self, command_type: DisplayListCommandType, payload: &[u8]) -> Option<FloatRect> {
        let mut bounds = FloatRect::default();
        // SAFETY: The painting has not ended, and the player reads the payload and writes the bounds during the call.
        unsafe {
            (self.painter.bounds_of_command)(
                self.painter.player,
                command_type,
                ak::Span::new(payload),
                &raw mut bounds,
            )
        }
        .then_some(bounds)
    }

    pub fn canvas_surface(&self, canvas_id: u64) -> Option<Rc<PaintingSurface>> {
        // SAFETY: The painting has not ended.
        let surface = unsafe { (self.painter.canvas_surface)(self.painter.player, canvas_id) };
        // SAFETY: The player lends a live surface, or null.
        (!surface.is_null()).then(|| unsafe { PaintingSurface::retained_from_ffi(surface) })
    }

    /// See `FfiCanvas2DPainter::lend_image_frame_pixels`.
    ///
    /// # Safety
    ///
    /// `receive` must take `receiver` and the pixels during the call.
    pub unsafe fn lend_image_frame_pixels(
        &self,
        frame_id: u64,
        held_pixels_id: u64,
        receiver: *mut c_void,
        receive: unsafe extern "C" fn(*mut c_void, *const FfiImageFramePixels),
    ) -> u64 {
        // SAFETY: The painting has not ended, the player calls the receiver only before it returns, and the caller
        // vouches for the receiver.
        unsafe {
            (self.painter.lend_image_frame_pixels)(self.painter.player, frame_id, held_pixels_id, receiver, receive)
        }
    }

    pub fn end_reporting_whether_video_frames_were_sampled_on_the_gpu(self) -> bool {
        // SAFETY: The host outlives this.
        unsafe { (self.raster.0.end_canvas_2d_painting)(self.raster.host()) }
    }
}

impl RasterHost {
    /// The GPU that the main thread's Skia context paints with on Direct3D 12, where it does.
    pub fn window_server_gpu_device(&self) -> Option<FfiWindowServerGpuDevice> {
        let mut device = FfiWindowServerGpuDevice {
            adapter: std::ptr::null_mut(),
            queue: std::ptr::null_mut(),
            backend_context: std::ptr::null(),
        };
        // SAFETY: The host outlives this, and writes the device where it answers true.
        unsafe { (self.0.window_server_gpu_device)(self.host(), &raw mut device) }.then_some(device)
    }

    /// A surface over a buffer of a swap chain, which the surface holds a reference to.
    ///
    /// # Safety
    ///
    /// `resource` must be a live `ID3D12Resource` of the size.
    pub unsafe fn wrap_d3d12_resource_as_surface(
        &self,
        resource: *mut c_void,
        size: IntSize,
    ) -> Option<Rc<PaintingSurface>> {
        // SAFETY: The host outlives this, the caller passes a live resource, and the host hands over a new surface or
        // null.
        unsafe {
            PaintingSurface::adopted_from_ffi((self.0.wrap_d3d12_resource_as_surface)(self.host(), resource, size))
        }
    }

    pub fn flush_surface_for_presentation(&self, surface: &Rc<PaintingSurface>) {
        // SAFETY: The surface is live.
        unsafe { (self.0.flush_surface_for_presentation)(Rc::as_ptr(surface)) };
    }

    pub fn finish_gpu_work(&self) {
        // SAFETY: The host outlives this.
        unsafe { (self.0.finish_gpu_work)(self.host()) };
    }
}
