/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::atlas::{Atlas, AtlasBytes, AtlasFormat, PageTexels};
use crate::blend::{self, DestinationReads, Output, Program, RareKey, RarePipelines, Route, SourceOverAlpha};
use crate::blur::{
    self, BlurEdge, BlurFormat, BlurInstance, BlurPass, BlurPipelines, KERNEL_TEXTURE_WIDTH, KernelRef, KernelStyle,
    KernelTable, MAX_KERNEL_TEXTURE_ROWS, PooledTexture, Shelves, TexturePool,
};
use crate::clip::{self, Clip, ClipElement, ClipMode, ClipShape, Mechanism, PlannedClip};
use crate::coverage::{Coverage, CoverageQuad};
use crate::draw::{
    AlphaType, BackdropFilter, BlendMode, Color, Draw, FilteredTexture, IntRect, MaskPlacement, Paint, Rect,
    RoundedRect, RoundedRectRing, Shadow, TargetPart, Transform,
};
use crate::filter::{self, FilterGraph, FilterInstance, FilterPass, FilterPipelines, FilterTextures, Geometry};
use crate::frame::{FrameCounters, PendingFrame};
use crate::gradient::{Gradient, Prepared};
use crate::image::{self, ImageInstance, ImageVariant, SourceTexture};
use crate::instance::{self, Fitted, Instance, QuadInstance, QuadKind, Target};
use crate::mipmap::{self, MipGenerator, MipJob, TextureState};
use crate::pipelines::{Key, Layouts, Pipelines};
use crate::shadow::{self, CacheRequest, Edges, JobShape, Planned, ShadowInstance, ShadowJob};
use crate::shadow_cache::{NewRegions, PageWrites, ShadowCache, ShadowCacheCounters};
use crate::source_color::{self, ColorSpace};
use crate::video::{self, VideoConverter, VideoFrame};
use bytemuck::Zeroable;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod canvas;

/// The format of every texture: BGRA, 8 bits per channel, premultiplied alpha. The renderer does not use an sRGB
/// format, so it blends the stored values as they are.
pub const TEXTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// The fewest target pixels of a simple image draw, see `ImageInstance::variant()`, that start a step of their own after
/// a step of the general variant. A change of pipeline costs about 1 to 8 us of GPU time, and a pixel of a simple draw
/// about 0.05 ns less with its variant, on radv at the idle clock.
const MIN_SIMPLE_STEP_PIXELS: f32 = 32768.0;

/// The number of instances in one instance buffer. A longer draw list fills several buffers.
const INSTANCES_PER_BUFFER: usize = 4096;
/// The number of instances in one buffer of quad instances.
const QUADS_PER_BUFFER: usize = 8192;
/// The number of instances in one buffer of image instances.
const IMAGES_PER_BUFFER: usize = 4096;
/// The number of instances in one buffer of shadow instances.
const SHADOWS_PER_BUFFER: usize = 4096;

/// The first buffer of each kind of instances holds this many at first, and grows in powers of two up to the number of
/// one buffer: 40 KiB of instances, where a full buffer takes 640 KiB.
const FIRST_INSTANCE_ENTRIES: usize = 256;

/// A run of draws of quads with source-over (glyph masks, path coverage), with only changes of the clip or the scissor
/// rect between them, goes to the quad pipeline if it has at least this many quads. A shorter run goes to the fill
/// pipeline, in the batch of the draws around it. A quad is an instance of 52 bytes in the quad pipeline and of 160
/// bytes in the fill pipeline, whose shader is also larger, but a run in the quad pipeline takes draw calls of its own.
///
/// The values come from lists of tiles of text: a background rect, then a run of k glyph masks, then a rect or a rounded
/// rect, repeated, with k from 1 to 500, and lists of glyph masks alone and of path coverage alone. On a GPU (radv), a
/// change of pipeline between such small draws costs more GPU time than the fill pipeline loses on runs of up to 500
/// glyph masks, and the quad pipeline is faster from about 1000. On a CPU device (llvmpipe), the quad pipeline is
/// faster from runs of about 100 glyph masks, and the fill pipeline up to about 50.
const LONG_QUAD_RUN: usize = 512;
const LONG_QUAD_RUN_ON_CPU: usize = 64;

/// A fill or a quad with source-over of at most this many target pixels that comes after a step of LCD masks takes the
/// pipeline of LCD masks, which blends it as source-over; a larger one takes its own pipeline. On radv, a change between
/// the two pipelines took about 1.25 us of GPU time, and dual-source blending about 0.05 ns more per pixel than
/// source-over, so the two cost the same at about 24,000 pixels. Glyph masks and the strips of path coverage are far
/// smaller.
const LCD_JOIN_PIXELS: f32 = 16384.0;

/// The most pages of regions that the shadows of one draw list fill, each a texture of the pool for the shapes and
/// another for the pass between the two axes, and the most texels of regions in all pages. As the pages round their
/// sides up and the pool can give larger textures, they take at most about 4 * MAX_SHADOW_TEXELS bytes. The shadows
/// whose regions do not fit are not drawn.
const MAX_SHADOW_PAGES: usize = 8;
const MAX_SHADOW_TEXELS: u64 = 16 << 20;

/// The most pages of masks of clips that one draw list fills, and the most texels of their regions in all pages. A
/// page is a texture of the pool with one byte per texel, at most blur::MAX_POOL_SIDE texels wide and high, so the
/// masks of a list take at most 64 MiB. A clip whose region does not fit leaves nothing to draw. Group 0 binds every
/// page, see clip.wgsl.
const MAX_CLIP_PAGES: usize = 4;
const MAX_CLIP_MASK_TEXELS: u64 = 16 << 20;

/// The bind group of the clip in every pipeline that draws, see clip.wgsl.
const CLIP_GROUP: u32 = 0;

/// The most texels of a texture whose clear a draw list draws as a fill where clears cannot share a render pass with
/// draws, see `Renderer::render_part()`. On radv, the fill of a texture of 1280x900 took about 0.13 ms more of the GPU
/// than its clear, and a render pass of its own for a clear took about 0.02 to 0.03 ms for a texture of any size.
const MAX_FILLED_CLEAR_TEXELS: u64 = 1 << 17;

/// A buffer of a read back that is larger than this is not kept for the next read back.
const MAX_KEPT_READBACK_BYTES: u64 = 32 << 20;

/// Frame data that no frame needed at more than a quarter of its size for this long is dropped: the data textures,
/// the buffers of the instances of blurs and filters, and the arrays of the frame in CPU memory. So one frame with much
/// data does not keep its memory for good, and the next frame that needs them makes them again at its size. A time, as
/// for the staging buffers, see frame.rs. Data textures and buffers of their first size, and arrays of at most
/// KEPT_ARRAY_BYTES, stay. The free textures of the pool, the planes of video frames and the buffer of read backs that
/// no frame used for this long go too. The flush drops them, see `Renderer::release_idle()` for an idle renderer.
const FRAME_DATA_KEEP_TIME: Duration = Duration::from_secs(2);
const KEPT_ARRAY_BYTES: u64 = 1 << 20;

/// The binding of the origin of the part of the target in group 0, see clip.wgsl, and its size: a vec4 of floats.
const ORIGIN_BINDING: u32 = 2 + MAX_CLIP_PAGES as u32;
const ORIGIN_SIZE: u64 = 16;
/// The bindings of the page of the cache of shadows in group 0, and of the sampler that filters it, see
/// primitives.wgsl.
const SHADOW_PAGE_BINDING: u32 = ORIGIN_BINDING + 1;
const SHADOW_SAMPLER_BINDING: u32 = ORIGIN_BINDING + 2;

/// The most parts of targets with an origin other than (0, 0) that one frame draws into, see `TargetOrigins`.
const MAX_ORIGINS: usize = 63;

const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(CLIP_GROUP < limits.max_bind_groups);
    // The fragment stage of the quad pipeline has the most textures in its layout: alpha, mask, gradients, and those of
    // group 0: the data texture, the pages of the masks of clips, the copy of the destination and the page of shadows.
    assert!(3 + 3 + MAX_CLIP_PAGES as u32 <= limits.max_sampled_textures_per_shader_stage);
    // The quad pipeline uses four bind groups.
    assert!(4 <= limits.max_bind_groups);
};

/// The width of the textures that hold the coverage bytes of paths, a power of two. quads.wgsl has the same value. A
/// column of 4 bytes never crosses the end of a texture row.
const ALPHA_TEXTURE_WIDTH: u32 = 2048;
/// The first and the most rows of such a texture. The device limit can be lower.
const FIRST_ALPHA_TEXTURE_ROWS: u32 = 64;
const MAX_ALPHA_TEXTURE_ROWS: u32 = 4096;
/// The most such textures that one draw list fills. A path coverage whose bytes do not fit any more is not drawn.
const MAX_ALPHA_TEXTURES: usize = 4;

/// The width of the texture of gradient data, in texels of four 32-bit floats. It is a power of two, and
/// gradient.wgsl and clip.wgsl have the same value. A gradient continues from the end of one row at the start of the
/// next. Clips keep their data in the same texture.
const GRADIENT_TEXTURE_WIDTH: u32 = 1024;
/// The rows of that texture grow in powers of two from the first to the most rows. The most rows hold 8 MiB. A draw
/// list whose gradients need more texels does not draw the draws whose gradients do not fit.
const FIRST_GRADIENT_TEXTURE_ROWS: u32 = 16;
const MAX_GRADIENT_TEXTURE_ROWS: u32 = 512;

/// The first rows of the texture of kernels of blurs, see blur.rs.
const FIRST_KERNEL_TEXTURE_ROWS: u32 = 4;

/// The first size of the buffers of the instances of blurs and filters, which grow in powers of two.
const FIRST_BUFFER_SIZE: u64 = 4096;

// The texture of gradient data must fit the texture limits of every device.
const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    // A copy from a buffer into a texture needs rows of a multiple of 256 bytes, see `DataWriter::texel_rows()`.
    let row_alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
    assert!((GRADIENT_TEXTURE_WIDTH as usize * size_of::<[f32; 4]>()).is_multiple_of(row_alignment));
    assert!((KERNEL_TEXTURE_WIDTH as usize * size_of::<[f32; 4]>()).is_multiple_of(row_alignment));
    assert!((ALPHA_TEXTURE_WIDTH as usize).is_multiple_of(row_alignment));
    // The buffer of a read back can be as large as the device allows.
    assert!(MAX_KEPT_READBACK_BYTES <= limits.max_buffer_size);
    assert!(GRADIENT_TEXTURE_WIDTH.is_power_of_two());
    assert!(GRADIENT_TEXTURE_WIDTH <= limits.max_texture_dimension_2d);
    assert!(MAX_GRADIENT_TEXTURE_ROWS <= limits.max_texture_dimension_2d);
    // The flags of the instances hold a texel index plus 1 above PAINT_SHIFT, below the bit of a pattern, and those of
    // image instances above CONVERSION_SHIFT.
    assert!((GRADIENT_TEXTURE_WIDTH as u64 * MAX_GRADIENT_TEXTURE_ROWS as u64) < instance::PATTERN_PAINT as u64);
    assert!((GRADIENT_TEXTURE_WIDTH as u64 * MAX_GRADIENT_TEXTURE_ROWS as u64) < (1 << (32 - image::CONVERSION_SHIFT)));
};

/// A texture that the renderer can draw into and sample from. A new texture is transparent black. A clone is another
/// handle to the same texture.
///
/// The pages of a mask atlas are textures with one byte per texel. The renderer only samples them. A texture that
/// `Renderer::create_image()` makes holds decoded pixels, which the renderer only samples.
#[derive(Clone, Debug)]
pub struct Texture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    /// For the pages of atlases: the bind group in the layout of quads, through which fills and quads load the texels
    /// of masks, see `QuadKind`.
    mask_bind_group: Option<wgpu::BindGroup>,
    state: Arc<TextureState>,
}

impl Texture {
    /// Whether both are handles to the same texture.
    pub fn ptr_eq(&self, other: &Texture) -> bool {
        self.texture == other.texture
    }

    pub fn width(&self) -> u32 {
        self.texture.width()
    }

    pub fn height(&self) -> u32 {
        self.texture.height()
    }

    pub fn alpha_type(&self) -> AlphaType {
        self.state.alpha
    }

    /// The bytes of GPU memory that the texels of the texture take: its base level, and the mip levels that image
    /// draws made for it, if any.
    pub fn memory_bytes(&self) -> u64 {
        u64::from(self.width()) * u64::from(self.height()) * self.bytes_per_texel() as u64 + self.state.mip_bytes()
    }

    pub fn wgpu_texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// Tells that the texels change, see `TextureState::texels_change()`.
    pub(crate) fn texels_change(&self) {
        self.state.texels_change();
    }

    /// The same texture, whose texels have another alpha type and another conversion to sRGB.
    fn with_source(self, alpha: AlphaType, conversion: Option<Box<[[f32; 4]]>>) -> Self {
        Self {
            state: Arc::new(self.state.with_source(alpha, conversion)),
            ..self
        }
    }

    pub(crate) fn bytes_per_texel(&self) -> usize {
        self.texture.format().block_copy_size(None).unwrap_or(4) as usize
    }

    /// The texture with the bilinear sampler, in the layout of the bind groups of the texture pipelines.
    /// What the clones of the texture share: its alpha type, its conversion and its mip levels.
    pub(crate) fn state(&self) -> &TextureState {
        &self.state
    }

    pub(crate) fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bind_group
    }

    /// True if the texels are in another color space than sRGB. Only image draws read such a texture.
    pub fn is_converted(&self) -> bool {
        self.state.conversion.is_some()
    }

    /// Another handle to the texels, which image draws read as pixels in the color space and convert to sRGB, as for
    /// `Renderer::create_image()`. The texture must not be a target of the lists that draw the handle.
    pub fn with_color_space(&self, color_space: &ColorSpace) -> Result<Texture, ImageError> {
        let conversion = source_color::conversion_to_srgb(color_space).map_err(|_| ImageError::Invalid)?;
        Ok(self
            .clone()
            .with_source(self.state.alpha, conversion.map(Vec::into_boxed_slice)))
    }

    /// Another handle to the texels, through which image draws give the color in linear light in the primaries whose map
    /// to XYZ D50 is `target_to_xyz_d50`, as a target in a color space with a linear transfer function holds it, instead
    /// of sRGB.
    pub fn in_linear_light(&self, target_to_xyz_d50: &[[f32; 3]; 3]) -> Result<Texture, ImageError> {
        let target = target_to_xyz_d50.map(|row| row.map(f64::from));
        let conversion =
            source_color::conversion_to_linear(self.state.conversion.as_deref(), &target).ok_or(ImageError::Invalid)?;
        Ok(self
            .clone()
            .with_source(self.state.alpha, Some(conversion.into_boxed_slice())))
    }

    /// The texture in the layout that the quad and fill pipelines load texels through: for the page of a mask atlas,
    /// and for the image of a pattern from the first list that fills with it on, see `Batches::pattern_paint()`.
    fn texel_bind_group(&self) -> Option<&wgpu::BindGroup> {
        self.mask_bind_group
            .as_ref()
            .or_else(|| self.state.pattern_bind_group.get())
    }
}

/// What the last `Renderer::render()` did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    pub draw_calls: u32,
    /// The changes of pipeline in the passes of the draws of the list, the first pipeline of each pass included.
    pub pipeline_changes: u32,
    /// Instances of the shape and texture pipelines, without the quads among them.
    pub instances: u32,
    /// Quads of path coverage and masks: the fill pipelines draw those with source-over in short runs, see
    /// `LONG_QUAD_RUN`, the quad pipeline the others.
    pub quads: u32,
    /// Bytes written to the GPU for the draw list: instances, coverage bytes, gradient data and image instances.
    pub upload_bytes: u64,
    /// The gradients whose data the draw list uploaded. A gradient that several draws use counts once.
    pub gradients: u32,
    /// The textures of coverage bytes that the draw list used.
    pub alpha_textures: u32,
    /// Draws that were not drawn, because their coverage bytes or their gradient data did not fit, and clips whose data
    /// or mask did not fit, once each. The draws under such a clip draw nothing.
    pub dropped_draws: u32,
    /// Instances of the image pipelines.
    pub image_instances: u32,
    /// Mip levels that the draw list made before its draws.
    pub mip_levels_made: u32,
    /// Render passes, including the one of the draws and those of the mip levels and the shadows before it.
    pub passes: u32,
    /// Instances of the shadow pipeline: shadows drawn in the list.
    pub shadows: u32,
    /// Regions that the passes before the list made for its shadows: blurred shapes, and clips.
    pub shadow_regions: u32,
    /// The render passes among `passes` that made those regions.
    pub shadow_passes: u32,
    /// Shadows that the fill pipelines drew from the cache of regions of shadows, and the regions that the list placed
    /// in the cache, which the next flush makes. See shadow_cache.rs.
    pub cached_shadows: u32,
    pub cache_regions_placed: u32,
    /// The most bytes of textures of the pool in use at once during the list.
    pub blur_texture_bytes: u64,
    /// The clips that the list set, each once.
    pub clips: u32,
    /// The masks of clips that the list made, and the bytes of the pages that hold them.
    pub clip_masks: u32,
    pub clip_mask_bytes: u64,
    /// The breaks of the list before draws that read the destination, the copies of rects of the target at them, and
    /// the bytes of the texture that holds the copies.
    pub destination_breaks: u32,
    pub destination_copies: u32,
    pub destination_copy_bytes: u64,
    /// The pipelines that the list made on first use.
    pub pipelines_made: u32,
    /// The draws through filter graphs and the backdrop filters of the list, the passes of their graphs, and the bytes of
    /// the textures of the pool that the passes drew into.
    pub filters: u32,
    pub filter_passes: u32,
    pub filter_texture_bytes: u64,
}

/// The bytes of memory that the renderer holds, by kind, see `Renderer::memory_report()`, or that `Renderer::trim()`
/// and `Renderer::release_idle()` gave back. The textures that the caller made are not in it; the pages of its atlases
/// are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryReport {
    /// Staging buffers: those that hold uploads in flight, and the free ones that wait for the next uploads.
    pub staging: u64,
    /// The buffer that the last read back used.
    pub readback: u64,
    /// The free textures of the pool, which shadows, masks of clips, filters, copies of the destination and blurs take,
    /// and those in use by the pending frame.
    pub pool_free: u64,
    pub pool_in_use: u64,
    /// The textures of the data of draw lists: gradients and clips, coverage bytes of paths, and kernels of blurs.
    pub data_textures: u64,
    /// The vertex buffers of instances, of the passes of blurs and filters, and the buffer of the origins of parts of
    /// targets.
    pub instance_buffers: u64,
    /// The textures of planes of video frames that the pool keeps for the next frames.
    pub video_planes: u64,
    /// The page of the cache of shadows, and the two scratch textures that make its new regions.
    pub shadow_cache: u64,
    pub shadow_scratch: u64,
    /// The textures of the pages of the atlases that the renderer made, and the copies of their texels in CPU memory.
    pub atlas_pages: u64,
    pub atlas_copies: u64,
    /// CPU memory: the arrays of the data of the frame, which keep their capacity from frame to frame.
    pub cpu_arrays: u64,
    /// The pipelines that the renderer made, a count.
    pub pipelines: u32,
}

impl MemoryReport {
    /// The bytes of GPU memory. The allocator of wgpu takes blocks of device memory that can hold more than this, see
    /// device.rs.
    pub fn gpu_bytes(&self) -> u64 {
        self.staging
            + self.readback
            + self.pool_free
            + self.pool_in_use
            + self.data_textures
            + self.instance_buffers
            + self.video_planes
            + self.shadow_cache
            + self.shadow_scratch
            + self.atlas_pages
    }

    /// The bytes of CPU memory: the arrays of the frame and the copies of the pages of atlases.
    pub fn cpu_bytes(&self) -> u64 {
        self.cpu_arrays + self.atlas_copies
    }

    fn minus(&self, other: &Self) -> Self {
        Self {
            staging: self.staging.saturating_sub(other.staging),
            readback: self.readback.saturating_sub(other.readback),
            pool_free: self.pool_free.saturating_sub(other.pool_free),
            pool_in_use: self.pool_in_use.saturating_sub(other.pool_in_use),
            data_textures: self.data_textures.saturating_sub(other.data_textures),
            instance_buffers: self.instance_buffers.saturating_sub(other.instance_buffers),
            video_planes: self.video_planes.saturating_sub(other.video_planes),
            shadow_cache: self.shadow_cache.saturating_sub(other.shadow_cache),
            shadow_scratch: self.shadow_scratch.saturating_sub(other.shadow_scratch),
            atlas_pages: self.atlas_pages.saturating_sub(other.atlas_pages),
            atlas_copies: self.atlas_copies.saturating_sub(other.atlas_copies),
            cpu_arrays: self.cpu_arrays.saturating_sub(other.cpu_arrays),
            pipelines: self.pipelines.saturating_sub(other.pipelines),
        }
    }
}

/// Why `Renderer::blur()` refused a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlurError {
    /// The source cannot be read or the destination cannot be drawn into, or a rect is empty or not inside its
    /// texture.
    Invalid,
    /// The texels that the blur reads do not fit the largest texture of the pool.
    TooLarge,
}

/// What `Renderer::blur()` reads and writes.
#[derive(Clone, Copy, Debug, Default)]
pub struct BlurRequest {
    /// The texels of the source that the blur reads. Past them, `edge` says what it reads.
    pub source_rect: IntRect,
    pub edge: BlurEdge,
    /// The standard deviations in texels, as Skia's blur image filter applies them. A sigma that is not a positive
    /// number does not blur that axis.
    pub sigma_x: f32,
    pub sigma_y: f32,
    /// The texels of the result to write, in texels of the source. They can reach past the source rect.
    pub result_rect: IntRect,
    /// Where the top-left texel of the result goes in the destination. The texels that land outside it are left out.
    pub destination_x: i32,
    pub destination_y: i32,
    /// None writes the blurred texels. A color writes the color times the blurred alpha, which is the shadow of a
    /// drop-shadow filter.
    pub tint: Option<Color>,
}

/// Why `Renderer::create_image()` or `Renderer::update_image()` refused the pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageError {
    /// A side is 0, or the pixels do not hold every row.
    Invalid,
    /// A side is larger than `Renderer::max_texture_size()`. The renderer cannot hold the image in one texture, so it
    /// must be drawn another way.
    TooLarge,
}

/// The GPU did not finish a read back, for example because the device was lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadbackError;

/// A read back that `Renderer::start_read_back()` started, whose texels the GPU copies into a buffer while the caller
/// does other work.
pub struct PendingReadBack {
    buffer: wgpu::Buffer,
    copy: TexelCopy,
    row_size: usize,
    padded_row_size: usize,
    submission: wgpu::SubmissionIndex,
    mapped: std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pipeline {
    FillSourceOver,
    FillReplace,
    /// destination * (1 - coverage). The first half of an antialiased fill with BlendMode::Source.
    FillErase,
    /// destination + source * coverage. The second half of an antialiased fill with BlendMode::Source.
    FillAdd,
    TextureSourceOver,
    TextureReplace,
    /// destination + source * coverage. The second half of a texture draw with BlendMode::Source under a clip.
    TextureAdd,
    /// Texture draws through a mask, with source-over blending.
    MaskedTexture,
    /// Fills with source-over and quads of LCD masks, with dual-source blending, see lcd.wgsl. A fill with source-over
    /// that comes after such a step joins it, see `Batches::push_draw()`.
    FillLcd,
}

impl Pipeline {
    /// All pipelines, in the order of their values.
    pub(crate) const ALL: [Self; 9] = [
        Self::FillSourceOver,
        Self::FillReplace,
        Self::FillErase,
        Self::FillAdd,
        Self::TextureSourceOver,
        Self::TextureReplace,
        Self::TextureAdd,
        Self::MaskedTexture,
        Self::FillLcd,
    ];

    pub(crate) fn samples_texture(self) -> bool {
        matches!(
            self,
            Self::TextureSourceOver | Self::TextureReplace | Self::TextureAdd | Self::MaskedTexture
        )
    }

    /// The blend state of the pipeline, with the factors of `alpha` for the alpha of source-over.
    pub(crate) fn blend(self, alpha: SourceOverAlpha) -> Option<wgpu::BlendState> {
        use wgpu::BlendFactor::{One, OneMinusSrcAlpha, Zero};
        let blend = |src_factor, dst_factor| {
            let component = wgpu::BlendComponent {
                src_factor,
                dst_factor,
                operation: wgpu::BlendOperation::Add,
            };
            Some(wgpu::BlendState {
                color: component,
                alpha: component,
            })
        };
        match self {
            Self::FillSourceOver | Self::TextureSourceOver | Self::MaskedTexture => Some(blend::source_over(alpha)),
            Self::FillLcd => Some(blend::lcd(alpha)),
            Self::FillReplace | Self::TextureReplace => None,
            Self::FillErase => blend(Zero, OneMinusSrcAlpha),
            Self::FillAdd | Self::TextureAdd => blend(One, One),
        }
    }
}

/// The pipelines of image draws. Their blending is that of the fill pipeline of the same name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImagePipeline {
    SourceOver,
    Replace,
    Erase,
    Add,
}

impl ImagePipeline {
    pub(crate) const ALL: [Self; 4] = [Self::SourceOver, Self::Replace, Self::Erase, Self::Add];

    pub(crate) fn blend(self, alpha: SourceOverAlpha) -> Option<wgpu::BlendState> {
        match self {
            Self::SourceOver => Pipeline::FillSourceOver,
            Self::Replace => Pipeline::FillReplace,
            Self::Erase => Pipeline::FillErase,
            Self::Add => Pipeline::FillAdd,
        }
        .blend(alpha)
    }
}

/// The steps of a draw list. A draw step holds `clipped`, which picks the variant of its pipeline: true if an instance
/// of the step has a clip. The instances of one step can have different clips.
enum Step<'a> {
    /// Limits the following draws to a rect of target pixels, as edges. Only the draws that the renderer cannot cut to
    /// their scissor rect need it, see `Batches::emit_state()`.
    Scissor(Edges),
    /// A range of instances of fills or texture draws. A fill pipeline reads `alpha_texture` and `mask` for the quads
    /// of whole pixels among its fills, see primitives.wgsl. They are None if no quad of the step reads them.
    Draw {
        pipeline: Pipeline,
        texture: Option<&'a Texture>,
        alpha_texture: Option<u32>,
        mask: Option<&'a Texture>,
        clipped: bool,
        /// True if an instance of the step is a ring or a shadow from the cache of shadows, which take the variant of
        /// the fill pipelines with rings and shadows.
        rings: bool,
        instances: Range<u32>,
    },
    /// A range of instances of texture draws from one texture through one mask.
    MaskedTextures {
        texture: &'a Texture,
        mask: &'a Texture,
        clipped: bool,
        instances: Range<u32>,
    },
    /// A range of image instances that read the textures of one bind group. `variant` is the variant of the pipeline
    /// that draws all of them, see `ImageInstance::variant()`.
    Images {
        pipeline: ImagePipeline,
        bind_group: wgpu::BindGroup,
        clipped: bool,
        variant: ImageVariant,
        instances: Range<u32>,
    },
    /// A range of shadow instances. Each reads the page of its region and the page of its clip, see `ShadowPages`.
    Shadows { clipped: bool, instances: Range<u32> },
    /// A range of instances of a pipeline that the renderer makes on first use. An instance of a draw that reads the
    /// destination holds the header of the draw in place of its clip.
    Rare {
        pipeline: (Program, Output),
        source: RareSource<'a>,
        clipped: bool,
        instances: Range<u32>,
    },
    /// Ends the render pass, makes the copies of the destination of the break with this index, and starts a new render
    /// pass.
    CopyDestination(usize),
    /// Ends the render pass, runs the passes of the backdrop filter of the filter job with this index, and starts a new
    /// render pass.
    Backdrop(usize),
}

/// What the draws of a `Step::Rare` read, besides group 0.
#[derive(Clone)]
enum RareSource<'a> {
    /// Fills read the gradient texture.
    Gradients,
    Texture(&'a Texture),
    /// Fills with a pattern read the gradient texture and the image of the pattern, which takes the place of the mask
    /// of quads.
    Pattern(&'a Texture),
    Quads {
        alpha_texture: Option<u32>,
        mask: Option<&'a Texture>,
    },
    /// The bind group of an image draw.
    Image(wgpu::BindGroup),
    /// The result of the filter job with this index.
    Filtered(usize),
}

impl<'a> RareSource<'a> {
    /// Returns true if the draws of `other` can read what this source binds. Quads join if each texture is the same or
    /// one of the two quads reads none, and this source then binds the textures of both. Always inlined, so that the
    /// glyph masks of a long run, which are quads, skip the other kinds.
    #[inline(always)]
    fn join(&mut self, other: &RareSource<'a>) -> bool {
        match (self, other) {
            (Self::Gradients, Self::Gradients) => true,
            (Self::Texture(a), Self::Texture(b)) | (Self::Pattern(a), Self::Pattern(b)) => std::ptr::eq(*a, *b),
            (
                Self::Quads {
                    alpha_texture: a_alpha,
                    mask: a_mask,
                },
                Self::Quads {
                    alpha_texture: b_alpha,
                    mask: b_mask,
                },
            ) => {
                let alpha_joins = a_alpha.is_none() || b_alpha.is_none() || a_alpha == b_alpha;
                let mask_joins = a_mask.is_none()
                    || b_mask.is_none()
                    || a_mask.map(std::ptr::from_ref) == b_mask.map(std::ptr::from_ref);
                if alpha_joins && mask_joins {
                    *a_alpha = a_alpha.or(*b_alpha);
                    *a_mask = a_mask.or(*b_mask);
                }
                alpha_joins && mask_joins
            }
            (Self::Image(a), Self::Image(b)) => a == b,
            (Self::Filtered(a), Self::Filtered(b)) => a == b,
            _ => false,
        }
    }
}

/// A step of a pass that draws into a page of one byte per texel: the shapes of shadows, or the masks of clips.
pub(crate) enum MaskStep {
    /// Limits the following draws to a rect of the page.
    Scissor(IntRect),
    /// Fills of rects and rounded rects in white, drawn over the page with source-over, or subtracted from it.
    Fills { subtract: bool, instances: Range<u32> },
    Quads {
        pipeline: MaskQuads,
        alpha_texture: Option<u32>,
        /// The bind group of the page of a mask atlas that the quads read, see `Texture::mask_bind_group`.
        mask: Option<wgpu::BindGroup>,
        instances: Range<u32>,
    },
}

/// The pipelines that draw quads into pages of one byte per texel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MaskQuads {
    /// Coverage drawn over the page with source-over: the shapes of shadows. See `blend()` for its factors.
    Over,
    /// The product of the shapes of a clip, which replaces what the page holds.
    ClipShapes,
    /// Coverage that multiplies what the page holds: the coverage c of a path that a clip intersects with.
    Multiply,
    /// 1 - c multiplies what the page holds: the coverage c of a path that a clip subtracts.
    MultiplyInverse,
}

impl MaskQuads {
    pub(crate) const ALL: [Self; 4] = [Self::Over, Self::ClipShapes, Self::Multiply, Self::MultiplyInverse];

    pub(crate) fn fragment_entry(self) -> &'static str {
        match self {
            Self::ClipShapes => "shapes_fragment",
            _ => "fragment_main",
        }
    }

    /// The blend state of the pipeline.
    ///
    /// `Over` adds the coverage s of a draw to the coverage d of the page as s * (1 - d) + d. This is source-over,
    /// s + d * (1 - s), and it gives the same bytes. But it does not have the factors of source-over, (1, 1 - s). With
    /// those, the drivers of the Radeon 780M (radv and radeonsi of Mesa 26.1.8) let the GPU write a texel of s = 1
    /// without a read of the page, and blend the other texels. Then a page of the shapes of path shadows lost texels
    /// of full coverage in about 1 of 1000 draw lists, in blocks of 4 by 2 texels where the two triangles of a quad
    /// meet. A factor of the source that reads the page gives the GPU no such choice.
    pub(crate) fn blend(self) -> Option<wgpu::BlendState> {
        let add = |src_factor, dst_factor| {
            let component = wgpu::BlendComponent {
                src_factor,
                dst_factor,
                operation: wgpu::BlendOperation::Add,
            };
            Some(wgpu::BlendState {
                color: component,
                alpha: component,
            })
        };
        match self {
            Self::Over => add(wgpu::BlendFactor::OneMinusDst, wgpu::BlendFactor::One),
            Self::ClipShapes => None,
            Self::Multiply => add(wgpu::BlendFactor::Zero, wgpu::BlendFactor::Src),
            Self::MultiplyInverse => add(wgpu::BlendFactor::Zero, wgpu::BlendFactor::OneMinusSrc),
        }
    }
}

/// A texture of the pool that holds the masks of clips, and the draws that make them.
struct ClipPage {
    texture: PooledTexture,
    steps: Vec<MaskStep>,
}

/// A clip that a draw list set.
struct ListClip<'a> {
    /// The elements that the list set, from which a ring plans the clip with its inner rounded rect, see `add_ring()`.
    elements: &'a [ClipElement<'a>],
    planned: PlannedClip<'a>,
    /// The first texel of its data in the data texture, for a clip with a mask or an analytic one.
    header: Option<u32>,
    /// The value of the clip in the instances of the draws under it, see clip.wgsl. 0 for a clip that only the scissor
    /// rect applies.
    value: u32,
    /// For a mask: the pixels that the draws under the clip can touch, and the page of its region once it is placed.
    used: Option<Edges>,
    page: Option<usize>,
    /// Its rounded rects that it intersects with, in the sides of the list, see `widened_under_clip()`. Empty for a
    /// clip that is only a scissor rect.
    sides: Range<u32>,
}

/// A rounded rect that a clip intersects with: past its sides the clip leaves nothing. Its transform, its edges and
/// clamped radii in local space, and 1/512 and 2 pixels in its local units.
#[derive(Clone, Copy, Debug)]
struct ClipSide {
    transform: Transform,
    edges: [f32; 4],
    radii: ([f32; 4], [f32; 4]),
    near: f32,
    margin: f32,
}

impl ClipSide {
    /// The side of an element of a clip, or None for an element that subtracts, is not a rounded rect, has no area,
    /// or has a transform with perspective.
    fn of(element: &ClipElement) -> Option<Self> {
        let ClipShape::RoundedRect { rect, radii, transform } = element.shape else {
            return None;
        };
        if element.mode != ClipMode::Intersect || rect.is_empty_or_invalid() {
            return None;
        }
        let (smallest, largest) = instance::singular_values(&transform)?;
        Some(Self {
            transform,
            edges: rect.edges(),
            radii: instance::clamped_radii(radii, rect).unwrap_or_default(),
            near: (1.0 / 512.0 / largest) as f32,
            margin: (2.0 / smallest) as f32,
        })
    }

    /// Moves out each side of `edges` that lies at or past the same side of this rounded rect, by 2 pixels.
    fn widen(&self, edges: &mut [f32; 4]) {
        let side = self.edges;
        if edges[0] <= side[0] + self.near {
            edges[0] = edges[0].min(side[0] - self.margin);
        }
        if edges[1] <= side[1] + self.near {
            edges[1] = edges[1].min(side[1] - self.margin);
        }
        if edges[2] >= side[2] - self.near {
            edges[2] = edges[2].max(side[2] + self.margin);
        }
        if edges[3] >= side[3] - self.near {
            edges[3] = edges[3].max(side[3] + self.margin);
        }
    }
}

/// A texture of the pool that holds regions of shadows at one level, and another one for the pass between the two
/// axes of their blurs.
struct ShadowPage {
    size: (u32, u32),
    shelves: Shelves,
    mask: Option<PooledTexture>,
    temp: Option<PooledTexture>,
    steps: Vec<MaskStep>,
}

/// Where the region of a job is: its page and its rect in texels of the page.
#[derive(Clone, Copy, Debug)]
struct Place {
    page: usize,
    rect: IntRect,
}

/// The pages of the regions that each shadow instance reads: its job and its clip, or None.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShadowPages {
    mask: Option<u32>,
    clip: Option<u32>,
}

/// A texture that holds coverage bytes of paths, in rows of ALPHA_TEXTURE_WIDTH bytes, or gradient data, in rows of
/// GRADIENT_TEXTURE_WIDTH texels.
struct DataTexture {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

/// The pipeline that the render pass has bound, so that it binds only what changes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bound {
    Pipeline(Key),
    Rare(RareKey),
}

/// What group 1 of the shape and texture pipelines holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group1 {
    Texture(*const Texture),
    Gradients,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundBuffer {
    Instances(usize),
    Quads(usize),
    Images(usize),
    Shadows(usize),
}

/// Returns true if a binding must be set: nothing is bound yet, or the step needs another one than is bound. `None`
/// as `wanted` means that the step reads nothing from it.
fn must_bind<T: PartialEq>(bound: Option<Option<T>>, wanted: Option<T>) -> bool {
    match (bound, wanted) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(bound), Some(wanted)) => bound != Some(wanted),
    }
}

/// Draws lists of rects, rounded rects, textures, path coverage, masks and shadows into textures, under clips, and
/// blurs textures.
///
/// It needs no device features and stays within `wgpu::Limits::downlevel_webgl2_defaults()`: it uses no storage buffers
/// and no uniform buffers. The texture pipelines use one bind group with one texture and one sampler, the masked
/// texture pipeline two of them, the shape pipelines three bind groups with the gradient texture and the mask and alpha
/// textures of the quads that they draw, the quad pipeline three bind groups with one texture each, and the image
/// pipelines and the pipeline that makes mip levels one bind group with two textures and one texture. The shadow
/// pipeline uses two bind groups of the layout of the texture pipelines, the blur passes that and the one of the
/// gradient texture. Every pipeline that draws into a target or into a mask of a clip has the clip as group 0, with the
/// gradient texture, the pages of masks of the list and the copy of the destination, and the groups above after it, and
/// reads the clip of each draw from its instance, see clip.wgsl. Each pipeline that draws comes in two variants, for
/// batches with and without a clip. Textures are only sampled through loads, except by `Draw::DrawTexture`,
/// `Draw::DrawMaskTransformed`, `Draw::DrawMaskedTexture`, and the shadows and blurs that run at a coarser level. The
/// renderer draws into textures of `TEXTURE_FORMAT`, and the passes of shadows, blurs and clips also into textures of
/// `R8Unorm`, which every device can draw into, blend and filter. The pass of video frames reads the planes from
/// textures of `R8Unorm`, `Rg8Unorm` or `Rgba8Unorm`, with a load for luma and gathers for chroma, and its parameters
/// from a uniform buffer, all from one bind group. The renderer makes most of its pipelines on first use, see
/// pipelines.rs.
pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// `LONG_QUAD_RUN` for this device.
    long_quad_run: usize,
    texture_bind_group_layout: wgpu::BindGroupLayout,
    /// One texture that the quad pipeline loads texels from.
    quad_bind_group_layout: wgpu::BindGroupLayout,
    /// The texture of gradient data, at binding 2, for the shape pipelines and the quad pipeline.
    gradient_bind_group_layout: wgpu::BindGroupLayout,
    bilinear_sampler: wgpu::Sampler,
    /// The pipelines that draw, made on first use. They come in two variants: for draws without a clip, whose shaders
    /// hold no code of clips, and for draws with one.
    pipelines: Pipelines,
    /// The base level and the mip levels of a texture, for the image pipelines.
    image_bind_group_layout: wgpu::BindGroupLayout,
    mip_generator: MipGenerator,
    /// The work that is not submitted yet, see frame.rs. The arrays of instances, values and texels below hold the
    /// data of its draw lists and blurs, and the buffers and textures next to them hold that data once it is flushed.
    frame: PendingFrame,
    /// Buffers and textures of the data of the pending frame that larger ones replaced, see rule 3 of frame.rs.
    replaced: Vec<Replaced>,
    /// The pages of atlases with changes that are not recorded yet, see rule 6 of frame.rs.
    atlas_pages: Vec<Arc<Mutex<PageTexels>>>,
    /// Each holds IMAGES_PER_BUFFER image instances, the first at least FIRST_INSTANCE_ENTRIES, see
    /// `reserve_frame_resources()`.
    image_buffers: Vec<wgpu::Buffer>,
    images: Vec<ImageInstance>,
    /// Each holds INSTANCES_PER_BUFFER instances, the first at least FIRST_INSTANCE_ENTRIES. The renderer keeps the ones
    /// that the last frame used.
    instance_buffers: Vec<wgpu::Buffer>,
    instances: Vec<Instance>,
    /// Each holds QUADS_PER_BUFFER quad instances, the first at least FIRST_INSTANCE_ENTRIES.
    quad_buffers: Vec<wgpu::Buffer>,
    quads: Vec<QuadInstance>,
    /// The textures of coverage bytes, their bytes, and how many of them the frame fills so far.
    alpha_textures: Vec<DataTexture>,
    alpha_bytes: Vec<Vec<u8>>,
    used_alpha_textures: usize,
    /// Binds a texture of one transparent texel where a step of quads reads no alpha or mask texture.
    empty_bind_group: wgpu::BindGroup,
    /// The texture of gradient data, and the texels of the frame and the places of the gradients of a list, by the
    /// gradient's address. A list adds the gradients that it draws again, even where an earlier list added them.
    gradient_texture: Option<DataTexture>,
    gradient_texels: Vec<[f32; 4]>,
    gradient_headers: HashMap<usize, u32>,
    /// Binds a texture of one texel where no gradient texture exists yet.
    empty_gradient_bind_group: wgpu::BindGroup,
    /// Binds a texture of one transparent texel in the layout of `Texture::bind_group`, where a shadow reads no page.
    empty_texture_bind_group: wgpu::BindGroup,
    blur_pipelines: BlurPipelines,
    pool: TexturePool,
    /// The kernels of the blurs of the frame, and the texture that holds them.
    kernels: KernelTable,
    kernel_texture: Option<DataTexture>,
    /// The instances of the passes of blurs, and the buffer that holds them.
    blur_instances: Vec<BlurInstance>,
    blur_buffer: Option<wgpu::Buffer>,
    /// Each holds SHADOWS_PER_BUFFER shadow instances, the first at least FIRST_INSTANCE_ENTRIES.
    shadow_buffers: Vec<wgpu::Buffer>,
    shadow_instances: Vec<ShadowInstance>,
    /// The cache of the regions of shadows, see shadow_cache.rs. A list that is planned holds it.
    shadow_cache: Option<ShadowCache>,
    /// Group 0 of the pipelines that draw: the data texture, the pages of masks and the copy of the destination.
    clip_bind_group_layout: wgpu::BindGroupLayout,
    /// The data texture of the last list, with a transparent texel as each page and as the copy, for lists without
    /// masks and copies.
    clip_bind_group: wgpu::BindGroup,
    empty_gradient_texture: wgpu::Texture,
    empty_view: wgpu::TextureView,
    /// The pipelines of rare blend modes, made on first use.
    rare_pipelines: RarePipelines,
    /// The pipelines of filters, made on first use, the instances of their passes, and the buffer that holds them.
    filter_pipelines: FilterPipelines,
    filter_instances: Vec<FilterInstance>,
    filter_buffer: Option<wgpu::Buffer>,
    /// The pass that converts video frames and the pool of the textures of their planes, made on first use.
    video: Option<VideoConverter>,
    /// The buffer that the last read back used, which the next one uses again where it is large enough, and when.
    readback_buffer: Option<wgpu::Buffer>,
    readback_used_at: Instant,
    /// When a frame last needed each kind of frame data, see FRAME_DATA_KEEP_TIME.
    data_needed: DataNeeded,
    /// The origins of the parts of targets that the lists of the frame draw into, see `render_part()`.
    origins: TargetOrigins,
    /// Whether the device can blend LCD masks, see `supports_lcd_masks()`.
    lcd_masks: bool,
    next_atlas_id: AtomicU32,
    /// The bytes of the pages of the atlases that the renderer made, see `MemoryReport`.
    atlas_bytes: Arc<AtlasBytes>,
    last_stats: RenderStats,
}

/// A buffer or texture of the data of the pending frame that a larger one replaced. The passes recorded before still
/// read it, so the flush writes the data that fits into it too.
enum Replaced {
    /// The first buffer of a kind of instances: 0 instances, 1 quads, 2 images, 3 shadows.
    Instances(usize, wgpu::Buffer),
    Blurs(wgpu::Buffer),
    Filters(wgpu::Buffer),
    Gradients(wgpu::Texture),
    Kernels(wgpu::Texture),
    Alphas(usize, wgpu::Texture),
}

/// The work of the cache of shadows that a flush records, see `Renderer::take_shadow_regions()`: the page before it
/// grew, which the flush copies into the new page, and the new regions of the frame with the ranges of the blur
/// instances of their passes: the averages, the blurs along x and the blurs along y.
struct RegionWork {
    old_page: Option<PooledTexture>,
    new: Option<(NewRegions, [std::ops::Range<u32>; 3])>,
}

/// The lengths of the arrays of the frame's data when a draw list began, so that its statistics count its own data.
#[derive(Clone, Copy)]
struct DataMarks {
    instances: usize,
    quads: usize,
    images: usize,
    shadows: usize,
    blurs: usize,
    filters: usize,
    gradient_texels: usize,
    kernel_texels: usize,
    /// The coverage textures that the frame fills, and the bytes of the last one.
    alpha_textures: usize,
    alpha_bytes: usize,
}

impl Renderer {
    /// Makes a renderer that draws with the device. On D3D12, threads make the pipelines that pages often need, see
    /// `with_warm_up()`: D3D12 compiles each shader again in each process, which takes seconds with FXC. On other
    /// backends, it makes the pipelines of a first frame of plain content before it returns, and the others on first
    /// use.
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        Self::with_warm_up(device, queue, device.adapter_info().backend == wgpu::Backend::Dx12)
    }

    /// As `new()`, with a choice. With `warm_up`, threads make the pipelines of a first frame of plain content and those
    /// of rounded borders, box shadows and clips, and this returns before they are done: a list waits only for the
    /// pipelines that it uses and that a thread still makes. Without it, this makes the pipelines of a first frame
    /// before it returns, and a list makes the others that it uses.
    pub fn with_warm_up(device: &wgpu::Device, queue: &wgpu::Queue, warm_up: bool) -> Self {
        let texture_bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compositor_renderer texture"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let bilinear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("compositor_renderer bilinear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let gradient_bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compositor_renderer gradients"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });

        let load_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        // The data texture, the pages of the masks of clips, the copy of the destination for the draws that read it,
        // and the origin of the part of the target, see `TargetOrigins`.
        let mut clip_entries: Vec<wgpu::BindGroupLayoutEntry> =
            (0..2 + MAX_CLIP_PAGES as u32).map(load_entry).collect();
        // The vertex stages read the boxes of analytic clips from the data texture, see clip_boxes() in clip.wgsl.
        clip_entries[0].visibility = wgpu::ShaderStages::VERTEX_FRAGMENT;
        clip_entries.push(wgpu::BindGroupLayoutEntry {
            binding: ORIGIN_BINDING,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(ORIGIN_SIZE),
            },
            count: None,
        });
        clip_entries.push(wgpu::BindGroupLayoutEntry {
            binding: SHADOW_PAGE_BINDING,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        });
        clip_entries.push(wgpu::BindGroupLayoutEntry {
            binding: SHADOW_SAMPLER_BINDING,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        });
        let clip_bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compositor_renderer clip"),
            entries: &clip_entries,
        });
        let origins = TargetOrigins::new(device);
        let clip = Some(&clip_bind_group_layout);

        let quad_bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compositor_renderer quads"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        // Groups 2 and 3 hold the mask texture and the alpha texture of the quads that fills draw.
        let fill_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer fill"),
            bind_group_layouts: &[
                clip,
                Some(&gradient_bind_group_layout),
                Some(&quad_bind_group_layout),
                Some(&quad_bind_group_layout),
            ],
            immediate_size: 0,
        });
        let texture_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer texture"),
            bind_group_layouts: &[clip, Some(&texture_bind_group_layout)],
            immediate_size: 0,
        });
        let masked_texture_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer masked texture"),
            bind_group_layouts: &[clip, Some(&texture_bind_group_layout), Some(&texture_bind_group_layout)],
            immediate_size: 0,
        });
        let quad_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer quads"),
            bind_group_layouts: &[
                clip,
                Some(&quad_bind_group_layout),
                Some(&quad_bind_group_layout),
                Some(&gradient_bind_group_layout),
            ],
            immediate_size: 0,
        });
        let shadow_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer shadows"),
            bind_group_layouts: &[clip, Some(&texture_bind_group_layout), Some(&texture_bind_group_layout)],
            immediate_size: 0,
        });
        let blur_pipelines = BlurPipelines::new(device, &texture_bind_group_layout, &gradient_bind_group_layout);

        let image_texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let image_bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compositor_renderer image"),
            entries: &[image_texture_entry(0), image_texture_entry(1)],
        });
        let image_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer images"),
            bind_group_layouts: &[clip, Some(&image_bind_group_layout)],
            immediate_size: 0,
        });
        // The device tells how source-over blends in every pipeline that the renderer makes.
        let source_over_alpha = SourceOverAlpha::for_device(device);
        let mut pipelines = Pipelines::new(
            device,
            Layouts {
                fill: fill_layout,
                texture: texture_layout,
                masked_texture: masked_texture_layout,
                quads: quad_layout,
                images: image_layout,
                shadows: shadow_layout,
            },
            source_over_alpha,
            warm_up,
        );
        // Long runs of glyph masks are on the first frame of most pages.
        let mut rare_pipelines = RarePipelines::new(source_over_alpha);
        rare_pipelines.prepare(
            device,
            &mut pipelines.modules,
            &pipelines.layouts,
            LONG_QUAD_RUN_PIPELINE,
        );
        let empty_texture = create_byte_texture(device, "compositor_renderer empty", 1, 1);
        let empty_bind_group = create_quad_bind_group(device, &quad_bind_group_layout, &empty_texture);
        let empty_view = empty_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let empty_texture_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("compositor_renderer empty"),
            layout: &texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&empty_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&bilinear_sampler),
                },
            ],
        });
        let empty_gradient_texture = create_gradient_texture(device, 1, 1);
        let empty_gradient_bind_group =
            create_gradient_bind_group(device, &gradient_bind_group_layout, &empty_gradient_texture);
        let clip_bind_group = create_clip_bind_group(
            device,
            &clip_bind_group_layout,
            &empty_gradient_texture,
            &[],
            (&empty_view, &empty_view),
            &origins.buffer,
            (&empty_view, &bilinear_sampler),
        );
        let filter_pipelines = FilterPipelines::new(
            device,
            &texture_bind_group_layout,
            &gradient_bind_group_layout,
            source_over_alpha,
        );

        let shadow_cache = ShadowCache::new(
            device,
            &texture_bind_group_layout,
            &bilinear_sampler,
            device.limits().max_texture_dimension_2d,
        );

        Self {
            device: device.clone(),
            queue: queue.clone(),
            texture_bind_group_layout,
            quad_bind_group_layout,
            gradient_bind_group_layout,
            bilinear_sampler,
            pipelines,
            image_bind_group_layout,
            mip_generator: MipGenerator::new(device),
            frame: PendingFrame::new(device),
            replaced: Vec::new(),
            atlas_pages: Vec::new(),
            image_buffers: Vec::new(),
            images: Vec::new(),
            instance_buffers: Vec::new(),
            instances: Vec::new(),
            quad_buffers: Vec::new(),
            quads: Vec::new(),
            alpha_textures: Vec::new(),
            alpha_bytes: Vec::new(),
            used_alpha_textures: 0,
            empty_bind_group,
            gradient_texture: None,
            gradient_texels: Vec::new(),
            gradient_headers: HashMap::new(),
            empty_gradient_bind_group,
            empty_texture_bind_group,
            blur_pipelines,
            pool: TexturePool::default(),
            kernels: KernelTable::default(),
            kernel_texture: None,
            blur_instances: Vec::new(),
            blur_buffer: None,
            shadow_buffers: Vec::new(),
            shadow_instances: Vec::new(),
            shadow_cache: Some(shadow_cache),
            clip_bind_group_layout,
            clip_bind_group,
            empty_gradient_texture,
            empty_view,
            rare_pipelines,
            long_quad_run: match device.adapter_info().device_type {
                wgpu::DeviceType::Cpu => LONG_QUAD_RUN_ON_CPU,
                _ => LONG_QUAD_RUN,
            },
            filter_pipelines,
            filter_instances: Vec::new(),
            filter_buffer: None,
            video: None,
            readback_buffer: None,
            readback_used_at: Instant::now(),
            data_needed: DataNeeded::new(),
            origins,
            lcd_masks: device.features().contains(wgpu::Features::DUAL_SOURCE_BLENDING),
            next_atlas_id: AtomicU32::new(0),
            atlas_bytes: Arc::default(),
            last_stats: RenderStats::default(),
        }
    }

    /// What the last `render()` did.
    pub fn last_render_stats(&self) -> RenderStats {
        self.last_stats
    }

    /// Turns the cache of the regions of shadows on or off, see shadow_cache.rs. It is on in a new renderer. Without it,
    /// each list makes the regions of its shadows, which gives the same pixels within a level, or within 3 levels for
    /// the shadows under a rotation that the cache serves; for checks and measurements, and for a device on which the
    /// cache must stay off. A renderer whose cache is off from the start makes no texture for it. A cache that is
    /// turned off later keeps its textures and its regions until `trim()`, and reads them again once it is on.
    pub fn set_shadow_cache(&mut self, enabled: bool) {
        if let Some(cache) = &mut self.shadow_cache {
            cache.enabled = enabled;
        }
    }

    /// What the cache of shadows did since the renderer was made, and the regions that it holds.
    pub fn shadow_cache_counters(&self) -> (ShadowCacheCounters, usize) {
        self.shadow_cache
            .as_ref()
            .map_or((ShadowCacheCounters::default(), 0), |cache| {
                (cache.counters, cache.len())
            })
    }

    /// True if `Draw::DrawMask` draws the masks of an atlas of `AtlasFormat::LcdMask`: the device was opened with
    /// `wgpu::Features::DUAL_SOURCE_BLENDING`, as `GpuDevice::create()` opens it where the adapter has the feature.
    /// Elsewhere such draws draw nothing, and the caller draws masks of `AtlasFormat::Mask` in their place.
    pub fn supports_lcd_masks(&self) -> bool {
        self.lcd_masks
    }

    /// The longest side of a texture that the device allows.
    pub fn max_texture_size(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d
    }

    pub(crate) fn next_atlas_id(&self) -> u32 {
        self.next_atlas_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn atlas_bytes(&self) -> &Arc<AtlasBytes> {
        &self.atlas_bytes
    }

    /// Each side must be from 1 to `max_texture_dimension_2d` of the device limits.
    pub fn create_texture(&self, width: u32, height: u32) -> Texture {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("compositor_renderer texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TEXTURE_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.wrap_texture(texture)
    }

    /// Makes a texture that holds decoded pixels: BGRA, 8 bits per channel, with the alpha type and the color space
    /// that the pixels have. Row y starts at `pixels[y * stride]`. Draws only sample the texture; it is never a draw
    /// target.
    ///
    /// The texture takes `width * height * 4` bytes of GPU memory, and a third more once a draw reads mip levels of it.
    /// The pixels are copied into a staging buffer at once, as for `upload()`.
    ///
    /// `Draw::DrawImage` and `Draw::DrawImageRepeated` convert the texels of a color space other than sRGB to sRGB,
    /// after the filter, see source_color.rs. Other draws of such a texture draw nothing. A color space with a value
    /// that is not finite, a matrix that cannot be inverted or a table of the wrong length is `ImageError::Invalid`.
    pub fn create_image(
        &mut self,
        width: u32,
        height: u32,
        alpha: AlphaType,
        color_space: &ColorSpace,
        pixels: &[u8],
        stride: usize,
    ) -> Result<Texture, ImageError> {
        check_image_pixels(width, height, pixels.len(), stride)?;
        if width > self.max_texture_size() || height > self.max_texture_size() {
            return Err(ImageError::TooLarge);
        }
        let conversion = source_color::conversion_to_srgb(color_space).map_err(|_| ImageError::Invalid)?;
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("compositor_renderer image"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TEXTURE_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let texture = self
            .wrap_texture(texture)
            .with_source(alpha, conversion.map(Vec::into_boxed_slice));
        self.upload(
            &texture,
            IntRect::new(0, 0, width as i32, height as i32),
            pixels,
            stride,
        );
        Ok(texture)
    }

    /// Replaces all pixels of a texture, as the next frame of an animated image does. The pixels have the size, the
    /// alpha type and the color space of the texture.
    pub fn update_image(&mut self, texture: &Texture, pixels: &[u8], stride: usize) -> Result<(), ImageError> {
        let (width, height) = (texture.width(), texture.height());
        check_image_pixels(width, height, pixels.len(), stride)?;
        if texture.texture.format() != TEXTURE_FORMAT {
            return Err(ImageError::Invalid);
        }
        self.upload(texture, IntRect::new(0, 0, width as i32, height as i32), pixels, stride);
        Ok(())
    }

    /// Makes a texture of a video frame: uploads the planes of the frame and converts them into a texture of
    /// `TEXTURE_FORMAT` with the size of the frame, see video.rs. Draws read it as an opaque image in the color space
    /// of the frame, or in sRGB for a frame with a tone map. The uploads and the conversion go into the pending frame,
    /// see frame.rs.
    ///
    /// The texture takes `width * height * 4` bytes of GPU memory. The textures of the planes go back to a pool, which
    /// keeps those of the last two layouts and sizes of frames; see `video_pool_bytes()`.
    ///
    /// A frame whose planes do not hold all their rows, with a bit depth outside of 8 to 16, or with a color space
    /// that `create_image()` refuses, is `ImageError::Invalid`. So is a frame with a tone map whose color space is sRGB
    /// or has a table, or whose encoding cannot be inverted.
    pub fn create_video_frame(&mut self, frame: &VideoFrame<'_>) -> Result<Texture, ImageError> {
        let conversion = video::output_conversion(frame, self.max_texture_size()).map_err(image_error)?;
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("compositor_renderer video frame"),
            size: wgpu::Extent3d {
                width: frame.width,
                height: frame.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TEXTURE_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let texture = self
            .wrap_texture(texture)
            .with_source(AlphaType::Opaque, conversion.map(Vec::into_boxed_slice));
        self.convert_video_frame(&texture, frame)?;
        Ok(texture)
    }

    /// Puts the next frame of a video into the texture that `create_video_frame()` made. The frame must have the size
    /// of the texture, and its texels the same color space, or else nothing changes and the result is
    /// `ImageError::Invalid`. Draws recorded before see the frame before.
    pub fn update_video_frame(&mut self, texture: &Texture, frame: &VideoFrame<'_>) -> Result<(), ImageError> {
        let conversion = video::output_conversion(frame, self.max_texture_size()).map_err(image_error)?;
        let same = texture.width() == frame.width
            && texture.height() == frame.height
            && texture.texture.format() == TEXTURE_FORMAT
            && texture.texture.usage().contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
            && texture.state.alpha == AlphaType::Opaque
            && texture.state.conversion.as_deref() == conversion.as_deref();
        if !same {
            return Err(ImageError::Invalid);
        }
        self.convert_video_frame(texture, frame)
    }

    /// Records the uploads of the planes of the frame and the pass that converts them into the texture.
    fn convert_video_frame(&mut self, texture: &Texture, frame: &VideoFrame<'_>) -> Result<(), ImageError> {
        let video = self
            .video
            .get_or_insert_with(|| VideoConverter::new(&self.device, TEXTURE_FORMAT));
        let (set, uploads) = video.take_set(&self.device, frame).map_err(image_error)?;
        self.frame.record_clear_of(&self.device, &texture.texture);
        for upload in uploads {
            match upload {
                video::Upload::Plane(plane_texture, plane) => {
                    let copy = TexelCopy {
                        x: 0,
                        y: 0,
                        width: plane_texture.width(),
                        height: plane_texture.height(),
                    };
                    self.write_texels(&plane_texture, copy, plane.data, plane.stride);
                }
                video::Upload::Parameters(buffer, parameters) => {
                    self.write_buffer(&buffer, bytemuck::cast_slice(parameters.as_slice()));
                }
            }
        }
        self.frame.counters.render_passes += 1;
        if let Some(video) = &mut self.video {
            video.record_pass(self.frame.encoder(&self.device), set, &texture.view);
        }
        texture.state.texels_change();
        Ok(())
    }

    /// Records a copy of the bytes into the start of the buffer, through a staging buffer, at the place of the call.
    fn write_buffer(&mut self, buffer: &wgpu::Buffer, bytes: &[u8]) {
        let frame = &mut self.frame;
        let size = bytes.len();
        let staged = frame
            .staging
            .write(&self.device, &mut frame.counters, size as u64, |mut staging| {
                staging.slice(..size).copy_from_slice(bytes);
            });
        if let Some((staging, offset)) = staged {
            frame.counters.copies += 1;
            frame
                .encoder(&self.device)
                .copy_buffer_to_buffer(&staging, offset, buffer, 0, size as u64);
        }
    }

    /// The bytes of the textures of planes of video frames that the pool holds.
    pub fn video_pool_bytes(&self) -> u64 {
        self.video.as_ref().map_or(0, VideoConverter::pool_bytes)
    }

    /// The memory that the renderer holds, by kind: on the GPU, and the arrays of the frame in CPU memory, with the
    /// number of pipelines that it made. Cheap: it adds the sizes that the renderer keeps. The textures and atlases of
    /// the caller are not in it.
    pub fn memory_report(&self) -> MemoryReport {
        let buffer_bytes = |buffers: &[wgpu::Buffer]| buffers.iter().map(wgpu::Buffer::size).sum::<u64>();
        let replaced = self.replaced.iter().map(|replaced| match replaced {
            Replaced::Instances(_, buffer) | Replaced::Blurs(buffer) | Replaced::Filters(buffer) => (0, buffer.size()),
            Replaced::Gradients(texture) | Replaced::Kernels(texture) | Replaced::Alphas(_, texture) => {
                (mipmap::texture_bytes(texture), 0)
            }
        });
        let (replaced_textures, replaced_buffers) =
            replaced.fold((0, 0), |sums, bytes| (sums.0 + bytes.0, sums.1 + bytes.1));
        let data_textures = [&self.gradient_texture, &self.kernel_texture]
            .into_iter()
            .flatten()
            .chain(&self.alpha_textures)
            .map(|data| mipmap::texture_bytes(&data.texture))
            .sum::<u64>();
        MemoryReport {
            staging: self.frame.staging.bytes(),
            readback: self.readback_buffer.as_ref().map_or(0, wgpu::Buffer::size),
            pool_free: self.pool.free_bytes(),
            pool_in_use: self.pool.in_use_bytes(),
            data_textures: data_textures + replaced_textures,
            instance_buffers: buffer_bytes(&self.instance_buffers)
                + buffer_bytes(&self.quad_buffers)
                + buffer_bytes(&self.image_buffers)
                + buffer_bytes(&self.shadow_buffers)
                + [&self.blur_buffer, &self.filter_buffer]
                    .into_iter()
                    .flatten()
                    .map(wgpu::Buffer::size)
                    .sum::<u64>()
                + replaced_buffers
                + self.origins.buffer.size(),
            video_planes: self.video_pool_bytes(),
            shadow_cache: self.shadow_cache.as_ref().map_or(0, ShadowCache::page_bytes),
            shadow_scratch: self.shadow_cache.as_ref().map_or(0, ShadowCache::scratch_bytes),
            atlas_pages: self.atlas_bytes.textures.load(Ordering::Relaxed),
            atlas_copies: self.atlas_bytes.copies.load(Ordering::Relaxed),
            cpu_arrays: self.array_bytes().1,
            pipelines: (self.pipelines.count()
                + self.rare_pipelines.count()
                + self.filter_pipelines.count()
                + self.blur_pipelines.count()
                + self.mip_generator.pipelines()
                + usize::from(self.video.is_some())) as u32,
        }
    }

    /// Gives back the memory that the next frame can make again cheaply: the staging buffers, the buffer of read backs,
    /// the free textures of the pool, the data textures and the buffers of instances, the textures of planes of video
    /// frames, the page and the scratch textures of the cache of shadows with all its regions, and the arrays of the
    /// frame in CPU memory. Submits the pending frame first, so that none of them holds its data. The pipelines stay,
    /// and so do the bind groups that the textures of the caller hold. For a tab that goes to the background, and when
    /// the system is low on memory.
    ///
    /// Returns the memory before, and what it gave back by kind. The GPU frees the memory once it is done with the work
    /// that reads it.
    pub fn trim(&mut self) -> (MemoryReport, MemoryReport) {
        self.release(true)
    }

    /// Gives back what `trim()` gives back, but the page of the cache of shadows and its regions, which take GPU time
    /// to make again. For a caller whose frames stopped: call it once no frame came for about a second, from a timer
    /// that each flush starts again. The first frame after it makes the buffers and textures that it needs again.
    /// Unlike `trim()`, it submits nothing: where work is pending, which the next flush submits with the command buffers
    /// of the caller, it gives back nothing.
    ///
    /// While frames come, the flush drops each of these that no frame needed for FRAME_DATA_KEEP_TIME. An idle renderer
    /// does not flush, so without this call it keeps them.
    pub fn release_idle(&mut self) -> (MemoryReport, MemoryReport) {
        if self.has_pending_work() {
            return (self.memory_report(), MemoryReport::default());
        }
        self.release(false)
    }

    /// Whether the pending frame holds work or data that the next flush submits.
    pub fn has_pending_work(&self) -> bool {
        !self.frame.is_empty()
            || !self.atlas_pages.is_empty()
            || !self.frame_data_is_empty()
            || !self.replaced.is_empty()
            || self.shadow_cache.as_ref().is_some_and(ShadowCache::has_work)
    }

    fn release(&mut self, with_cache: bool) -> (MemoryReport, MemoryReport) {
        self.flush();
        let before = self.memory_report();
        self.frame.staging.trim();
        self.readback_buffer = None;
        self.pool.trim();
        self.gradient_texture = None;
        self.kernel_texture = None;
        self.alpha_textures.clear();
        self.instance_buffers.clear();
        self.quad_buffers.clear();
        self.image_buffers.clear();
        self.shadow_buffers.clear();
        self.blur_buffer = None;
        self.filter_buffer = None;
        if let Some(video) = &mut self.video {
            video.trim();
        }
        if let Some(cache) = &mut self.shadow_cache {
            if with_cache {
                cache.trim();
            } else {
                cache.drop_scratch();
            }
        }
        // Group 0 of lists without masks held the data texture and the page of the cache.
        self.update_clip_bind_group();
        self.drop_arrays();
        let after = self.memory_report();
        (before, before.minus(&after))
    }

    /// Makes group 0 of lists without masks again, after its data texture or the page of the cache of shadows changed.
    fn update_clip_bind_group(&mut self) {
        let data = self
            .gradient_texture
            .as_ref()
            .map_or(&self.empty_gradient_texture, |texture| &texture.texture);
        self.clip_bind_group = create_clip_bind_group(
            &self.device,
            &self.clip_bind_group_layout,
            data,
            &[],
            (&self.empty_view, &self.empty_view),
            &self.origins.buffer,
            (self.shadow_page_view(), &self.bilinear_sampler),
        );
    }

    /// The page of the cache of shadows, or a transparent texel where it has none.
    fn shadow_page_view(&self) -> &wgpu::TextureView {
        self.shadow_cache
            .as_ref()
            .and_then(ShadowCache::page)
            .map_or(&self.empty_view, |page| &page.view)
    }

    /// The bytes of the arrays of the frame's data in CPU memory: those that the frame uses, and their capacity.
    fn array_bytes(&self) -> (u64, u64) {
        fn bytes<T>(array: &Vec<T>) -> (u64, u64) {
            let size = size_of::<T>() as u64;
            (array.len() as u64 * size, array.capacity() as u64 * size)
        }
        // The bytes of alpha textures that the frame did not use are left from earlier frames.
        let alphas = self.alpha_bytes.iter().enumerate().map(|(index, array)| {
            let (used, held) = bytes(array);
            (if index < self.used_alpha_textures { used } else { 0 }, held)
        });
        [
            bytes(&self.instances),
            bytes(&self.quads),
            bytes(&self.images),
            bytes(&self.shadow_instances),
            bytes(&self.blur_instances),
            bytes(&self.filter_instances),
            bytes(&self.gradient_texels),
            bytes(&self.kernels.texels),
        ]
        .into_iter()
        .chain(alphas)
        .fold((0, 0), |sums, bytes| (sums.0 + bytes.0, sums.1 + bytes.1))
    }

    fn drop_arrays(&mut self) {
        self.instances = Vec::new();
        self.quads = Vec::new();
        self.images = Vec::new();
        self.shadow_instances = Vec::new();
        self.blur_instances = Vec::new();
        self.filter_instances = Vec::new();
        self.gradient_texels = Vec::new();
        self.kernels = KernelTable::default();
        self.alpha_bytes = Vec::new();
    }

    /// Drops the frame data that no frame needed at more than a quarter of its size for FRAME_DATA_KEEP_TIME. Runs
    /// after the submission of a frame, while the arrays still hold its data.
    fn drop_idle_frame_data(&mut self) {
        let now = Instant::now();
        // Whether to keep data of `held` bytes, of which the frame needed `needed`, where `first` is the first size.
        let keeps = move |needed_at: &mut Instant, (needed, held, first): (u64, u64, u64)| {
            if held <= first || needed * 4 > held {
                *needed_at = now;
            }
            now.duration_since(*needed_at) < FRAME_DATA_KEEP_TIME
        };
        let texel = size_of::<[f32; 4]>() as u64;
        let data_bytes = |data: &DataTexture| mipmap::texture_bytes(&data.texture);
        let buffer_bytes = |buffer: &Option<wgpu::Buffer>| buffer.as_ref().map_or(0, wgpu::Buffer::size);
        let gradients = (
            self.gradient_texels.len() as u64 * texel,
            self.gradient_texture.as_ref().map_or(0, data_bytes),
            u64::from(GRADIENT_TEXTURE_WIDTH * FIRST_GRADIENT_TEXTURE_ROWS) * texel,
        );
        if !keeps(&mut self.data_needed.gradients, gradients) {
            self.gradient_texture = None;
            self.update_clip_bind_group();
        }
        let used: usize = self.alpha_bytes[..self.used_alpha_textures].iter().map(Vec::len).sum();
        let alphas = (
            used as u64,
            self.alpha_textures.iter().map(data_bytes).sum(),
            u64::from(ALPHA_TEXTURE_WIDTH * FIRST_ALPHA_TEXTURE_ROWS),
        );
        if !keeps(&mut self.data_needed.alphas, alphas) {
            self.alpha_textures.clear();
        }
        let kernels = (
            self.kernels.texels.len() as u64 * texel,
            self.kernel_texture.as_ref().map_or(0, data_bytes),
            u64::from(KERNEL_TEXTURE_WIDTH * FIRST_KERNEL_TEXTURE_ROWS) * texel,
        );
        if !keeps(&mut self.data_needed.kernels, kernels) {
            self.kernel_texture = None;
        }
        let blurs = (
            size_of_val(self.blur_instances.as_slice()) as u64,
            buffer_bytes(&self.blur_buffer),
            FIRST_BUFFER_SIZE,
        );
        if !keeps(&mut self.data_needed.blurs, blurs) {
            self.blur_buffer = None;
        }
        let filters = (
            size_of_val(self.filter_instances.as_slice()) as u64,
            buffer_bytes(&self.filter_buffer),
            FIRST_BUFFER_SIZE,
        );
        if !keeps(&mut self.data_needed.filters, filters) {
            self.filter_buffer = None;
        }
        let instance_buffers = [
            (
                &self.instance_buffers,
                size_of_val(self.instances.as_slice()),
                size_of::<Instance>(),
            ),
            (
                &self.quad_buffers,
                size_of_val(self.quads.as_slice()),
                size_of::<QuadInstance>(),
            ),
            (
                &self.image_buffers,
                size_of_val(self.images.as_slice()),
                size_of::<ImageInstance>(),
            ),
            (
                &self.shadow_buffers,
                size_of_val(self.shadow_instances.as_slice()),
                size_of::<ShadowInstance>(),
            ),
        ];
        let instances = instance_buffers
            .iter()
            .filter(|(buffers, ..)| !buffers.is_empty())
            .fold((0, 0, 0), |sums, (buffers, used, size)| {
                let held: u64 = buffers.iter().map(wgpu::Buffer::size).sum();
                (
                    sums.0 + *used as u64,
                    sums.1 + held,
                    sums.2 + (FIRST_INSTANCE_ENTRIES * size) as u64,
                )
            });
        if !keeps(&mut self.data_needed.instances, instances) {
            self.instance_buffers.clear();
            self.quad_buffers.clear();
            self.image_buffers.clear();
            self.shadow_buffers.clear();
        }
        let (used, held) = self.array_bytes();
        if !keeps(&mut self.data_needed.arrays, (used, held, KEPT_ARRAY_BYTES)) {
            self.drop_arrays();
        }
        // An idle renderer runs no rounds of the pool, so free textures also go by time.
        self.pool.drop_idle(FRAME_DATA_KEEP_TIME);
        if let Some(video) = &mut self.video {
            video.drop_idle(FRAME_DATA_KEEP_TIME);
        }
        if now.duration_since(self.readback_used_at) >= FRAME_DATA_KEEP_TIME {
            self.readback_buffer = None;
        }
    }

    /// Makes a page of an atlas. A mask page has one byte per texel, the page of an LCD mask four, and neither is ever a
    /// draw target. The page of a color atlas is a texture of `create_texture()`, which the quads of color masks also
    /// load texels from.
    pub(crate) fn create_atlas_texture(&self, format: AtlasFormat, width: u32, height: u32) -> Texture {
        match format {
            AtlasFormat::Color => {
                let texture = self.create_texture(width, height);
                let mask_bind_group =
                    create_quad_bind_group(&self.device, &self.quad_bind_group_layout, &texture.texture);
                Texture {
                    mask_bind_group: Some(mask_bind_group),
                    ..texture
                }
            }
            AtlasFormat::Mask | AtlasFormat::LcdMask => {
                let (label, texel_format) = match format {
                    AtlasFormat::LcdMask => ("compositor_renderer LCD mask atlas", wgpu::TextureFormat::Rgba8Unorm),
                    _ => ("compositor_renderer mask atlas", wgpu::TextureFormat::R8Unorm),
                };
                let texture = create_mask_texture(&self.device, label, texel_format, (width, height));
                let mask_bind_group = create_quad_bind_group(&self.device, &self.quad_bind_group_layout, &texture);
                Texture {
                    mask_bind_group: Some(mask_bind_group),
                    ..self.wrap_texture(texture)
                }
            }
        }
    }

    /// A texture in new memory with the size, the format, the usages, the alpha type and the conversion of `texture`,
    /// but not its texels, which `copy_texels()` copies. A caller that moves its textures so lets the allocator give
    /// back blocks that hold little else, see `device::memory_hints()`. Without mip levels: the next draw that reads
    /// them makes them. None where the texture does not allow copies from and into it, as the frames of videos.
    pub fn create_texture_like(&self, texture: &Texture) -> Option<Texture> {
        let source = &texture.texture;
        if !source
            .usage()
            .contains(wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST)
            || source.mip_level_count() != 1
        {
            return None;
        }
        let new_texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("compositor_renderer moved texture"),
            size: source.size(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: source.dimension(),
            format: source.format(),
            usage: source.usage(),
            view_formats: &[],
        });
        let mut new_texture = self
            .wrap_texture(new_texture)
            .with_source(texture.state.alpha, texture.state.conversion.clone());
        if texture.mask_bind_group.is_some() {
            new_texture.mask_bind_group = Some(create_quad_bind_group(
                &self.device,
                &self.quad_bind_group_layout,
                &new_texture.texture,
            ));
        }
        Some(new_texture)
    }

    /// Moves the page of the cache of shadows into new memory, see `create_texture_like()`. The next flush copies it.
    pub fn move_shadow_page(&mut self) {
        if self.shadow_cache.as_mut().is_some_and(ShadowCache::move_page) {
            self.update_clip_bind_group();
        }
    }

    /// Copies all texels of `source` into `destination`, as the next GPU work, where both have the same size and format
    /// and allow the copy. Answers false, and copies nothing, otherwise.
    pub fn copy_texels(&mut self, source: &Texture, destination: &Texture) -> bool {
        let (from, to) = (&source.texture, &destination.texture);
        if from == to
            || from.size() != to.size()
            || from.format() != to.format()
            || !from.usage().contains(wgpu::TextureUsages::COPY_SRC)
            || !to.usage().contains(wgpu::TextureUsages::COPY_DST)
        {
            return false;
        }
        destination.texels_change();
        self.copy_texture(source, destination);
        true
    }

    /// Copies all texels of `source` to the top-left corner of `destination`, which must be at least as large.
    pub(crate) fn copy_texture(&mut self, source: &Texture, destination: &Texture) {
        self.record_atlas_uploads();
        self.frame.settle(&self.device);
        self.frame.encoder(&self.device).copy_texture_to_texture(
            source.texture.as_image_copy(),
            destination.texture.as_image_copy(),
            source.texture.size(),
        );
    }

    /// Makes a texture that the renderer can use of one made elsewhere, as one that wraps an image of the backend. It must
    /// have `TEXTURE_FORMAT` and the usages of the textures that `create_texture()` makes.
    pub fn wrap_texture(&self, texture: wgpu::Texture) -> Texture {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("compositor_renderer texture"),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.bilinear_sampler),
                },
            ],
        });
        let image_bind_group =
            mipmap::create_image_bind_group(&self.device, &self.image_bind_group_layout, &texture, &view);
        Texture {
            texture,
            view,
            bind_group,
            mask_bind_group: None,
            state: Arc::new(TextureState::new(AlphaType::Premultiplied, image_bind_group)),
        }
    }

    /// Writes pixels into a rect of the texture. Row y of the rect starts at `pixels[y * stride]`. The pixels are
    /// copied into a staging buffer at once, and land in the texture after the work that the calls before recorded,
    /// see frame.rs.
    pub fn upload(&mut self, texture: &Texture, rect: IntRect, pixels: &[u8], stride: usize) {
        let Some(copy) = TexelCopy::new(texture, rect, pixels.len(), stride) else {
            return;
        };
        texture.state.texels_change();
        self.record_atlas_uploads_into(&texture.texture);
        self.frame.record_clear_of(&self.device, &texture.texture);
        self.write_texels(&texture.texture, copy, pixels, stride);
    }

    /// Records copies of rows of texels into a rect of the texture, through staging buffers, in bands of rows that fit
    /// a staging buffer. Row y of the rect starts at `pixels[y * stride]`.
    pub(crate) fn write_texels(&mut self, texture: &wgpu::Texture, copy: TexelCopy, pixels: &[u8], stride: usize) {
        let bytes_per_texel = texture.format().block_copy_size(None).unwrap_or(4) as usize;
        let row_size = copy.width as usize * bytes_per_texel;
        // A copy from a buffer needs rows padded to 256 bytes.
        let padded_row_size = row_size.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        let band_height = (self.frame.staging.max_write() / padded_row_size).max(1) as u32;
        for band_top in (0..copy.height).step_by(band_height as usize) {
            let band = TexelCopy {
                y: copy.y + band_top,
                height: band_height.min(copy.height - band_top),
                ..copy
            };
            let rows = &pixels[band_top as usize * stride..];
            let size = padded_row_size * band.height as usize;
            let frame = &mut self.frame;
            let staged = frame
                .staging
                .write(&self.device, &mut frame.counters, size as u64, |mut staging| {
                    // Rows that already have the padded size go in one copy.
                    if stride == padded_row_size {
                        let length = size - padded_row_size + row_size;
                        staging.slice(..length).copy_from_slice(&rows[..length]);
                        return;
                    }
                    for row in 0..band.height as usize {
                        let start = row * padded_row_size;
                        staging
                            .slice(start..start + row_size)
                            .copy_from_slice(&rows[row * stride..][..row_size]);
                    }
                });
            let Some((buffer, offset)) = staged else {
                return;
            };
            frame.counters.copies += 1;
            frame.encoder(&self.device).copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(padded_row_size as u32),
                        rows_per_image: None,
                    },
                },
                band.texture_info(texture),
                band.extent(),
            );
        }
    }

    /// Reads a rect of the texture into `pixels`, after all work so far, which this submits. Row y of the rect goes to
    /// `pixels[y * stride]`. This blocks until the GPU is done.
    pub fn read_back(
        &mut self,
        texture: &Texture,
        rect: IntRect,
        pixels: &mut [u8],
        stride: usize,
    ) -> Result<(), ReadbackError> {
        let Some(copy) = TexelCopy::new(texture, rect, pixels.len(), stride) else {
            return Ok(());
        };
        // A copy to a buffer needs rows padded to 256 bytes. The buffer cannot be larger than the device allows,
        // so a large rect goes through it in bands of rows.
        let row_size = copy.width as usize * texture.bytes_per_texel();
        let padded_row_size = row_size.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        let max_buffer_size = self.device.limits().max_buffer_size;
        let max_rows = (max_buffer_size / padded_row_size as u64).max(1);
        let band_height = copy.height.min(u32::try_from(max_rows).unwrap_or(u32::MAX));
        let size = (padded_row_size * band_height as usize) as u64;
        self.readback_used_at = Instant::now();
        let buffer = match &self.readback_buffer {
            Some(buffer) if buffer.size() >= size => buffer.clone(),
            _ => {
                self.frame.counters.buffers_made += 1;
                let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("compositor_renderer read back"),
                    size: size.next_power_of_two().min(max_buffer_size).max(size),
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                self.readback_buffer = Some(buffer.clone());
                buffer
            }
        };
        let result = (0..copy.height).step_by(band_height as usize).try_for_each(|band_top| {
            let band = TexelCopy {
                y: copy.y + band_top,
                height: band_height.min(copy.height - band_top),
                ..copy
            };
            self.read_band(texture, &band, &buffer, padded_row_size)?;
            let mapped = buffer
                .slice(..padded_row_size as u64 * u64::from(band.height))
                .get_mapped_range()
                .map_err(|_| ReadbackError)?;
            for (row, source) in mapped.chunks(padded_row_size).enumerate() {
                pixels[(band_top as usize + row) * stride..][..row_size].copy_from_slice(&source[..row_size]);
            }
            drop(mapped);
            buffer.unmap();
            Ok(())
        });
        // A buffer for a large read back is not kept, nor one whose read back failed: it can still be mapped, or have
        // a map pending, and each later copy into it would fail.
        if buffer.size() > MAX_KEPT_READBACK_BYTES || result.is_err() {
            self.readback_buffer = None;
        }
        result
    }

    /// Starts a read back of `rect` of the texture after the work so far: records the copy into a buffer of its own,
    /// submits the pending frame, and maps the buffer once the GPU is done, without waiting for it. None for an empty
    /// rect, or one larger than a buffer can hold. Panics if the rect is not inside the texture.
    pub fn start_read_back(&mut self, texture: &Texture, rect: IntRect) -> Option<PendingReadBack> {
        let row_size = usize::try_from(rect.width).ok()? * texture.bytes_per_texel();
        let copy = TexelCopy::new(texture, rect, row_size * usize::try_from(rect.height).ok()?, row_size)?;
        let padded_row_size = row_size.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        let size = padded_row_size as u64 * u64::from(copy.height);
        if size > self.device.limits().max_buffer_size {
            return None;
        }
        self.frame.counters.buffers_made += 1;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("compositor_renderer read back"),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.record_atlas_uploads();
        self.frame.settle(&self.device);
        self.frame.encoder(&self.device).copy_texture_to_buffer(
            copy.texture_info(&texture.texture),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row_size as u32),
                    rows_per_image: None,
                },
            },
            copy.extent(),
        );
        let submission = self.flush()?;
        let (sender, mapped) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            // The receiver goes away where the read back is dropped unfinished.
            let _ = sender.send(result);
        });
        Some(PendingReadBack {
            buffer,
            copy,
            row_size,
            padded_row_size,
            submission,
            mapped,
        })
    }

    /// Writes the texels of a read back that `start_read_back()` started, waiting for the GPU where it is not done
    /// yet. Row y of the rect goes to `pixels[y * stride]`. Answers whether it waited.
    pub fn finish_read_back(
        &self,
        pending: PendingReadBack,
        pixels: &mut [u8],
        stride: usize,
    ) -> Result<bool, ReadbackError> {
        let height = pending.copy.height as usize;
        assert!(
            stride >= pending.row_size && pixels.len() >= stride * (height - 1) + pending.row_size,
            "pixel memory is too small"
        );
        let mut waited = false;
        let result = match pending.mapped.try_recv() {
            Ok(result) => result,
            Err(_) => {
                waited = true;
                self.device
                    .poll(wgpu::PollType::Wait {
                        submission_index: Some(pending.submission),
                        timeout: None,
                    })
                    .map_err(|_| ReadbackError)?;
                // The wait above runs the map callback.
                pending.mapped.try_recv().map_err(|_| ReadbackError)?
            }
        };
        result.map_err(|_| ReadbackError)?;
        let mapped = pending.buffer.slice(..).get_mapped_range().map_err(|_| ReadbackError)?;
        for (row, source) in mapped.chunks(pending.padded_row_size).take(height).enumerate() {
            pixels[row * stride..][..pending.row_size].copy_from_slice(&source[..pending.row_size]);
        }
        Ok(waited)
    }

    /// Copies a band of rows into the start of the buffer, submits the frame, and maps that part of the buffer once the
    /// GPU is done.
    fn read_band(
        &mut self,
        texture: &Texture,
        band: &TexelCopy,
        buffer: &wgpu::Buffer,
        padded_row_size: usize,
    ) -> Result<(), ReadbackError> {
        self.record_atlas_uploads();
        self.frame.settle(&self.device);
        self.frame.encoder(&self.device).copy_texture_to_buffer(
            band.texture_info(&texture.texture),
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row_size as u32),
                    rows_per_image: None,
                },
            },
            band.extent(),
        );
        let submission = self.flush().ok_or(ReadbackError)?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let size = padded_row_size as u64 * u64::from(band.height);
        buffer.slice(..size).map_async(wgpu::MapMode::Read, move |result| {
            // The receiver only goes away if this function returned early.
            let _ = sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: None,
            })
            .map_err(|_| ReadbackError)?;
        // The wait above runs the map callback if the map succeeded.
        receiver
            .try_recv()
            .map_err(|_| ReadbackError)?
            .map_err(|_| ReadbackError)
    }

    /// Submits the pending frame, see frame.rs: the data of its draw lists and blurs, the passes that make the new
    /// regions of the cache of shadows, then its work. Returns the index of the submission, or None where no work was
    /// pending.
    pub fn flush(&mut self) -> Option<wgpu::SubmissionIndex> {
        self.flush_with([])
    }

    /// Submits the pending frame as `flush()` does, with command buffers of the caller after its work. Submits them
    /// even where no work is pending.
    pub fn flush_with(&mut self, last: impl IntoIterator<Item = wgpu::CommandBuffer>) -> Option<wgpu::SubmissionIndex> {
        self.record_atlas_uploads();
        // The passes of the new regions of the cache of shadows read the data of the frame, and go into the command
        // buffer of the data after it: each command buffer takes a pool of command buffers of wgpu while the GPU runs
        // it, which keeps the command buffers of the driver that it made.
        let regions = self.take_shadow_regions();
        let data = self.write_frame_data(regions.is_some());
        let data = self.record_shadow_regions(data, regions);
        let (first, work) = self.frame.finish(&self.device);
        let mut command_buffers: Vec<wgpu::CommandBuffer> = first.into_iter().chain(data).chain(work).collect();
        command_buffers.extend(last);
        if command_buffers.is_empty() {
            return None;
        }
        self.frame.staging.unmap_written();
        let submission = self.queue.submit(command_buffers);
        self.frame.staging.map_again();
        self.frame.counters.submissions += 1;
        self.end_frame_data();
        if let Some(cache) = &mut self.shadow_cache {
            cache.end_frame();
        }
        Some(submission)
    }

    /// Puts a command buffer of the caller first in the next submission, before the work that the renderer records. The
    /// buffer must not depend on work of the renderer that is not submitted yet.
    pub fn put_first(&mut self, command_buffer: wgpu::CommandBuffer) {
        self.frame.put_first(command_buffer);
    }

    /// Records a change of the texture into the state, after the work that the calls before recorded, in the command
    /// buffer of the pending frame. A caller that hands the texture to others at the end of a frame uses this instead
    /// of a command buffer of its own. Later work changes the state again where it needs to.
    pub fn transition(&mut self, texture: &Texture, state: wgpu::TextureUses) {
        self.frame.record_clear_of(&self.device, &texture.texture);
        self.frame.encoder(&self.device).transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture: &texture.texture,
                selector: None,
                state,
            }),
        );
    }

    pub(crate) fn queue_atlas_page(&mut self, page: Arc<Mutex<PageTexels>>) {
        self.atlas_pages.push(page);
    }

    /// Records the changes of the pages of atlases, before work that can read them.
    pub(crate) fn record_atlas_uploads(&mut self) {
        if !self.atlas_pages.is_empty() {
            let pages = std::mem::take(&mut self.atlas_pages);
            self.record_page_changes(pages);
        }
    }

    /// Records the changes of the pages of atlases before an upload into `texture` where it is one of the pages.
    fn record_atlas_uploads_into(&mut self, texture: &wgpu::Texture) {
        let is_page = |page: &Arc<Mutex<PageTexels>>| page.lock().is_ok_and(|page| page.texture() == texture);
        if self.atlas_pages.iter().any(is_page) {
            self.record_atlas_uploads();
        }
    }

    /// Readies the frame for a copy into a page of an atlas.
    pub(crate) fn before_atlas_upload(&mut self, texture: &wgpu::Texture) {
        self.frame.record_clear_of(&self.device, texture);
    }

    /// What the renderer did since it was made.
    pub fn frame_counters(&self) -> FrameCounters {
        self.frame.counters
    }

    /// The bytes of the staging buffers that the renderer keeps.
    pub fn staging_bytes(&self) -> u64 {
        self.frame.staging.bytes()
    }

    /// Runs a draw list on the target: records its passes into the pending frame, see frame.rs. Later draw lists may
    /// sample the target. Nothing is drawn into a texture that only holds decoded pixels or mask coverage.
    pub fn render(&mut self, target: &Texture, draws: &[Draw]) {
        let whole = TargetPart {
            x: 0,
            y: 0,
            width: target.width(),
            height: target.height(),
        };
        self.render_part(target, whole, draws);
    }

    /// Runs a draw list on a texture that holds a part of a larger target, as `render()` runs it on the larger target:
    /// the draws are in the space of the larger target, and the texture gets the same values as the pixels of `part`
    /// of the larger target would get, byte for byte. So a layer can live in a texture of the size of its bounds.
    ///
    /// The part can lie at any x and y, also below 0, and reach past the right and bottom of the larger target: the
    /// list then draws as on the smallest larger target that holds the part too, whose pixels outside the size of the
    /// part count as any others. So the texture of a layer can hold what a filter of the layer reads past the edges of
    /// the viewport. The size of the larger target keeps two meanings: `SetScissor(None)`, the clear of a whole target,
    /// and the space of clips, shadows and filters reach over that smallest target, but a backdrop filter without a
    /// backdrop rect reads the rect of the size at (0, 0), past which it repeats the edge pixels, as it does on the
    /// larger target.
    ///
    /// The pixels outside the texture count as transparent, and draw lists cannot change them. Only backdrop filters
    /// read the target at other pixels: one near the edge of the texture can see other values than on the larger
    /// target, where draws outside the texture left pixels that are not transparent. Mask clips, the copies of the
    /// destination and the draws are limited to the texture; shadows and filter graphs are planned as on the larger
    /// target, so that their values stay the same. Nothing is drawn if the larger target with the part is larger than
    /// the largest texture.
    ///
    /// A part can lie at any x and y. On a Radeon 780M, a part at an odd x or y gave values that differ by 1 from the
    /// larger target in a few pixels of gradients, images and patterns while the alpha of source-over had the factors
    /// of the source there, see `SourceOverAlpha`. With the factors that read the destination, which its devices get,
    /// and on llvmpipe, the bytes were the same at odd and at even places in all scenes of primitives-check.
    pub fn render_part(&mut self, target: &Texture, part: TargetPart, draws: &[Draw]) {
        let space = part_space(part, (target.width(), target.height()));
        let max_side = i64::from(self.max_texture_size());
        if !target.texture.usage().contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
            || target.texture.format() != TEXTURE_FORMAT
            || part.width == 0
            || part.height == 0
            || space[2] - space[0] > max_side
            || space[3] - space[1] > max_side
        {
            return;
        }
        target.state.texels_change();
        self.record_atlas_uploads();
        // A frame holds the origins of a few parts. A list into another part goes into a new frame.
        if self.origins.slot(part).is_none() {
            self.flush();
        }
        let (mut load, mut clear_index) = leading_clear(draws, space);
        // Where a clear must not share a render pass with draws, see frame::begin_render_pass(), a list into a small
        // texture draws its clear, and the clear that waits for its target, as a fill, which costs less than a render
        // pass of its own there. A larger texture gets the render pass, which costs less than the fill there.
        let mut first_clear = None;
        let texels = u64::from(target.width()) * u64::from(target.height());
        if self.frame.clear_alone && texels <= MAX_FILLED_CLEAR_TEXELS {
            if let (wgpu::LoadOp::Clear(_), Some(index)) = (load, clear_index)
                && index + 1 < draws.len()
            {
                (load, clear_index) = (wgpu::LoadOp::Load, None);
            }
            if matches!(load, wgpu::LoadOp::Load) {
                first_clear = self.frame.take_clear_of(&target.texture);
            }
        }
        let frame_had_data = !self.frame_data_is_empty();
        let mut list = self.plan(target, part, draws, (clear_index, first_clear));
        // A list that drops draws can have found the textures of the frame's data full of the data of earlier lists. It
        // is planned again on a new frame, where it has as much room as a list alone.
        if list.batches.dropped_draws > 0 && frame_had_data {
            self.abandon(list);
            self.flush();
            list = self.plan(target, part, draws, (clear_index, first_clear));
        }
        let origin_offset = self.origins.slot(part).unwrap_or(0);
        self.record(target, (part, origin_offset), load, list);
    }

    /// Plans a draw list: puts its instances and data at the end of the arrays of the frame, and plans the passes that
    /// make the regions of its shadows, the masks of its clips and its filters. Skips the draw at `skipped`, and begins
    /// with a clear to `first_clear`, a premultiplied color.
    fn plan<'a>(
        &mut self,
        target: &Texture,
        part: TargetPart,
        draws: &[Draw<'a>],
        (skipped, first_clear): (Option<usize>, Option<wgpu::Color>),
    ) -> PlannedList<'a> {
        // The cache of shadows makes its page before the first list that draws a shadow, and a larger one before the
        // first such list of a frame after its page was too small.
        if let Some(cache) = self.shadow_cache.as_mut().filter(|cache| cache.enabled)
            && draws.iter().any(|draw| matches!(draw, Draw::Shadow(_)))
            && cache.make_page()
        {
            self.update_clip_bind_group();
        }
        let marks = self.data_marks();
        let space = part_space(part, (target.width(), target.height()));
        let (x, y) = (i64::from(part.x), i64::from(part.y));
        let part_edges = [x, y, x + i64::from(target.width()), y + i64::from(target.height())];
        let max_region_side = self.max_texture_size().min(blur::MAX_POOL_SIDE);
        let mut batches = Batches {
            instances: std::mem::take(&mut self.instances),
            quad_count: 0,
            quads_in_long_run: false,
            quads: std::mem::take(&mut self.quads),
            alpha_bytes: std::mem::take(&mut self.alpha_bytes),
            used_alpha_textures: self.used_alpha_textures,
            first_alpha_texture: None,
            alpha_texture_capacity: ALPHA_TEXTURE_WIDTH as usize * self.max_alpha_texture_rows() as usize,
            gradient_texels: std::mem::take(&mut self.gradient_texels),
            gradient_headers: std::mem::take(&mut self.gradient_headers),
            gradient_capacity: GRADIENT_TEXTURE_WIDTH as usize * self.max_gradient_texture_rows() as usize,
            conversion_headers: HashMap::new(),
            images: std::mem::take(&mut self.images),
            mip_jobs: Vec::new(),
            shadow_instances: std::mem::take(&mut self.shadow_instances),
            shadow_jobs: Vec::new(),
            shadow_parts: Vec::new(),
            shadow_cache: self.shadow_cache.take(),
            cached_shadows: 0,
            cache_regions_placed: 0,
            kernels: std::mem::take(&mut self.kernels),
            max_region_side,
            zeros_under_shapes: self.frame.clear_alone,
            device: self.device.clone(),
            image_bind_group_layout: self.image_bind_group_layout.clone(),
            quad_bind_group_layout: self.quad_bind_group_layout.clone(),
            target: target.state.clone(),
            last_mask_color: (Color::default(), 0, [0.0; 4]),
            steps: Vec::new(),
            space,
            whole: [0, 0, i64::from(part.width), i64::from(part.height)],
            part: part_edges,
            scissor: space,
            scissor_is_empty: false,
            requested_scissor: space,
            emitted_scissor: space,
            draw_target: Target::of_space(space),
            clips: Vec::new(),
            clip_indices: HashMap::new(),
            clip: None,
            clip_sides: Vec::new(),
            clip_has_sides: false,
            state_changed: false,
            dropped_draws: 0,
            destination: DestinationReads::default(),
            target_copyable: target.texture.usage().contains(wgpu::TextureUsages::COPY_SRC),
            max_texture_side: self.max_texture_size(),
            target_readable: target.texture.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING),
            filter_jobs: Vec::new(),
            pattern: None,
            lcd_masks: self.lcd_masks,
            transparent_from: None,
        };
        if let Some(Draw::Clear(color)) = skipped.and_then(|index| draws.get(index))
            && color.premultiplied()[3] == 0.0
        {
            batches.transparent_from = Some(batches.work_so_far());
        }
        // The gradients of a list are known by their addresses, which other lists can use for other gradients.
        batches.gradient_headers.clear();
        if let Some(color) = first_clear {
            batches.add_clear([color.r, color.g, color.b, color.a].map(|value| value as f32));
            if color.a == 0.0 {
                batches.transparent_from = Some(batches.work_so_far());
            }
        }
        let (mut index, mut run_end) = (0, 0);
        while index < draws.len() {
            if index >= run_end {
                let (length, quads) = quad_run(&draws[index..]);
                run_end = index + length;
                batches.quads_in_long_run = quads >= self.long_quad_run;
            }
            // Glyph masks with source-over come many in a row, and take a loop of their own.
            if is_mask_over(&draws[index]) {
                let end = draws[index..run_end]
                    .iter()
                    .position(|draw| !is_mask_over(draw))
                    .map_or(run_end, |length| index + length);
                batches.add_masks(&draws[index..end]);
                index = end;
                continue;
            }
            if Some(index) != skipped {
                batches.add(&draws[index]);
            }
            index += 1;
        }
        let mut blur_instances = std::mem::take(&mut self.blur_instances);
        let mut resources = ShadowResources {
            device: &self.device,
            pool: &mut self.pool,
            texture_layout: &self.texture_bind_group_layout,
            sampler: &self.bilinear_sampler,
        };
        let shadow_passes = batches.place_shadows(&mut resources, &mut blur_instances);
        let clip_pages = batches.place_clips(&mut resources);
        let mut filter_textures = FilterTextures::default();
        let mut filter_passes = Vec::new();
        let mut filter_instances = std::mem::take(&mut self.filter_instances);
        batches.place_filters(
            &mut resources,
            &mut filter_textures,
            &mut filter_passes,
            &mut filter_instances,
            &mut blur_instances,
        );
        PlannedList {
            batches,
            shadow_passes,
            clip_pages,
            filter_textures,
            filter_passes,
            blur_instances,
            filter_instances,
            marks,
        }
    }

    /// Gives back what a planned list took, without recording its passes. Its data stays in the arrays of the frame
    /// until the flush. The mip levels that it planned are recorded, as their textures count them as made.
    fn abandon(&mut self, list: PlannedList<'_>) {
        let PlannedList {
            mut batches,
            shadow_passes,
            clip_pages,
            filter_textures,
            blur_instances,
            filter_instances,
            ..
        } = list;
        if !batches.mip_jobs.is_empty() {
            self.mip_generator.make_pipeline(&self.device);
            self.frame.settle(&self.device);
            let encoder = self.frame.encoder(&self.device);
            self.mip_generator.encode(&self.device, encoder, &batches.mip_jobs);
        }
        for page in shadow_passes.pages {
            for texture in [page.mask, page.temp].into_iter().flatten() {
                self.pool.release(texture);
            }
        }
        for page in clip_pages {
            self.pool.release(page.texture);
        }
        for texture in filter_textures.textures {
            self.pool.release(texture);
        }
        self.pool.end_round();
        self.give_back(&mut batches, blur_instances, filter_instances);
    }

    /// Records the passes of a planned list into the pending frame: the passes before its draws, then the pass of its
    /// draws, which continues the open pass into the target where no pass comes before it. `origin_offset` is the
    /// offset of the origin of the part in the buffer of origins.
    fn record(
        &mut self,
        target: &Texture,
        (part, origin_offset): (TargetPart, u32),
        load: wgpu::LoadOp<wgpu::Color>,
        list: PlannedList<'_>,
    ) {
        let pipelines_made = self.prepare_pipelines(&list);
        let PlannedList {
            mut batches,
            shadow_passes,
            clip_pages,
            filter_textures,
            filter_passes,
            blur_instances,
            filter_instances,
            marks,
        } = list;
        let mut stats = RenderStats {
            instances: (batches.instances.len() - marks.instances) as u32 - batches.quad_count,
            quads: (batches.quads.len() - marks.quads) as u32 + batches.quad_count,
            alpha_textures: batches
                .first_alpha_texture
                .map_or(0, |first| batches.used_alpha_textures - first) as u32,
            gradients: batches.gradient_headers.len() as u32,
            dropped_draws: batches.dropped_draws,
            image_instances: (batches.images.len() - marks.images) as u32,
            shadows: (batches.shadow_instances.len() - marks.shadows - shadow_part_instances(&batches.shadow_parts))
                as u32
                + batches.cached_shadows,
            shadow_regions: shadow_passes.regions,
            cached_shadows: batches.cached_shadows,
            cache_regions_placed: batches.cache_regions_placed,
            clips: batches.clips.len() as u32,
            clip_masks: batches.clips.iter().filter(|clip| clip.page.is_some()).count() as u32,
            clip_mask_bytes: clip_pages.iter().map(|page| page.texture.bytes()).sum(),
            filters: batches.filter_jobs.len() as u32,
            filter_passes: filter_passes.len() as u32,
            filter_texture_bytes: filter_textures.bytes(),
            upload_bytes: list_data_bytes(&batches, &blur_instances, &filter_instances, &marks),
            ..RenderStats::default()
        };
        // The arrays go back to the renderer at once, as the reservation below reads them.
        self.give_back(&mut batches, blur_instances, filter_instances);
        self.reserve_frame_resources();
        stats.pipelines_made = pipelines_made;
        let gradient_bind_group = self
            .gradient_texture
            .as_ref()
            .map_or(&self.empty_gradient_bind_group, |texture| &texture.bind_group);
        let data_texture = self
            .gradient_texture
            .as_ref()
            .map_or(&self.empty_gradient_texture, |texture| &texture.texture);
        // Draws that read the destination read the copies from group 0, next to the clip.
        let destination_copy = (!batches.destination.breaks.is_empty()).then(|| {
            let (width, height) = batches.destination.size;
            self.pool.acquire(
                &self.device,
                &self.texture_bind_group_layout,
                &self.bilinear_sampler,
                BlurFormat::Color,
                width,
                height,
            )
        });
        // Group 0 of the list: the data texture, the pages of the masks of its clips, and the copy of the destination.
        let list_clip_group = (!clip_pages.is_empty() || destination_copy.is_some()).then(|| {
            let pages: Vec<&wgpu::TextureView> = clip_pages.iter().map(|page| &page.texture.view).collect();
            create_clip_bind_group(
                &self.device,
                &self.clip_bind_group_layout,
                data_texture,
                &pages,
                (
                    &self.empty_view,
                    destination_copy.as_ref().map_or(&self.empty_view, |copy| &copy.view),
                ),
                &self.origins.buffer,
                (self.shadow_page_view(), &self.bilinear_sampler),
            )
        });

        // The graphs of the layers with filters and of the backdrop filters of textures come first in the passes of
        // filters.
        let layer_passes = batches
            .filter_jobs
            .iter()
            .filter(|job| !job.runs_at_break())
            .map(|job| job.passes.end)
            .max()
            .unwrap_or(0);
        let has_passes_before = !batches.mip_jobs.is_empty()
            || shadow_passes.pages.iter().any(|page| page.mask.is_some())
            || !clip_pages.is_empty()
            || layer_passes > 0;
        self.frame.begin_list(&self.device, &target.texture, !has_passes_before);
        let recording = filter::Recording {
            pipelines: &self.filter_pipelines,
            blur_pipelines: &self.blur_pipelines,
            textures: &filter_textures,
            instance_buffer: self.filter_buffer.as_ref(),
            blur_buffer: self.blur_buffer.as_ref(),
            data: gradient_bind_group,
            kernels: self
                .kernel_texture
                .as_ref()
                .map_or(&self.empty_gradient_bind_group, |texture| &texture.bind_group),
            empty: &self.empty_texture_bind_group,
            target: &target.bind_group,
            clear_alone: self.frame.clear_alone,
        };
        if has_passes_before {
            let clear_alone = self.frame.clear_alone;
            let mut encoder = self.frame.take_encoder(&self.device);
            // The mip levels that the draws read are made first, then the regions of the shadows.
            stats.mip_levels_made = self.mip_generator.encode(&self.device, &mut encoder, &batches.mip_jobs);
            let (shadow_passes_recorded, shadow_draw_calls) = self.encode_shadow_passes(&mut encoder, &shadow_passes);
            // Then the masks of the clips, one pass per page.
            for page in &clip_pages {
                let mut pass = blur::begin_pass(
                    &mut encoder,
                    "compositor_renderer clip masks",
                    &page.texture.view,
                    (true, clear_alone),
                );
                stats.draw_calls += self.encode_mask_steps(&mut pass, &page.steps);
            }
            stats.draw_calls += shadow_draw_calls;
            stats.shadow_passes = shadow_passes_recorded;
            stats.passes = stats.mip_levels_made + shadow_passes_recorded + clip_pages.len() as u32;
            // Then the graphs of the layers with filters.
            stats.draw_calls += recording.record(&mut encoder, &filter_passes[..layer_passes]);
            self.frame.put_encoder(encoder);
        }
        stats.passes += stats.filter_passes;
        self.frame.counters.render_passes += u64::from(stats.passes);
        let bindings = ListBindings {
            clip_group: list_clip_group.as_ref().unwrap_or(&self.clip_bind_group),
            origin_offset,
            part: PartOfTarget::new(part, batches.space, (target.width(), target.height())),
            gradients: gradient_bind_group,
            shadow_passes: &shadow_passes,
            filter_jobs: &batches.filter_jobs,
            filter_textures: &filter_textures,
        };
        if let (wgpu::LoadOp::Clear(color), true) = (load, batches.steps.is_empty() && !has_passes_before) {
            // A list that only clears its target records no pass, see rule 5 of frame.rs.
            self.frame
                .clear_later(&self.device, &target.texture, &target.view, color);
            stats.passes += 1;
        } else {
            // The steps between two breaks, for copies of the destination and for backdrop filters, go into one render
            // pass each. The first pass continues the open pass into the target where the list allows it.
            let (mut pass, continued) =
                self.frame
                    .pass_for_list(&self.device, &target.texture, &target.view, load, !has_passes_before);
            // A pass that an earlier list began has the scissor rect of that list.
            let mut scissor = continued.then_some(batches.space);
            let mut start = 0;
            loop {
                let end = batches.steps[start..]
                    .iter()
                    .position(|step| matches!(step, Step::CopyDestination(_) | Step::Backdrop(_)))
                    .map_or(batches.steps.len(), |offset| start + offset);
                let (draw_calls, pipeline_changes) =
                    self.encode_list_steps(&mut pass, &batches.steps[start..end], &mut scissor, &bindings);
                stats.draw_calls += draw_calls;
                stats.pipeline_changes += pipeline_changes;
                stats.passes += 1;
                match (batches.steps.get(end), &destination_copy) {
                    (Some(Step::Backdrop(job)), _) => {
                        drop(pass);
                        let mut encoder = self.frame.take_encoder(&self.device);
                        let passes = &filter_passes[batches.filter_jobs[*job].passes.clone()];
                        stats.draw_calls += recording.record(&mut encoder, passes);
                        self.frame.put_encoder(encoder);
                    }
                    (Some(Step::CopyDestination(index)), Some(copy)) => {
                        drop(pass);
                        let mut encoder = self.frame.take_encoder(&self.device);
                        for destination in &batches.destination.breaks[*index] {
                            // The regions of the copies lie inside the part of the target, see read_destination().
                            let source = destination.source;
                            encoder.copy_texture_to_texture(
                                wgpu::TexelCopyTextureInfo {
                                    texture: &target.texture,
                                    mip_level: 0,
                                    origin: wgpu::Origin3d {
                                        x: (i64::from(source.x) - i64::from(part.x)) as u32,
                                        y: (i64::from(source.y) - i64::from(part.y)) as u32,
                                        z: 0,
                                    },
                                    aspect: wgpu::TextureAspect::All,
                                },
                                wgpu::TexelCopyTextureInfo {
                                    texture: &copy.texture,
                                    mip_level: 0,
                                    origin: wgpu::Origin3d {
                                        x: destination.place.0,
                                        y: destination.place.1,
                                        z: 0,
                                    },
                                    aspect: wgpu::TextureAspect::All,
                                },
                                wgpu::Extent3d {
                                    width: source.width as u32,
                                    height: source.height as u32,
                                    depth_or_array_layers: 1,
                                },
                            );
                            stats.destination_copies += 1;
                        }
                        self.frame.put_encoder(encoder);
                        stats.destination_breaks += 1;
                    }
                    _ => break,
                }
                pass = self.frame.begin_pass(&self.device, &target.view, wgpu::LoadOp::Load);
                start = end + 1;
            }
            self.frame.keep_open(&target.texture, pass);
        }
        // The textures of the pool can go to the next list: the GPU runs its passes after these.
        for page in shadow_passes.pages {
            for texture in [page.mask, page.temp].into_iter().flatten() {
                self.pool.release(texture);
            }
        }
        for page in clip_pages {
            self.pool.release(page.texture);
        }
        if let Some(copy) = destination_copy {
            stats.destination_copy_bytes = copy.bytes();
            self.pool.release(copy);
        }
        for texture in filter_textures.textures {
            self.pool.release(texture);
        }
        stats.blur_texture_bytes = self.pool.end_round();
        self.last_stats = stats;
    }

    /// Puts the arrays of the frame that a planned list took back into the renderer.
    fn give_back(
        &mut self,
        batches: &mut Batches<'_>,
        blur_instances: Vec<BlurInstance>,
        filter_instances: Vec<FilterInstance>,
    ) {
        self.instances = std::mem::take(&mut batches.instances);
        self.quads = std::mem::take(&mut batches.quads);
        self.alpha_bytes = std::mem::take(&mut batches.alpha_bytes);
        self.used_alpha_textures = batches.used_alpha_textures;
        self.gradient_texels = std::mem::take(&mut batches.gradient_texels);
        self.gradient_headers = std::mem::take(&mut batches.gradient_headers);
        self.images = std::mem::take(&mut batches.images);
        self.shadow_instances = std::mem::take(&mut batches.shadow_instances);
        self.shadow_cache = batches.shadow_cache.take();
        self.kernels = std::mem::take(&mut batches.kernels);
        self.blur_instances = blur_instances;
        self.filter_instances = filter_instances;
    }

    /// Whether the arrays of the frame hold no data of draw lists or blurs.
    fn frame_data_is_empty(&self) -> bool {
        self.instances.is_empty()
            && self.quads.is_empty()
            && self.images.is_empty()
            && self.shadow_instances.is_empty()
            && self.blur_instances.is_empty()
            && self.filter_instances.is_empty()
            && self.gradient_texels.is_empty()
            && self.kernels.texels.is_empty()
            && self.used_alpha_textures == 0
            && self.origins.used.is_empty()
    }

    fn data_marks(&self) -> DataMarks {
        DataMarks {
            instances: self.instances.len(),
            quads: self.quads.len(),
            images: self.images.len(),
            shadows: self.shadow_instances.len(),
            blurs: self.blur_instances.len(),
            filters: self.filter_instances.len(),
            gradient_texels: self.gradient_texels.len(),
            kernel_texels: self.kernels.texels.len(),
            alpha_textures: self.used_alpha_textures,
            alpha_bytes: self
                .used_alpha_textures
                .checked_sub(1)
                .map_or(0, |current| self.alpha_bytes[current].len()),
        }
    }

    fn max_alpha_texture_rows(&self) -> u32 {
        self.max_texture_size().min(MAX_ALPHA_TEXTURE_ROWS)
    }

    fn max_gradient_texture_rows(&self) -> u32 {
        self.max_texture_size().min(MAX_GRADIENT_TEXTURE_ROWS)
    }

    /// Makes the buffers and textures of the frame's data large enough for the data so far, before passes are recorded
    /// with them. A larger buffer or texture replaces the one that the passes before were recorded with, see rule 3 of
    /// frame.rs.
    fn reserve_frame_resources(&mut self) {
        let max_gradient_rows = self.max_gradient_texture_rows();
        let max_alpha_rows = self.max_alpha_texture_rows();
        let device = &self.device;
        let counters = &mut self.frame.counters;
        for (kind, (buffers, count, per_buffer, size, label)) in [
            (
                &mut self.instance_buffers,
                self.instances.len(),
                INSTANCES_PER_BUFFER,
                size_of::<Instance>(),
                "compositor_renderer instances",
            ),
            (
                &mut self.quad_buffers,
                self.quads.len(),
                QUADS_PER_BUFFER,
                size_of::<QuadInstance>(),
                "compositor_renderer quads",
            ),
            (
                &mut self.image_buffers,
                self.images.len(),
                IMAGES_PER_BUFFER,
                size_of::<ImageInstance>(),
                "compositor_renderer images",
            ),
            (
                &mut self.shadow_buffers,
                self.shadow_instances.len(),
                SHADOWS_PER_BUFFER,
                size_of::<ShadowInstance>(),
                "compositor_renderer shadows",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let mut create = |entries: usize| {
                counters.buffers_made += 1;
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: (entries * size) as u64,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                })
            };
            // The first buffer holds as many as the frame needs, in powers of two, the others `per_buffer` each.
            let first_entries = count
                .min(per_buffer)
                .next_power_of_two()
                .clamp(FIRST_INSTANCE_ENTRIES, per_buffer);
            if count > 0
                && let Some(first) = buffers.first_mut()
                && (first.size() as usize) < count.min(per_buffer) * size
            {
                let old = std::mem::replace(first, create(first_entries));
                self.replaced.push(Replaced::Instances(kind, old));
            }
            while buffers.len() < count.div_ceil(per_buffer) {
                let entries = if buffers.is_empty() { first_entries } else { per_buffer };
                buffers.push(create(entries));
            }
        }
        let blur_bytes = size_of_val(self.blur_instances.as_slice()) as u64;
        if let Some(old) = grow_buffer(
            device,
            counters,
            &mut self.blur_buffer,
            blur_bytes,
            "compositor_renderer blurs",
        ) {
            self.replaced.push(Replaced::Blurs(old));
        }
        let filter_bytes = size_of_val(self.filter_instances.as_slice()) as u64;
        if let Some(old) = grow_buffer(
            device,
            counters,
            &mut self.filter_buffer,
            filter_bytes,
            "compositor_renderer filters",
        ) {
            self.replaced.push(Replaced::Filters(old));
        }

        // Textures grow in powers of two, so that data that grows a little does not make new ones each time.
        let rows = self.gradient_texels.len().div_ceil(GRADIENT_TEXTURE_WIDTH as usize) as u32;
        if rows > 0
            && self
                .gradient_texture
                .as_ref()
                .is_none_or(|texture| texture.texture.height() < rows)
        {
            let height = rows
                .next_power_of_two()
                .clamp(FIRST_GRADIENT_TEXTURE_ROWS, max_gradient_rows);
            counters.data_textures_made += 1;
            let texture = create_gradient_texture(device, GRADIENT_TEXTURE_WIDTH, height);
            let bind_group = create_gradient_bind_group(device, &self.gradient_bind_group_layout, &texture);
            let shadow_page = self
                .shadow_cache
                .as_ref()
                .and_then(ShadowCache::page)
                .map_or(&self.empty_view, |page| &page.view);
            self.clip_bind_group = create_clip_bind_group(
                device,
                &self.clip_bind_group_layout,
                &texture,
                &[],
                (&self.empty_view, &self.empty_view),
                &self.origins.buffer,
                (shadow_page, &self.bilinear_sampler),
            );
            if let Some(old) = self.gradient_texture.replace(DataTexture { texture, bind_group }) {
                self.replaced.push(Replaced::Gradients(old.texture));
            }
        }
        for (index, bytes) in self.alpha_bytes[..self.used_alpha_textures].iter().enumerate() {
            let rows = bytes.len().div_ceil(ALPHA_TEXTURE_WIDTH as usize).max(1) as u32;
            if self
                .alpha_textures
                .get(index)
                .is_some_and(|texture| texture.texture.height() >= rows)
            {
                continue;
            }
            let height = rows.next_power_of_two().clamp(FIRST_ALPHA_TEXTURE_ROWS, max_alpha_rows);
            counters.data_textures_made += 1;
            let texture = create_byte_texture(device, "compositor_renderer alphas", ALPHA_TEXTURE_WIDTH, height);
            let bind_group = create_quad_bind_group(device, &self.quad_bind_group_layout, &texture);
            let alpha_texture = DataTexture { texture, bind_group };
            if index < self.alpha_textures.len() {
                let old = std::mem::replace(&mut self.alpha_textures[index], alpha_texture);
                self.replaced.push(Replaced::Alphas(index, old.texture));
            } else {
                self.alpha_textures.push(alpha_texture);
            }
        }
        let rows = self.kernels.texels.len().div_ceil(KERNEL_TEXTURE_WIDTH as usize) as u32;
        if rows > 0
            && self
                .kernel_texture
                .as_ref()
                .is_none_or(|texture| texture.texture.height() < rows)
        {
            let height = rows
                .next_power_of_two()
                .clamp(FIRST_KERNEL_TEXTURE_ROWS, MAX_KERNEL_TEXTURE_ROWS);
            counters.data_textures_made += 1;
            let texture = create_gradient_texture(device, KERNEL_TEXTURE_WIDTH, height);
            let bind_group = create_gradient_bind_group(device, &self.gradient_bind_group_layout, &texture);
            if let Some(old) = self.kernel_texture.replace(DataTexture { texture, bind_group }) {
                self.replaced.push(Replaced::Kernels(old.texture));
            }
        }
    }

    /// Records the copies of the frame's data into the buffers and textures that its passes read, into an encoder of
    /// its own whose command buffer goes before the work of the frame. Returns None where the frame has no data, unless
    /// `always`.
    fn write_frame_data(&mut self, always: bool) -> Option<wgpu::CommandEncoder> {
        if self.frame_data_is_empty() && self.replaced.is_empty() && !always {
            return None;
        }
        self.reserve_frame_resources();
        let mut writer = DataWriter {
            device: &self.device,
            frame: &mut self.frame,
            encoder: self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("compositor_renderer frame data"),
            }),
        };
        let instance_data: [&[u8]; 4] = [
            bytemuck::cast_slice(&self.instances),
            bytemuck::cast_slice(&self.quads),
            bytemuck::cast_slice(&self.images),
            bytemuck::cast_slice(&self.shadow_instances),
        ];
        for (buffers, data, per_buffer) in [
            (
                &self.instance_buffers,
                instance_data[0],
                INSTANCES_PER_BUFFER * size_of::<Instance>(),
            ),
            (
                &self.quad_buffers,
                instance_data[1],
                QUADS_PER_BUFFER * size_of::<QuadInstance>(),
            ),
            (
                &self.image_buffers,
                instance_data[2],
                IMAGES_PER_BUFFER * size_of::<ImageInstance>(),
            ),
            (
                &self.shadow_buffers,
                instance_data[3],
                SHADOWS_PER_BUFFER * size_of::<ShadowInstance>(),
            ),
        ] {
            for (buffer, chunk) in buffers.iter().zip(data.chunks(per_buffer)) {
                writer.buffer(buffer, chunk);
            }
        }
        let blur_instances: &[u8] = bytemuck::cast_slice(&self.blur_instances);
        let filter_instances: &[u8] = bytemuck::cast_slice(&self.filter_instances);
        let gradient_texels: &[u8] = bytemuck::cast_slice(&self.gradient_texels);
        let kernel_texels: &[u8] = bytemuck::cast_slice(&self.kernels.texels);
        let gradient_row = GRADIENT_TEXTURE_WIDTH * size_of::<[f32; 4]>() as u32;
        let kernel_row = KERNEL_TEXTURE_WIDTH * size_of::<[f32; 4]>() as u32;
        if let Some(buffer) = &self.blur_buffer {
            writer.buffer(buffer, blur_instances);
        }
        if let Some(buffer) = &self.filter_buffer {
            writer.buffer(buffer, filter_instances);
        }
        if let Some(texture) = &self.gradient_texture {
            writer.texel_rows(&texture.texture, gradient_row, gradient_texels);
        }
        for (texture, bytes) in self
            .alpha_textures
            .iter()
            .zip(&self.alpha_bytes[..self.used_alpha_textures])
        {
            writer.texel_rows(&texture.texture, ALPHA_TEXTURE_WIDTH, bytes);
        }
        if let Some(texture) = &self.kernel_texture {
            writer.texel_rows(&texture.texture, kernel_row, kernel_texels);
        }
        if !self.origins.used.is_empty() {
            writer.buffer(&self.origins.buffer, &self.origins.bytes());
        }
        for replaced in &self.replaced {
            match replaced {
                // The bytes that fit, which are those of the passes recorded with it.
                Replaced::Instances(kind, buffer) => writer.buffer(buffer, instance_data[*kind]),
                Replaced::Blurs(buffer) => writer.buffer(buffer, blur_instances),
                Replaced::Filters(buffer) => writer.buffer(buffer, filter_instances),
                Replaced::Gradients(texture) => writer.texel_rows(texture, gradient_row, gradient_texels),
                Replaced::Kernels(texture) => writer.texel_rows(texture, kernel_row, kernel_texels),
                Replaced::Alphas(index, texture) => {
                    if let Some(bytes) = self.alpha_bytes[..self.used_alpha_textures].get(*index) {
                        writer.texel_rows(texture, ALPHA_TEXTURE_WIDTH, bytes);
                    }
                }
            }
        }
        Some(writer.encoder)
    }

    /// Empties the arrays of the frame's data after a flush, and drops the buffers of instances that a larger frame
    /// needed before.
    fn end_frame_data(&mut self) {
        self.drop_idle_frame_data();
        for (buffers, count, per_buffer) in [
            (&mut self.instance_buffers, self.instances.len(), INSTANCES_PER_BUFFER),
            (&mut self.quad_buffers, self.quads.len(), QUADS_PER_BUFFER),
            (&mut self.image_buffers, self.images.len(), IMAGES_PER_BUFFER),
            (
                &mut self.shadow_buffers,
                self.shadow_instances.len(),
                SHADOWS_PER_BUFFER,
            ),
        ] {
            buffers.truncate(count.div_ceil(per_buffer).max(1));
        }
        self.instances.clear();
        self.quads.clear();
        self.images.clear();
        self.shadow_instances.clear();
        self.blur_instances.clear();
        self.filter_instances.clear();
        self.gradient_texels.clear();
        self.kernels.clear();
        self.used_alpha_textures = 0;
        self.replaced.clear();
        self.origins.used.clear();
    }

    /// Takes the work of the cache of shadows for the flush: the copy of the page before it grew, and the new regions of
    /// the pending frame, whose blur instances go with the data of the frame. None where there is none.
    fn take_shadow_regions(&mut self) -> Option<RegionWork> {
        let cache = self.shadow_cache.as_mut()?;
        let old_page = cache.take_old_page();
        let new = (!cache.new.is_empty()).then(|| cache.take_new());
        if old_page.is_none() && new.is_none() {
            return None;
        }
        let Some(new) = new else {
            return Some(RegionWork { old_page, new: None });
        };
        let device = &self.device;
        let zeros = new.zeros.iter().chain(&new.staged_zeros);
        for step in new.shapes.iter().chain(&new.staged_shapes).chain(zeros) {
            match step {
                MaskStep::Fills { subtract, .. } => self.pipelines.make(device, Key::MaskFill(*subtract)),
                MaskStep::Quads { pipeline, .. } => self.pipelines.make(device, Key::MaskQuads(*pipeline)),
                MaskStep::Scissor(_) => false,
            };
        }
        if !new.prepares.is_empty() {
            self.blur_pipelines.make(device, BlurPass::Prepare(BlurFormat::Mask));
        }
        self.blur_pipelines.make(device, BlurPass::Blur(BlurFormat::Mask));
        // The instances of the passes go with the data of the frame.
        let start = self.blur_instances.len() as u32;
        let prepares = start..start + new.prepares.len() as u32;
        let horizontal = prepares.end..prepares.end + new.horizontal.len() as u32;
        let vertical = horizontal.end..horizontal.end + new.vertical.len() as u32;
        let instances = new.prepares.iter().chain(&new.horizontal).chain(&new.vertical);
        self.blur_instances.extend(instances.copied());
        Some(RegionWork {
            old_page,
            new: Some((new, [prepares, horizontal, vertical])),
        })
    }

    /// Records the work of the cache of shadows into the encoder of the data of the frame, after the data: the copy of
    /// the page before it grew into the new page, then the passes that make the new regions, see shadow_cache.rs: the
    /// shapes at full resolution into the second scratch texture, the shapes at their level and the averages of the first
    /// ones into the first scratch texture, then the blurs along x into the second texture and along y into the page.
    /// Where the page takes only copies, see `PageWrites`, the blurs along y go back into the first texture, and the
    /// copies of the regions follow. The regions depend on the data of the frame only, so the lists of the frame read
    /// them after these passes. Returns the command buffer of the data.
    fn record_shadow_regions(
        &mut self,
        encoder: Option<wgpu::CommandEncoder>,
        work: Option<RegionWork>,
    ) -> Option<wgpu::CommandBuffer> {
        let mut encoder = encoder?;
        if let Some(work) = work
            && let Some(mut cache) = self.shadow_cache.take()
        {
            self.encode_shadow_regions(&mut encoder, &mut cache, work);
            self.shadow_cache = Some(cache);
        }
        Some(encoder.finish())
    }

    fn encode_shadow_regions(&mut self, encoder: &mut wgpu::CommandEncoder, cache: &mut ShadowCache, work: RegionWork) {
        if let (Some(old_page), Some(page)) = (&work.old_page, cache.page()) {
            encoder.copy_texture_to_texture(
                old_page.texture.as_image_copy(),
                page.texture.as_image_copy(),
                old_page.texture.size(),
            );
        }
        let Some((new, [prepares, horizontal, vertical])) = work.new else {
            return;
        };
        let copies = cache.page_writes == PageWrites::Copies;
        let Some((page, [first, second])) = cache.region_textures() else {
            return;
        };
        let Some(blur_buffer) = self.blur_buffer.as_ref() else {
            return;
        };
        let kernels = self
            .kernel_texture
            .as_ref()
            .map_or(&self.empty_gradient_bind_group, |texture| &texture.bind_group);
        // The shapes blend with what their texture holds, and the scratch textures hold the shapes of the frame
        // before. So a pass that clears one and then draws shapes clears it in a pass of its own where the device needs
        // that, see frame::begin_render_pass(). The averages and the blurs do not blend, so a pass that draws only
        // them keeps its clear.
        let clear_alone = self.frame.clear_alone;
        let mut passes = 0;
        if !new.staged_shapes.is_empty() {
            let mut pass = blur::begin_pass(
                encoder,
                "compositor_renderer shadow shapes",
                &second.view,
                (true, clear_alone),
            );
            self.encode_mask_steps(&mut pass, &new.staged_zeros);
            self.encode_mask_steps(&mut pass, &new.staged_shapes);
            passes += 1;
        }
        {
            let mut pass = blur::begin_pass(
                encoder,
                "compositor_renderer shadow shapes",
                &first.view,
                (true, clear_alone && !new.shapes.is_empty()),
            );
            self.encode_mask_steps(&mut pass, &new.zeros);
            self.encode_mask_steps(&mut pass, &new.shapes);
            if let (false, Some(pipeline)) = (
                prepares.is_empty(),
                self.blur_pipelines.get(BlurPass::Prepare(BlurFormat::Mask)),
            ) {
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &second.bind_group, &[]);
                pass.set_vertex_buffer(0, blur_buffer.slice(..));
                pass.draw(0..6, prepares);
            }
            passes += 1;
        }
        // Along x from the first scratch texture into the second. Then along y into the page, whose other regions stay,
        // or back into the first scratch texture, whose shapes the blur along x has read.
        let last = if copies { first } else { page };
        for (source, target, instances, clear) in [(first, second, horizontal, true), (second, last, vertical, copies)]
        {
            let mut pass = blur::begin_pass(encoder, "compositor_renderer shadow blur", &target.view, (clear, false));
            passes += 1;
            let Some(pipeline) = self.blur_pipelines.get(BlurPass::Blur(BlurFormat::Mask)) else {
                continue;
            };
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &source.bind_group, &[]);
            pass.set_bind_group(1, kernels, &[]);
            pass.set_vertex_buffer(0, blur_buffer.slice(..));
            pass.draw(0..6, instances);
        }
        // The copies of the regions into a page that takes only copies. Its other regions stay.
        for (from, to) in &new.copies {
            let at = |texture, rect: &IntRect| wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: rect.x as u32,
                    y: rect.y as u32,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            };
            let size = wgpu::Extent3d {
                width: from.width as u32,
                height: from.height as u32,
                depth_or_array_layers: 1,
            };
            encoder.copy_texture_to_texture(at(&first.texture, from), at(&page.texture, to), size);
        }
        self.frame.counters.render_passes += passes;
        self.frame.counters.shadow_region_passes += passes;
    }

    /// Records the passes that make the regions of the shadows of a list: the shapes, the averages of the shapes that
    /// need a coarser level, and the blurs along x and along y. Returns the number of passes and of draw calls.
    fn encode_shadow_passes(&self, encoder: &mut wgpu::CommandEncoder, passes: &ShadowPasses) -> (u32, u32) {
        let clear_alone = self.frame.clear_alone;
        let mut pass_count = 0;
        let mut draw_calls = 0;
        for page in &passes.pages {
            let Some(mask) = &page.mask else {
                continue;
            };
            let mut pass = blur::begin_pass(
                encoder,
                "compositor_renderer shadow shapes",
                &mask.view,
                (true, clear_alone),
            );
            pass_count += 1;
            draw_calls += self.encode_mask_steps(&mut pass, &page.steps);
        }
        let Some(blur_buffer) = &self.blur_buffer else {
            return (pass_count, draw_calls);
        };
        let kernel_bind_group = self
            .kernel_texture
            .as_ref()
            .map_or(&self.empty_gradient_bind_group, |texture| &texture.bind_group);
        for (target, runs) in &passes.prepares {
            let Some(mask) = &passes.pages[*target].mask else {
                continue;
            };
            let mut pass = blur::begin_pass(encoder, "compositor_renderer shadow levels", &mask.view, (false, false));
            pass_count += 1;
            let Some(pipeline) = self.blur_pipelines.get(BlurPass::Prepare(BlurFormat::Mask)) else {
                continue;
            };
            pass.set_pipeline(pipeline);
            pass.set_vertex_buffer(0, blur_buffer.slice(..));
            for (source, instances) in runs {
                let Some(source) = &passes.pages[*source].mask else {
                    continue;
                };
                pass.set_bind_group(0, &source.bind_group, &[]);
                pass.draw(0..6, instances.clone());
                draw_calls += 1;
            }
        }
        // Along x from the page into its second texture, then along y back.
        for (page, horizontal, vertical) in &passes.blurs {
            let page = &passes.pages[*page];
            let (Some(mask), Some(temp)) = (&page.mask, &page.temp) else {
                continue;
            };
            for (source, target, instances, clear) in [(mask, temp, horizontal, true), (temp, mask, vertical, false)] {
                // The blur pipelines do not blend, so their draws do not read what the clear wrote.
                let mut pass =
                    blur::begin_pass(encoder, "compositor_renderer shadow blur", &target.view, (clear, false));
                pass_count += 1;
                let Some(pipeline) = self.blur_pipelines.get(BlurPass::Blur(BlurFormat::Mask)) else {
                    continue;
                };
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &source.bind_group, &[]);
                pass.set_bind_group(1, kernel_bind_group, &[]);
                pass.set_vertex_buffer(0, blur_buffer.slice(..));
                pass.draw(0..6, instances.clone());
                draw_calls += 1;
            }
        }
        (pass_count, draw_calls)
    }

    /// Records the draws into a page of one byte per texel. Returns the number of draw calls.
    fn encode_mask_steps(&self, pass: &mut wgpu::RenderPass<'_>, steps: &[MaskStep]) -> u32 {
        let mut draw_calls = 0;
        let mut bound_fills = None;
        let mut bound_quads = None;
        // The draws into a page have no clip. Group 0 gives the shapes of clips their data.
        pass.set_bind_group(CLIP_GROUP, &self.clip_bind_group, &[0]);
        for step in steps {
            match step {
                MaskStep::Scissor(rect) => {
                    pass.set_scissor_rect(rect.x as u32, rect.y as u32, rect.width as u32, rect.height as u32);
                }
                MaskStep::Fills { subtract, instances } => {
                    if bound_fills != Some(*subtract) {
                        let Some(pipeline) = self.pipelines.get(Key::MaskFill(*subtract)) else {
                            continue;
                        };
                        pass.set_pipeline(pipeline);
                        pass.set_bind_group(1, &self.empty_gradient_bind_group, &[]);
                        pass.set_bind_group(2, &self.empty_bind_group, &[]);
                        pass.set_bind_group(3, &self.empty_bind_group, &[]);
                        bound_fills = Some(*subtract);
                        bound_quads = None;
                    }
                    // A step never spans two buffers, see Batches::push_mask_fill().
                    let buffer = instances.start as usize / INSTANCES_PER_BUFFER;
                    pass.set_vertex_buffer(0, self.instance_buffers[buffer].slice(..));
                    let first = (buffer * INSTANCES_PER_BUFFER) as u32;
                    pass.draw(0..6, instances.start - first..instances.end - first);
                    draw_calls += 1;
                }
                MaskStep::Quads {
                    pipeline,
                    alpha_texture,
                    mask,
                    instances,
                } => {
                    if bound_quads != Some(*pipeline) {
                        let Some(render_pipeline) = self.pipelines.get(Key::MaskQuads(*pipeline)) else {
                            continue;
                        };
                        pass.set_pipeline(render_pipeline);
                        pass.set_bind_group(3, &self.empty_gradient_bind_group, &[]);
                        bound_quads = Some(*pipeline);
                        bound_fills = None;
                    }
                    let alpha = alpha_texture
                        .and_then(|index| self.alpha_textures.get(index as usize))
                        .map_or(&self.empty_bind_group, |texture| &texture.bind_group);
                    pass.set_bind_group(1, alpha, &[]);
                    pass.set_bind_group(2, mask.as_ref().unwrap_or(&self.empty_bind_group), &[]);
                    // A step never spans two buffers, see Batches::push_mask_quad().
                    let buffer = instances.start as usize / QUADS_PER_BUFFER;
                    pass.set_vertex_buffer(0, self.quad_buffers[buffer].slice(..));
                    let first = (buffer * QUADS_PER_BUFFER) as u32;
                    pass.draw(0..6, instances.start - first..instances.end - first);
                    draw_calls += 1;
                }
            }
        }
        draw_calls
    }

    /// Records the steps of a draw list between two breaks into a render pass. `scissor` holds the scissor rect that
    /// the steps before set, and gets the one that these steps set. Returns the number of draw calls.
    /// Records the steps into the pass. Returns the draw calls and the changes of pipeline.
    fn encode_list_steps(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        steps: &[Step<'_>],
        scissor: &mut Option<Edges>,
        bindings: &ListBindings<'_, '_>,
    ) -> (u32, u32) {
        let mut draw_calls = 0;
        let mut pipeline_changes = 0;
        // The shape and texture pipelines, the quad pipeline and the image pipelines have different bind group
        // layouts, so the bind groups are set again after a change between them.
        let mut current_pipeline = None;
        let mut current_group1 = None;
        let mut current_alpha_texture = None;
        let mut current_mask = None;
        let mut current_image_bind_group = None;
        let mut current_shadow_pages = None;
        let mut current_buffer = None;
        // Every pipeline reads the clips of its instances with group 0, which the list binds once. A new pass starts
        // with the scissor rect of the pass before. A pass that a list into another part of the texture began has the
        // viewport of that part.
        pass.set_bind_group(CLIP_GROUP, bindings.clip_group, &[bindings.origin_offset]);
        let (width, height) = bindings.part.size;
        match bindings.part.viewport {
            Some((x, y, width, height)) => pass.set_viewport(x, y, width, height, 0.0, 1.0),
            None if scissor.is_some() => pass.set_viewport(0.0, 0.0, width as f32, height as f32, 0.0, 1.0),
            None => {}
        }
        if let Some(rect) = *scissor {
            bindings.part.set_scissor_rect(pass, rect);
        }
        for step in steps {
            match step {
                Step::Scissor(rect) => {
                    bindings.part.set_scissor_rect(pass, *rect);
                    *scissor = Some(*rect);
                }
                Step::MaskedTextures {
                    texture,
                    mask,
                    clipped,
                    instances,
                } => {
                    let key = Key::Draw(Pipeline::MaskedTexture, *clipped, false);
                    if current_pipeline != Some(Bound::Pipeline(key)) {
                        let Some(pipeline) = self.pipelines.get(key) else {
                            continue;
                        };
                        if !matches!(current_pipeline, Some(Bound::Pipeline(Key::Draw(..)))) {
                            current_group1 = None;
                        }
                        pass.set_pipeline(pipeline);
                        pipeline_changes += 1;
                        current_pipeline = Some(Bound::Pipeline(key));
                    }
                    current_mask = None;
                    let group1 = Group1::Texture(std::ptr::from_ref(*texture));
                    if current_group1 != Some(group1) {
                        pass.set_bind_group(1, &texture.bind_group, &[]);
                        current_group1 = Some(group1);
                    }
                    // Other pipelines have other layouts at group 2, so the mask is set each time.
                    pass.set_bind_group(2, &mask.bind_group, &[]);
                    // A step never spans two buffers, see Batches::push_masked().
                    let buffer = instances.start as usize / INSTANCES_PER_BUFFER;
                    if current_buffer != Some(BoundBuffer::Instances(buffer)) {
                        pass.set_vertex_buffer(0, self.instance_buffers[buffer].slice(..));
                        current_buffer = Some(BoundBuffer::Instances(buffer));
                    }
                    let first = (buffer * INSTANCES_PER_BUFFER) as u32;
                    pass.draw(0..6, instances.start - first..instances.end - first);
                    draw_calls += 1;
                }
                Step::Draw {
                    pipeline,
                    texture,
                    alpha_texture,
                    mask,
                    clipped,
                    rings,
                    instances,
                } => {
                    let key = Key::Draw(*pipeline, *clipped, *rings);
                    if current_pipeline != Some(Bound::Pipeline(key)) {
                        let Some(render_pipeline) = self.pipelines.get(key) else {
                            continue;
                        };
                        if !matches!(current_pipeline, Some(Bound::Pipeline(Key::Draw(..)))) {
                            current_group1 = None;
                        }
                        // Only the fill pipelines have the textures of quads in groups 2 and 3.
                        if pipeline.samples_texture() {
                            current_alpha_texture = None;
                            current_mask = None;
                        }
                        pass.set_pipeline(render_pipeline);
                        pipeline_changes += 1;
                        current_pipeline = Some(Bound::Pipeline(key));
                    }
                    if !pipeline.samples_texture() {
                        // A step that reads no alpha or mask texture keeps what is bound, if anything is.
                        if must_bind(current_mask, mask.map(std::ptr::from_ref)) {
                            let bind_group = mask
                                .and_then(Texture::texel_bind_group)
                                .unwrap_or(&self.empty_bind_group);
                            pass.set_bind_group(2, bind_group, &[]);
                            current_mask = Some(mask.map(std::ptr::from_ref));
                        }
                        if must_bind(current_alpha_texture, *alpha_texture) {
                            let bind_group = alpha_texture
                                .and_then(|index| self.alpha_textures.get(index as usize))
                                .map_or(&self.empty_bind_group, |texture| &texture.bind_group);
                            pass.set_bind_group(3, bind_group, &[]);
                            current_alpha_texture = Some(*alpha_texture);
                        }
                    }
                    // Texture draws read their texture from group 1, fills the gradient texture.
                    let group1 = texture.map_or(Group1::Gradients, |texture| {
                        Group1::Texture(std::ptr::from_ref(texture))
                    });
                    if current_group1 != Some(group1) {
                        let bind_group = texture.map_or(bindings.gradients, |texture| &texture.bind_group);
                        pass.set_bind_group(1, bind_group, &[]);
                        current_group1 = Some(group1);
                    }
                    // A step never spans two buffers, see Batches::push().
                    let buffer = instances.start as usize / INSTANCES_PER_BUFFER;
                    if current_buffer != Some(BoundBuffer::Instances(buffer)) {
                        pass.set_vertex_buffer(0, self.instance_buffers[buffer].slice(..));
                        current_buffer = Some(BoundBuffer::Instances(buffer));
                    }
                    let first = (buffer * INSTANCES_PER_BUFFER) as u32;
                    pass.draw(0..6, instances.start - first..instances.end - first);
                    draw_calls += 1;
                }
                Step::Images {
                    pipeline,
                    bind_group,
                    clipped,
                    variant,
                    instances,
                } => {
                    let key = Key::Image(*pipeline, *clipped, *variant);
                    if current_pipeline != Some(Bound::Pipeline(key)) {
                        let Some(pipeline) = self.pipelines.get(key) else {
                            continue;
                        };
                        if !matches!(current_pipeline, Some(Bound::Pipeline(Key::Image(..)))) {
                            current_image_bind_group = None;
                        }
                        pass.set_pipeline(pipeline);
                        pipeline_changes += 1;
                        current_pipeline = Some(Bound::Pipeline(key));
                        current_group1 = None;
                        current_alpha_texture = None;
                        current_mask = None;
                    }
                    if current_image_bind_group.as_ref() != Some(bind_group) {
                        pass.set_bind_group(1, bind_group, &[]);
                        current_image_bind_group = Some(bind_group.clone());
                    }
                    // A step never spans two buffers, see Batches::push_image().
                    let buffer = instances.start as usize / IMAGES_PER_BUFFER;
                    if current_buffer != Some(BoundBuffer::Images(buffer)) {
                        pass.set_vertex_buffer(0, self.image_buffers[buffer].slice(..));
                        current_buffer = Some(BoundBuffer::Images(buffer));
                    }
                    let first = (buffer * IMAGES_PER_BUFFER) as u32;
                    pass.draw(0..6, instances.start - first..instances.end - first);
                    draw_calls += 1;
                }
                Step::Shadows { clipped, instances } => {
                    let key = Key::Shadow(*clipped);
                    if current_pipeline != Some(Bound::Pipeline(key)) {
                        let Some(pipeline) = self.pipelines.get(key) else {
                            continue;
                        };
                        pass.set_pipeline(pipeline);
                        pipeline_changes += 1;
                        current_pipeline = Some(Bound::Pipeline(key));
                        current_group1 = None;
                        current_alpha_texture = None;
                        current_mask = None;
                        current_shadow_pages = None;
                    }
                    // A step never spans two buffers, see Batches::push_shadow().
                    let buffer = instances.start as usize / SHADOWS_PER_BUFFER;
                    if current_buffer != Some(BoundBuffer::Shadows(buffer)) {
                        pass.set_vertex_buffer(0, self.shadow_buffers[buffer].slice(..));
                        current_buffer = Some(BoundBuffer::Shadows(buffer));
                    }
                    let first = (buffer * SHADOWS_PER_BUFFER) as u32;
                    // Each run of instances that read the same pages is one draw.
                    let shadow_passes = bindings.shadow_passes;
                    let mut start = instances.start;
                    while start < instances.end {
                        let pages = shadow_passes.instance_pages[start as usize];
                        let mut end = start + 1;
                        while end < instances.end && shadow_passes.instance_pages[end as usize] == pages {
                            end += 1;
                        }
                        if current_shadow_pages != Some(pages) {
                            pass.set_bind_group(
                                1,
                                shadow_passes.page_bind_group(pages.mask, &self.empty_texture_bind_group),
                                &[],
                            );
                            pass.set_bind_group(
                                2,
                                shadow_passes.page_bind_group(pages.clip, &self.empty_texture_bind_group),
                                &[],
                            );
                            current_shadow_pages = Some(pages);
                        }
                        pass.draw(0..6, start - first..end - first);
                        draw_calls += 1;
                        start = end;
                    }
                }
                Step::Rare {
                    pipeline: (program, output),
                    source,
                    clipped,
                    instances,
                } => {
                    let key = RareKey {
                        program: *program,
                        output: *output,
                        clipped: *clipped,
                    };
                    // The pipelines of the steps were made before the list was recorded.
                    let Some(pipeline) = self.rare_pipelines.get(key) else {
                        continue;
                    };
                    if current_pipeline != Some(Bound::Rare(key)) {
                        pass.set_pipeline(pipeline);
                        pipeline_changes += 1;
                        current_pipeline = Some(Bound::Rare(key));
                    }
                    // These pipelines have the layouts of the others, so the steps after them bind their groups again.
                    current_group1 = None;
                    current_alpha_texture = None;
                    current_mask = None;
                    current_image_bind_group = None;
                    match source {
                        RareSource::Filtered(job) => {
                            let Some(bind_group) = bindings.filtered(*job, *program) else {
                                continue;
                            };
                            pass.set_bind_group(1, bind_group, &[]);
                        }
                        RareSource::Gradients => {
                            pass.set_bind_group(1, bindings.gradients, &[]);
                            pass.set_bind_group(2, &self.empty_bind_group, &[]);
                            pass.set_bind_group(3, &self.empty_bind_group, &[]);
                        }
                        RareSource::Texture(texture) => pass.set_bind_group(1, &texture.bind_group, &[]),
                        RareSource::Pattern(texture) => {
                            let image = texture.texel_bind_group().unwrap_or(&self.empty_bind_group);
                            pass.set_bind_group(1, bindings.gradients, &[]);
                            pass.set_bind_group(2, image, &[]);
                            pass.set_bind_group(3, &self.empty_bind_group, &[]);
                        }
                        RareSource::Image(bind_group) => pass.set_bind_group(1, bind_group, &[]),
                        RareSource::Quads { alpha_texture, mask } => {
                            let alpha = alpha_texture
                                .and_then(|index| self.alpha_textures.get(index as usize))
                                .map_or(&self.empty_bind_group, |texture| &texture.bind_group);
                            pass.set_bind_group(1, alpha, &[]);
                            let mask = mask
                                .and_then(Texture::texel_bind_group)
                                .unwrap_or(&self.empty_bind_group);
                            pass.set_bind_group(2, mask, &[]);
                            pass.set_bind_group(3, bindings.gradients, &[]);
                        }
                    }
                    let (buffers, per_buffer, bound): (&[wgpu::Buffer], usize, fn(usize) -> BoundBuffer) = match program
                    {
                        Program::Fill | Program::Texture | Program::PatternFill | Program::LayerFill => {
                            (&self.instance_buffers, INSTANCES_PER_BUFFER, BoundBuffer::Instances)
                        }
                        Program::Quads | Program::PatternQuads | Program::LayerQuads => {
                            (&self.quad_buffers, QUADS_PER_BUFFER, BoundBuffer::Quads)
                        }
                        Program::Image | Program::ConvertedImage => {
                            (&self.image_buffers, IMAGES_PER_BUFFER, BoundBuffer::Images)
                        }
                    };
                    // A step never spans two buffers, see Batches::push_rare().
                    let buffer = instances.start as usize / per_buffer;
                    if current_buffer != Some(bound(buffer)) {
                        pass.set_vertex_buffer(0, buffers[buffer].slice(..));
                        current_buffer = Some(bound(buffer));
                    }
                    let first = (buffer * per_buffer) as u32;
                    pass.draw(0..6, instances.start - first..instances.end - first);
                    draw_calls += 1;
                }
                // The steps are split at the breaks.
                Step::CopyDestination(_) | Step::Backdrop(_) => {}
            }
        }
        (draw_calls, pipeline_changes)
    }

    /// Makes the pipelines that a planned list uses and that do not exist yet: those of its steps, of the passes of
    /// its shadows, clips and filters, and of its mip levels. Returns how many it made.
    fn prepare_pipelines(&mut self, list: &PlannedList<'_>) -> u32 {
        let device = &self.device;
        let mut made = u32::from(!list.batches.mip_jobs.is_empty() && self.mip_generator.make_pipeline(device));
        let mut make = |key| made += u32::from(self.pipelines.make(device, key));
        for step in &list.batches.steps {
            match step {
                Step::Draw {
                    pipeline,
                    clipped,
                    rings,
                    ..
                } => make(Key::Draw(*pipeline, *clipped, *rings)),
                Step::MaskedTextures { clipped, .. } => make(Key::Draw(Pipeline::MaskedTexture, *clipped, false)),
                Step::Images {
                    pipeline,
                    clipped,
                    variant,
                    ..
                } => make(Key::Image(*pipeline, *clipped, *variant)),
                Step::Shadows { clipped, .. } => make(Key::Shadow(*clipped)),
                Step::Scissor(_) | Step::Rare { .. } | Step::CopyDestination(_) | Step::Backdrop(_) => {}
            }
        }
        let shadow_steps = list.shadow_passes.pages.iter().flat_map(|page| &page.steps);
        for step in shadow_steps.chain(list.clip_pages.iter().flat_map(|page| &page.steps)) {
            match step {
                MaskStep::Fills { subtract, .. } => make(Key::MaskFill(*subtract)),
                MaskStep::Quads { pipeline, .. } => make(Key::MaskQuads(*pipeline)),
                MaskStep::Scissor(_) => {}
            }
        }
        for step in &list.batches.steps {
            if let Step::Rare {
                pipeline: (program, output),
                clipped,
                ..
            } = step
            {
                let key = RareKey {
                    program: *program,
                    output: *output,
                    clipped: *clipped,
                };
                let (modules, layouts) = (&mut self.pipelines.modules, &self.pipelines.layouts);
                made += u32::from(self.rare_pipelines.prepare(device, modules, layouts, key));
            }
        }
        let shadow_passes = &list.shadow_passes;
        for (needed, pass) in [
            (!shadow_passes.prepares.is_empty(), BlurPass::Prepare(BlurFormat::Mask)),
            (!shadow_passes.blurs.is_empty(), BlurPass::Blur(BlurFormat::Mask)),
        ] {
            made += u32::from(needed && self.blur_pipelines.make(device, pass));
        }
        made + filter::prepare_pipelines(
            device,
            &mut self.filter_pipelines,
            &mut self.blur_pipelines,
            &list.filter_passes,
        )
    }

    /// Blurs the texels of a rect of `source` and writes a rect of the result into `destination`, as Skia's blur image
    /// filter does, with the edge mode of the request past the source rect. A sigma of zero on both axes copies the
    /// texels as they are. The passes go into the pending frame, see frame.rs.
    ///
    /// The source and the destination may be the same texture. The blur takes textures of the pool for the texels that
    /// it reads around the result, at the level of its sigma, see blur.rs.
    pub fn blur(&mut self, source: &Texture, request: &BlurRequest, destination: &Texture) -> Result<(), BlurError> {
        let readable = source.texture.format() == TEXTURE_FORMAT
            && source.texture.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING);
        let drawable = destination.texture.format() == TEXTURE_FORMAT
            && destination
                .texture
                .usage()
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT);
        let inside_source = |rect: IntRect| {
            rect.x >= 0
                && rect.y >= 0
                && rect.width > 0
                && rect.height > 0
                && i64::from(rect.x) + i64::from(rect.width) <= i64::from(source.width())
                && i64::from(rect.y) + i64::from(rect.height) <= i64::from(source.height())
        };
        if !readable || !drawable || !inside_source(request.source_rect) {
            return Err(BlurError::Invalid);
        }
        // The part of the result that lands inside the destination.
        let result = request.result_rect;
        let destination_rect = |x: i64, y: i64, width: i64, height: i64| {
            let left = x.max(0);
            let top = y.max(0);
            let right = (x + width).min(i64::from(destination.width()));
            let bottom = (y + height).min(i64::from(destination.height()));
            (left < right && top < bottom).then_some([left, top, right, bottom])
        };
        let Some(written) = destination_rect(
            i64::from(request.destination_x),
            i64::from(request.destination_y),
            i64::from(result.width),
            i64::from(result.height),
        ) else {
            return Err(BlurError::Invalid);
        };
        // The written texels in texels of the source.
        let shift = [
            i64::from(result.x) - i64::from(request.destination_x),
            i64::from(result.y) - i64::from(request.destination_y),
        ];
        let sigma_x = blur::applied_sigma(f64::from(request.sigma_x), KernelStyle::Image);
        let sigma_y = blur::applied_sigma(f64::from(request.sigma_y), KernelStyle::Image);
        let scale = (blur::filter_level_scale(sigma_x), blur::filter_level_scale(sigma_y));
        let mut kernels = self.blur_kernels((sigma_x, sigma_y), scale);
        // The kernels of earlier lists and blurs can fill the table of the frame. A new frame has room.
        if kernels.is_err() && !self.frame_data_is_empty() {
            self.flush();
            kernels = self.blur_kernels((sigma_x, sigma_y), scale);
        }
        let (kernel_x, kernel_y) = kernels?;
        let reach =
            |kernel: Option<KernelRef>, scale: u32| kernel.map_or(0, |kernel| i64::from(blur::reach(kernel, scale)));
        let (reach_x, reach_y) = (reach(kernel_x, scale.0), reach(kernel_y, scale.1));
        // The texels that the written result reads, in texels of the source.
        let input = [
            written[0] + shift[0] - reach_x,
            written[1] + shift[1] - reach_y,
            written[2] + shift[0] + reach_x,
            written[3] + shift[1] + reach_y,
        ];
        let level_side = |length: i64, scale: u32| (length + i64::from(scale) - 1) / i64::from(scale);
        let level_width = level_side(input[2] - input[0], scale.0);
        let level_height = level_side(input[3] - input[1], scale.1);
        let max_side = i64::from(self.max_texture_size().min(blur::MAX_POOL_SIDE));
        if level_width > max_side || level_height > max_side || input.iter().any(|edge| i32::try_from(*edge).is_err()) {
            return Err(BlurError::TooLarge);
        }
        let (level_width, level_height) = (level_width as u32, level_height as u32);
        let format = if request.tint.is_some() {
            BlurFormat::Mask
        } else {
            BlurFormat::Color
        };

        let blurs = usize::from(kernel_x.is_some()) + usize::from(kernel_y.is_some());
        let mut textures = vec![self.acquire(format, level_width, level_height)];
        if blurs > 0 {
            textures.push(self.acquire(format, level_width, level_height));
        }
        let place = IntRect::new(0, 0, level_width as i32, level_height as i32);
        let mut instances = std::mem::take(&mut self.blur_instances);
        let first = instances.len() as u32;
        // The source rect is averaged down into the first texture at the level, with what the edge mode gives.
        instances.push(BlurInstance::new(
            place,
            textures[0].size(),
            [input[0] as i32, input[1] as i32],
            request.source_rect,
            blur::prepare_params(request.edge, request.tint.is_some(), scale),
            [0.0; 4],
        ));
        // Each pass reads one texture and draws into the other, from the first one on.
        let mut next = 1;
        for (kernel, vertical) in [(kernel_x, false), (kernel_y, true)] {
            if let Some(kernel) = kernel {
                instances.push(BlurInstance::new(
                    place,
                    textures[next].size(),
                    [0, 0],
                    place,
                    blur::blur_params(kernel, vertical),
                    [0.0; 4],
                ));
                next = 1 - next;
            }
        }
        let written_rect = IntRect::new(
            written[0] as i32,
            written[1] as i32,
            (written[2] - written[0]) as i32,
            (written[3] - written[1]) as i32,
        );
        let tint = request.tint.map_or([0.0; 4], Color::premultiplied);
        instances.push(BlurInstance::new(
            written_rect,
            (destination.width(), destination.height()),
            [
                (written[0] + shift[0] - input[0]) as i32,
                (written[1] + shift[1] - input[1]) as i32,
            ],
            place,
            blur::output_params(scale, request.tint.is_some()),
            tint,
        ));
        let last = instances.len() as u32 - 1;
        self.blur_instances = instances;
        self.reserve_frame_resources();

        for (needed, pass) in [
            (true, BlurPass::Prepare(format)),
            (blurs > 0, BlurPass::Blur(format)),
            (true, BlurPass::Output),
        ] {
            if needed {
                self.blur_pipelines.make(&self.device, pass);
            }
        }
        self.record_atlas_uploads();
        self.frame.settle(&self.device);
        let mut encoder = self.frame.take_encoder(&self.device);
        if let Some(buffer) = &self.blur_buffer {
            self.frame.counters.render_passes += 2 + blurs as u64;
            let kernel_bind_group = self
                .kernel_texture
                .as_ref()
                .map_or(&self.empty_gradient_bind_group, |texture| &texture.bind_group);
            {
                // The blur pipelines do not blend, so their draws do not read what the clear wrote.
                let mut pass = blur::begin_pass(
                    &mut encoder,
                    "compositor_renderer blur prepare",
                    &textures[0].view,
                    (true, false),
                );
                if let Some(pipeline) = self.blur_pipelines.get(BlurPass::Prepare(format)) {
                    pass.set_pipeline(pipeline);
                }
                pass.set_bind_group(0, &source.bind_group, &[]);
                pass.set_vertex_buffer(0, buffer.slice(..));
                pass.draw(0..6, first..first + 1);
            }
            // Each axis reads one texture and writes the other.
            let mut current = 0;
            for index in 0..blurs {
                let next = 1 - current;
                let mut pass = blur::begin_pass(
                    &mut encoder,
                    "compositor_renderer blur",
                    &textures[next].view,
                    (true, false),
                );
                if let Some(pipeline) = self.blur_pipelines.get(BlurPass::Blur(format)) {
                    pass.set_pipeline(pipeline);
                }
                pass.set_bind_group(0, &textures[current].bind_group, &[]);
                pass.set_bind_group(1, kernel_bind_group, &[]);
                pass.set_vertex_buffer(0, buffer.slice(..));
                let instance = first + index as u32 + 1;
                pass.draw(0..6, instance..instance + 1);
                current = next;
            }
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("compositor_renderer blur output"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &destination.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some(pipeline) = self.blur_pipelines.get(BlurPass::Output) {
                pass.set_pipeline(pipeline);
            }
            pass.set_bind_group(0, &textures[current].bind_group, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            pass.draw(0..6, last..last + 1);
        }
        self.frame.put_encoder(encoder);
        destination.state.texels_change();
        for texture in textures {
            self.pool.release(texture);
        }
        self.pool.end_round();
        Ok(())
    }

    /// The kernels of a blur along x and along y, in the kernel table of the frame.
    fn blur_kernels(
        &mut self,
        sigma: (f64, f64),
        scale: (u32, u32),
    ) -> Result<(Option<KernelRef>, Option<KernelRef>), BlurError> {
        let mut kernel_for = |sigma: f64, scale: u32| {
            if sigma > 0.0 {
                self.kernels.kernel(sigma, scale).map(Some).ok_or(BlurError::TooLarge)
            } else {
                Ok(None)
            }
        };
        Ok((kernel_for(sigma.0, scale.0)?, kernel_for(sigma.1, scale.1)?))
    }

    fn acquire(&mut self, format: BlurFormat, width: u32, height: u32) -> PooledTexture {
        self.pool.acquire(
            &self.device,
            &self.texture_bind_group_layout,
            &self.bilinear_sampler,
            format,
            width,
            height,
        )
    }

    /// The bytes of the textures that the pool of blurs holds now, free or in use.
    pub fn blur_pool_bytes(&self) -> u64 {
        self.pool.bytes()
    }
}

/// When a frame last needed more than a quarter of each kind of frame data that the renderer holds, or held it at its
/// first size, see FRAME_DATA_KEEP_TIME.
struct DataNeeded {
    instances: Instant,
    gradients: Instant,
    alphas: Instant,
    kernels: Instant,
    blurs: Instant,
    filters: Instant,
    arrays: Instant,
}

impl DataNeeded {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            instances: now,
            gradients: now,
            alphas: now,
            kernels: now,
            blurs: now,
            filters: now,
            arrays: now,
        }
    }
}

/// The origins of the parts of targets that the lists of a frame draw into, see `Renderer::render_part()`: a uniform
/// buffer of one slot per origin, which group 0 binds at the offset of the slot of each list. The fragment shaders add
/// the origin to the position of each pixel, see clip.wgsl. Slot 0 holds (0, 0) for whole targets and the pages of
/// masks. The flush writes the other slots of the frame, see rule 3 of frame.rs.
struct TargetOrigins {
    buffer: wgpu::Buffer,
    /// The bytes from one slot to the next: the alignment of dynamic offsets of the device.
    stride: u32,
    /// The origins of slots 1 and on in the pending frame.
    used: Vec<(i32, i32)>,
}

impl TargetOrigins {
    fn new(device: &wgpu::Device) -> Self {
        let stride = device
            .limits()
            .min_uniform_buffer_offset_alignment
            .max(ORIGIN_SIZE as u32);
        Self {
            // A new buffer holds zeros, so slot 0 is (0, 0).
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("compositor_renderer origins"),
                size: u64::from(stride) * (MAX_ORIGINS as u64 + 1),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            stride,
            used: Vec::new(),
        }
    }

    /// The offset of the slot of the origin of the part in the buffer, after taking a slot for it if it has none. None
    /// if the frame has no slot left.
    fn slot(&mut self, part: TargetPart) -> Option<u32> {
        let origin = (part.x, part.y);
        if origin == (0, 0) {
            return Some(0);
        }
        let index = match self.used.iter().position(|used| *used == origin) {
            Some(index) => index,
            None if self.used.len() < MAX_ORIGINS => {
                self.used.push(origin);
                self.used.len() - 1
            }
            None => return None,
        };
        Some((index as u32 + 1) * self.stride)
    }

    /// The bytes of the slots that the frame uses, from slot 0 on.
    fn bytes(&self) -> Vec<u8> {
        let mut bytes = vec![0; (self.used.len() + 1) * self.stride as usize];
        for (index, (x, y)) in self.used.iter().enumerate() {
            let slot = (index + 1) * self.stride as usize;
            let origin = [*x as f32, *y as f32, 0.0, 0.0];
            bytes[slot..slot + ORIGIN_SIZE as usize].copy_from_slice(bytemuck::cast_slice(&origin));
        }
        bytes
    }
}

/// How the pass of a list maps the part of the target that its texture holds: the viewport, which places the space of
/// the draws, so that the rasterizer gets the positions of the space less the origin of the part, and the scissor
/// rects, which the texture holds.
#[derive(Clone, Copy)]
struct PartOfTarget {
    origin: (i64, i64),
    size: (u32, u32),
    /// None for a whole target, which keeps the viewport of the pass.
    viewport: Option<(f32, f32, f32, f32)>,
}

impl PartOfTarget {
    /// The part of `space`, the space of the draws, that a texture of the size holds.
    fn new(part: TargetPart, space: Edges, size: (u32, u32)) -> Self {
        let origin = (i64::from(part.x), i64::from(part.y));
        let whole = origin == (0, 0) && space == [0, 0, i64::from(size.0), i64::from(size.1)];
        // The space holds the part, so its corner is at or above and left of the origin, and the viewport is within
        // the bounds that wgpu allows: its sides at most the largest texture, its corner from minus that on.
        Self {
            origin,
            size,
            viewport: (!whole).then_some((
                (space[0] - origin.0) as f32,
                (space[1] - origin.1) as f32,
                (space[2] - space[0]) as f32,
                (space[3] - space[1]) as f32,
            )),
        }
    }

    /// Sets a scissor rect in pixels of the larger target, cut to the texture. The draws of the list skip a scissor
    /// rect that has no pixel in the texture, see `Batches::update_scissor()`.
    fn set_scissor_rect(&self, pass: &mut wgpu::RenderPass<'_>, rect: Edges) {
        let (width, height) = (i64::from(self.size.0), i64::from(self.size.1));
        let left = (rect[0] - self.origin.0).clamp(0, width);
        let top = (rect[1] - self.origin.1).clamp(0, height);
        let right = (rect[2] - self.origin.0).clamp(left, width);
        let bottom = (rect[3] - self.origin.1).clamp(top, height);
        pass.set_scissor_rect(left as u32, top as u32, (right - left) as u32, (bottom - top) as u32);
    }
}

/// The space of the draws of a list into a texture of the size that holds the part: the smallest rect that holds the
/// larger target and the part, as (left, top, right, bottom).
fn part_space(part: TargetPart, size: (u32, u32)) -> Edges {
    let (x, y) = (i64::from(part.x), i64::from(part.y));
    [
        x.min(0),
        y.min(0),
        (x + i64::from(size.0)).max(i64::from(part.width)),
        (y + i64::from(size.1)).max(i64::from(part.height)),
    ]
}

/// A draw list that `Renderer::plan()` planned, with the arrays of the frame that it took.
struct PlannedList<'a> {
    batches: Batches<'a>,
    shadow_passes: ShadowPasses,
    clip_pages: Vec<ClipPage>,
    filter_textures: FilterTextures,
    filter_passes: Vec<FilterPass<'a>>,
    blur_instances: Vec<BlurInstance>,
    filter_instances: Vec<FilterInstance>,
    marks: DataMarks,
}

/// The clear that a draw list begins with, as the load operation of its first pass, and the index of that draw. A
/// scissor rect that covers the whole target can come before the clear.
fn leading_clear(draws: &[Draw], space: Edges) -> (wgpu::LoadOp<wgpu::Color>, Option<usize>) {
    let (index, color) = match draws {
        [Draw::Clear(color), ..] => (0, *color),
        [Draw::SetScissor(rect), Draw::Clear(color), ..] if clamp_to_space(*rect, space) == space => (1, *color),
        _ => return (wgpu::LoadOp::Load, None),
    };
    let [red, green, blue, alpha] = color.premultiplied().map(f64::from);
    let color = wgpu::Color {
        r: red,
        g: green,
        b: blue,
        a: alpha,
    };
    (wgpu::LoadOp::Clear(color), Some(index))
}

/// The bytes of the data that a list added to the arrays of the frame, which the flush writes for it.
fn list_data_bytes(
    batches: &Batches<'_>,
    blur_instances: &[BlurInstance],
    filter_instances: &[FilterInstance],
    marks: &DataMarks,
) -> u64 {
    let added = |length: usize, mark: usize, size: usize| ((length - mark) * size) as u64;
    let texel = size_of::<[f32; 4]>();
    let mut bytes = added(batches.instances.len(), marks.instances, size_of::<Instance>())
        + added(batches.quads.len(), marks.quads, size_of::<QuadInstance>())
        + added(batches.images.len(), marks.images, size_of::<ImageInstance>())
        + added(
            batches.shadow_instances.len(),
            marks.shadows,
            size_of::<ShadowInstance>(),
        )
        + added(blur_instances.len(), marks.blurs, size_of::<BlurInstance>())
        + added(filter_instances.len(), marks.filters, size_of::<FilterInstance>())
        + added(batches.gradient_texels.len(), marks.gradient_texels, texel)
        + added(batches.kernels.texels.len(), marks.kernel_texels, texel);
    // Coverage bytes go in whole rows.
    if let Some(first) = batches.first_alpha_texture {
        for index in first..batches.used_alpha_textures {
            let length = batches.alpha_bytes[index].len();
            let before = if index + 1 == marks.alpha_textures {
                marks.alpha_bytes
            } else {
                0
            };
            bytes += (length - before) as u64;
            if index + 1 == batches.used_alpha_textures {
                bytes += (length.next_multiple_of(ALPHA_TEXTURE_WIDTH as usize) - length) as u64;
            }
        }
    }
    bytes
}

/// Makes the buffer at least `bytes` large, in powers of two, where it is smaller. Returns the buffer that a new one
/// replaced.
fn grow_buffer(
    device: &wgpu::Device,
    counters: &mut FrameCounters,
    buffer: &mut Option<wgpu::Buffer>,
    bytes: u64,
    label: &str,
) -> Option<wgpu::Buffer> {
    if bytes == 0 || buffer.as_ref().is_some_and(|buffer| buffer.size() >= bytes) {
        return None;
    }
    counters.buffers_made += 1;
    buffer.replace(device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: bytes.next_power_of_two().max(FIRST_BUFFER_SIZE),
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    }))
}

/// Records copies of the data of the frame through staging buffers.
struct DataWriter<'r> {
    device: &'r wgpu::Device,
    frame: &'r mut PendingFrame,
    encoder: wgpu::CommandEncoder,
}

impl DataWriter<'_> {
    /// Writes the bytes that fit into the start of the buffer, in parts that fit a staging buffer.
    fn buffer(&mut self, buffer: &wgpu::Buffer, bytes: &[u8]) {
        let size = bytes.len().min(buffer.size() as usize);
        let frame = &mut *self.frame;
        let part_size = frame.staging.max_write();
        for (index, part) in bytes[..size].chunks(part_size).enumerate() {
            let staged = frame
                .staging
                .write(self.device, &mut frame.counters, part.len() as u64, |mut staging| {
                    staging.slice(..part.len()).copy_from_slice(part);
                });
            let Some((staging, offset)) = staged else {
                return;
            };
            frame.counters.copies += 1;
            self.encoder
                .copy_buffer_to_buffer(&staging, offset, buffer, (index * part_size) as u64, part.len() as u64);
        }
    }

    /// Writes the bytes that fit into the first rows of the texture, in rows of `row_size` bytes, in bands of rows that
    /// fit a staging buffer. The last row is filled up with zeros.
    fn texel_rows(&mut self, texture: &wgpu::Texture, row_size: u32, bytes: &[u8]) {
        let rows = bytes.len().div_ceil(row_size as usize).min(texture.height() as usize);
        let row_size = row_size as usize;
        let band_rows = (self.frame.staging.max_write() / row_size).max(1);
        for band_top in (0..rows).step_by(band_rows) {
            let band_height = band_rows.min(rows - band_top);
            let size = band_height * row_size;
            let start = (band_top * row_size).min(bytes.len());
            let band = &bytes[start..bytes.len().min(start + size)];
            let frame = &mut *self.frame;
            let staged = frame
                .staging
                .write(self.device, &mut frame.counters, size as u64, |mut staging| {
                    staging.slice(..band.len()).copy_from_slice(band);
                    staging.slice(band.len()..size).fill(0);
                });
            let Some((staging, offset)) = staged else {
                return;
            };
            frame.counters.copies += 1;
            self.encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &staging,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(row_size as u32),
                        rows_per_image: None,
                    },
                },
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: band_top as u32,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: texture.width(),
                    height: band_height as u32,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

fn image_error(error: video::FrameError) -> ImageError {
    match error {
        video::FrameError::Invalid => ImageError::Invalid,
        video::FrameError::TooLarge => ImageError::TooLarge,
    }
}

/// Checks the size of decoded pixels and of their memory.
fn check_image_pixels(width: u32, height: u32, memory_size: usize, stride: usize) -> Result<(), ImageError> {
    let row_size = width as usize * 4;
    let fits = width > 0
        && height > 0
        && stride >= row_size
        && u32::try_from(stride).is_ok()
        && memory_size >= stride * (height as usize - 1) + row_size;
    if fits { Ok(()) } else { Err(ImageError::Invalid) }
}

/// A texture with one byte per texel that the renderer samples and copies, but never draws into.
fn create_byte_texture(device: &wgpu::Device, label: &str, width: u32, height: u32) -> wgpu::Texture {
    create_mask_texture(device, label, wgpu::TextureFormat::R8Unorm, (width, height))
}

/// A texture that the shaders load texels from, and that copies write and read.
fn create_mask_texture(
    device: &wgpu::Device,
    label: &str,
    format: wgpu::TextureFormat,
    (width, height): (u32, u32),
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

/// A texture of four 32-bit floats per texel that the shaders load texels from.
fn create_gradient_texture(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("compositor_renderer gradients"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn create_gradient_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    texture: &wgpu::Texture,
) -> wgpu::BindGroup {
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("compositor_renderer gradients"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 2,
            resource: wgpu::BindingResource::TextureView(&view),
        }],
    })
}

/// The bind group of the clip: the data texture, the pages of masks, with `empty` where a list has fewer, the copy of
/// the destination, the buffer of the origins of parts of targets, and the page of the cache of shadows with the
/// sampler that filters it.
fn create_clip_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    data: &wgpu::Texture,
    pages: &[&wgpu::TextureView],
    (empty, destination): (&wgpu::TextureView, &wgpu::TextureView),
    origins: &wgpu::Buffer,
    (shadow_page, sampler): (&wgpu::TextureView, &wgpu::Sampler),
) -> wgpu::BindGroup {
    let data = data.create_view(&wgpu::TextureViewDescriptor::default());
    let mut entries = vec![wgpu::BindGroupEntry {
        binding: 0,
        resource: wgpu::BindingResource::TextureView(&data),
    }];
    entries.extend((0..MAX_CLIP_PAGES).map(|index| wgpu::BindGroupEntry {
        binding: 1 + index as u32,
        resource: wgpu::BindingResource::TextureView(pages.get(index).copied().unwrap_or(empty)),
    }));
    entries.push(wgpu::BindGroupEntry {
        binding: 1 + MAX_CLIP_PAGES as u32,
        resource: wgpu::BindingResource::TextureView(destination),
    });
    entries.push(wgpu::BindGroupEntry {
        binding: ORIGIN_BINDING,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer: origins,
            offset: 0,
            size: wgpu::BufferSize::new(ORIGIN_SIZE),
        }),
    });
    entries.push(wgpu::BindGroupEntry {
        binding: SHADOW_PAGE_BINDING,
        resource: wgpu::BindingResource::TextureView(shadow_page),
    });
    entries.push(wgpu::BindGroupEntry {
        binding: SHADOW_SAMPLER_BINDING,
        resource: wgpu::BindingResource::Sampler(sampler),
    });
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("compositor_renderer clip"),
        layout,
        entries: &entries,
    })
}

fn create_quad_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    texture: &wgpu::Texture,
) -> wgpu::BindGroup {
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("compositor_renderer quads"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(&view),
        }],
    })
}

/// A validated rect of a texture for a copy to or from memory.
#[derive(Clone, Copy)]
pub(crate) struct TexelCopy {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl TexelCopy {
    /// Panics if the rect is not inside the texture or the memory is too small. Returns None for an empty rect.
    fn new(texture: &Texture, rect: IntRect, memory_size: usize, stride: usize) -> Option<Self> {
        let (Ok(x), Ok(y), Ok(width), Ok(height)) = (
            u32::try_from(rect.x),
            u32::try_from(rect.y),
            u32::try_from(rect.width),
            u32::try_from(rect.height),
        ) else {
            panic!("rect {rect:?} has a negative value");
        };
        assert!(
            u64::from(x) + u64::from(width) <= u64::from(texture.width())
                && u64::from(y) + u64::from(height) <= u64::from(texture.height()),
            "rect {rect:?} is not inside the texture"
        );
        if width == 0 || height == 0 {
            return None;
        }
        let row_size = width as usize * texture.bytes_per_texel();
        assert!(
            stride >= row_size && u32::try_from(stride).is_ok(),
            "stride {stride} does not fit a row"
        );
        assert!(
            memory_size >= stride * (height as usize - 1) + row_size,
            "pixel memory is too small"
        );
        Some(Self { x, y, width, height })
    }

    fn texture_info<'a>(&self, texture: &'a wgpu::Texture) -> wgpu::TexelCopyTextureInfo<'a> {
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: self.x,
                y: self.y,
                z: 0,
            },
            aspect: wgpu::TextureAspect::All,
        }
    }

    fn extent(&self) -> wgpu::Extent3d {
        wgpu::Extent3d {
            width: self.width,
            height: self.height,
            depth_or_array_layers: 1,
        }
    }
}

/// The instances of a draw list, and the steps that draw them in order.
struct Batches<'a> {
    instances: Vec<Instance>,
    /// The quads of whole pixels of the list in `instances`, which fill pipelines draw, see `push_any_quad()`.
    quad_count: u32,
    /// True while the draws of a run of at least `Renderer::long_quad_run` quads come.
    quads_in_long_run: bool,
    quads: Vec<QuadInstance>,
    images: Vec<ImageInstance>,
    /// The mip levels that the draws read and that are not up to date.
    mip_jobs: Vec<MipJob>,
    device: wgpu::Device,
    image_bind_group_layout: wgpu::BindGroupLayout,
    /// For the bind group of the image of a pattern, see `pattern_paint()`.
    quad_bind_group_layout: wgpu::BindGroupLayout,
    /// The state of the target, which no draw may read.
    target: Arc<TextureState>,
    /// The color and the bits of the opacity of the last glyph mask, and its premultiplied color, see `mask_color()`.
    last_mask_color: (Color, u32, [f32; 4]),
    /// The coverage bytes for each alpha texture, how many textures the frame fills so far, and the first one that the
    /// list fills.
    alpha_bytes: Vec<Vec<u8>>,
    used_alpha_textures: usize,
    first_alpha_texture: Option<usize>,
    alpha_texture_capacity: usize,
    /// The data of the gradients of the list, and the first texel of each gradient in it, by the gradient's address.
    gradient_texels: Vec<[f32; 4]>,
    gradient_headers: HashMap<usize, u32>,
    gradient_capacity: usize,
    /// The first texel of the data of the conversion of each texture whose texels the list converts, in the gradient
    /// data, by the address of the state of the texture.
    conversion_headers: HashMap<usize, u32>,
    /// The instances that draw the shadows of the list, and the jobs that make the regions that they read.
    shadow_instances: Vec<ShadowInstance>,
    shadow_jobs: Vec<ShadowJob<'a>>,
    /// The instances of shadows that have parts, see `shadow::Planned`, and the instances of their other parts.
    shadow_parts: Vec<(u32, std::ops::Range<u32>)>,
    /// The cache of shadows of the renderer while it plans the list, see `add_cached_shadow()`. The shadows of the list
    /// that the fill pipelines draw from it, and the regions that the list placed in it.
    shadow_cache: Option<ShadowCache>,
    cached_shadows: u32,
    cache_regions_placed: u32,
    kernels: KernelTable,
    /// The largest side of the region of a job at its level.
    max_region_side: u32,
    /// True where the shapes of a region need a draw of zeros under them, see `push_mask_zero()`.
    zeros_under_shapes: bool,
    steps: Vec<Step<'a>>,
    /// The pixels of the space of the draws, see `part_space()`, and those of the larger target, (0, 0) to its size.
    space: Edges,
    whole: Edges,
    /// The pixels of the target that its texture holds, see `Renderer::render_part()`: all of them, or a part.
    part: Edges,
    /// The rect that the draws can touch: the scissor rect within the bounds of the clip, as edges in target pixels.
    /// All zeros where it is empty.
    scissor: Edges,
    scissor_is_empty: bool,
    /// The scissor rect that the list set.
    requested_scissor: Edges,
    /// The scissor rect that the steps set last, see `emit_state()`.
    emitted_scissor: Edges,
    /// The target of the draws that come now, see `update_draw_target()`.
    draw_target: Target,
    /// Set when the scissor rect or the clip changes, until the next draw.
    state_changed: bool,
    /// The clips of the list, the index of each by its address, and the current one.
    clips: Vec<ListClip<'a>>,
    clip_indices: HashMap<usize, usize>,
    clip: Option<usize>,
    /// The rounded rects that the clips of the list intersect with, see `ListClip::sides`.
    clip_sides: Vec<ClipSide>,
    /// True if the current clip has a coverage below 1 at some pixels and intersects with a rounded rect, see
    /// `widened_under_clip()`.
    clip_has_sides: bool,
    dropped_draws: u32,
    /// The copies of the destination that draws with blend modes read, and whether the target can be copied.
    destination: DestinationReads,
    target_copyable: bool,
    max_texture_side: u32,
    /// Whether the passes of backdrop filters can read the target.
    target_readable: bool,
    /// The filter graphs of the list.
    filter_jobs: Vec<FilterJob<'a>>,
    /// The image of the pattern that `paint()` returned last, see renderer/canvas.rs.
    pattern: Option<&'a Texture>,
    /// Whether the device can draw LCD masks, see `Renderer::supports_lcd_masks()`.
    lcd_masks: bool,
    /// Where the list cleared its target to transparent, see `work_so_far()`. Until the list draws more, a draw that
    /// blends with the destination sees transparent pixels, and blends as with source-over.
    transparent_from: Option<[usize; 5]>,
}

impl FilterJob<'_> {
    /// True if the passes of the graph come at a break of the list: for a backdrop filter that reads the target.
    fn runs_at_break(&self) -> bool {
        matches!(self.kind, FilterKind::Backdrop { draw } if draw.source.is_none())
    }
}

/// A filter graph of a draw list, and how its result reaches the target.
struct FilterJob<'a> {
    graph: &'a FilterGraph<'a>,
    geometry: Geometry,
    kind: FilterKind<'a>,
    /// The instance that draws the result: in `instances` for a layer, in `images` for a backdrop.
    instance: u32,
    /// After the run: the result, the passes of the graph in the passes of filters of the list, and the bind group of
    /// the result for the image pipelines.
    result: Option<filter::Image<'a>>,
    passes: Range<usize>,
    image_bind_group: Option<wgpu::BindGroup>,
}

enum FilterKind<'a> {
    /// A layer drawn through a graph, or a backdrop filter whose backdrop is a texture: the passes of its graph come
    /// before the list.
    Layer {
        draw: &'a FilteredTexture<'a>,
        /// The texels of the source in filter space.
        source: Edges,
        /// The pixels that the result covers: the bounds of the result, or with a blend mode that changes the
        /// destination under a transparent source, all pixels that the draw can touch.
        covered: Edges,
    },
    Backdrop {
        draw: &'a BackdropFilter<'a>,
    },
}

/// An instance of a `Step::Rare`, which goes into the buffers of its kind. It holds a reference. When an arm of a match
/// moved an instance into it, the compiler copied the instance before the match, so every draw paid for the copy.
enum RareInstance<'i> {
    Shape(&'i Instance),
    Quad(&'i QuadInstance),
    Image(&'i ImageInstance),
}

/// What the steps of a draw list bind, besides what they hold.
struct ListBindings<'b, 'a> {
    /// Group 0 of the list, and the offset of the origin of its part of the target in it.
    clip_group: &'b wgpu::BindGroup,
    origin_offset: u32,
    part: PartOfTarget,
    gradients: &'b wgpu::BindGroup,
    shadow_passes: &'b ShadowPasses,
    filter_jobs: &'b [FilterJob<'a>],
    filter_textures: &'b FilterTextures,
}

impl ListBindings<'_, '_> {
    /// The bind group of the result of a filter job for the program: in the layout of `Texture::bind_group` for texture
    /// draws, in that of image draws for the others.
    fn filtered(&self, job: usize, program: Program) -> Option<&wgpu::BindGroup> {
        let job = self.filter_jobs.get(job)?;
        if program == Program::Image {
            return job.image_bind_group.as_ref();
        }
        match job.result.as_ref()?.input {
            filter::Input::Texture(texture) => Some(texture.bind_group()),
            filter::Input::Pooled(index) => self
                .filter_textures
                .textures
                .get(index)
                .map(|texture| &texture.bind_group),
            filter::Input::Bound(index) => self.filter_textures.bind_groups.get(index),
            filter::Input::None | filter::Input::Target => None,
        }
    }
}

/// What the placing of the regions of shadows needs of the renderer.
struct ShadowResources<'r> {
    device: &'r wgpu::Device,
    pool: &'r mut TexturePool,
    texture_layout: &'r wgpu::BindGroupLayout,
    sampler: &'r wgpu::Sampler,
}

/// Runs of instances of a pass, each with the page that it reads.
type SourceRuns = Vec<(usize, Range<u32>)>;

/// The passes that make the regions of the shadows of a list.
#[derive(Default)]
struct ShadowPasses {
    pages: Vec<ShadowPage>,
    /// For each shadow instance, the pages that it reads.
    instance_pages: Vec<ShadowPages>,
    /// For each page that gets averages of shapes at full resolution: the instances of the prepare pipeline, by the
    /// page that they read.
    prepares: Vec<(usize, SourceRuns)>,
    /// For each page with blurs: the instances of the pass along x and of the pass along y.
    blurs: Vec<(usize, Range<u32>, Range<u32>)>,
    regions: u32,
}

impl ShadowPasses {
    fn page_bind_group<'b>(&'b self, page: Option<u32>, empty: &'b wgpu::BindGroup) -> &'b wgpu::BindGroup {
        page.and_then(|page| self.pages.get(page as usize))
            .and_then(|page| page.mask.as_ref())
            .map_or(empty, |texture| &texture.bind_group)
    }
}

impl<'a> Batches<'a> {
    /// The counts of the steps and of the instances of each kind so far: where they are the same at a later point, the
    /// list drew nothing in between, as each draw adds an instance, also one that joins the last step.
    fn work_so_far(&self) -> [usize; 5] {
        [
            self.steps.len(),
            self.instances.len(),
            self.quads.len(),
            self.images.len(),
            self.shadow_instances.len(),
        ]
    }

    /// Fills the whole target with the premultiplied color, as `Draw::Clear` does.
    fn add_clear(&mut self, premultiplied: [f32; 4]) {
        let [left, top, right, bottom] = self.space.map(|edge| edge as f32);
        let rect = Rect::new(left, top, right - left, bottom - top);
        let target = self.draw_target;
        if let Some(fitted) = instance::fill(rect, None, &Transform::IDENTITY, premultiplied, 0, false, &target) {
            self.push_fill(&fitted, BlendMode::Source, (false, false), || None);
        }
    }

    /// Always inlined into the loop of `Renderer::plan()`: as a call, it took 37 more instructions per glyph mask.
    #[inline(always)]
    fn add(&mut self, draw: &Draw<'a>) {
        if self.scissor_is_empty && !matches!(draw, Draw::SetScissor(_) | Draw::SetClip(_)) {
            return;
        }
        let space = self.space;
        match *draw {
            Draw::Clear(color) => {
                let first = self.steps.iter().all(|step| matches!(step, Step::Scissor(_)));
                self.add_clear(color.premultiplied());
                if first && color.premultiplied()[3] == 0.0 && self.scissor == self.space {
                    self.transparent_from = Some(self.work_so_far());
                }
            }
            Draw::SetScissor(rect) => {
                self.requested_scissor = clamp_to_space(rect, space);
                self.update_scissor();
            }
            Draw::SetClip(clip) => self.set_clip(clip),
            Draw::FillRect {
                rect,
                transform,
                paint,
                blend_mode,
                antialias,
            } => {
                let Some((color, paint)) = self.paint(paint, 1.0) else {
                    return;
                };
                let target = self.draw_target;
                let rect = if antialias && self.clip_has_sides {
                    self.widened_under_clip(rect, &transform, None)
                } else {
                    rect
                };
                // A rect on whole pixels covers each pixel fully or not at all, with antialiasing or without it.
                let antialias = antialias && clip::whole_pixel_rect(rect, &transform).is_none();
                if antialias && self.push_fill_parts(((rect, None), &transform), (color, paint), blend_mode) {
                    return;
                }
                if let Some(fitted) = instance::fill(rect, None, &transform, color, paint, antialias, &target) {
                    let bounds = || shadow::pixel_bounds(rect, &transform, space);
                    self.push_fill(&fitted, blend_mode, (antialias, false), bounds);
                }
            }
            Draw::FillRoundedRect {
                rect,
                radii,
                transform,
                paint,
                blend_mode,
            } => {
                let mut radii = instance::clamped_radii(radii, rect);
                let Some((color, paint)) = self.paint(paint, 1.0) else {
                    return;
                };
                let target = self.draw_target;
                // A rounded rect that an element of the clip repeats is the clip's own shape there: a rect around it
                // gives the same pixels, with the edges of the clip alone.
                let mut rect = rect;
                if self.clip_has_sides && self.clip_repeats(rect, radii, &transform) {
                    rect = self.widened_under_clip(rect, &transform, None);
                    radii = None;
                }
                let antialias = radii.is_some() || clip::whole_pixel_rect(rect, &transform).is_none();
                if antialias && self.push_fill_parts(((rect, radii), &transform), (color, paint), blend_mode) {
                    return;
                }
                if let Some(fitted) = instance::fill(rect, radii, &transform, color, paint, antialias, &target) {
                    let bounds = || shadow::pixel_bounds(rect, &transform, space);
                    self.push_fill(&fitted, blend_mode, (antialias, false), bounds);
                }
            }
            Draw::FillRoundedRectRing(ring) => self.add_ring(ring),
            Draw::DrawTexture {
                texture,
                source,
                destination,
                transform,
                filter,
                opacity,
                blend_mode,
            } => {
                if Arc::ptr_eq(&texture.state, &self.target) || texture.is_converted() {
                    return;
                }
                let target = self.draw_target;
                let Some(fitted) = instance::texture(source, destination, &transform, filter, opacity, &target) else {
                    return;
                };
                let (instance, needs_scissor) = (&fitted.instance, fitted.needs_scissor);
                match (blend_mode, self.is_clipped()) {
                    (BlendMode::SourceOver, _) => {
                        self.push(Pipeline::TextureSourceOver, Some(texture), instance, needs_scissor);
                    }
                    (BlendMode::Source, false) => {
                        self.push(Pipeline::TextureReplace, Some(texture), instance, needs_scissor);
                    }
                    (BlendMode::Source, true) => {
                        // As for fills, see push_fill(): a fill of the same quad scales the destination by 1 - the
                        // coverage of the clip, then the texels times that coverage are added.
                        let erase = instance::fill(destination, None, &transform, [1.0; 4], 0, false, &target);
                        if let Some(erase) = erase {
                            self.push(Pipeline::FillErase, None, &erase.instance, erase.needs_scissor);
                            self.push(Pipeline::TextureAdd, Some(texture), instance, needs_scissor);
                        }
                    }
                    (BlendMode::Clear, _) => {
                        // The fill of the same quad scales the destination by 1 - the coverage of the clip.
                        let erase = instance::fill(destination, None, &transform, [1.0; 4], 0, false, &target);
                        if let Some(erase) = erase {
                            self.push(Pipeline::FillErase, None, &erase.instance, erase.needs_scissor);
                        }
                    }
                    (mode, _) => {
                        let bounds = || shadow::pixel_bounds(destination, &transform, space);
                        // Multiply blends on the GPU where it has dual-source blending, without a copy of the
                        // destination, see texture_multiply.wgsl.
                        let route = if mode == BlendMode::Multiply && self.lcd_masks {
                            Some((Output::Multiply, None))
                        } else {
                            self.rare_output(mode, bounds)
                        };
                        if let Some((output, header)) = route {
                            let instance = RareInstance::Shape(&instance.without_blitter_opacity());
                            let source = RareSource::Texture(texture);
                            self.push_rare(Program::Texture, output, source, header, instance, needs_scissor);
                        }
                    }
                }
            }
            Draw::DrawMaskedTexture {
                texture,
                source,
                mask,
                mask_source,
                kind,
                destination,
                transform,
                filter,
                opacity,
            } => {
                if self.plain_source(texture).is_none() || self.plain_source(mask).is_none() {
                    return;
                }
                let target = self.draw_target;
                let Some(fitted) = instance::texture(source, destination, &transform, filter, opacity, &target) else {
                    return;
                };
                if let Some(instance) = fitted.instance.with_mask(source, mask_source, kind) {
                    self.push_masked(texture, mask, &instance, fitted.needs_scissor);
                }
            }
            Draw::FillCoverage {
                coverage,
                paint,
                opacity,
                blend_mode,
            } => self.add_coverage(coverage, paint, opacity, blend_mode),
            Draw::DrawImage {
                texture,
                source,
                destination,
                transform,
                filter,
                constraint,
                antialias,
                clip,
                opacity,
                blend_mode,
            } => {
                let Some(source_texture) = self.image_source(texture) else {
                    return;
                };
                let common = image::Common {
                    transform: &transform,
                    filter,
                    antialias,
                    clip,
                    target: self.draw_target,
                };
                if let Some(mut fitted) = image::image(source_texture, source, destination, constraint, &common) {
                    if antialias && (self.clip_has_sides || clip.is_some()) {
                        fitted
                            .instance
                            .widen_shape(|edges| self.widened_under_clip(edges, &transform, clip));
                    }
                    // Only a draw with an opacity below 1 scales its color. The others, as all images of a page, keep
                    // the instance of an opaque draw, which `image::image()` made.
                    if opacity < 1.0 || opacity.is_nan() {
                        let unscaled = image::is_unscaled(source, destination, &transform);
                        let (instance, levels) = fitted.instance.with_opacity(opacity, unscaled);
                        if levels == 0 && blend::keeps_destination_under_transparent(blend_mode) {
                            return;
                        }
                        fitted.instance = instance;
                    }
                    let bounds = || shadow::pixel_bounds(destination, &transform, space);
                    // Only source-over draws the parts of a large antialiased image, as for fills. The parts that need
                    // no antialiasing come first, so that they form a step of simple draws.
                    if blend_mode == BlendMode::SourceOver
                        && let Some(parts) = fitted.instance.parts(&transform, &self.draw_target)
                    {
                        for instance in parts.into_iter().rev().flatten() {
                            let part = Fitted {
                                instance,
                                needs_scissor: fitted.needs_scissor,
                            };
                            self.push_image(texture, &part, blend_mode, || None);
                        }
                        return;
                    }
                    self.push_image(texture, &fitted, blend_mode, bounds);
                }
            }
            Draw::DrawImageRepeated {
                texture,
                source,
                tiling,
                area,
                transform,
                filter,
                antialias,
                clip,
                blend_mode,
            } => {
                let Some(source_texture) = self.image_source(texture) else {
                    return;
                };
                let common = image::Common {
                    transform: &transform,
                    filter,
                    antialias,
                    clip,
                    target: self.draw_target,
                };
                if let Some(mut fitted) = image::repeated(source_texture, source, &tiling, area, &common) {
                    if antialias && (self.clip_has_sides || clip.is_some()) {
                        fitted
                            .instance
                            .widen_shape(|edges| self.widened_under_clip(edges, &transform, clip));
                    }
                    let bounds = || shadow::pixel_bounds(area, &transform, space);
                    self.push_image(texture, &fitted, blend_mode, bounds);
                }
            }
            Draw::DrawMask {
                atlas,
                location,
                x,
                y,
                color,
                opacity,
                blend_mode,
            } => {
                let color = self.mask_color(color, opacity);
                let rect = IntRect::new(x, y, location.rect.width, location.rect.height);
                let invisible = color[3] <= 0.0 && blend::keeps_destination_under_transparent(blend_mode);
                // LCD masks only blend with source-over, see lcd.wgsl.
                let kind = match atlas.format() {
                    AtlasFormat::Mask => QuadKind::Mask,
                    AtlasFormat::Color => QuadKind::ColorMask,
                    AtlasFormat::LcdMask if self.lcd_masks && blend_mode == BlendMode::SourceOver => QuadKind::LcdMask,
                    AtlasFormat::LcdMask => return,
                };
                if invisible {
                    return;
                }
                let Some(texture) = atlas.texture_for(location) else {
                    return;
                };
                let Some(inside) = self.place_in_scissor(rect) else {
                    return;
                };
                // Pages are at most 4096 texels wide and high, so each position fits 16 bits.
                let source = location.rect.x as u32 | (location.rect.y as u32) << 16;
                let route = if blend_mode == BlendMode::SourceOver {
                    None
                } else {
                    let edges = [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height].map(i64::from);
                    let Some(output) = self.rare_output(blend_mode, || Some(edges)) else {
                        return;
                    };
                    Some(output)
                };
                self.push_any_quad(route, (rect, kind, source, inside), color, 0, None, Some(texture));
            }
            Draw::Shadow(shadow) => {
                if self.add_cached_shadow(shadow) {
                    return;
                }
                let limits = shadow::Limits::new(self.scissor, space, self.max_region_side);
                match shadow::plan(shadow, &limits, &mut self.kernels) {
                    Ok(None) => {}
                    Err(shadow::Dropped) => self.dropped_draws += 1,
                    Ok(Some(Planned {
                        mut instance,
                        jobs,
                        outside,
                    })) => {
                        let index = self.shadow_instances.len() as u32;
                        instance.set_draw_clip(self.clip_value());
                        self.shadow_instances.push(instance);
                        let count = outside.map_or(0, |outside| {
                            outside.parts(&mut self.shadow_instances, &limits.target) as u32
                        });
                        for mut job in jobs.into_iter().flatten() {
                            job.instance = index;
                            self.shadow_jobs.push(job);
                        }
                        for part in index..=index + count {
                            self.push_shadow(part);
                        }
                        if count > 0 {
                            self.shadow_parts.push((index, index + 1..index + 1 + count));
                        }
                    }
                }
            }
            Draw::DrawMaskTransformed {
                atlas,
                location,
                destination,
                transform,
                filter,
                color,
                opacity,
                blend_mode,
            } => {
                let color = premultiplied_with_opacity(color, opacity);
                let invisible = color[3] <= 0.0 && blend::keeps_destination_under_transparent(blend_mode);
                if atlas.format() != AtlasFormat::Mask || invisible {
                    return;
                }
                let Some(texture) = atlas.texture_for(location) else {
                    return;
                };
                let rect = location.rect;
                let source = Rect::new(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32);
                let target = self.draw_target;
                let Some(fitted) = instance::texture(source, destination, &transform, filter, 1.0, &target) else {
                    return;
                };
                let instance = fitted.instance.with_mask_color(color);
                if blend_mode == BlendMode::SourceOver {
                    self.push(
                        Pipeline::TextureSourceOver,
                        Some(texture),
                        &instance,
                        fitted.needs_scissor,
                    );
                    return;
                }
                let bounds = || shadow::pixel_bounds(destination, &transform, space);
                if let Some((output, header)) = self.rare_output(blend_mode, bounds) {
                    let source = RareSource::Texture(texture);
                    let instance = RareInstance::Shape(&instance);
                    self.push_rare(Program::Texture, output, source, header, instance, fitted.needs_scissor);
                }
            }
            Draw::Layered(draw) => self.add_layered(draw),
            Draw::DrawFiltered(filtered) => self.add_filtered(filtered),
            Draw::BackdropFilter(backdrop) => self.add_backdrop(backdrop),
        }
    }

    /// Adds glyph masks with source-over, as `add()` adds them one by one, in a loop that takes fewer instructions per
    /// glyph. Always inlined, as most runs of glyphs are short.
    #[inline(always)]
    fn add_masks(&mut self, draws: &[Draw<'a>]) {
        if self.scissor_is_empty {
            return;
        }
        for draw in draws {
            let Draw::DrawMask {
                atlas,
                location,
                x,
                y,
                color,
                opacity,
                ..
            } = *draw
            else {
                continue;
            };
            let kind = match atlas.format() {
                AtlasFormat::Mask => QuadKind::Mask,
                AtlasFormat::Color => QuadKind::ColorMask,
                AtlasFormat::LcdMask if self.lcd_masks => QuadKind::LcdMask,
                AtlasFormat::LcdMask => continue,
            };
            let color = self.mask_color(color, opacity);
            if color[3] <= 0.0 {
                continue;
            }
            let Some(texture) = atlas.texture_for(location) else {
                continue;
            };
            let rect = IntRect::new(x, y, location.rect.width, location.rect.height);
            let Some(inside) = self.place_in_scissor(rect) else {
                continue;
            };
            // Pages are at most 4096 texels wide and high, so each position fits 16 bits.
            let source = location.rect.x as u32 | (location.rect.y as u32) << 16;
            self.push_any_quad(None, (rect, kind, source, inside), color, 0, None, Some(texture));
        }
    }

    /// Sets the target of the draws that come now: their scissor rect, where the GPU does not apply it already, and
    /// their clip.
    fn update_draw_target(&mut self) {
        self.draw_target = Target {
            pixel_to_clip: self.draw_target.pixel_to_clip,
            clip_origin: self.draw_target.clip_origin,
            scissor: (self.scissor != self.emitted_scissor).then_some(self.scissor),
            clip: self.clip.map_or(0, |index| self.clips[index].value),
        };
    }

    /// The scissor rect, as edges.
    fn scissor_edges(&self) -> Edges {
        self.scissor
    }

    /// Plans the rects of a texture drawn through a filter graph over the pixels that the draw can touch, and adds the
    /// draw of the result, whose instance the run of the graph fills in.
    fn add_filtered(&mut self, draw: &'a FilteredTexture<'a>) {
        let texture = draw.texture;
        if self.plain_source(texture).is_none() {
            return;
        }
        let source = draw.source;
        let inside = shadow::intersect(
            [
                source.x,
                source.y,
                source.x.saturating_add(source.width),
                source.y.saturating_add(source.height),
            ]
            .map(i64::from),
            [0, 0, i64::from(texture.width()), i64::from(texture.height())],
        );
        let shift = (
            i64::from(draw.x) - i64::from(source.x),
            i64::from(draw.y) - i64::from(source.y),
        );
        let inside = inside.map(|edges| {
            [
                edges[0] + shift.0,
                edges[1] + shift.1,
                edges[2] + shift.0,
                edges[3] + shift.1,
            ]
        });
        let region = self.scissor_edges();
        let Some(geometry) = filter::geometry(draw.graph, inside, region, &mut self.kernels) else {
            self.dropped_draws += 1;
            return;
        };
        // A blend mode that changes the destination under a transparent source changes every pixel of the region.
        let covered = if blend::keeps_destination_under_transparent(draw.blend_mode) {
            geometry.output()
        } else {
            Some(region)
        };
        let Some(covered) = covered else {
            return;
        };
        let (output, header) = if draw.blend_mode == BlendMode::SourceOver {
            (Output::SourceOver, None)
        } else {
            let Some(route) = self.rare_output(draw.blend_mode, || Some(covered)) else {
                return;
            };
            route
        };
        let job = self.filter_jobs.len();
        self.filter_jobs.push(FilterJob {
            graph: draw.graph,
            geometry,
            kind: FilterKind::Layer {
                draw,
                source: inside.unwrap_or_default(),
                covered,
            },
            instance: self.instances.len() as u32,
            result: None,
            passes: 0..0,
            image_bind_group: None,
        });
        // The result can reach past the scissor rect, so the GPU applies it.
        let instance = RareInstance::Shape(&Instance::zeroed());
        self.push_rare(
            Program::Texture,
            output,
            RareSource::Filtered(job),
            header,
            instance,
            true,
        );
    }

    /// Plans the rects of a backdrop filter, and adds the break that runs it and the draw of its result, whose instance
    /// the run of the graph fills in.
    fn add_backdrop(&mut self, draw: &'a BackdropFilter<'a>) {
        let target = self.space;
        let Some(region) = shadow::pixel_bounds(draw.region.rect, &Transform::IDENTITY, target)
            .and_then(|bounds| shadow::intersect(bounds, self.scissor_edges()))
        else {
            return;
        };
        match draw.source {
            Some(source) if self.plain_source(source.texture).is_none() => return,
            None if !self.target_readable => {
                self.dropped_draws += 1;
                return;
            }
            _ => {}
        }
        let Some(geometry) = filter::geometry(draw.graph, Some(target), region, &mut self.kernels) else {
            self.dropped_draws += 1;
            return;
        };
        if geometry.output().is_none() {
            return;
        }
        let job = self.filter_jobs.len();
        self.filter_jobs.push(FilterJob {
            graph: draw.graph,
            geometry,
            kind: FilterKind::Backdrop { draw },
            instance: self.images.len() as u32,
            result: None,
            passes: 0..0,
            image_bind_group: None,
        });
        // A backdrop of a texture is filtered before the list, which then does not break.
        if draw.source.is_none() {
            self.steps.push(Step::Backdrop(job));
        }
        let instance = RareInstance::Image(&ImageInstance::zeroed());
        let source = RareSource::Filtered(job);
        self.push_rare(Program::Image, Output::SourceOver, source, None, instance, true);
    }

    /// The texture as an image draw reads it, or None if the draw must not read it: it is the target, or it holds
    /// mask coverage.
    fn image_source(&self, texture: &Texture) -> Option<SourceTexture> {
        let readable = !Arc::ptr_eq(&texture.state, &self.target)
            && texture.texture.format() == TEXTURE_FORMAT
            && texture.texture.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING);
        readable.then(|| SourceTexture {
            width: texture.width(),
            height: texture.height(),
            alpha: texture.state.alpha,
            converted: texture.is_converted(),
        })
    }

    /// As `image_source()`, for the draws that read texels as they are: None also for texels in another color space
    /// than sRGB.
    fn plain_source(&self, texture: &Texture) -> Option<SourceTexture> {
        self.image_source(texture).filter(|source| !source.converted)
    }

    fn push_image(
        &mut self,
        texture: &Texture,
        fitted: &Fitted<ImageInstance>,
        blend_mode: BlendMode,
        bounds: impl FnOnce() -> Option<Edges>,
    ) {
        let (instance, needs_scissor) = (&fitted.instance, fitted.needs_scissor);
        let bind_group = mipmap::image_bind_group(
            &self.device,
            &self.image_bind_group_layout,
            &texture.texture,
            &texture.state,
            instance.deepest_mip_level(),
            &mut self.mip_jobs,
        );
        if let Some(conversion) = &texture.state.conversion
            && blend_mode != BlendMode::Clear
        {
            // The draws of texels in another color space go through the pipelines that convert them, which the
            // renderer makes on first use. Clear needs no color, so it erases as for other images.
            let Some(header) = self.conversion_header(&texture.state, conversion) else {
                return;
            };
            let instance = RareInstance::Image(&instance.converting(header));
            let source = RareSource::Image(bind_group);
            if blend_mode == BlendMode::SourceOver {
                let output = Output::SourceOver;
                self.push_rare(Program::ConvertedImage, output, source, None, instance, needs_scissor);
            } else if let Some((output, header)) = self.rare_output(blend_mode, bounds) {
                self.push_rare(Program::ConvertedImage, output, source, header, instance, needs_scissor);
            }
            return;
        }
        match (blend_mode, instance.has_partial_coverage() || self.is_clipped()) {
            (BlendMode::SourceOver, _) => {
                self.push_image_instance(ImagePipeline::SourceOver, &bind_group, instance, needs_scissor);
            }
            (BlendMode::Source, false) => {
                self.push_image_instance(ImagePipeline::Replace, &bind_group, instance, needs_scissor);
            }
            (BlendMode::Source, true) => {
                // As for fills, see push_fill(): the destination is scaled by 1 - coverage, then the image times the
                // coverage is added.
                self.push_image_instance(ImagePipeline::Erase, &bind_group, &instance.erasing(), needs_scissor);
                self.push_image_instance(ImagePipeline::Add, &bind_group, instance, needs_scissor);
            }
            // out = destination * (1 - coverage).
            (BlendMode::Clear, _) => {
                self.push_image_instance(ImagePipeline::Erase, &bind_group, &instance.erasing(), needs_scissor);
            }
            (mode, _) => {
                if let Some((output, header)) = self.rare_output(mode, bounds) {
                    let source = RareSource::Image(bind_group);
                    let instance = RareInstance::Image(instance);
                    self.push_rare(Program::Image, output, source, header, instance, needs_scissor);
                }
            }
        }
    }

    /// Adds the instance to the last step if that step is a step of images with the same pipeline and bind group, if
    /// the instance goes into the same instance buffer, and if it does not need the general variant after simple draws.
    fn push_image_instance(
        &mut self,
        pipeline: ImagePipeline,
        bind_group: &wgpu::BindGroup,
        instance: &ImageInstance,
        needs_scissor: bool,
    ) {
        self.emit_state(needs_scissor);
        let instance_variant = instance.variant();
        let clip = instance.draw_clip();
        let index = self.images.len() as u32;
        self.images.push(*instance);
        let starts_buffer = (index as usize).is_multiple_of(IMAGES_PER_BUFFER);
        if !starts_buffer
            && let Some(Step::Images {
                pipeline: last_pipeline,
                bind_group: last_bind_group,
                clipped,
                variant,
                instances,
            }) = self.steps.last_mut()
            && *last_pipeline == pipeline
            && last_bind_group == bind_group
            && instances.end == index
            // The pixels of simple draws cost less with their variant than with the general one, so a draw that needs
            // the general one starts a step of its own after simple draws, and so does a large simple draw after it.
            && match (*variant, instance_variant) {
                (ImageVariant::General, ImageVariant::General) => true,
                (ImageVariant::General, _) => instance.pixel_area(&self.draw_target) < MIN_SIMPLE_STEP_PIXELS,
                (_, other) => other != ImageVariant::General,
            }
        {
            *clipped |= clip != 0;
            *variant = (*variant).max(instance_variant);
            instances.end = index + 1;
            return;
        }
        self.steps.push(Step::Images {
            pipeline,
            bind_group: bind_group.clone(),
            clipped: clip != 0,
            variant: instance_variant,
            instances: index..index + 1,
        });
    }

    /// Adds the quads of a path coverage. The solid quads need no coverage bytes. The other quads get their columns
    /// of coverage bytes copied into the alpha textures, and a quad that does not fit into the rest of a texture is
    /// cut at a column. If the bytes of all visible quads do not fit, the coverage is not drawn.
    fn add_coverage(&mut self, coverage: &Coverage, paint: Paint<'a>, opacity: f32, blend_mode: BlendMode) {
        let keeps_destination = blend::keeps_destination_under_transparent(blend_mode);
        if clamped_opacity(opacity) <= 0.0 && keeps_destination {
            return;
        }
        let clip = coverage.clip();
        let target_rect = |quad: &CoverageQuad| {
            let x = i32::try_from(i64::from(clip.x) + i64::from(quad.x)).ok()?;
            let y = i32::try_from(i64::from(clip.y) + i64::from(quad.y)).ok()?;
            Some(IntRect::new(x, y, i32::from(quad.width), i32::from(quad.height)))
        };
        let needed: usize = coverage
            .quads()
            .filter(|quad| quad.alpha_column.is_some() && target_rect(quad).is_some_and(|rect| self.is_visible(rect)))
            .map(|quad| usize::from(quad.width) * 4)
            .sum();
        if needed > self.free_alpha_bytes() {
            self.dropped_draws += 1;
            return;
        }
        let Some((color, paint)) = self.paint(paint, opacity) else {
            return;
        };
        if color[3] <= 0.0 && keeps_destination {
            return;
        }
        let route = if blend_mode == BlendMode::SourceOver {
            // The quads of a pattern go to a pipeline of their own.
            (paint & instance::PATTERN_PAINT != 0).then_some((Output::SourceOver, None))
        } else {
            let Some(output) = self.rare_output(blend_mode, || shadow::coverage_bounds(coverage)) else {
                return;
            };
            Some(output)
        };
        for quad in coverage.quads() {
            let Some(rect) = target_rect(&quad) else {
                continue;
            };
            let Some(inside) = self.place_in_scissor(rect) else {
                continue;
            };
            let Some(column) = quad.alpha_column else {
                self.push_any_quad(route, (rect, QuadKind::Solid, 0, inside), color, paint, None, None);
                continue;
            };
            let start = column as usize * 4;
            let Some(mut bytes) = coverage.alphas().get(start..start + usize::from(quad.width) * 4) else {
                continue;
            };
            let mut x = rect.x;
            while let Some((texture, first_column, columns)) = self.append_alpha_columns(bytes) {
                let part = IntRect::new(x, rect.y, columns as i32, rect.height);
                let quad = (part, QuadKind::AlphaColumns, first_column, inside);
                self.push_any_quad(route, quad, color, paint, Some(texture), None);
                x += columns as i32;
                bytes = &bytes[columns * 4..];
            }
        }
    }

    /// Adds a quad of whole pixels, with the rect, kind and source of `QuadInstance::new()`, and whether it lies inside
    /// the scissor rect: with source-over blending as a fill, see primitives.wgsl, or to the quad pipeline in a long
    /// run, or with `route` from `rare_output()`.
    fn push_any_quad(
        &mut self,
        route: Option<(Output, Option<u32>)>,
        (rect, kind, source, inside): (IntRect, QuadKind, u32, bool),
        color: [f32; 4],
        paint: u32,
        alpha_texture: Option<u32>,
        mask: Option<&'a Texture>,
    ) {
        let target = &self.draw_target;
        let lcd = kind == QuadKind::LcdMask;
        match route {
            None if self.quads_in_long_run => {
                if let Some(quad) = QuadInstance::new(rect, kind, source, color, paint, target, inside) {
                    self.push_long_run_quad(&quad, alpha_texture, mask, lcd);
                }
            }
            None => {
                if let Some(instance) = instance::quad(rect, kind, source, color, paint, target, inside) {
                    self.quad_count += 1;
                    let quad_textures = (alpha_texture, mask);
                    let pipeline = if lcd {
                        Pipeline::FillLcd
                    } else {
                        Pipeline::FillSourceOver
                    };
                    self.push_draw(pipeline, None, quad_textures, &instance, false, false);
                }
            }
            Some((output, header)) => {
                if let Some(quad) = QuadInstance::new(rect, kind, source, color, paint, target, inside) {
                    // The image of a pattern takes the place of the mask.
                    let (program, mask) = if paint & instance::PATTERN_PAINT != 0 {
                        (Program::PatternQuads, self.pattern)
                    } else {
                        (Program::Quads, mask)
                    };
                    let source = RareSource::Quads { alpha_texture, mask };
                    self.push_rare(program, output, source, header, RareInstance::Quad(&quad), false);
                }
            }
        }
    }

    /// Adds a quad of a long run to the quad pipeline with source-over, see `LONG_QUAD_RUN`, or to that of LCD masks
    /// for the quad of an LCD mask: to the last step if that step uses that pipeline, binds textures that the quad can
    /// read, see `RareSource::join()`, and if the quad goes into the same buffer. A small quad with source-over takes
    /// the pipeline of LCD masks after a step of that pipeline, see `LCD_JOIN_PIXELS`.
    fn push_long_run_quad(
        &mut self,
        quad: &QuadInstance,
        alpha_texture: Option<u32>,
        mask: Option<&'a Texture>,
        lcd: bool,
    ) {
        self.emit_state(false);
        let clip = self.clip_value();
        let index = self.quads.len() as u32;
        self.quads.push(*quad);
        let program = LONG_QUAD_RUN_PIPELINE.program;
        let pipeline = (program, if lcd { Output::Lcd } else { Output::SourceOver });
        let source = RareSource::Quads { alpha_texture, mask };
        if !(index as usize).is_multiple_of(QUADS_PER_BUFFER)
            && let Some(Step::Rare {
                pipeline: last_pipeline,
                source: last_source,
                clipped,
                instances,
            }) = self.steps.last_mut()
            && (*last_pipeline == pipeline
                || (!lcd
                    && *last_pipeline == (program, Output::Lcd)
                    && quad.pixel_area(&self.draw_target) <= LCD_JOIN_PIXELS))
            && instances.end == index
            && last_source.join(&source)
        {
            *clipped |= clip != 0;
            instances.end = index + 1;
            return;
        }
        let pipeline = if !lcd && quad.pixel_area(&self.draw_target) <= LCD_JOIN_PIXELS && self.follows_lcd_step() {
            (program, Output::Lcd)
        } else {
            pipeline
        };
        self.steps.push(Step::Rare {
            pipeline,
            source,
            clipped: clip != 0,
            instances: index..index + 1,
        });
    }

    /// How the draws of a blend mode that the pipelines made at start do not cover go into `Step::Rare`: the output of
    /// their pipeline, and for a draw that reads the destination, the first texel of its header in the data texture.
    /// `bounds` gives the target pixels that the draw can touch. Returns None if the draw draws nothing.
    fn rare_output(
        &mut self,
        mode: BlendMode,
        bounds: impl FnOnce() -> Option<Edges>,
    ) -> Option<(Output, Option<u32>)> {
        // Over transparent pixels, a blend mode of the colors gives the source, as source-over does.
        if blend::is_source_over_on_transparent(mode)
            && let Some([steps, instances, quads, images, shadows]) = self.transparent_from
            && self.instances.len() == instances
            && self.quads.len() == quads
            && self.images.len() == images
            && self.shadow_instances.len() == shadows
            && self
                .steps
                .get(steps..)
                .is_some_and(|steps| steps.iter().all(|step| matches!(step, Step::Scissor(_))))
        {
            return Some((Output::SourceOver, None));
        }
        match blend::route(mode) {
            Route::Fixed(output) => Some((output, None)),
            Route::Common | Route::ReadsDestination => {
                let header = self.read_destination(bounds(), mode)?;
                Some((Output::ReadsDestination, Some(header)))
            }
        }
    }

    /// Plans the copy of the pixels that a draw that reads the destination can touch, inside the scissor rect, and adds
    /// the header of the draw to the data texture, see blend.wgsl. Returns the first texel of the header, or None if
    /// the draw draws nothing.
    fn read_destination(&mut self, bounds: Option<Edges>, mode: BlendMode) -> Option<u32> {
        // The draw only reads the pixels of the part of the target that the texture holds.
        let region =
            shadow::intersect(bounds?, self.scissor_edges()).and_then(|region| shadow::intersect(region, self.part))?;
        if !self.target_copyable || self.gradient_texels.len() + 2 > self.gradient_capacity {
            self.dropped_draws += 1;
            return None;
        }
        // The draw joins the break of the draw before if no other draw came between them.
        let after_last_read = self
            .steps
            .get(self.destination.steps_after_last_read..)
            .unwrap_or_default();
        let joins = after_last_read.iter().all(|step| matches!(step, Step::Scissor(_)));
        let Some((place, starts_break)) = self.destination.place(
            region,
            joins,
            (self.space[2] - self.space[0]) as u32,
            self.max_texture_side,
        ) else {
            self.dropped_draws += 1;
            return None;
        };
        if starts_break {
            self.steps
                .push(Step::CopyDestination(self.destination.breaks.len() - 1));
        }
        let header = self.gradient_texels.len() as u32;
        self.gradient_texels.push([
            mode as u32 as f32,
            (i64::from(place.0) - region[0]) as f32,
            (i64::from(place.1) - region[1]) as f32,
            self.clip_value() as f32,
        ]);
        // The region is inside the target, so its edges are whole numbers that floats hold exactly.
        self.gradient_texels.push(region.map(|edge| edge as f32));
        Some(header)
    }

    /// The premultiplied color of a glyph mask with its opacity. The glyphs of a run share their color, so the last one
    /// is kept.
    #[inline]
    fn mask_color(&mut self, color: Color, opacity: f32) -> [f32; 4] {
        let (last_color, last_opacity, premultiplied) = &mut self.last_mask_color;
        if *last_color != color || *last_opacity != opacity.to_bits() {
            *last_color = color;
            *last_opacity = opacity.to_bits();
            *premultiplied = premultiplied_with_opacity(color, opacity);
        }
        *premultiplied
    }

    /// The value of the current clip in the instances, see clip.wgsl: 0 for no clip.
    fn clip_value(&self) -> u32 {
        self.draw_target.clip
    }

    /// Adds the instance to the last step if that step is a `Step::Rare` of the same pipeline and source that ends just
    /// before it in the same instance buffer. `header` is the first texel of the header of a draw that reads the
    /// destination, which its instance holds in place of its clip. Draws that read the copies of one break touch no
    /// pixel in common, so they can share a draw call.
    fn push_rare(
        &mut self,
        program: Program,
        output: Output,
        source: RareSource<'a>,
        header: Option<u32>,
        instance: RareInstance<'_>,
        needs_scissor: bool,
    ) {
        self.emit_state(needs_scissor);
        let clip = header.unwrap_or_else(|| self.clip_value());
        let clipped = self.clip_value() != 0;
        let (index, per_buffer) = match instance {
            RareInstance::Shape(instance) => {
                self.instances.push(*instance);
                let index = self.instances.len() - 1;
                self.instances[index].set_draw_clip(clip);
                (index, INSTANCES_PER_BUFFER)
            }
            RareInstance::Quad(quad) => {
                self.quads.push(*quad);
                let index = self.quads.len() - 1;
                self.quads[index].set_draw_clip(clip);
                (index, QUADS_PER_BUFFER)
            }
            RareInstance::Image(image) => {
                self.images.push(*image);
                let index = self.images.len() - 1;
                self.images[index].set_draw_clip(clip);
                (index, IMAGES_PER_BUFFER)
            }
        };
        let index = index as u32;
        let starts_buffer = (index as usize).is_multiple_of(per_buffer);
        let merged = !starts_buffer
            && match self.steps.last_mut() {
                Some(Step::Rare {
                    pipeline,
                    source: last_source,
                    clipped: last_clipped,
                    instances,
                }) if *pipeline == (program, output) && instances.end == index => {
                    let joins = last_source.join(&source);
                    if joins {
                        *last_clipped |= clipped;
                        instances.end = index + 1;
                    }
                    joins
                }
                _ => false,
            };
        if !merged {
            self.steps.push(Step::Rare {
                pipeline: (program, output),
                source,
                clipped,
                instances: index..index + 1,
            });
        }
        if header.is_some() {
            self.destination.steps_after_last_read = self.steps.len();
        }
    }

    /// Returns the premultiplied color of an instance and its paint: 0 for a solid color, or the first texel of a
    /// gradient plus 1. Returns None if nothing is drawn, as for a gradient whose data does not fit. The common case,
    /// a color, is inlined into the fills.
    #[inline(always)]
    fn paint(&mut self, paint: Paint<'a>, opacity: f32) -> Option<([f32; 4], u32)> {
        match paint {
            Paint::Color(color) => Some((premultiplied_with_opacity(color, opacity), 0)),
            Paint::Gradient(gradient) => self.gradient_paint(gradient, opacity),
            Paint::Pattern(pattern) => self.pattern_paint(pattern, opacity),
        }
    }

    #[inline(never)]
    fn gradient_paint(&mut self, gradient: &'a Gradient, opacity: f32) -> Option<([f32; 4], u32)> {
        match gradient.prepared() {
            Prepared::Nothing => None,
            Prepared::Solid(color) => Some((color.map(|channel| channel * clamped_opacity(opacity)), 0)),
            Prepared::Texels(texels) => {
                let header = self.gradient_header(gradient, texels)?;
                Some(([clamped_opacity(opacity); 4], header + 1))
            }
        }
    }

    /// The first texel of the data of the conversion of a texture in the data of the list. The data of a texture is
    /// added once. Returns None if it does not fit.
    fn conversion_header(&mut self, state: &Arc<TextureState>, conversion: &[[f32; 4]]) -> Option<u32> {
        let key = Arc::as_ptr(state).addr();
        if let Some(header) = self.conversion_headers.get(&key) {
            return Some(*header);
        }
        if self.gradient_texels.len() + conversion.len() > self.gradient_capacity {
            self.dropped_draws += 1;
            return None;
        }
        let header = self.gradient_texels.len() as u32;
        self.gradient_texels.extend_from_slice(conversion);
        self.conversion_headers.insert(key, header);
        Some(header)
    }

    /// The first texel of the gradient in the gradient data of the list. A gradient is added once. Returns None if
    /// its data does not fit.
    fn gradient_header(&mut self, gradient: &'a Gradient, texels: &[[f32; 4]]) -> Option<u32> {
        let key = std::ptr::from_ref(gradient).addr();
        if let Some(header) = self.gradient_headers.get(&key) {
            return Some(*header);
        }
        if self.gradient_texels.len() + texels.len() > self.gradient_capacity {
            self.dropped_draws += 1;
            return None;
        }
        let header = self.gradient_texels.len() as u32;
        self.gradient_texels.extend_from_slice(texels);
        self.gradient_headers.insert(key, header);
        Some(header)
    }

    /// The coverage bytes that still fit into the alpha textures of the list.
    fn free_alpha_bytes(&self) -> usize {
        let used_in_current = match self.used_alpha_textures {
            0 => 0,
            used => self.alpha_bytes[used - 1].len(),
        };
        let textures_left = MAX_ALPHA_TEXTURES - self.used_alpha_textures.max(1);
        self.alpha_texture_capacity - used_in_current + textures_left * self.alpha_texture_capacity
    }

    /// Appends as many whole columns of 4 bytes as fit into the current alpha texture, after starting a new one if
    /// it is full. Returns the texture, the first column in it and the number of columns, or None if no bytes are
    /// left or no texture is left.
    fn append_alpha_columns(&mut self, bytes: &[u8]) -> Option<(u32, u32, usize)> {
        let columns = bytes.len() / 4;
        if columns == 0 {
            return None;
        }
        loop {
            if let Some(current) = self.used_alpha_textures.checked_sub(1) {
                let page = &mut self.alpha_bytes[current];
                let free_columns = (self.alpha_texture_capacity - page.len()) / 4;
                if free_columns > 0 {
                    let count = free_columns.min(columns);
                    let first_column = (page.len() / 4) as u32;
                    page.extend_from_slice(&bytes[..count * 4]);
                    self.first_alpha_texture.get_or_insert(current);
                    return Some((current as u32, first_column, count));
                }
            }
            if self.used_alpha_textures == MAX_ALPHA_TEXTURES {
                return None;
            }
            if self.alpha_bytes.len() == self.used_alpha_textures {
                self.alpha_bytes.push(Vec::new());
            }
            self.alpha_bytes[self.used_alpha_textures].clear();
            self.used_alpha_textures += 1;
        }
    }

    /// Where a rect of target pixels lies against the scissor rect: None if it has no pixel inside it, or else whether
    /// it lies wholly inside, so that its quad needs no cut. This decides per quad, from its own rect, which is cheaper
    /// than the cut.
    #[inline]
    fn place_in_scissor(&self, rect: IntRect) -> Option<bool> {
        let [scissor_left, scissor_top, scissor_right, scissor_bottom] = self.scissor;
        let (left, top) = (i64::from(rect.x), i64::from(rect.y));
        let (right, bottom) = (left + i64::from(rect.width), top + i64::from(rect.height));
        if left >= scissor_right || right <= scissor_left || top >= scissor_bottom || bottom <= scissor_top {
            return None;
        }
        Some(left >= scissor_left && top >= scissor_top && right <= scissor_right && bottom <= scissor_bottom)
    }

    /// Returns true if the rect has pixels inside the scissor rect.
    fn is_visible(&self, rect: IntRect) -> bool {
        let [scissor_left, scissor_top, scissor_right, scissor_bottom] = self.scissor;
        let (left, top) = (i64::from(rect.x), i64::from(rect.y));
        let (right, bottom) = (left + i64::from(rect.width), top + i64::from(rect.height));
        left < scissor_right && right > scissor_left && top < scissor_bottom && bottom > scissor_top
    }

    /// Adds the instance to the last draw step if that step uses the same pipeline and texture, and the same alpha and
    /// mask textures of quads, or none where the instance or the step needs none, and if the instance comes right after
    /// the step in the same instance buffer: the shapes of new regions of the cache of shadows go into the same array.
    /// Always inlined, so that the fills and texture draws, which have no textures of quads, skip their checks.
    #[inline(always)]
    fn push_draw(
        &mut self,
        pipeline: Pipeline,
        texture: Option<&'a Texture>,
        (alpha_texture, mask): (Option<u32>, Option<&'a Texture>),
        instance: &Instance,
        needs_scissor: bool,
        ring: bool,
    ) {
        self.emit_state(needs_scissor);
        let clip = instance.draw_clip();
        let index = self.instances.len() as u32;
        self.instances.push(*instance);
        let starts_buffer = (index as usize).is_multiple_of(INSTANCES_PER_BUFFER);
        if !starts_buffer
            && let Some(Step::Draw {
                pipeline: last_pipeline,
                texture: last_texture,
                alpha_texture: last_alpha_texture,
                mask: last_mask,
                clipped,
                rings,
                instances,
            }) = self.steps.last_mut()
            && (*last_pipeline == pipeline
                || (*last_pipeline == Pipeline::FillLcd
                    && pipeline == Pipeline::FillSourceOver
                    && instance.pixel_area(&self.draw_target) <= LCD_JOIN_PIXELS))
            && instances.end == index
            && last_texture.map(std::ptr::from_ref) == texture.map(std::ptr::from_ref)
            && (alpha_texture.is_none() || last_alpha_texture.is_none() || *last_alpha_texture == alpha_texture)
            && (mask.is_none()
                || last_mask.is_none()
                || last_mask.map(std::ptr::from_ref) == mask.map(std::ptr::from_ref))
        {
            *last_alpha_texture = last_alpha_texture.or(alpha_texture);
            *last_mask = last_mask.or(mask);
            *clipped |= clip != 0;
            *rings |= ring;
            instances.end = index + 1;
            return;
        }
        // A small fill with source-over after a step of LCD masks takes their pipeline, which blends it as source-over,
        // so that the pass changes no pipeline, see lcd.wgsl and LCD_JOIN_PIXELS.
        let pipeline = if pipeline == Pipeline::FillSourceOver
            && instance.pixel_area(&self.draw_target) <= LCD_JOIN_PIXELS
            && self.follows_lcd_step()
        {
            Pipeline::FillLcd
        } else {
            pipeline
        };
        self.steps.push(Step::Draw {
            pipeline,
            texture,
            alpha_texture,
            mask,
            clipped: clip != 0,
            rings: ring,
            instances: index..index + 1,
        });
    }

    /// True if the last step other than a change of the scissor rect uses a pipeline of LCD masks. Not inlined, as only
    /// new steps ask.
    #[inline(never)]
    fn follows_lcd_step(&self) -> bool {
        let last = self.steps.iter().rev().find(|step| !matches!(step, Step::Scissor(_)));
        match last {
            Some(Step::Draw { pipeline, .. }) => *pipeline == Pipeline::FillLcd,
            Some(Step::Rare {
                pipeline: (_, output), ..
            }) => *output == Output::Lcd,
            _ => false,
        }
    }

    fn push(&mut self, pipeline: Pipeline, texture: Option<&'a Texture>, instance: &Instance, needs_scissor: bool) {
        self.push_draw(pipeline, texture, (None, None), instance, needs_scissor, false);
    }

    /// `bounds` gives the target pixels that the fill can touch. `ring` tells that the fill is a ring, see
    /// `add_ring()`.
    fn push_fill(
        &mut self,
        fitted: &Fitted<Instance>,
        blend_mode: BlendMode,
        (antialias, ring): (bool, bool),
        bounds: impl FnOnce() -> Option<Edges>,
    ) {
        let (instance, needs_scissor) = (&fitted.instance, fitted.needs_scissor);
        if instance.has_pattern() && blend_mode != BlendMode::Clear {
            self.push_pattern_fill(fitted, blend_mode, bounds);
            return;
        }
        let push = |batches: &mut Self, pipeline, instance: &Instance| {
            batches.push_draw(pipeline, None, (None, None), instance, needs_scissor, ring);
        };
        match (blend_mode, antialias || self.is_clipped()) {
            (BlendMode::SourceOver, _) => push(self, Pipeline::FillSourceOver, instance),
            (BlendMode::Source, false) => push(self, Pipeline::FillReplace, instance),
            (BlendMode::Source, true) => {
                // The result is source * coverage + destination * (1 - coverage). Fixed function blending cannot
                // scale the destination by the coverage while it adds the source, so this takes two quads. Each
                // pair gets its own steps, because a batch of such pairs is only right if the quads do not overlap.
                push(self, Pipeline::FillErase, &instance.with_white_color());
                push(self, Pipeline::FillAdd, instance);
            }
            // out = destination * (1 - coverage).
            (BlendMode::Clear, _) => push(self, Pipeline::FillErase, &instance.with_white_color()),
            (mode, _) => {
                if let Some((output, header)) = self.rare_output(mode, bounds) {
                    let instance = RareInstance::Shape(instance);
                    let source = RareSource::Gradients;
                    self.push_rare(Program::Fill, output, source, header, instance, needs_scissor);
                }
            }
        }
    }

    /// Adds an antialiased fill with source-over in parts, see `instance::fill_parts()`, if its transform only scales and
    /// translates and its rect covers at least `instance::MIN_PARTS_PIXELS`. Returns false if it did not. Not inlined,
    /// so that the loop of plan(), into which add() is inlined, stays small.
    #[inline(never)]
    fn push_fill_parts(
        &mut self,
        ((rect, radii), transform): (shadow::ClampedRoundedRect, &Transform),
        (color, paint): ([f32; 4], u32),
        blend_mode: BlendMode,
    ) -> bool {
        let m = &transform.elements;
        let scales = m[0][1] == 0.0 && m[1][0] == 0.0 && m[3] == [0.0, 0.0, 0.0, 1.0];
        let pixels = (rect.width * m[0][0] * rect.height * m[1][1]).abs();
        if blend_mode != BlendMode::SourceOver
            || paint & instance::PATTERN_PAINT != 0
            || !scales
            || pixels.is_nan()
            || pixels < instance::MIN_PARTS_PIXELS
        {
            return false;
        }
        let (radii_x, radii_y) = radii.unwrap_or_default();
        let Some(holes) = clip::covered_pixels(rect, radii_x, radii_y, transform) else {
            return false;
        };
        if !instance::holes_worth_parts(&holes) {
            return false;
        }
        let target = self.draw_target;
        for part in instance::fill_parts(rect, radii, transform, (color, paint), holes, &target)
            .iter()
            .flatten()
        {
            self.push_fill(part, blend_mode, (true, false), || None);
        }
        true
    }

    /// Adds a ring: the outer rounded rect under the current clip with the inner rounded rect as one more shape that
    /// subtracts. Where that clip would be analytic and the paint is a color, the shader of the fill computes the clip
    /// of the inner rounded rect itself, see primitives.wgsl, so the ring needs no clip of its own and joins the batch
    /// of the fills around it. Otherwise the list plans that clip, which takes a mask, as a caller that sets it would.
    // Not inlined, so that the loop of plan(), into which add() is inlined, stays small.
    #[inline(never)]
    fn add_ring(&mut self, ring: &RoundedRectRing<'a>) {
        let RoundedRectRing {
            outer,
            inner,
            transform,
            paint,
            blend_mode,
        } = *ring;
        let fill = Draw::FillRoundedRect {
            rect: outer.rect,
            radii: outer.radii,
            transform,
            paint,
            blend_mode,
        };
        // A clip element without pixels takes nothing away.
        if inner.rect.is_empty_or_invalid() || outer.rect.is_empty_or_invalid() {
            self.add(&fill);
            return;
        }
        // The fill of a ring takes the place of the paint data for the inner rounded rect. A paint that needs data of its
        // own is drawn under a clip that takes the inner rounded rect away instead.
        let solid = match paint {
            Paint::Color(_) => true,
            Paint::Gradient(gradient) => !matches!(gradient.prepared(), Prepared::Texels(_)),
            Paint::Pattern(_) => false,
        };
        if !solid {
            self.add_under_cutout(&fill, inner, transform);
            return;
        }
        let Some((color, _)) = self.paint(paint, 1.0) else {
            return;
        };
        if self.gradient_texels.len() + 3 > self.gradient_capacity {
            self.dropped_draws += 1;
            return;
        }
        // The data of the inner rounded rect, as a clip holds it for a rounded rect.
        let first = self.gradient_texels.len() as u32;
        let (radii_x, radii_y) = instance::clamped_radii(inner.radii, inner.rect).unwrap_or_default();
        self.gradient_texels.extend([inner.rect.edges(), radii_x, radii_y]);
        // Only source-over draws the parts of the ring around its holes. The other blend modes keep one quad.
        let holes = (blend_mode == BlendMode::SourceOver)
            .then(|| clip::covered_pixels(inner.rect, radii_x, radii_y, &transform))
            .flatten();
        let radii = instance::clamped_radii(outer.radii, outer.rect);
        let target = self.draw_target;
        let space = self.space;
        for fitted in instance::ring(outer.rect, radii, &transform, color, first, holes, &target)
            .iter()
            .flatten()
        {
            let bounds = || shadow::pixel_bounds(outer.rect, &transform, space);
            self.push_fill(fitted, blend_mode, (true, true), bounds);
        }
    }

    /// Moves out each side of a rect of an antialiased draw that lies at or past the same side of a rounded rect that
    /// the clip intersects with under the same transform, or of `own`, a rounded rect that limits the draw itself, by 2
    /// pixels. Past that side the clip leaves nothing, so the draw covers the same pixels, but where the two edges lie
    /// on each other, only the edge of the clip gives coverage: the coverages of the draw and of the clip multiply,
    /// which would give c squared for a pixel of coverage c that both edges cross. A side up to 1/512 of a pixel inside
    /// counts as on the side. Not under a transform with perspective.
    #[inline(never)]
    fn widened_under_clip(&self, rect: Rect, transform: &Transform, own: Option<&RoundedRect>) -> Rect {
        let mut edges = rect.edges();
        if let Some(index) = self.clip {
            let sides = &self.clips[index].sides;
            for side in &self.clip_sides[sides.start as usize..sides.end as usize] {
                if side.transform == *transform {
                    side.widen(&mut edges);
                }
            }
        }
        let own = own.and_then(|rounded| {
            ClipSide::of(&ClipElement {
                shape: ClipShape::RoundedRect {
                    rect: rounded.rect,
                    radii: rounded.radii,
                    transform: *transform,
                },
                mode: ClipMode::Intersect,
            })
        });
        if let Some(side) = own {
            side.widen(&mut edges);
        }
        Rect::new(edges[0], edges[1], edges[2] - edges[0], edges[3] - edges[1])
    }

    /// Returns true if a rounded rect that the current clip intersects with is this rounded rect, under the same
    /// transform.
    #[inline(never)]
    fn clip_repeats(&self, rect: Rect, radii: Option<([f32; 4], [f32; 4])>, transform: &Transform) -> bool {
        let Some(index) = self.clip else {
            return false;
        };
        let edges = rect.edges();
        let (radii_x, radii_y) = radii.unwrap_or_default();
        let sides = &self.clips[index].sides;
        self.clip_sides[sides.start as usize..sides.end as usize]
            .iter()
            .any(|side| {
                let close = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(a, b)| (a - b).abs() <= side.near);
                side.transform == *transform
                    && close(&edges, &side.edges)
                    && close(&radii_x, &side.radii.0)
                    && close(&radii_y, &side.radii.1)
            })
    }

    /// Adds the draw under the current clip with the inner rounded rect of a ring as one more element that subtracts.
    fn add_under_cutout(&mut self, fill: &Draw<'a>, inner: RoundedRect, transform: Transform) {
        let current = self.clip;
        let elements = current.map_or(&[][..], |index| self.clips[index].elements);
        let cutout = ClipElement {
            shape: ClipShape::RoundedRect {
                rect: inner.rect,
                radii: inner.radii,
                transform,
            },
            mode: ClipMode::Difference,
        };
        let planned = clip::plan(elements.iter().copied().chain([cutout]), self.space);
        self.clip = Some(self.add_clip(&[], planned));
        self.update_scissor();
        self.add(fill);
        self.clip = current;
        self.update_scissor();
    }

    /// Adds the instance to the last step if that step draws from the same texture through the same mask, and if the
    /// instance goes into the same instance buffer.
    fn push_masked(&mut self, texture: &'a Texture, mask: &'a Texture, instance: &Instance, needs_scissor: bool) {
        self.emit_state(needs_scissor);
        let clip = instance.draw_clip();
        let index = self.instances.len() as u32;
        self.instances.push(*instance);
        let starts_buffer = (index as usize).is_multiple_of(INSTANCES_PER_BUFFER);
        if !starts_buffer
            && let Some(Step::MaskedTextures {
                texture: last_texture,
                mask: last_mask,
                clipped,
                instances,
            }) = self.steps.last_mut()
            && std::ptr::eq(*last_texture, texture)
            && std::ptr::eq(*last_mask, mask)
            && instances.end == index
        {
            *clipped |= clip != 0;
            instances.end = index + 1;
            return;
        }
        self.steps.push(Step::MaskedTextures {
            texture,
            mask,
            clipped: clip != 0,
            instances: index..index + 1,
        });
    }

    /// Makes a clip the current one. The first time that the list sets a clip, this plans it and adds its data to the
    /// data texture.
    fn set_clip(&mut self, clip: Option<&'a Clip<'a>>) {
        self.clip = clip.map(|clip| {
            let key = std::ptr::from_ref(clip).addr();
            if let Some(index) = self.clip_indices.get(&key) {
                return *index;
            }
            let index = self.add_clip(clip.elements, clip::plan(clip.elements.iter().copied(), self.space));
            self.clip_indices.insert(key, index);
            index
        });
        self.clip_has_sides = self.clip.is_some_and(|index| !self.clips[index].sides.is_empty());
        self.update_scissor();
    }

    /// Adds a planned clip and its data to the list. Returns its index.
    fn add_clip(&mut self, elements: &'a [ClipElement<'a>], mut planned: PlannedClip<'a>) -> usize {
        let mut header = None;
        let mut value = 0;
        if planned.mechanism != Mechanism::Scissor {
            if self.gradient_texels.len() + planned.texels.len() <= self.gradient_capacity {
                let first = self.gradient_texels.len() as u32;
                self.gradient_texels.extend_from_slice(&planned.texels);
                header = Some(first);
                value = first + 1;
            } else {
                // The data does not fit, so the clip leaves nothing to draw.
                planned.bounds = None;
                self.dropped_draws += 1;
            }
        }
        let first = self.clip_sides.len() as u32;
        if planned.mechanism != Mechanism::Scissor {
            self.clip_sides.extend(elements.iter().filter_map(ClipSide::of));
        }
        let sides = first..self.clip_sides.len() as u32;
        self.clips.push(ListClip {
            elements,
            planned,
            header,
            value,
            used: None,
            page: None,
            sides,
        });
        self.clips.len() - 1
    }

    /// Sets the rect that the draws can touch: the scissor rect within the bounds of the clip.
    fn update_scissor(&mut self) {
        self.state_changed = true;
        let clip_bounds = match self.clip {
            Some(index) => self.clips[index].planned.bounds,
            None => Some(self.space),
        };
        self.scissor = clip_bounds
            .and_then(|bounds| shadow::intersect(self.requested_scissor, bounds))
            .unwrap_or([0; 4]);
        // Draws under an empty scissor rect are skipped, so the empty rect never reaches the GPU. So are draws under a
        // scissor rect outside the part of the target that the texture holds, see `Renderer::render_part()`.
        self.scissor_is_empty = shadow::intersect(self.scissor_edges(), self.part).is_none();
        self.update_draw_target();
    }

    /// True if the coverage of the current clip can be below 1 inside the scissor rect.
    fn is_clipped(&self) -> bool {
        self.clip_value() != 0
    }

    /// Readies the steps for the next draw. Most draws are cut to their scissor rect, see `Projection::cut()`, so they
    /// only need a scissor rect of the GPU that holds theirs, and a change of the scissor rect does not end a batch. A
    /// draw that `needs_scissor` gets its scissor rect on the GPU. A mask must cover all pixels that the draws under
    /// its clip can touch. Only the first draw after a change of the scissor rect or the clip does work here, and the
    /// draws that need the scissor rect.
    #[inline]
    fn emit_state(&mut self, needs_scissor: bool) {
        if self.state_changed || needs_scissor {
            self.emit_changed_state(needs_scissor);
        }
    }

    fn emit_changed_state(&mut self, needs_scissor: bool) {
        if self.state_changed {
            self.state_changed = false;
            if let Some(index) = self.clip
                && self.clips[index].planned.mechanism == Mechanism::Mask
            {
                let drawn = self.scissor_edges();
                let used = &mut self.clips[index].used;
                *used = Some(used.map_or(drawn, |used| union(used, drawn)));
            }
        }
        let (scissor, emitted) = (self.scissor, self.emitted_scissor);
        let holds_scissor = emitted[0] <= scissor[0]
            && emitted[1] <= scissor[1]
            && scissor[2] <= emitted[2]
            && scissor[3] <= emitted[3];
        let wanted = match (needs_scissor, holds_scissor) {
            (true, _) => self.scissor,
            (false, true) => return,
            (false, false) => self.space,
        };
        if self.emitted_scissor != wanted {
            self.steps.push(Step::Scissor(wanted));
            self.emitted_scissor = wanted;
            self.update_draw_target();
        }
    }

    /// Places the regions of the masks of the clips into pages, writes into the data of each clip where its region is,
    /// and records the draws that make the masks: first the shapes of the clip, then each path multiplies the region
    /// by its coverage. A clip whose region or coverage bytes do not fit leaves nothing to draw.
    fn place_clips(&mut self, resources: &mut ShadowResources<'_>) -> Vec<ClipPage> {
        // The regions, from the highest to the lowest, as for shadows.
        let mut requests: Vec<(usize, Edges)> = self
            .clips
            .iter()
            .enumerate()
            .filter_map(|(index, clip)| {
                let region = shadow::intersect(clip.used?, clip.planned.bounds?)?;
                // The draws under the clip only touch the part of the target that the texture holds.
                Some((index, shadow::intersect(region, self.part)?))
            })
            .collect();
        requests.sort_by_key(|(_, region)| {
            (
                std::cmp::Reverse(region[3] - region[1]),
                std::cmp::Reverse(region[2] - region[0]),
            )
        });
        let area: u64 = requests
            .iter()
            .map(|(_, region)| ((region[2] - region[0]) * (region[3] - region[1])) as u64)
            .sum();
        let widest = requests
            .iter()
            .map(|(_, region)| region[2] - region[0])
            .max()
            .unwrap_or(1) as u32;
        let width = blur::pool_side((area as f64 * 1.2).sqrt().ceil() as u32)
            .max(blur::pool_side(widest))
            .min(self.max_region_side);
        let mut shelves: Vec<Shelves> = Vec::new();
        let mut places = Vec::new();
        let mut placed_texels = 0;
        for (index, region) in requests {
            let (region_width, region_height) = ((region[2] - region[0]) as u32, (region[3] - region[1]) as u32);
            placed_texels += u64::from(region_width) * u64::from(region_height);
            let needed: usize = self.clips[index]
                .planned
                .coverages
                .iter()
                .flat_map(|(coverage, _)| alpha_quads_in(coverage, region))
                .map(|quad| usize::from(quad.width) * 4)
                .sum();
            let mut placed = None;
            if placed_texels <= MAX_CLIP_MASK_TEXELS && needed <= self.free_alpha_bytes() {
                placed = shelves
                    .iter_mut()
                    .enumerate()
                    .find_map(|(page, shelves)| Some((page, shelves.allocate(region_width, region_height)?)));
                if placed.is_none() && shelves.len() < MAX_CLIP_PAGES {
                    shelves.push(Shelves::new(width, self.max_region_side));
                    let page = shelves.len() - 1;
                    placed = shelves[page]
                        .allocate(region_width, region_height)
                        .map(|corner| (page, corner));
                }
            }
            let Some(header) = self.clips[index].header else {
                continue;
            };
            match placed {
                Some((page, (x, y))) => {
                    let offset = (x as i32 - region[0] as i32, y as i32 - region[1] as i32);
                    let shapes = self.gradient_texels[header as usize][1];
                    self.gradient_texels[header as usize] = clip::mask_header(shapes, page, offset);
                    self.clips[index].page = Some(page);
                    places.push((index, page, region, offset));
                }
                None => {
                    self.gradient_texels[header as usize] = clip::NOTHING_HEADER;
                    self.dropped_draws += 1;
                }
            }
        }

        let mut pages: Vec<ClipPage> = shelves
            .iter()
            .map(|shelves| {
                let height = blur::pool_side(shelves.used_height()).min(self.max_region_side);
                ClipPage {
                    texture: resources.pool.acquire(
                        resources.device,
                        resources.texture_layout,
                        resources.sampler,
                        BlurFormat::Mask,
                        width,
                        height,
                    ),
                    steps: Vec::new(),
                }
            })
            .collect();
        let place_of = |region: Edges, offset: (i32, i32)| {
            IntRect::new(
                region[0] as i32 + offset.0,
                region[1] as i32 + offset.1,
                (region[2] - region[0]) as i32,
                (region[3] - region[1]) as i32,
            )
        };
        // The shapes of each clip write every texel of its region first, so the regions need no clear of their own.
        // The regions do not overlap, so their quads need no scissor rect and batch.
        for &(index, page, region, offset) in &places {
            let header = self.clips[index].header.unwrap_or(0);
            let shapes = QuadInstance::new(
                place_of(region, offset),
                QuadKind::Solid,
                header,
                [1.0; 4],
                0,
                &Target::whole(pages[page].texture.size()),
                false,
            );
            let mut steps = std::mem::take(&mut pages[page].steps);
            self.push_mask_quad(&mut steps, MaskQuads::ClipShapes, shapes, None, None);
            pages[page].steps = steps;
        }
        // Then each path multiplies the region by its coverage, inside the region.
        let mut uncovered = Vec::new();
        for (index, page, region, offset) in places {
            let coverages = self.clips[index].planned.coverages.clone();
            if coverages.is_empty() {
                continue;
            }
            let page_size = pages[page].texture.size();
            let place = place_of(region, offset);
            let mut steps = std::mem::take(&mut pages[page].steps);
            steps.push(MaskStep::Scissor(place));
            for (coverage, mode) in coverages {
                let pipeline = match mode {
                    ClipMode::Intersect => MaskQuads::Multiply,
                    ClipMode::Difference => MaskQuads::MultiplyInverse,
                };
                let clip_rect = coverage.clip();
                for quad in coverage.quads() {
                    let rect = IntRect::new(
                        clip_rect.x + i32::from(quad.x) + offset.0,
                        clip_rect.y + i32::from(quad.y) + offset.1,
                        i32::from(quad.width),
                        i32::from(quad.height),
                    );
                    if !overlaps(rect, place) {
                        continue;
                    }
                    let Some(column) = quad.alpha_column else {
                        let instance =
                            QuadInstance::new(rect, QuadKind::Solid, 0, [1.0; 4], 0, &Target::whole(page_size), false);
                        self.push_mask_quad(&mut steps, pipeline, instance, None, None);
                        continue;
                    };
                    let start = column as usize * 4;
                    let Some(mut bytes) = coverage.alphas().get(start..start + usize::from(quad.width) * 4) else {
                        continue;
                    };
                    let mut x = rect.x;
                    while let Some((texture, first_column, columns)) = self.append_alpha_columns(bytes) {
                        let part = IntRect::new(x, rect.y, columns as i32, rect.height);
                        let instance = QuadInstance::new(
                            part,
                            QuadKind::AlphaColumns,
                            first_column,
                            [1.0; 4],
                            0,
                            &Target::whole(page_size),
                            false,
                        );
                        self.push_mask_quad(&mut steps, pipeline, instance, Some(texture), None);
                        x += columns as i32;
                        bytes = &bytes[columns * 4..];
                    }
                }
                // Outside the coverage of a path that the clip intersects with, the clip has no coverage.
                if mode == ClipMode::Intersect {
                    uncovered.clear();
                    clip::uncovered_rects(coverage, region, &mut uncovered);
                    for rect in &uncovered {
                        let rect = IntRect::new(rect.x + offset.0, rect.y + offset.1, rect.width, rect.height);
                        let instance =
                            QuadInstance::new(rect, QuadKind::Solid, 0, [0.0; 4], 0, &Target::whole(page_size), false);
                        self.push_mask_quad(&mut steps, pipeline, instance, None, None);
                    }
                }
            }
            pages[page].steps = steps;
        }
        pages
    }

    /// Runs the filter graphs of the list: those of layers first, then those of backdrops, in the order in which the
    /// passes are recorded, so that a backdrop never draws into a texture whose result a layer has yet to give. Fills in
    /// the instances that draw the results. A graph that does not fit draws nothing.
    fn place_filters(
        &mut self,
        resources: &mut ShadowResources<'_>,
        textures: &mut FilterTextures,
        passes: &mut Vec<FilterPass<'a>>,
        instances: &mut Vec<FilterInstance>,
        blur_instances: &mut Vec<BlurInstance>,
    ) {
        let mut jobs = std::mem::take(&mut self.filter_jobs);
        let whole = self.whole;
        for at_breaks in [false, true] {
            for job in &mut jobs {
                if job.runs_at_break() != at_breaks {
                    continue;
                }
                let start = passes.len();
                let mut runner = filter::Runner {
                    device: resources.device,
                    pool: resources.pool,
                    texture_layout: resources.texture_layout,
                    sampler: resources.sampler,
                    textures,
                    passes,
                    instances,
                    blur_instances,
                    kernels: &mut self.kernels,
                    data: &mut self.gradient_texels,
                    data_capacity: self.gradient_capacity,
                    max_side: self.max_region_side,
                    image_layout: &self.image_bind_group_layout,
                    mip_jobs: &mut self.mip_jobs,
                };
                let result = match job.kind {
                    FilterKind::Layer { draw, source, covered } => {
                        let origin = (
                            i64::from(draw.x) - i64::from(draw.source.x),
                            i64::from(draw.y) - i64::from(draw.source.y),
                        );
                        let source = (source[0] < source[2])
                            .then(|| filter::placed(filter::Input::Texture(draw.texture), source, origin));
                        run_layer(&mut runner, job.graph, &job.geometry, source.as_ref(), covered)
                    }
                    FilterKind::Backdrop { draw } => {
                        // The pixels of the target that the texture holds, or of a texture of the draw.
                        let source = match draw.source {
                            None => filter::placed(filter::Input::Target, self.part, (self.part[0], self.part[1])),
                            Some(source) => {
                                let (x, y) = (i64::from(source.x), i64::from(source.y));
                                let (width, height) = (source.texture.width(), source.texture.height());
                                let rect = [x, y, x + i64::from(width), y + i64::from(height)];
                                filter::placed(filter::Input::Texture(source.texture), rect, (x, y))
                            }
                        };
                        let backdrop = match (draw.backdrop, draw.source) {
                            (Some(rect), _) => {
                                let (x, y) = (i64::from(rect.x), i64::from(rect.y));
                                [x, y, x + i64::from(rect.width), y + i64::from(rect.height)]
                            }
                            (None, Some(_)) => source.rect,
                            (None, None) => whole,
                        };
                        run_backdrop(
                            &mut runner,
                            job.graph,
                            &job.geometry,
                            (backdrop, source),
                            draw.base_color,
                        )
                    }
                };
                job.passes = start..passes.len();
                match result {
                    Ok(result) => job.result = result,
                    Err(filter::DoesNotFit) => self.dropped_draws += 1,
                }
            }
        }
        for job in &mut jobs {
            let Some(result) = &job.result else {
                continue;
            };
            let to_rect = |edges: [f32; 4]| Rect::new(edges[0], edges[1], edges[2] - edges[0], edges[3] - edges[1]);
            // A blur at a level is read with filtering over the pixels that its texels cover, as the output pass of
            // blurs reads it, and drawn over the pixels of the image only.
            let (texels, destination, filter, drawn) = match result.level {
                Some(level) => {
                    let place = level.place;
                    let texels = Rect::new(0.0, 0.0, place.width as f32, place.height as f32);
                    let filter = if level.scale == (1, 1) {
                        crate::draw::Filter::Nearest
                    } else {
                        crate::draw::Filter::Bilinear
                    };
                    let drawn = result.rect.map(|edge| edge as f32);
                    (
                        texels,
                        to_rect(level.covered().map(|edge| edge as f32)),
                        filter,
                        Some(drawn),
                    )
                }
                None => (
                    to_rect(result.texel_rect().map(|value| value as f32)),
                    to_rect(result.rect.map(|edge| edge as f32)),
                    crate::draw::Filter::Nearest,
                    None,
                ),
            };
            match job.kind {
                FilterKind::Layer { draw, .. } => {
                    let instance = instance::texture(
                        texels,
                        destination,
                        &Transform::IDENTITY,
                        filter,
                        draw.opacity,
                        &Target::of_space(self.space),
                    );
                    let mut instance = match instance {
                        Some(fitted) if draw.blend_mode != BlendMode::SourceOver => {
                            fitted.instance.without_blitter_opacity()
                        }
                        Some(fitted) => fitted.instance,
                        None => Instance::zeroed(),
                    };
                    if let Some(drawn) = drawn {
                        instance = instance.with_quad(drawn);
                    }
                    // The instance that the list added keeps the clip of the draw.
                    let index = job.instance as usize;
                    instance.set_draw_clip(self.instances[index].draw_clip());
                    self.instances[index] = instance;
                }
                FilterKind::Backdrop { draw } => {
                    let filter::Input::Pooled(index) = result.input else {
                        continue;
                    };
                    let texture = &textures.textures[index];
                    let (width, height) = texture.size();
                    let source = SourceTexture {
                        width,
                        height,
                        alpha: AlphaType::Premultiplied,
                        converted: false,
                    };
                    let common = image::Common {
                        transform: &Transform::IDENTITY,
                        filter,
                        antialias: false,
                        clip: Some(&draw.region),
                        target: Target::of_space(self.space),
                    };
                    let instance = image::image(
                        source,
                        texels,
                        destination,
                        crate::draw::SourceConstraint::Strict,
                        &common,
                    );
                    let mut instance = instance.map_or_else(ImageInstance::zeroed, |fitted| fitted.instance);
                    // The instance that the list added keeps the clip of the draw.
                    let index = job.instance as usize;
                    instance.set_draw_clip(self.images[index].draw_clip());
                    self.images[index] = instance;
                    job.image_bind_group = Some(mipmap::create_image_bind_group(
                        resources.device,
                        &self.image_bind_group_layout,
                        &texture.texture,
                        &texture.view,
                    ));
                }
            }
        }
        self.filter_jobs = jobs;
    }

    /// Adds a shadow that the fill pipelines draw from regions of the cache of shadows, see shadow_cache.rs, in the batch
    /// of the fills around it. Returns false if the cache does not serve the shadow or its regions do not fit, which
    /// leaves it to `shadow::plan()`.
    #[inline(never)]
    fn add_cached_shadow(&mut self, shadow: &'a Shadow<'a>) -> bool {
        let Some(cache) = self
            .shadow_cache
            .as_ref()
            .filter(|cache| cache.enabled && cache.page().is_some())
        else {
            return false;
        };
        let limits = shadow::Limits::new(self.scissor, self.space, self.max_region_side);
        let Some(planned) = shadow::plan_cached(shadow, &limits, &mut self.kernels, || cache.hasher()) else {
            return false;
        };
        let texels = if planned.clip.is_some() { 6 } else { 4 };
        if self.gradient_texels.len() + texels > self.gradient_capacity {
            return false;
        }
        let Some(shape_place) = self.cache_region(&planned.shape) else {
            return false;
        };
        let clip_place = match &planned.clip {
            Some(request) => match self.cache_region(request) {
                Some(place) => Some((place, request.job.region)),
                None => return false,
            },
            None => None,
        };
        let edges =
            |place: IntRect| [place.x, place.y, place.x + place.width, place.y + place.height].map(|edge| edge as f32);
        let mut data = planned.data;
        data[0] = edges(shape_place);
        if let Some((place, region)) = clip_place {
            data[4] = edges(place);
            data[5] = [(place.x - region.x) as f32, (place.y - region.y) as f32, 0.0, 0.0];
        }
        let first = self.gradient_texels.len() as u32;
        self.gradient_texels.extend_from_slice(&data[..texels]);
        let target = self.draw_target;
        let parts = instance::shadow(
            planned.quad,
            (planned.clip_shape, planned.holes),
            &planned.transform,
            planned.color,
            first,
            &target,
        );
        for fitted in parts.iter().flatten() {
            self.push_draw(
                Pipeline::FillSourceOver,
                None,
                (None, None),
                &fitted.instance,
                fitted.needs_scissor,
                true,
            );
        }
        self.cached_shadows += 1;
        true
    }

    /// The place in the page of the cache of the region that a shadow reads: where the cache holds it, or a new place,
    /// for which the shape is drawn into the scratch textures now and the passes that blur it are added. None if it
    /// does not fit.
    fn cache_region(&mut self, request: &CacheRequest<'a>) -> Option<IntRect> {
        let mut cache = self.shadow_cache.take()?;
        let place = self.place_in_cache(&mut cache, request);
        self.shadow_cache = Some(cache);
        place
    }

    fn place_in_cache(&mut self, cache: &mut ShadowCache, request: &CacheRequest<'a>) -> Option<IntRect> {
        if let Some(place) = cache.find(&request.key) {
            return Some(place);
        }
        let job = &request.job;
        let kernel = job.kernel?;
        // The shape is drawn now, so its coverage bytes must fit now.
        if job_alpha_bytes(job) > self.free_alpha_bytes() {
            return None;
        }
        let staging = job
            .needs_staging()
            .then_some((job.region.width as u32, job.region.height as u32));
        let place = cache.place(request.key, job.level_size(), staging)?;
        let page_size = cache.page()?.size();
        let (first, second) = (cache.scratch_size(), cache.scratch_size());
        // A shape at full resolution goes into the second texture, which a pass averages into the first.
        let (target, scale) = match place.staging {
            Some(staging) => (staging, 1),
            None => (place.scratch, job.scale),
        };
        let target_size = if place.staging.is_some() { second } else { first };
        if self.zeros_under_shapes {
            let zeros = if place.staging.is_some() {
                &mut cache.new.staged_zeros
            } else {
                &mut cache.new.zeros
            };
            let mut taken = std::mem::take(zeros);
            self.push_mask_zero(&mut taken, target, target_size);
            *zeros = taken;
        }
        let steps = if place.staging.is_some() {
            &mut cache.new.staged_shapes
        } else {
            &mut cache.new.shapes
        };
        let mut taken = std::mem::take(steps);
        for subtract in [false, true] {
            match job.shape {
                JobShape::Masks { atlas, masks } if !subtract => {
                    self.draw_masks_as_columns(&mut taken, atlas, masks, job.region, target, target_size);
                }
                JobShape::Masks { .. } => {}
                _ => self.draw_job_shape(&mut taken, job, target, scale, target_size, subtract),
            }
        }
        *steps = taken;
        let new = &mut cache.new;
        let corner = |rect: IntRect| [rect.x, rect.y];
        if let Some(staging) = place.staging {
            let params = blur::prepare_params(BlurEdge::Transparent, false, (job.scale, job.scale));
            let prepare = BlurInstance::new(place.scratch, first, corner(staging), staging, params, [0.0; 4]);
            new.prepares.push(prepare);
        }
        let params = blur::blur_params(kernel, false);
        let horizontal = BlurInstance::new(
            place.scratch,
            second,
            corner(place.scratch),
            place.scratch,
            params,
            [0.0; 4],
        );
        new.horizontal.push(horizontal);
        let params = blur::blur_params(kernel, true);
        // Into the page, or back into the first scratch texture, from which a copy then puts the region into the page.
        let (target, target_size) = match cache.page_writes {
            PageWrites::Draws => (place.page, page_size),
            PageWrites::Copies => (place.scratch, first),
        };
        let vertical = BlurInstance::new(
            target,
            target_size,
            corner(place.scratch),
            place.scratch,
            params,
            [0.0; 4],
        );
        new.vertical.push(vertical);
        if cache.page_writes == PageWrites::Copies {
            new.copies.push((place.scratch, place.page));
        }
        self.cache_regions_placed += 1;
        Some(place.page)
    }

    /// Draws glyph masks into a scratch texture of the cache as columns of coverage bytes, as path coverage is drawn,
    /// from the copies of their atlas pages in memory. The passes of the cache run before the work of the frame, which
    /// holds the uploads of the frame into the atlas pages, so they cannot read the pages. The bytes are those that the
    /// masks would read there.
    fn draw_masks_as_columns(
        &mut self,
        steps: &mut Vec<MaskStep>,
        atlas: &Atlas,
        masks: &[MaskPlacement],
        region: IntRect,
        target: IntRect,
        target_size: (u32, u32),
    ) {
        let (mut texels, mut columns) = (Vec::new(), Vec::new());
        for mask in masks {
            texels.clear();
            if !atlas.read_rows(mask.location, |row| texels.extend_from_slice(row)) {
                continue;
            }
            let (width, height) = (mask.location.rect.width as usize, mask.location.rect.height as usize);
            let (x, y) = (mask.x - region.x + target.x, mask.y - region.y + target.y);
            // Each band of 4 rows becomes columns of 4 bytes, from the top.
            for band in (0..height).step_by(4) {
                let rows = (height - band).min(4);
                columns.clear();
                columns.resize(width * 4, 0);
                for column in 0..width {
                    for row in 0..rows {
                        columns[column * 4 + row] = texels[(band + row) * width + column];
                    }
                }
                let (mut bytes, mut left) = (&columns[..], x);
                while let Some((texture, first_column, count)) = self.append_alpha_columns(bytes) {
                    let part = IntRect::new(left, y + band as i32, count as i32, rows as i32);
                    let page = Target::whole(target_size);
                    let quad = QuadInstance::new(part, QuadKind::AlphaColumns, first_column, [1.0; 4], 0, &page, false);
                    self.push_mask_quad(steps, MaskQuads::Over, quad, Some(texture), None);
                    left += count as i32;
                    bytes = &bytes[count * 4..];
                }
            }
        }
    }

    /// Adds the shadow instance to the last step if that step is a step of shadows that ends just before it, and if the
    /// instance goes into the same instance buffer. A shadow draws only inside its scissor rect, see shadow::plan().
    fn push_shadow(&mut self, index: u32) {
        self.emit_state(false);
        let clipped = self.is_clipped();
        let starts_buffer = (index as usize).is_multiple_of(SHADOWS_PER_BUFFER);
        if !starts_buffer
            && let Some(Step::Shadows {
                clipped: last_clipped,
                instances,
            }) = self.steps.last_mut()
            && instances.end == index
        {
            *last_clipped |= clipped;
            instances.end = index + 1;
            return;
        }
        self.steps.push(Step::Shadows {
            clipped,
            instances: index..index + 1,
        });
    }

    /// Places the regions of the jobs of the shadows into pages, and records what the passes before the list do: the
    /// instances that draw the shapes into the pages, which go into the instance buffers of the list, and the
    /// instances of the passes of blurs. A job that does not fit is not drawn, nor the shadow that reads it.
    fn place_shadows(
        &mut self,
        resources: &mut ShadowResources<'_>,
        blur_instances: &mut Vec<BlurInstance>,
    ) -> ShadowPasses {
        let mut passes = ShadowPasses {
            instance_pages: vec![ShadowPages { mask: None, clip: None }; self.shadow_instances.len()],
            ..ShadowPasses::default()
        };
        if self.shadow_jobs.is_empty() {
            return passes;
        }
        // Jobs that make the same region share it: the same shape at the same place in its region, with the same
        // blur. Cards in a list cast such shadows.
        let mut shared_with: Vec<Option<usize>> = vec![None; self.shadow_jobs.len()];
        let mut first_with_key: HashMap<Vec<u64>, usize> = HashMap::new();
        for (index, job) in self.shadow_jobs.iter().enumerate() {
            if let Some(key) = job.sharing_key() {
                match first_with_key.entry(key) {
                    std::collections::hash_map::Entry::Occupied(first) => shared_with[index] = Some(*first.get()),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(index);
                    }
                }
            }
        }
        // Each job needs a region at its level, and a job that averages its shape down needs one at full resolution
        // too. Rows of similar heights fill a page best, so the regions are placed from the highest to the lowest.
        let mut requests = Vec::new();
        for (index, job) in self.shadow_jobs.iter().enumerate() {
            if shared_with[index].is_some() {
                continue;
            }
            let (width, height) = job.level_size();
            requests.push((job.scale, height, width, index, false));
            if job.needs_staging() {
                requests.push((1, job.region.height as u32, job.region.width as u32, index, true));
            }
        }
        requests
            .sort_by_key(|&(scale, height, width, _, _)| (scale, std::cmp::Reverse(height), std::cmp::Reverse(width)));
        let mut places: Vec<Option<Place>> = vec![None; self.shadow_jobs.len()];
        let mut stagings: Vec<Option<Place>> = vec![None; self.shadow_jobs.len()];
        let mut pages: Vec<ShadowPage> = Vec::new();
        let mut placed_texels = 0;
        let mut start = 0;
        while start < requests.len() {
            let scale = requests[start].0;
            let end = requests[start..]
                .iter()
                .position(|request| request.0 != scale)
                .map_or(requests.len(), |offset| start + offset);
            let group = &requests[start..end];
            let area: u64 = group
                .iter()
                .map(|request| u64::from(request.1) * u64::from(request.2))
                .sum();
            let widest = group.iter().map(|request| request.2).max().unwrap_or(1);
            // Pages are about as wide as a square that holds the area, with room for the gaps at the ends of the
            // rows, and only as high as their rows reach.
            let width = blur::pool_side((area as f64 * 1.2).sqrt().ceil() as u32)
                .max(blur::pool_side(widest))
                .min(self.max_region_side);
            let first_page = pages.len();
            let mut current: Option<usize> = None;
            for &(_, height, width_of_request, job, staging) in group {
                placed_texels += u64::from(width_of_request) * u64::from(height);
                if placed_texels > MAX_SHADOW_TEXELS {
                    continue;
                }
                let mut placed =
                    current.and_then(|page| Some((page, pages[page].shelves.allocate(width_of_request, height)?)));
                if placed.is_none() && pages.len() < MAX_SHADOW_PAGES {
                    pages.push(ShadowPage {
                        size: (width, self.max_region_side),
                        shelves: Shelves::new(width, self.max_region_side),
                        mask: None,
                        temp: None,
                        steps: Vec::new(),
                    });
                    let page = pages.len() - 1;
                    current = Some(page);
                    placed = pages[page]
                        .shelves
                        .allocate(width_of_request, height)
                        .map(|corner| (page, corner));
                }
                if let Some((page, (x, y))) = placed {
                    let place = Place {
                        page,
                        rect: IntRect::new(x as i32, y as i32, width_of_request as i32, height as i32),
                    };
                    if staging {
                        stagings[job] = Some(place);
                    } else {
                        places[job] = Some(place);
                    }
                }
            }
            for page in &mut pages[first_page..] {
                page.size.1 = blur::pool_side(page.shelves.used_height()).min(self.max_region_side);
            }
            start = end;
        }

        let jobs = std::mem::take(&mut self.shadow_jobs);
        let mut placed_jobs = Vec::new();
        for (index, job) in jobs.iter().enumerate() {
            if shared_with[index].is_some() {
                continue;
            }
            match (places[index], job.needs_staging(), stagings[index]) {
                (Some(place), false, _) => placed_jobs.push((job, place, None)),
                (Some(place), true, Some(staging)) => placed_jobs.push((job, place, Some(staging))),
                _ => {
                    places[index] = None;
                    self.hide_shadow(job.instance);
                }
            }
        }
        // A job of coverage needs room for its coverage bytes.
        placed_jobs.retain(|(job, _, _)| {
            let JobShape::Coverage(coverage) = job.shape else {
                return true;
            };
            let needed: usize = coverage
                .quads()
                .filter(|quad| quad.alpha_column.is_some())
                .map(|quad| usize::from(quad.width) * 4)
                .sum();
            let fits = needed <= self.free_alpha_bytes();
            if !fits {
                self.hide_shadow(job.instance);
            }
            fits
        });

        // The instances of shared jobs read the region of the first job.
        for (index, job) in jobs.iter().enumerate() {
            if let Some(first) = shared_with[index] {
                match places[first] {
                    Some(place) => {
                        self.shadow_instances[job.instance as usize].set_mask_place(place.rect);
                        passes.instance_pages[job.instance as usize].mask = Some(place.page as u32);
                    }
                    None => self.hide_shadow(job.instance),
                }
            }
        }
        for (job, place, staging) in &placed_jobs {
            let pages_of_instance = &mut passes.instance_pages[job.instance as usize];
            let instance = &mut self.shadow_instances[job.instance as usize];
            if job.is_clip {
                instance.set_clip_place(job.region, place.rect);
                pages_of_instance.clip = Some(place.page as u32);
            } else {
                instance.set_mask_place(place.rect);
                pages_of_instance.mask = Some(place.page as u32);
            }
            for used in [Some(*place), *staging].into_iter().flatten() {
                let page = &mut pages[used.page];
                if page.mask.is_none() {
                    let mask = resources.pool.acquire(
                        resources.device,
                        resources.texture_layout,
                        resources.sampler,
                        BlurFormat::Mask,
                        page.size.0,
                        page.size.1,
                    );
                    // The pool can give a larger texture, whose size the instances of the page map to.
                    page.size = mask.size();
                    page.mask = Some(mask);
                }
            }
            if job.kernel.is_some() && pages[place.page].temp.is_none() {
                let page = &mut pages[place.page];
                page.temp = Some(resources.pool.acquire(
                    resources.device,
                    resources.texture_layout,
                    resources.sampler,
                    BlurFormat::Mask,
                    page.size.0,
                    page.size.1,
                ));
            }
        }
        // The other parts of a shadow read the regions of its instance.
        for (main, parts) in &self.shadow_parts {
            let (main_instance, main_pages) = (
                self.shadow_instances[*main as usize],
                passes.instance_pages[*main as usize],
            );
            for part in parts.clone() {
                self.shadow_instances[part as usize].follow(&main_instance);
                passes.instance_pages[part as usize] = main_pages;
            }
        }

        // The shapes. Within a page, the regions do not overlap, so the draws of all jobs can be batched: first what is
        // added, then what is subtracted. A job whose shape reaches past its region gets a scissor rect.
        for (page_index, page) in pages.iter_mut().enumerate() {
            let mut steps = std::mem::take(&mut page.steps);
            // Where each job of the page draws its shape, at which scale, and whether it needs a scissor rect.
            let on_page: Vec<_> = placed_jobs
                .iter()
                .filter_map(|(job, place, staging)| {
                    let target = staging.unwrap_or(*place);
                    let scale = if staging.is_some() { 1 } else { job.scale };
                    (target.page == page_index).then_some((*job, target.rect, scale))
                })
                .collect();
            if self.zeros_under_shapes {
                for (_, target, _) in &on_page {
                    self.push_mask_zero(&mut steps, *target, page.size);
                }
            }
            for subtract in [false, true] {
                for (job, target, scale) in on_page.iter().filter(|(job, _, _)| !job.needs_scissor) {
                    self.draw_job_shape(&mut steps, job, *target, *scale, page.size, subtract);
                }
            }
            for (job, target, scale) in on_page.iter().filter(|(job, _, _)| job.needs_scissor) {
                steps.push(MaskStep::Scissor(*target));
                for subtract in [false, true] {
                    self.draw_job_shape(&mut steps, job, *target, *scale, page.size, subtract);
                }
            }
            page.steps = steps;
        }

        // The averages of the shapes that were drawn at full resolution, by target page and source page.
        let mut prepares: Vec<(usize, usize, BlurInstance)> = placed_jobs
            .iter()
            .filter_map(|(job, place, staging)| {
                let staging = (*staging)?;
                let instance = BlurInstance::new(
                    place.rect,
                    pages[place.page].size,
                    [staging.rect.x, staging.rect.y],
                    staging.rect,
                    blur::prepare_params(BlurEdge::Transparent, false, (job.scale, job.scale)),
                    [0.0; 4],
                );
                Some((place.page, staging.page, instance))
            })
            .collect();
        prepares.sort_by_key(|(target, source, _)| (*target, *source));
        for (target, source, instance) in prepares {
            let index = blur_instances.len() as u32;
            blur_instances.push(instance);
            match passes.prepares.last_mut() {
                Some((last_target, runs)) if *last_target == target => match runs.last_mut() {
                    Some((last_source, range)) if *last_source == source => range.end = index + 1,
                    _ => runs.push((source, index..index + 1)),
                },
                _ => passes.prepares.push((target, vec![(source, index..index + 1)])),
            }
        }

        // The blurs along x, then along y, of each page.
        for (page_index, page) in pages.iter().enumerate() {
            let blurred: Vec<_> = placed_jobs
                .iter()
                .filter(|(job, place, _)| place.page == page_index && job.kernel.is_some())
                .collect();
            if blurred.is_empty() {
                continue;
            }
            // The pass along x draws into the second texture, the pass along y back into the first.
            let target_sizes = [page.temp.as_ref().map_or(page.size, PooledTexture::size), page.size];
            let mut ranges = [0..0, 0..0];
            for (axis, range) in ranges.iter_mut().enumerate() {
                let first = blur_instances.len() as u32;
                for (job, place, _) in &blurred {
                    if let Some(kernel) = job.kernel {
                        blur_instances.push(BlurInstance::new(
                            place.rect,
                            target_sizes[axis],
                            [place.rect.x, place.rect.y],
                            place.rect,
                            blur::blur_params(kernel, axis == 1),
                            [0.0; 4],
                        ));
                    }
                }
                *range = first..blur_instances.len() as u32;
            }
            let [horizontal, vertical] = ranges;
            passes.blurs.push((page_index, horizontal, vertical));
        }
        passes.regions = placed_jobs.len() as u32;
        passes.pages = pages;
        self.shadow_jobs = jobs;
        passes
    }

    fn hide_shadow(&mut self, instance: u32) {
        if let Some(instance) = self.shadow_instances.get_mut(instance as usize) {
            instance.hide();
            self.dropped_draws += 1;
        }
    }

    /// Adds a draw that writes 0 into the texels of `rect` of a page of one byte per texel: 0 times what the page
    /// holds, which is 0 whatever the GPU reads.
    ///
    /// The shapes of a region blend with what its texels hold, and a clear comes before them. On radv (Mesa 26.1.8,
    /// Radeon 780M), the blend then read other values than the clear wrote in some blocks of texels of a large page,
    /// also with the clear in a pass of its own, and wrote them back where the coverage of a shape is 0 or partial.
    /// After the blur, a shadow then had a blot of more shadow. After this draw, the shapes read what a draw wrote.
    fn push_mask_zero(&mut self, steps: &mut Vec<MaskStep>, rect: IntRect, page_size: (u32, u32)) {
        let page = Target::whole(page_size);
        let quad = QuadInstance::new(rect, QuadKind::Solid, 0, [0.0; 4], 0, &page, false);
        self.push_mask_quad(steps, MaskQuads::Multiply, quad, None, None);
    }

    /// Adds the draws of the shape of a job into `target`, a rect of texels of a page at the level of `scale`: the
    /// parts that are added, or with `subtract` those that are subtracted.
    fn draw_job_shape(
        &mut self,
        steps: &mut Vec<MaskStep>,
        job: &ShadowJob<'a>,
        target: IntRect,
        scale: u32,
        page_size: (u32, u32),
        subtract: bool,
    ) {
        let region = job.region;
        let white = [1.0; 4];
        let level_scale = 1.0 / scale as f32;
        let to_page = |transform: &Transform| {
            shadow::then_scale_and_translate(
                transform,
                level_scale,
                target.x as f32 - region.x as f32 * level_scale,
                target.y as f32 - region.y as f32 * level_scale,
            )
        };
        match job.shape {
            JobShape::RoundedRect { rect, radii, transform } => {
                let page = Target::whole(page_size);
                if !subtract
                    && let Some(fitted) = instance::fill(rect, radii, &to_page(&transform), white, 0, true, &page)
                {
                    self.push_mask_fill(steps, false, fitted.instance);
                }
            }
            JobShape::Ring {
                outer,
                inner,
                transform,
            } => {
                let (rect, radii) = if subtract { inner } else { outer };
                let page = Target::whole(page_size);
                if let Some(fitted) = instance::fill(rect, radii, &to_page(&transform), white, 0, true, &page) {
                    self.push_mask_fill(steps, subtract, fitted.instance);
                }
            }
            JobShape::Coverage(coverage) => {
                if subtract {
                    return;
                }
                let clip = coverage.clip();
                let offset = (target.x - region.x, target.y - region.y);
                for quad in coverage.quads() {
                    let rect = IntRect::new(
                        clip.x + i32::from(quad.x) + offset.0,
                        clip.y + i32::from(quad.y) + offset.1,
                        i32::from(quad.width),
                        i32::from(quad.height),
                    );
                    if !overlaps(rect, target) {
                        continue;
                    }
                    let Some(column) = quad.alpha_column else {
                        let instance =
                            QuadInstance::new(rect, QuadKind::Solid, 0, white, 0, &Target::whole(page_size), false);
                        self.push_mask_quad(steps, MaskQuads::Over, instance, None, None);
                        continue;
                    };
                    let start = column as usize * 4;
                    let Some(mut bytes) = coverage.alphas().get(start..start + usize::from(quad.width) * 4) else {
                        continue;
                    };
                    let mut x = rect.x;
                    while let Some((texture, first_column, columns)) = self.append_alpha_columns(bytes) {
                        let part = IntRect::new(x, rect.y, columns as i32, rect.height);
                        let instance = QuadInstance::new(
                            part,
                            QuadKind::AlphaColumns,
                            first_column,
                            white,
                            0,
                            &Target::whole(page_size),
                            false,
                        );
                        self.push_mask_quad(steps, MaskQuads::Over, instance, Some(texture), None);
                        x += columns as i32;
                        bytes = &bytes[columns * 4..];
                    }
                }
            }
            JobShape::Masks { atlas, masks } => {
                if subtract {
                    return;
                }
                for mask in masks {
                    let Some(texture) = atlas.texture_for(mask.location) else {
                        continue;
                    };
                    let size = mask.location.rect;
                    let rect = IntRect::new(
                        mask.x - region.x + target.x,
                        mask.y - region.y + target.y,
                        size.width,
                        size.height,
                    );
                    if !overlaps(rect, target) {
                        continue;
                    }
                    // Pages are at most 4096 texels wide and high, so each position fits 16 bits.
                    let source = size.x as u32 | (size.y as u32) << 16;
                    let instance =
                        QuadInstance::new(rect, QuadKind::Mask, source, white, 0, &Target::whole(page_size), false);
                    self.push_mask_quad(steps, MaskQuads::Over, instance, None, texture.mask_bind_group.as_ref());
                }
            }
        }
    }

    fn push_mask_fill(&mut self, steps: &mut Vec<MaskStep>, subtract: bool, instance: Instance) {
        let index = self.instances.len() as u32;
        self.instances.push(instance);
        let starts_buffer = (index as usize).is_multiple_of(INSTANCES_PER_BUFFER);
        if !starts_buffer
            && let Some(MaskStep::Fills {
                subtract: last_subtract,
                instances,
            }) = steps.last_mut()
            && *last_subtract == subtract
            && instances.end == index
        {
            instances.end = index + 1;
            return;
        }
        steps.push(MaskStep::Fills {
            subtract,
            instances: index..index + 1,
        });
    }

    /// Adds the quad, where it has pixels in the page.
    fn push_mask_quad(
        &mut self,
        steps: &mut Vec<MaskStep>,
        pipeline: MaskQuads,
        quad: Option<QuadInstance>,
        alpha_texture: Option<u32>,
        mask: Option<&wgpu::BindGroup>,
    ) {
        let Some(quad) = quad else {
            return;
        };
        let index = self.quads.len() as u32;
        self.quads.push(quad);
        let starts_buffer = (index as usize).is_multiple_of(QUADS_PER_BUFFER);
        if !starts_buffer
            && let Some(MaskStep::Quads {
                pipeline: last_pipeline,
                alpha_texture: last_alpha_texture,
                mask: last_mask,
                instances,
            }) = steps.last_mut()
            && *last_pipeline == pipeline
            && instances.end == index
            && (alpha_texture.is_none() || last_alpha_texture.is_none() || *last_alpha_texture == alpha_texture)
            && (mask.is_none() || last_mask.is_none() || last_mask.as_ref() == mask)
        {
            *last_alpha_texture = last_alpha_texture.or(alpha_texture);
            if last_mask.is_none() {
                *last_mask = mask.cloned();
            }
            instances.end = index + 1;
            return;
        }
        steps.push(MaskStep::Quads {
            pipeline,
            alpha_texture,
            mask: mask.cloned(),
            instances: index..index + 1,
        });
    }
}

/// Runs the graph of a layer. The result holds all pixels that the draw of the result covers.
fn run_layer<'a>(
    runner: &mut filter::Runner<'_, 'a>,
    graph: &FilterGraph<'a>,
    geometry: &Geometry,
    source: Option<&filter::Image<'a>>,
    covered: Edges,
) -> Result<Option<filter::Image<'a>>, filter::DoesNotFit> {
    let result = match runner.run(graph, geometry, source)? {
        Some(result) => result,
        // A transparent result still changes the destination under some blend modes.
        None => runner.begin(covered, BlurFormat::Color, [0.0; 4])?,
    };
    runner.filled(result, covered).map(Some)
}

/// Runs the graph of a backdrop filter on the backdrop over the base color, which the first pass that reads it applies.
/// Past the edges of the backdrop, the backdrop repeats its edge pixels, as Skia reads the backdrop of a layer with its
/// default tile mode, clamp. `backdrop` is the image of the target, whose texture holds the pixels of a part of the
/// target, or of a texture: its other pixels are transparent.
fn run_backdrop<'a>(
    runner: &mut filter::Runner<'_, 'a>,
    graph: &FilterGraph<'a>,
    geometry: &Geometry,
    (backdrop_edges, backdrop): (Edges, filter::Image<'a>),
    base_color: Color,
) -> Result<Option<filter::Image<'a>>, filter::DoesNotFit> {
    // A graph that does not read the backdrop, as a flood alone, runs without it.
    let Some(read) = geometry.source_required else {
        return runner.run(graph, geometry, None);
    };
    // The first pass that reads the backdrop applies the edges and the base color, see `filter::Image::clamp`.
    let source = filter::backdrop(backdrop, backdrop_edges, base_color.premultiplied(), read);
    let result = runner.run(graph, geometry, Some(&source));
    runner.done_with(&source);
    result
}

/// The instances of the parts of shadows that follow the instance of their shadow.
fn shadow_part_instances(parts: &[(u32, std::ops::Range<u32>)]) -> usize {
    parts.iter().map(|(_, range)| range.len()).sum()
}

/// The quads of a coverage with coverage bytes that have pixels in the region (left, top, right, bottom).
fn alpha_quads_in(coverage: &Coverage, region: Edges) -> impl Iterator<Item = CoverageQuad> + '_ {
    let clip = coverage.clip();
    coverage.quads().filter(move |quad| {
        let left = i64::from(clip.x) + i64::from(quad.x);
        let top = i64::from(clip.y) + i64::from(quad.y);
        quad.alpha_column.is_some()
            && left < region[2]
            && left + i64::from(quad.width) > region[0]
            && top < region[3]
            && top + i64::from(quad.height) > region[1]
    })
}

fn union(a: Edges, b: Edges) -> Edges {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

/// The coverage bytes that the shape of a job of the cache of shadows takes in the alpha textures: those of a path
/// coverage, and those of glyph masks, which go there as columns of 4 bytes, see `Batches::draw_masks_as_columns()`.
fn job_alpha_bytes(job: &ShadowJob<'_>) -> usize {
    match job.shape {
        JobShape::Coverage(coverage) => coverage
            .quads()
            .filter(|quad| quad.alpha_column.is_some())
            .map(|quad| usize::from(quad.width) * 4)
            .sum(),
        JobShape::Masks { atlas, masks } => masks
            .iter()
            .filter(|mask| atlas.texture_for(mask.location).is_some())
            .map(|mask| mask.location.rect.width as usize * 4 * (mask.location.rect.height as usize).div_ceil(4))
            .sum(),
        JobShape::RoundedRect { .. } | JobShape::Ring { .. } => 0,
    }
}

/// Returns true if the two rects share pixels.
fn overlaps(a: IntRect, b: IntRect) -> bool {
    let (a_right, a_bottom) = (
        i64::from(a.x) + i64::from(a.width),
        i64::from(a.y) + i64::from(a.height),
    );
    let (b_right, b_bottom) = (
        i64::from(b.x) + i64::from(b.width),
        i64::from(b.y) + i64::from(b.height),
    );
    i64::from(a.x) < b_right && a_right > i64::from(b.x) && i64::from(a.y) < b_bottom && a_bottom > i64::from(b.y)
}

/// The premultiplied color times the opacity, which is clamped to 0 to 1, with NaN as 0.
fn premultiplied_with_opacity(color: Color, opacity: f32) -> [f32; 4] {
    let opacity = clamped_opacity(opacity);
    color.premultiplied().map(|channel| channel * opacity)
}

/// The opacity clamped to 0 to 1, with NaN as 0.
fn clamped_opacity(opacity: f32) -> f32 {
    if opacity.is_nan() { 0.0 } else { opacity.clamp(0.0, 1.0) }
}

/// The pipeline of the quads of long runs, see `LONG_QUAD_RUN`.
const LONG_QUAD_RUN_PIPELINE: RareKey = RareKey {
    program: Program::Quads,
    output: Output::SourceOver,
    clipped: false,
};

/// True for a glyph mask with source-over, see `Batches::add_masks()`.
fn is_mask_over(draw: &Draw<'_>) -> bool {
    matches!(
        draw,
        Draw::DrawMask {
            blend_mode: BlendMode::SourceOver,
            ..
        }
    )
}

/// Returns the length of the run of draws at the start of `draws` that only draw quads with source-over or change the
/// clip or the scissor rect, and about how many quads they draw: one for each glyph mask, and one for each strip of a
/// coverage. The length is at least 1.
fn quad_run(draws: &[Draw<'_>]) -> (usize, usize) {
    let mut quads = 0;
    for (index, draw) in draws.iter().enumerate() {
        match draw {
            Draw::DrawMask {
                blend_mode: BlendMode::SourceOver,
                ..
            } => quads += 1,
            Draw::FillCoverage {
                coverage,
                blend_mode: BlendMode::SourceOver,
                ..
            } => quads += coverage.strips.len().saturating_sub(1),
            Draw::SetClip(_) | Draw::SetScissor(_) => {}
            _ => return (index.max(1), quads),
        }
    }
    (draws.len().max(1), quads)
}

/// The rect inside the space of the draws, as edges, or the space for None. Empty where they share no pixel.
fn clamp_to_space(rect: Option<IntRect>, space: Edges) -> Edges {
    let Some(rect) = rect else {
        return space;
    };
    let clamp = |start: i32, length: i32, low: i64, high: i64| {
        let start = i64::from(start);
        let end = start + i64::from(length.max(0));
        let clamped_start = start.clamp(low, high);
        (clamped_start, end.clamp(clamped_start, high))
    };
    let (left, right) = clamp(rect.x, rect.width, space[0], space[2]);
    let (top, bottom) = clamp(rect.y, rect.height, space[1], space[3]);
    [left, top, right, bottom]
}

/// The options of the fragment stage of a pipeline that draws: without a clip, the shaders hold no code of clips. See
/// CLIPPED in clip.wgsl.
pub(crate) fn fragment_options(clipped: bool) -> wgpu::PipelineCompilationOptions<'static> {
    const WITHOUT_CLIP: &[(&str, f64)] = &[("CLIPPED", 0.0)];
    wgpu::PipelineCompilationOptions {
        constants: if clipped { &[] } else { WITHOUT_CLIP },
        ..Default::default()
    }
}

/// As `fragment_options()`, for the pipelines of the module of fills and texture draws: without rings, the shaders also
/// hold no code of rings. See RINGS in primitives.wgsl.
pub(crate) fn primitives_options(clipped: bool, rings: bool) -> wgpu::PipelineCompilationOptions<'static> {
    const WITHOUT_RINGS: &[(&str, f64)] = &[("RINGS", 0.0)];
    const WITHOUT_EITHER: &[(&str, f64)] = &[("CLIPPED", 0.0), ("RINGS", 0.0)];
    if rings {
        return fragment_options(clipped);
    }
    wgpu::PipelineCompilationOptions {
        constants: if clipped { WITHOUT_RINGS } else { WITHOUT_EITHER },
        ..Default::default()
    }
}

/// Makes a pipeline of the module of fills and texture draws, with the options of `primitives_options()`.
pub(crate) fn create_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    fragment_entry: &str,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    options: wgpu::PipelineCompilationOptions<'static>,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(fragment_entry),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vertex_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(Instance::LAYOUT)],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fragment_entry),
            compilation_options: options,
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

pub(crate) fn create_image_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    fragment_entry: &str,
    blend: Option<wgpu::BlendState>,
    options: wgpu::PipelineCompilationOptions<'static>,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("images"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vertex_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(ImageInstance::LAYOUT)],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fragment_entry),
            compilation_options: options,
            targets: &[Some(wgpu::ColorTargetState {
                format: TEXTURE_FORMAT,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

pub(crate) fn create_quad_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    fragment_entry: &str,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    clipped: bool,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("quads"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vertex_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(QuadInstance::LAYOUT)],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fragment_entry),
            compilation_options: fragment_options(clipped),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

pub(crate) fn create_shadow_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    clipped: bool,
    alpha: SourceOverAlpha,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("shadows"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vertex_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(ShadowInstance::LAYOUT)],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fragment_main"),
            compilation_options: fragment_options(clipped),
            targets: &[Some(wgpu::ColorTargetState {
                format: TEXTURE_FORMAT,
                blend: Pipeline::FillSourceOver.blend(alpha),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}
