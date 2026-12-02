/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::atlas::AtlasFormat;
use crate::blur::{
    self, BlurEdge, BlurFormat, BlurInstance, BlurPipelines, KERNEL_TEXTURE_WIDTH, KernelRef, KernelStyle, KernelTable,
    MAX_KERNEL_TEXTURE_ROWS, PooledTexture, Shelves, TexturePool,
};
use crate::coverage::{Coverage, CoverageQuad};
use crate::draw::{AlphaType, BlendMode, Color, Draw, IntRect, Paint, Rect, Transform};
use crate::gradient::{Gradient, Prepared};
use crate::image::{self, ImageInstance, SourceTexture};
use crate::instance::{self, Instance, QuadInstance, QuadKind};
use crate::mipmap::{self, MipGenerator, MipJob, TextureState};
use crate::shadow::{self, JobShape, Planned, ShadowInstance, ShadowJob};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// The format of every texture: BGRA, 8 bits per channel, premultiplied alpha. The renderer does not use an sRGB
/// format, so it blends the stored values as they are.
pub const TEXTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// The number of instances in one instance buffer. A longer draw list fills several buffers.
const INSTANCES_PER_BUFFER: usize = 4096;
/// The number of instances in one buffer of quad instances.
const QUADS_PER_BUFFER: usize = 8192;
/// The number of instances in one buffer of image instances.
const IMAGES_PER_BUFFER: usize = 4096;
/// The number of instances in one buffer of shadow instances.
const SHADOWS_PER_BUFFER: usize = 4096;

/// The most pages of regions that the shadows of one draw list fill, each a texture of the pool for the shapes and
/// another for the pass between the two axes, and the most texels of regions in all pages. As the pages round their
/// sides up and the pool can give larger textures, they take at most about 4 * MAX_SHADOW_TEXELS bytes. The shadows
/// whose regions do not fit are not drawn.
const MAX_SHADOW_PAGES: usize = 8;
const MAX_SHADOW_TEXELS: u64 = 16 << 20;

/// The width of the textures that hold the coverage bytes of paths, a power of two. quads.wgsl has the same value. A
/// column of 4 bytes never crosses the end of a texture row.
const ALPHA_TEXTURE_WIDTH: u32 = 2048;
/// The most rows of such a texture. The device limit can be lower.
const MAX_ALPHA_TEXTURE_ROWS: u32 = 4096;
/// The most such textures that one draw list fills. A path coverage whose bytes do not fit any more is not drawn.
const MAX_ALPHA_TEXTURES: usize = 4;

/// The width of the texture of gradient data, in texels of four 32-bit floats. It is a power of two, and
/// gradient.wgsl has the same value. A gradient continues from the end of one row at the start of the next.
const GRADIENT_TEXTURE_WIDTH: u32 = 1024;
/// The rows of that texture grow in powers of two from the first to the most rows. The most rows hold 8 MiB. A draw
/// list whose gradients need more texels does not draw the draws whose gradients do not fit.
const FIRST_GRADIENT_TEXTURE_ROWS: u32 = 16;
const MAX_GRADIENT_TEXTURE_ROWS: u32 = 512;

// The texture of gradient data must fit the texture limits of every device.
const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(GRADIENT_TEXTURE_WIDTH.is_power_of_two());
    assert!(GRADIENT_TEXTURE_WIDTH <= limits.max_texture_dimension_2d);
    assert!(MAX_GRADIENT_TEXTURE_ROWS <= limits.max_texture_dimension_2d);
    // The flags of the instances hold a texel index plus 1 above PAINT_SHIFT.
    assert!((GRADIENT_TEXTURE_WIDTH as u64 * MAX_GRADIENT_TEXTURE_ROWS as u64) < (1 << (32 - instance::PAINT_SHIFT)));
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
    /// For textures with one byte per texel: the bind group of the quad pipeline.
    mask_bind_group: Option<wgpu::BindGroup>,
    state: Arc<TextureState>,
}

impl Texture {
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

    /// The same texture, whose texels have another alpha type.
    fn with_alpha(self, alpha: AlphaType) -> Self {
        Self {
            state: Arc::new(self.state.with_alpha(alpha)),
            ..self
        }
    }

    pub(crate) fn bytes_per_texel(&self) -> usize {
        self.texture.format().block_copy_size(None).unwrap_or(4) as usize
    }
}

/// What the last `Renderer::render()` did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    pub draw_calls: u32,
    /// Instances of the shape and texture pipelines.
    pub instances: u32,
    /// Instances of the quad pipeline, which draws path coverage and masks.
    pub quads: u32,
    /// Bytes written to the GPU for the draw list: instances, coverage bytes, gradient data and image instances.
    pub upload_bytes: u64,
    /// The gradients whose data the draw list uploaded. A gradient that several draws use counts once.
    pub gradients: u32,
    /// The textures of coverage bytes that the draw list used.
    pub alpha_textures: u32,
    /// Draws that were not drawn, because their coverage bytes or their gradient data did not fit.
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
    /// The most bytes of textures of the pool in use at once during the list.
    pub blur_texture_bytes: u64,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pipeline {
    FillSourceOver,
    FillReplace,
    /// destination * (1 - coverage). The first half of an antialiased fill with BlendMode::Source.
    FillErase,
    /// destination + source * coverage. The second half of an antialiased fill with BlendMode::Source.
    FillAdd,
    TextureSourceOver,
    TextureReplace,
}

impl Pipeline {
    /// All pipelines, in the order of their values.
    const ALL: [Self; 6] = [
        Self::FillSourceOver,
        Self::FillReplace,
        Self::FillErase,
        Self::FillAdd,
        Self::TextureSourceOver,
        Self::TextureReplace,
    ];

    fn samples_texture(self) -> bool {
        matches!(self, Self::TextureSourceOver | Self::TextureReplace)
    }

    fn blend(self) -> Option<wgpu::BlendState> {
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
            Self::FillSourceOver | Self::TextureSourceOver => blend(One, OneMinusSrcAlpha),
            Self::FillReplace | Self::TextureReplace => None,
            Self::FillErase => blend(Zero, OneMinusSrcAlpha),
            Self::FillAdd => blend(One, One),
        }
    }
}

/// The pipelines of image draws. Their blending is that of the fill pipeline of the same name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImagePipeline {
    SourceOver,
    Replace,
    Erase,
    Add,
}

impl ImagePipeline {
    const ALL: [Self; 4] = [Self::SourceOver, Self::Replace, Self::Erase, Self::Add];

    fn blend(self) -> Option<wgpu::BlendState> {
        match self {
            Self::SourceOver => Pipeline::FillSourceOver,
            Self::Replace => Pipeline::FillReplace,
            Self::Erase => Pipeline::FillErase,
            Self::Add => Pipeline::FillAdd,
        }
        .blend()
    }
}

enum Step<'a> {
    Scissor {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    },
    Draw {
        pipeline: Pipeline,
        texture: Option<&'a Texture>,
        instances: Range<u32>,
    },
    /// A range of quad instances. The alpha texture and the mask texture are None if no quad of the step reads them.
    Quads {
        alpha_texture: Option<u32>,
        mask: Option<&'a Texture>,
        instances: Range<u32>,
    },
    /// A range of image instances that read the textures of one bind group.
    Images {
        pipeline: ImagePipeline,
        bind_group: wgpu::BindGroup,
        instances: Range<u32>,
    },
    /// A range of shadow instances. Each reads the page of its region and the page of its clip, see `ShadowPages`.
    Shadows {
        instances: Range<u32>,
    },
}

/// A step of the pass that draws the shapes of the shadows into a page.
enum MaskStep<'a> {
    /// Limits the following draws to a rect of the page.
    Scissor(IntRect),
    /// Fills of rects and rounded rects in white, drawn over the page with source-over, or subtracted from it.
    Fills { subtract: bool, instances: Range<u32> },
    Quads {
        alpha_texture: Option<u32>,
        mask: Option<&'a Texture>,
        instances: Range<u32>,
    },
}

/// A texture of the pool that holds regions of shadows at one level, and another one for the pass between the two
/// axes of their blurs.
struct ShadowPage<'a> {
    size: (u32, u32),
    shelves: Shelves,
    mask: Option<PooledTexture>,
    temp: Option<PooledTexture>,
    steps: Vec<MaskStep<'a>>,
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

/// What the render pass has bound, so that it binds only what changes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bound {
    Pipeline(Pipeline),
    QuadPipeline,
    ImagePipeline(ImagePipeline),
    ShadowPipeline,
}

/// What group 0 of the shape and texture pipelines holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group0 {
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

/// Draws lists of rects, rounded rects, textures, path coverage, masks and shadows into textures, and blurs textures.
///
/// It needs no device features and stays within `wgpu::Limits::downlevel_webgl2_defaults()`: it uses no storage
/// buffers, no uniform buffers and one vertex buffer. The texture pipelines use one bind group with one texture and one
/// sampler, the shape pipelines one bind group with the gradient texture, the quad pipeline three bind groups with
/// one texture each, and the image pipelines and the pipeline that makes mip levels one bind group with two textures
/// and one texture. The shadow pipeline uses two bind groups of the layout of the texture pipelines, the blur passes
/// that and the one of the gradient texture. Textures are only sampled through loads, except by `Draw::DrawTexture`,
/// `Draw::DrawMaskTransformed`, and the shadows and blurs that run at a coarser level. The renderer draws into
/// textures of `TEXTURE_FORMAT`, and the passes of shadows and blurs also into textures of `R8Unorm`, which every
/// device can draw into, blend and filter.
pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    texture_bind_group_layout: wgpu::BindGroupLayout,
    /// One texture that the quad pipeline loads texels from.
    quad_bind_group_layout: wgpu::BindGroupLayout,
    /// The texture of gradient data, at binding 2, for the shape pipelines and the quad pipeline.
    gradient_bind_group_layout: wgpu::BindGroupLayout,
    bilinear_sampler: wgpu::Sampler,
    pipelines: [wgpu::RenderPipeline; Pipeline::ALL.len()],
    quad_pipeline: wgpu::RenderPipeline,
    /// The base level and the mip levels of a texture, for the image pipelines.
    image_bind_group_layout: wgpu::BindGroupLayout,
    image_pipelines: [wgpu::RenderPipeline; ImagePipeline::ALL.len()],
    mip_generator: MipGenerator,
    /// Each holds IMAGES_PER_BUFFER image instances.
    image_buffers: Vec<wgpu::Buffer>,
    images: Vec<ImageInstance>,
    /// Each holds INSTANCES_PER_BUFFER instances. The renderer keeps the ones that the last draw list used.
    instance_buffers: Vec<wgpu::Buffer>,
    instances: Vec<Instance>,
    /// Each holds QUADS_PER_BUFFER quad instances.
    quad_buffers: Vec<wgpu::Buffer>,
    quads: Vec<QuadInstance>,
    /// The textures of coverage bytes, and their bytes for the next upload. The renderer keeps both between draw
    /// lists, and writes the bytes of each list again.
    alpha_textures: Vec<DataTexture>,
    alpha_bytes: Vec<Vec<u8>>,
    /// Binds a texture of one transparent texel where a step of quads reads no alpha or mask texture.
    empty_bind_group: wgpu::BindGroup,
    /// The texture of gradient data, and the texels and places of the gradients of a list, by the gradient's address.
    /// The renderer keeps them between draw lists, and writes the gradients of each list again.
    gradient_texture: Option<DataTexture>,
    gradient_texels: Vec<[f32; 4]>,
    gradient_headers: HashMap<usize, u32>,
    /// Binds a texture of one texel where no gradient texture exists yet.
    empty_gradient_bind_group: wgpu::BindGroup,
    /// Fills into textures of one byte per texel, drawn over what they hold with source-over or subtracted from it,
    /// and quads, drawn with source-over.
    mask_fill_pipelines: [wgpu::RenderPipeline; 2],
    mask_quad_pipeline: wgpu::RenderPipeline,
    shadow_pipeline: wgpu::RenderPipeline,
    /// Binds a texture of one transparent texel in the layout of `Texture::bind_group`, where a shadow reads no page.
    empty_texture_bind_group: wgpu::BindGroup,
    blur_pipelines: BlurPipelines,
    pool: TexturePool,
    /// The kernels of the blurs of a list, and the texture that holds them. The renderer keeps both between lists.
    kernels: KernelTable,
    kernel_texture: Option<DataTexture>,
    /// The instances of the passes of blurs, and the buffer that holds them.
    blur_instances: Vec<BlurInstance>,
    blur_buffer: Option<wgpu::Buffer>,
    /// Each holds SHADOWS_PER_BUFFER shadow instances.
    shadow_buffers: Vec<wgpu::Buffer>,
    shadow_instances: Vec<ShadowInstance>,
    next_atlas_id: AtomicU32,
    last_stats: RenderStats,
}

impl Renderer {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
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

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor_renderer primitives"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(
                    include_str!("coverage.wgsl"),
                    include_str!("primitives.wgsl"),
                    include_str!("gradient.wgsl")
                )
                .into(),
            ),
        });
        let fill_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer fill"),
            bind_group_layouts: &[Some(&gradient_bind_group_layout)],
            immediate_size: 0,
        });
        let texture_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer texture"),
            bind_group_layouts: &[Some(&texture_bind_group_layout)],
            immediate_size: 0,
        });
        let pipelines = Pipeline::ALL.map(|pipeline| {
            let (layout, entry) = if pipeline.samples_texture() {
                (&texture_layout, "texture_fragment")
            } else {
                (&fill_layout, "fill_fragment")
            };
            create_pipeline(device, &module, layout, entry, TEXTURE_FORMAT, pipeline.blend())
        });
        // The shapes of shadows are drawn in white into a texture of one byte per texel, which takes the red channel,
        // with source-over blending, as Skia draws the glyphs of a text shadow into a layer. The inner part of a ring is
        // subtracted.
        let subtract = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::ReverseSubtract,
        };
        let subtract = Some(wgpu::BlendState {
            color: subtract,
            alpha: subtract,
        });
        let mask_fill_pipelines = [Pipeline::FillSourceOver.blend(), subtract].map(|blend| {
            create_pipeline(
                device,
                &module,
                &fill_layout,
                "fill_fragment",
                wgpu::TextureFormat::R8Unorm,
                blend,
            )
        });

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
        let quad_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor_renderer quads"),
            source: wgpu::ShaderSource::Wgsl(concat!(include_str!("quads.wgsl"), include_str!("gradient.wgsl")).into()),
        });
        // Group 0 holds the alpha texture, group 1 the mask texture and group 2 the gradient texture.
        let quad_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer quads"),
            bind_group_layouts: &[
                Some(&quad_bind_group_layout),
                Some(&quad_bind_group_layout),
                Some(&gradient_bind_group_layout),
            ],
            immediate_size: 0,
        });
        let quad_pipeline = create_quad_pipeline(
            device,
            &quad_module,
            &quad_layout,
            TEXTURE_FORMAT,
            Pipeline::FillSourceOver.blend(),
        );
        let mask_quad_pipeline = create_quad_pipeline(
            device,
            &quad_module,
            &quad_layout,
            wgpu::TextureFormat::R8Unorm,
            Pipeline::FillSourceOver.blend(),
        );

        let shadow_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor_renderer shadows"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(
                    include_str!("coverage.wgsl"),
                    include_str!("region.wgsl"),
                    include_str!("shadow.wgsl")
                )
                .into(),
            ),
        });
        // Group 0 holds the page of the region of a shadow, group 1 the page of its clip.
        let shadow_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer shadows"),
            bind_group_layouts: &[Some(&texture_bind_group_layout), Some(&texture_bind_group_layout)],
            immediate_size: 0,
        });
        let shadow_pipeline = create_shadow_pipeline(device, &shadow_module, &shadow_layout);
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
        let image_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor_renderer images"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(include_str!("coverage.wgsl"), include_str!("images.wgsl")).into(),
            ),
        });
        let image_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer images"),
            bind_group_layouts: &[Some(&image_bind_group_layout)],
            immediate_size: 0,
        });
        let image_pipelines = ImagePipeline::ALL
            .map(|pipeline| create_image_pipeline(device, &image_module, &image_layout, pipeline.blend()));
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

        Self {
            device: device.clone(),
            queue: queue.clone(),
            texture_bind_group_layout,
            quad_bind_group_layout,
            gradient_bind_group_layout,
            bilinear_sampler,
            pipelines,
            quad_pipeline,
            image_bind_group_layout,
            image_pipelines,
            mip_generator: MipGenerator::new(device),
            image_buffers: Vec::new(),
            images: Vec::new(),
            instance_buffers: Vec::new(),
            instances: Vec::new(),
            quad_buffers: Vec::new(),
            quads: Vec::new(),
            alpha_textures: Vec::new(),
            alpha_bytes: Vec::new(),
            empty_bind_group,
            gradient_texture: None,
            gradient_texels: Vec::new(),
            gradient_headers: HashMap::new(),
            empty_gradient_bind_group,
            mask_fill_pipelines,
            mask_quad_pipeline,
            shadow_pipeline,
            empty_texture_bind_group,
            blur_pipelines,
            pool: TexturePool::default(),
            kernels: KernelTable::default(),
            kernel_texture: None,
            blur_instances: Vec::new(),
            blur_buffer: None,
            shadow_buffers: Vec::new(),
            shadow_instances: Vec::new(),
            next_atlas_id: AtomicU32::new(0),
            last_stats: RenderStats::default(),
        }
    }

    /// What the last `render()` did.
    pub fn last_render_stats(&self) -> RenderStats {
        self.last_stats
    }

    /// The longest side of a texture that the device allows.
    pub fn max_texture_size(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d
    }

    pub(crate) fn next_atlas_id(&self) -> u32 {
        self.next_atlas_id.fetch_add(1, Ordering::Relaxed)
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

    /// Makes a texture that holds decoded pixels: BGRA, 8 bits per channel, with the alpha type that the pixels have.
    /// Row y starts at `pixels[y * stride]`. Draws only sample the texture; it is never a draw target.
    ///
    /// The texture takes `width * height * 4` bytes of GPU memory, and a third more once a draw reads mip levels of it.
    /// The pixels are copied into a staging buffer at once and go to the texture with the next submission.
    pub fn create_image(
        &self,
        width: u32,
        height: u32,
        alpha: AlphaType,
        pixels: &[u8],
        stride: usize,
    ) -> Result<Texture, ImageError> {
        check_image_pixels(width, height, pixels.len(), stride)?;
        if width > self.max_texture_size() || height > self.max_texture_size() {
            return Err(ImageError::TooLarge);
        }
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
        let texture = self.wrap_texture(texture).with_alpha(alpha);
        self.upload(
            &texture,
            IntRect::new(0, 0, width as i32, height as i32),
            pixels,
            stride,
        );
        Ok(texture)
    }

    /// Replaces all pixels of a texture, as the next frame of an animated image does. The pixels have the size and the
    /// alpha type of the texture.
    pub fn update_image(&self, texture: &Texture, pixels: &[u8], stride: usize) -> Result<(), ImageError> {
        let (width, height) = (texture.width(), texture.height());
        check_image_pixels(width, height, pixels.len(), stride)?;
        if texture.texture.format() != TEXTURE_FORMAT {
            return Err(ImageError::Invalid);
        }
        self.upload(texture, IntRect::new(0, 0, width as i32, height as i32), pixels, stride);
        Ok(())
    }

    /// Makes a page of an atlas. A mask page has one byte per texel and is never a draw target.
    pub(crate) fn create_atlas_texture(&self, format: AtlasFormat, width: u32, height: u32) -> Texture {
        match format {
            AtlasFormat::Color => self.create_texture(width, height),
            AtlasFormat::Mask => {
                let texture = create_byte_texture(&self.device, "compositor_renderer mask atlas", width, height);
                let mask_bind_group = create_quad_bind_group(&self.device, &self.quad_bind_group_layout, &texture);
                Texture {
                    mask_bind_group: Some(mask_bind_group),
                    ..self.wrap_texture(texture)
                }
            }
        }
    }

    /// Copies all texels of `source` to the top-left corner of `destination`, which must be at least as large.
    pub(crate) fn copy_texture(&self, source: &Texture, destination: &Texture) {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_texture(
            source.texture.as_image_copy(),
            destination.texture.as_image_copy(),
            source.texture.size(),
        );
        self.queue.submit([encoder.finish()]);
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

    /// Writes pixels into a rect of the texture. Row y of the rect starts at `pixels[y * stride]`.
    pub fn upload(&self, texture: &Texture, rect: IntRect, pixels: &[u8], stride: usize) {
        let Some(copy) = TexelCopy::new(texture, rect, pixels.len(), stride) else {
            return;
        };
        texture.state.texels_change();
        self.queue.write_texture(
            copy.texture_info(texture),
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride as u32),
                rows_per_image: None,
            },
            copy.extent(),
        );
    }

    /// Reads a rect of the texture into `pixels`, after all draws so far are done. Row y of the rect goes to
    /// `pixels[y * stride]`. This blocks until the GPU is done.
    pub fn read_back(
        &self,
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
        let max_rows = (self.device.limits().max_buffer_size / padded_row_size as u64).max(1);
        let band_height = copy.height.min(u32::try_from(max_rows).unwrap_or(u32::MAX));
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("compositor_renderer read back"),
            size: (padded_row_size * band_height as usize) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        for band_top in (0..copy.height).step_by(band_height as usize) {
            let band = TexelCopy {
                y: copy.y + band_top,
                height: band_height.min(copy.height - band_top),
                ..copy
            };
            self.read_band(texture, &band, &buffer, padded_row_size)?;
            let mapped = buffer.slice(..).get_mapped_range().map_err(|_| ReadbackError)?;
            for (row, source) in mapped.chunks(padded_row_size).take(band.height as usize).enumerate() {
                pixels[(band_top as usize + row) * stride..][..row_size].copy_from_slice(&source[..row_size]);
            }
            drop(mapped);
            buffer.unmap();
        }
        Ok(())
    }

    /// Copies a band of rows into the buffer, and maps the buffer once the GPU is done.
    fn read_band(
        &self,
        texture: &Texture,
        band: &TexelCopy,
        buffer: &wgpu::Buffer,
        padded_row_size: usize,
    ) -> Result<(), ReadbackError> {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            band.texture_info(texture),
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
        let submission = self.queue.submit([encoder.finish()]);
        let (sender, receiver) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| {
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

    /// Runs a draw list on the target and submits it to the GPU. Later draw lists may sample the target. Nothing is
    /// drawn into a texture that only holds decoded pixels or mask coverage.
    pub fn render(&mut self, target: &Texture, draws: &[Draw]) {
        if !target.texture.usage().contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
            || target.texture.format() != TEXTURE_FORMAT
        {
            return;
        }
        target.state.texels_change();
        let mut draws = draws;
        let mut load = wgpu::LoadOp::Load;
        if let Some((Draw::Clear(color), rest)) = draws.split_first() {
            let [red, green, blue, alpha] = color.premultiplied().map(f64::from);
            load = wgpu::LoadOp::Clear(wgpu::Color {
                r: red,
                g: green,
                b: blue,
                a: alpha,
            });
            draws = rest;
        }

        let target_size = (target.width(), target.height());
        let max_region_side = self.max_texture_size().min(blur::MAX_POOL_SIDE);
        let mut batches = Batches {
            instances: std::mem::take(&mut self.instances),
            quads: std::mem::take(&mut self.quads),
            alpha_bytes: std::mem::take(&mut self.alpha_bytes),
            used_alpha_textures: 0,
            alpha_texture_capacity: ALPHA_TEXTURE_WIDTH as usize * self.max_alpha_texture_rows() as usize,
            gradient_texels: std::mem::take(&mut self.gradient_texels),
            gradient_headers: std::mem::take(&mut self.gradient_headers),
            gradient_capacity: GRADIENT_TEXTURE_WIDTH as usize * self.max_gradient_texture_rows() as usize,
            images: std::mem::take(&mut self.images),
            mip_jobs: Vec::new(),
            shadow_instances: std::mem::take(&mut self.shadow_instances),
            shadow_jobs: Vec::new(),
            kernels: std::mem::take(&mut self.kernels),
            max_region_side,
            device: self.device.clone(),
            image_bind_group_layout: self.image_bind_group_layout.clone(),
            target: target.state.clone(),
            steps: Vec::new(),
            target_size,
            scissor: (0, 0, target_size.0, target_size.1),
            scissor_is_empty: false,
            dropped_draws: 0,
        };
        batches.instances.clear();
        batches.quads.clear();
        batches.images.clear();
        batches.gradient_texels.clear();
        batches.gradient_headers.clear();
        batches.shadow_instances.clear();
        batches.kernels.clear();
        for draw in draws {
            batches.add(draw);
        }
        let mut blur_instances = std::mem::take(&mut self.blur_instances);
        blur_instances.clear();
        let shadow_passes = batches.place_shadows(
            &mut ShadowResources {
                device: &self.device,
                pool: &mut self.pool,
                texture_layout: &self.texture_bind_group_layout,
                sampler: &self.bilinear_sampler,
            },
            &mut blur_instances,
        );
        let mut stats = RenderStats {
            instances: batches.instances.len() as u32,
            quads: batches.quads.len() as u32,
            alpha_textures: batches.used_alpha_textures as u32,
            gradients: batches.gradient_headers.len() as u32,
            dropped_draws: batches.dropped_draws,
            image_instances: batches.images.len() as u32,
            shadows: batches.shadow_instances.len() as u32,
            shadow_regions: shadow_passes.regions,
            ..RenderStats::default()
        };
        stats.upload_bytes += self.upload_instances(&batches.instances);
        stats.upload_bytes += self.upload_quads(&batches.quads);
        stats.upload_bytes += self.upload_alpha_bytes(&mut batches.alpha_bytes[..batches.used_alpha_textures]);
        stats.upload_bytes += self.upload_gradient_texels(&batches.gradient_texels);
        stats.upload_bytes += self.upload_images(&batches.images);
        stats.upload_bytes += self.upload_shadows(&batches.shadow_instances);
        stats.upload_bytes += self.upload_blur_instances(&blur_instances);
        stats.upload_bytes += self.upload_kernels(&batches.kernels);
        let gradient_bind_group = self
            .gradient_texture
            .as_ref()
            .map_or(&self.empty_gradient_bind_group, |texture| &texture.bind_group);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        // The mip levels that the draws read are made first, then the regions of the shadows.
        stats.mip_levels_made = self.mip_generator.encode(&self.device, &mut encoder, &batches.mip_jobs);
        let (shadow_passes_recorded, shadow_draw_calls) = self.encode_shadow_passes(&mut encoder, &shadow_passes);
        stats.passes = stats.mip_levels_made + shadow_passes_recorded + 1;
        stats.draw_calls = shadow_draw_calls;
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("compositor_renderer draw list"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            // The shape and texture pipelines, the quad pipeline and the image pipelines have different bind group
            // layouts, so the bind groups are set again after a change between them.
            let mut current_pipeline = None;
            let mut current_group0 = None;
            let mut current_alpha_texture = None;
            let mut current_mask = None;
            let mut current_image_bind_group = None;
            let mut current_shadow_pages = None;
            let mut current_buffer = None;
            for step in &batches.steps {
                match step {
                    Step::Scissor { x, y, width, height } => pass.set_scissor_rect(*x, *y, *width, *height),
                    Step::Draw {
                        pipeline,
                        texture,
                        instances,
                    } => {
                        if current_pipeline != Some(Bound::Pipeline(*pipeline)) {
                            if !matches!(current_pipeline, Some(Bound::Pipeline(_))) {
                                current_group0 = None;
                            }
                            pass.set_pipeline(&self.pipelines[*pipeline as usize]);
                            current_pipeline = Some(Bound::Pipeline(*pipeline));
                        }
                        // Texture draws read their texture from group 0, fills the gradient texture.
                        let group0 = texture.map_or(Group0::Gradients, |texture| {
                            Group0::Texture(std::ptr::from_ref(texture))
                        });
                        if current_group0 != Some(group0) {
                            let bind_group = texture.map_or(gradient_bind_group, |texture| &texture.bind_group);
                            pass.set_bind_group(0, bind_group, &[]);
                            current_group0 = Some(group0);
                        }
                        // A step never spans two buffers, see Batches::push().
                        let buffer = instances.start as usize / INSTANCES_PER_BUFFER;
                        if current_buffer != Some(BoundBuffer::Instances(buffer)) {
                            pass.set_vertex_buffer(0, self.instance_buffers[buffer].slice(..));
                            current_buffer = Some(BoundBuffer::Instances(buffer));
                        }
                        let first = (buffer * INSTANCES_PER_BUFFER) as u32;
                        pass.draw(0..6, instances.start - first..instances.end - first);
                        stats.draw_calls += 1;
                    }
                    Step::Quads {
                        alpha_texture,
                        mask,
                        instances,
                    } => {
                        if current_pipeline != Some(Bound::QuadPipeline) {
                            pass.set_pipeline(&self.quad_pipeline);
                            pass.set_bind_group(2, gradient_bind_group, &[]);
                            current_pipeline = Some(Bound::QuadPipeline);
                            current_group0 = None;
                            current_alpha_texture = None;
                            current_mask = None;
                        }
                        // A step that reads no alpha or mask texture keeps what is bound, if anything is.
                        if must_bind(current_alpha_texture, *alpha_texture) {
                            let bind_group = alpha_texture
                                .and_then(|index| self.alpha_textures.get(index as usize))
                                .map_or(&self.empty_bind_group, |texture| &texture.bind_group);
                            pass.set_bind_group(0, bind_group, &[]);
                            current_alpha_texture = Some(*alpha_texture);
                        }
                        let mask_pointer = mask.map(std::ptr::from_ref);
                        if must_bind(current_mask, mask_pointer) {
                            let bind_group = mask
                                .and_then(|mask| mask.mask_bind_group.as_ref())
                                .unwrap_or(&self.empty_bind_group);
                            pass.set_bind_group(1, bind_group, &[]);
                            current_mask = Some(mask_pointer);
                        }
                        // A step never spans two buffers, see Batches::push_quad().
                        let buffer = instances.start as usize / QUADS_PER_BUFFER;
                        if current_buffer != Some(BoundBuffer::Quads(buffer)) {
                            pass.set_vertex_buffer(0, self.quad_buffers[buffer].slice(..));
                            current_buffer = Some(BoundBuffer::Quads(buffer));
                        }
                        let first = (buffer * QUADS_PER_BUFFER) as u32;
                        pass.draw(0..6, instances.start - first..instances.end - first);
                        stats.draw_calls += 1;
                    }
                    Step::Images {
                        pipeline,
                        bind_group,
                        instances,
                    } => {
                        if current_pipeline != Some(Bound::ImagePipeline(*pipeline)) {
                            if !matches!(current_pipeline, Some(Bound::ImagePipeline(_))) {
                                current_image_bind_group = None;
                            }
                            pass.set_pipeline(&self.image_pipelines[*pipeline as usize]);
                            current_pipeline = Some(Bound::ImagePipeline(*pipeline));
                        }
                        if current_image_bind_group.as_ref() != Some(bind_group) {
                            pass.set_bind_group(0, bind_group, &[]);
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
                        stats.draw_calls += 1;
                    }
                    Step::Shadows { instances } => {
                        if current_pipeline != Some(Bound::ShadowPipeline) {
                            pass.set_pipeline(&self.shadow_pipeline);
                            current_pipeline = Some(Bound::ShadowPipeline);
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
                        let mut start = instances.start;
                        while start < instances.end {
                            let pages = shadow_passes.instance_pages[start as usize];
                            let mut end = start + 1;
                            while end < instances.end && shadow_passes.instance_pages[end as usize] == pages {
                                end += 1;
                            }
                            if current_shadow_pages != Some(pages) {
                                pass.set_bind_group(
                                    0,
                                    shadow_passes.page_bind_group(pages.mask, &self.empty_texture_bind_group),
                                    &[],
                                );
                                pass.set_bind_group(
                                    1,
                                    shadow_passes.page_bind_group(pages.clip, &self.empty_texture_bind_group),
                                    &[],
                                );
                                current_shadow_pages = Some(pages);
                            }
                            pass.draw(0..6, start - first..end - first);
                            stats.draw_calls += 1;
                            start = end;
                        }
                    }
                }
            }
        }
        self.queue.submit([encoder.finish()]);
        for page in shadow_passes.pages {
            for texture in [page.mask, page.temp].into_iter().flatten() {
                self.pool.release(texture);
            }
        }
        stats.blur_texture_bytes = self.pool.end_round();
        self.instances = batches.instances;
        self.quads = batches.quads;
        self.alpha_bytes = batches.alpha_bytes;
        self.gradient_texels = batches.gradient_texels;
        self.gradient_headers = batches.gradient_headers;
        self.images = batches.images;
        self.shadow_instances = batches.shadow_instances;
        self.kernels = batches.kernels;
        self.blur_instances = blur_instances;
        self.last_stats = stats;
    }

    fn max_alpha_texture_rows(&self) -> u32 {
        self.max_texture_size().min(MAX_ALPHA_TEXTURE_ROWS)
    }

    fn max_gradient_texture_rows(&self) -> u32 {
        self.max_texture_size().min(MAX_GRADIENT_TEXTURE_ROWS)
    }

    /// Returns the number of bytes written.
    fn upload_instances(&mut self, instances: &[Instance]) -> u64 {
        let buffer_count = instances.len().div_ceil(INSTANCES_PER_BUFFER);
        // Drop the buffers that a longer list needed before.
        self.instance_buffers.truncate(buffer_count.max(1));
        while self.instance_buffers.len() < buffer_count {
            self.instance_buffers
                .push(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("compositor_renderer instances"),
                    size: (INSTANCES_PER_BUFFER * size_of::<Instance>()) as u64,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
        }
        for (buffer, chunk) in self.instance_buffers.iter().zip(instances.chunks(INSTANCES_PER_BUFFER)) {
            self.queue.write_buffer(buffer, 0, bytemuck::cast_slice(chunk));
        }
        size_of_val(instances) as u64
    }

    /// Returns the number of bytes written.
    fn upload_images(&mut self, images: &[ImageInstance]) -> u64 {
        let buffer_count = images.len().div_ceil(IMAGES_PER_BUFFER);
        // Drop the buffers that a longer list needed before.
        self.image_buffers.truncate(buffer_count.max(1));
        while self.image_buffers.len() < buffer_count {
            self.image_buffers
                .push(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("compositor_renderer images"),
                    size: (IMAGES_PER_BUFFER * size_of::<ImageInstance>()) as u64,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
        }
        for (buffer, chunk) in self.image_buffers.iter().zip(images.chunks(IMAGES_PER_BUFFER)) {
            self.queue.write_buffer(buffer, 0, bytemuck::cast_slice(chunk));
        }
        size_of_val(images) as u64
    }

    /// Returns the number of bytes written.
    fn upload_quads(&mut self, quads: &[QuadInstance]) -> u64 {
        let buffer_count = quads.len().div_ceil(QUADS_PER_BUFFER);
        // Drop the buffers that a longer list needed before.
        self.quad_buffers.truncate(buffer_count.max(1));
        while self.quad_buffers.len() < buffer_count {
            self.quad_buffers
                .push(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("compositor_renderer quads"),
                    size: (QUADS_PER_BUFFER * size_of::<QuadInstance>()) as u64,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
        }
        for (buffer, chunk) in self.quad_buffers.iter().zip(quads.chunks(QUADS_PER_BUFFER)) {
            self.queue.write_buffer(buffer, 0, bytemuck::cast_slice(chunk));
        }
        size_of_val(quads) as u64
    }

    /// Writes the coverage bytes of each alpha texture that the draw list uses, in whole rows, and makes textures
    /// larger where needed. Returns the number of bytes written.
    fn upload_alpha_bytes(&mut self, pages: &mut [Vec<u8>]) -> u64 {
        let width = ALPHA_TEXTURE_WIDTH as usize;
        let mut written = 0;
        for (index, bytes) in pages.iter_mut().enumerate() {
            let rows = bytes.len().div_ceil(width).max(1) as u32;
            bytes.resize(rows as usize * width, 0);
            let needs_texture = self
                .alpha_textures
                .get(index)
                .is_none_or(|texture| texture.texture.height() < rows);
            if needs_texture {
                // Textures grow in powers of two, so that a list that grows a little does not make new ones each time.
                let height = rows.next_power_of_two().clamp(64, self.max_alpha_texture_rows());
                let texture =
                    create_byte_texture(&self.device, "compositor_renderer alphas", ALPHA_TEXTURE_WIDTH, height);
                let bind_group = create_quad_bind_group(&self.device, &self.quad_bind_group_layout, &texture);
                let alpha_texture = DataTexture { texture, bind_group };
                if index < self.alpha_textures.len() {
                    self.alpha_textures[index] = alpha_texture;
                } else {
                    self.alpha_textures.push(alpha_texture);
                }
            }
            self.queue.write_texture(
                self.alpha_textures[index].texture.as_image_copy(),
                bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(ALPHA_TEXTURE_WIDTH),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: ALPHA_TEXTURE_WIDTH,
                    height: rows,
                    depth_or_array_layers: 1,
                },
            );
            written += bytes.len() as u64;
        }
        written
    }

    /// Writes the gradient data of the draw list, and makes the texture larger where needed. Returns the number of
    /// bytes written.
    fn upload_gradient_texels(&mut self, texels: &[[f32; 4]]) -> u64 {
        if texels.is_empty() {
            return 0;
        }
        let rows = texels.len().div_ceil(GRADIENT_TEXTURE_WIDTH as usize) as u32;
        if self
            .gradient_texture
            .as_ref()
            .is_none_or(|texture| texture.texture.height() < rows)
        {
            let height = rows
                .next_power_of_two()
                .clamp(FIRST_GRADIENT_TEXTURE_ROWS, self.max_gradient_texture_rows());
            let texture = create_gradient_texture(&self.device, GRADIENT_TEXTURE_WIDTH, height);
            let bind_group = create_gradient_bind_group(&self.device, &self.gradient_bind_group_layout, &texture);
            self.gradient_texture = Some(DataTexture { texture, bind_group });
        }
        let Some(gradient_texture) = &self.gradient_texture else {
            return 0;
        };
        write_texel_rows(&self.queue, &gradient_texture.texture, GRADIENT_TEXTURE_WIDTH, texels);
        size_of_val(texels) as u64
    }

    /// Writes the kernel weights of the blurs of a list or a blur, and makes the texture larger where needed. Returns
    /// the number of bytes written.
    fn upload_kernels(&mut self, kernels: &KernelTable) -> u64 {
        let texels = &kernels.texels;
        if texels.is_empty() {
            return 0;
        }
        let rows = texels.len().div_ceil(KERNEL_TEXTURE_WIDTH as usize) as u32;
        if self
            .kernel_texture
            .as_ref()
            .is_none_or(|texture| texture.texture.height() < rows)
        {
            let height = rows.next_power_of_two().clamp(4, MAX_KERNEL_TEXTURE_ROWS);
            let texture = create_gradient_texture(&self.device, KERNEL_TEXTURE_WIDTH, height);
            let bind_group = create_gradient_bind_group(&self.device, &self.gradient_bind_group_layout, &texture);
            self.kernel_texture = Some(DataTexture { texture, bind_group });
        }
        let Some(kernel_texture) = &self.kernel_texture else {
            return 0;
        };
        write_texel_rows(&self.queue, &kernel_texture.texture, KERNEL_TEXTURE_WIDTH, texels);
        size_of_val(texels.as_slice()) as u64
    }

    /// Returns the number of bytes written.
    fn upload_shadows(&mut self, shadows: &[ShadowInstance]) -> u64 {
        let buffer_count = shadows.len().div_ceil(SHADOWS_PER_BUFFER);
        // Drop the buffers that a longer list needed before.
        self.shadow_buffers.truncate(buffer_count.max(1));
        while self.shadow_buffers.len() < buffer_count {
            self.shadow_buffers
                .push(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("compositor_renderer shadows"),
                    size: (SHADOWS_PER_BUFFER * size_of::<ShadowInstance>()) as u64,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
        }
        for (buffer, chunk) in self.shadow_buffers.iter().zip(shadows.chunks(SHADOWS_PER_BUFFER)) {
            self.queue.write_buffer(buffer, 0, bytemuck::cast_slice(chunk));
        }
        size_of_val(shadows) as u64
    }

    /// Writes the instances of the passes of blurs into one buffer, which grows in powers of two. Returns the number
    /// of bytes written.
    fn upload_blur_instances(&mut self, instances: &[BlurInstance]) -> u64 {
        if instances.is_empty() {
            return 0;
        }
        let size = size_of_val(instances) as u64;
        if self.blur_buffer.as_ref().is_none_or(|buffer| buffer.size() < size) {
            self.blur_buffer = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("compositor_renderer blurs"),
                size: size.next_power_of_two().max(4096),
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        if let Some(buffer) = &self.blur_buffer {
            self.queue.write_buffer(buffer, 0, bytemuck::cast_slice(instances));
        }
        size
    }

    /// Records the passes that make the regions of the shadows of a list: the shapes, the averages of the shapes that
    /// need a coarser level, and the blurs along x and along y. Returns the number of passes and of draw calls.
    fn encode_shadow_passes(&self, encoder: &mut wgpu::CommandEncoder, passes: &ShadowPasses<'_>) -> (u32, u32) {
        let mut pass_count = 0;
        let mut draw_calls = 0;
        for page in &passes.pages {
            let Some(mask) = &page.mask else {
                continue;
            };
            let mut pass = blur::begin_pass(encoder, "compositor_renderer shadow shapes", &mask.view, true);
            pass_count += 1;
            draw_calls += self.encode_mask_steps(&mut pass, page);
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
            let mut pass = blur::begin_pass(encoder, "compositor_renderer shadow levels", &mask.view, false);
            pass_count += 1;
            pass.set_pipeline(self.blur_pipelines.prepare(BlurFormat::Mask));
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
                let mut pass = blur::begin_pass(encoder, "compositor_renderer shadow blur", &target.view, clear);
                pass_count += 1;
                pass.set_pipeline(self.blur_pipelines.blur(BlurFormat::Mask));
                pass.set_bind_group(0, &source.bind_group, &[]);
                pass.set_bind_group(1, kernel_bind_group, &[]);
                pass.set_vertex_buffer(0, blur_buffer.slice(..));
                pass.draw(0..6, instances.clone());
                draw_calls += 1;
            }
        }
        (pass_count, draw_calls)
    }

    /// Records the draws of the shapes of a page. Returns the number of draw calls.
    fn encode_mask_steps(&self, pass: &mut wgpu::RenderPass<'_>, page: &ShadowPage<'_>) -> u32 {
        let mut draw_calls = 0;
        let mut bound_fills = None;
        let mut bound_quads = false;
        for step in &page.steps {
            match step {
                MaskStep::Scissor(rect) => {
                    pass.set_scissor_rect(rect.x as u32, rect.y as u32, rect.width as u32, rect.height as u32);
                }
                MaskStep::Fills { subtract, instances } => {
                    if bound_fills != Some(*subtract) {
                        pass.set_pipeline(&self.mask_fill_pipelines[usize::from(*subtract)]);
                        pass.set_bind_group(0, &self.empty_gradient_bind_group, &[]);
                        bound_fills = Some(*subtract);
                        bound_quads = false;
                    }
                    // A step never spans two buffers, see Batches::push_mask_fill().
                    let buffer = instances.start as usize / INSTANCES_PER_BUFFER;
                    pass.set_vertex_buffer(0, self.instance_buffers[buffer].slice(..));
                    let first = (buffer * INSTANCES_PER_BUFFER) as u32;
                    pass.draw(0..6, instances.start - first..instances.end - first);
                    draw_calls += 1;
                }
                MaskStep::Quads {
                    alpha_texture,
                    mask,
                    instances,
                } => {
                    if !bound_quads {
                        pass.set_pipeline(&self.mask_quad_pipeline);
                        pass.set_bind_group(2, &self.empty_gradient_bind_group, &[]);
                        bound_quads = true;
                        bound_fills = None;
                    }
                    let alpha = alpha_texture
                        .and_then(|index| self.alpha_textures.get(index as usize))
                        .map_or(&self.empty_bind_group, |texture| &texture.bind_group);
                    pass.set_bind_group(0, alpha, &[]);
                    let mask = mask
                        .and_then(|mask| mask.mask_bind_group.as_ref())
                        .unwrap_or(&self.empty_bind_group);
                    pass.set_bind_group(1, mask, &[]);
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

    /// Blurs the texels of a rect of `source` and writes a rect of the result into `destination`, as Skia's blur image
    /// filter does, with the edge mode of the request past the source rect. A sigma of zero on both axes copies the
    /// texels as they are. The passes are submitted to the GPU at once.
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
        let scale = (blur::level_scale(sigma_x), blur::level_scale(sigma_y));
        self.kernels.clear();
        let mut kernel_for = |sigma: f64, scale: u32| {
            if sigma > 0.0 {
                self.kernels.kernel(sigma, scale).map(Some).ok_or(BlurError::TooLarge)
            } else {
                Ok(None)
            }
        };
        let kernel_x = kernel_for(sigma_x, scale.0)?;
        let kernel_y = kernel_for(sigma_y, scale.1)?;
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
        instances.clear();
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
        self.upload_blur_instances(&instances);
        let kernels = std::mem::take(&mut self.kernels);
        self.upload_kernels(&kernels);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        if let Some(buffer) = &self.blur_buffer {
            let kernel_bind_group = self
                .kernel_texture
                .as_ref()
                .map_or(&self.empty_gradient_bind_group, |texture| &texture.bind_group);
            {
                let mut pass = blur::begin_pass(
                    &mut encoder,
                    "compositor_renderer blur prepare",
                    &textures[0].view,
                    true,
                );
                pass.set_pipeline(self.blur_pipelines.prepare(format));
                pass.set_bind_group(0, &source.bind_group, &[]);
                pass.set_vertex_buffer(0, buffer.slice(..));
                pass.draw(0..6, 0..1);
            }
            // Each axis reads one texture and writes the other.
            let mut current = 0;
            for index in 0..blurs {
                let next = 1 - current;
                let mut pass = blur::begin_pass(&mut encoder, "compositor_renderer blur", &textures[next].view, true);
                pass.set_pipeline(self.blur_pipelines.blur(format));
                pass.set_bind_group(0, &textures[current].bind_group, &[]);
                pass.set_bind_group(1, kernel_bind_group, &[]);
                pass.set_vertex_buffer(0, buffer.slice(..));
                let instance = index as u32 + 1;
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
            pass.set_pipeline(self.blur_pipelines.output());
            pass.set_bind_group(0, &textures[current].bind_group, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            let last = instances.len() as u32 - 1;
            pass.draw(0..6, last..last + 1);
        }
        destination.state.texels_change();
        self.queue.submit([encoder.finish()]);
        for texture in textures {
            self.pool.release(texture);
        }
        self.pool.end_round();
        self.blur_instances = instances;
        self.kernels = kernels;
        Ok(())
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

/// Writes texels into the rows of a texture that are `row_width` texels wide: the whole rows, then the start of the
/// last row.
fn write_texel_rows(queue: &wgpu::Queue, texture: &wgpu::Texture, row_width: u32, texels: &[[f32; 4]]) {
    let width = row_width as usize;
    let whole_rows = texels.len() / width;
    let (whole, rest) = texels.split_at(whole_rows * width);
    for (y, part, part_width, part_rows) in [
        (0, whole, row_width, whole_rows as u32),
        (whole_rows as u32, rest, rest.len() as u32, 1),
    ] {
        if part.is_empty() {
            continue;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x: 0, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(part),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(part_width * size_of::<[f32; 4]>() as u32),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: part_width,
                height: part_rows,
                depth_or_array_layers: 1,
            },
        );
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
        format: wgpu::TextureFormat::R8Unorm,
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
struct TexelCopy {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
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

    fn texture_info<'a>(&self, texture: &'a Texture) -> wgpu::TexelCopyTextureInfo<'a> {
        wgpu::TexelCopyTextureInfo {
            texture: &texture.texture,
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
    quads: Vec<QuadInstance>,
    images: Vec<ImageInstance>,
    /// The mip levels that the draws read and that are not up to date.
    mip_jobs: Vec<MipJob>,
    device: wgpu::Device,
    image_bind_group_layout: wgpu::BindGroupLayout,
    /// The state of the target, which no draw may read.
    target: Arc<TextureState>,
    /// The coverage bytes for each alpha texture, and how many textures the list fills so far.
    alpha_bytes: Vec<Vec<u8>>,
    used_alpha_textures: usize,
    alpha_texture_capacity: usize,
    /// The data of the gradients of the list, and the first texel of each gradient in it, by the gradient's address.
    gradient_texels: Vec<[f32; 4]>,
    gradient_headers: HashMap<usize, u32>,
    gradient_capacity: usize,
    /// The instances that draw the shadows of the list, and the jobs that make the regions that they read.
    shadow_instances: Vec<ShadowInstance>,
    shadow_jobs: Vec<ShadowJob<'a>>,
    kernels: KernelTable,
    /// The largest side of the region of a job at its level.
    max_region_side: u32,
    steps: Vec<Step<'a>>,
    target_size: (u32, u32),
    /// The current scissor rect, as (x, y, width, height) in target pixels.
    scissor: (u32, u32, u32, u32),
    scissor_is_empty: bool,
    dropped_draws: u32,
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
struct ShadowPasses<'a> {
    pages: Vec<ShadowPage<'a>>,
    /// For each shadow instance, the pages that it reads.
    instance_pages: Vec<ShadowPages>,
    /// For each page that gets averages of shapes at full resolution: the instances of the prepare pipeline, by the
    /// page that they read.
    prepares: Vec<(usize, SourceRuns)>,
    /// For each page with blurs: the instances of the pass along x and of the pass along y.
    blurs: Vec<(usize, Range<u32>, Range<u32>)>,
    regions: u32,
}

impl ShadowPasses<'_> {
    fn page_bind_group<'b>(&'b self, page: Option<u32>, empty: &'b wgpu::BindGroup) -> &'b wgpu::BindGroup {
        page.and_then(|page| self.pages.get(page as usize))
            .and_then(|page| page.mask.as_ref())
            .map_or(empty, |texture| &texture.bind_group)
    }
}

impl<'a> Batches<'a> {
    fn add(&mut self, draw: &Draw<'a>) {
        if self.scissor_is_empty && !matches!(draw, Draw::SetScissor(_)) {
            return;
        }
        let target_size = self.target_size;
        match *draw {
            Draw::Clear(color) => {
                let rect = Rect::new(0.0, 0.0, target_size.0 as f32, target_size.1 as f32);
                let premultiplied = color.premultiplied();
                if let Some(instance) =
                    instance::fill(rect, None, &Transform::IDENTITY, premultiplied, 0, false, target_size)
                {
                    self.push(Pipeline::FillReplace, None, instance);
                }
            }
            Draw::SetScissor(rect) => {
                let (x, y, width, height) = clamp_to_target(rect, target_size);
                // Draws under an empty scissor rect are skipped, so the empty rect never reaches the GPU.
                self.scissor_is_empty = width == 0 || height == 0;
                self.scissor = (x, y, width, height);
                if !self.scissor_is_empty {
                    self.steps.push(Step::Scissor { x, y, width, height });
                }
            }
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
                if let Some(instance) = instance::fill(rect, None, &transform, color, paint, antialias, target_size) {
                    self.push_fill(instance, blend_mode, antialias);
                }
            }
            Draw::FillRoundedRect {
                rect,
                radii,
                transform,
                paint,
                blend_mode,
            } => {
                let radii = instance::clamped_radii(radii, rect);
                let Some((color, paint)) = self.paint(paint, 1.0) else {
                    return;
                };
                if let Some(instance) = instance::fill(rect, radii, &transform, color, paint, true, target_size) {
                    self.push_fill(instance, blend_mode, true);
                }
            }
            Draw::DrawTexture {
                texture,
                source,
                destination,
                transform,
                filter,
                opacity,
                blend_mode,
            } => {
                let pipeline = match blend_mode {
                    BlendMode::SourceOver => Pipeline::TextureSourceOver,
                    BlendMode::Source => Pipeline::TextureReplace,
                };
                if let Some(instance) = instance::texture(source, destination, &transform, filter, opacity, target_size)
                {
                    self.push(pipeline, Some(texture), instance);
                }
            }
            Draw::FillCoverage {
                coverage,
                paint,
                opacity,
            } => self.add_coverage(coverage, paint, opacity),
            Draw::DrawImage {
                texture,
                source,
                destination,
                transform,
                filter,
                constraint,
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
                    target_size,
                };
                if let Some(instance) = image::image(source_texture, source, destination, constraint, &common) {
                    self.push_image(texture, instance, blend_mode);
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
                    target_size,
                };
                if let Some(instance) = image::repeated(source_texture, source, &tiling, area, &common) {
                    self.push_image(texture, instance, blend_mode);
                }
            }
            Draw::DrawMask {
                atlas,
                location,
                x,
                y,
                color,
                opacity,
            } => {
                let color = premultiplied_with_opacity(color, opacity);
                let rect = IntRect::new(x, y, location.rect.width, location.rect.height);
                if atlas.format() != AtlasFormat::Mask || color[3] <= 0.0 || !self.is_visible(rect) {
                    return;
                }
                let Some(texture) = atlas.texture_for(location) else {
                    return;
                };
                // Pages are at most 4096 texels wide and high, so each position fits 16 bits.
                let source = location.rect.x as u32 | (location.rect.y as u32) << 16;
                let quad = QuadInstance::new(rect, QuadKind::Mask, source, color, 0, target_size);
                self.push_quad(quad, None, Some(texture));
            }
            Draw::Shadow(shadow) => {
                let limits = shadow::Limits::new(self.scissor, target_size, self.max_region_side);
                match shadow::plan(shadow, &limits, &mut self.kernels) {
                    Ok(None) => {}
                    Err(shadow::Dropped) => self.dropped_draws += 1,
                    Ok(Some(Planned { instance, jobs })) => {
                        let index = self.shadow_instances.len() as u32;
                        self.shadow_instances.push(instance);
                        for mut job in jobs.into_iter().flatten() {
                            job.instance = index;
                            self.shadow_jobs.push(job);
                        }
                        self.push_shadow(index);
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
            } => {
                let color = premultiplied_with_opacity(color, opacity);
                if atlas.format() != AtlasFormat::Mask || color[3] <= 0.0 {
                    return;
                }
                let Some(texture) = atlas.texture_for(location) else {
                    return;
                };
                let rect = location.rect;
                let source = Rect::new(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32);
                if let Some(instance) = instance::texture(source, destination, &transform, filter, 1.0, target_size) {
                    self.push(
                        Pipeline::TextureSourceOver,
                        Some(texture),
                        instance.with_mask_color(color),
                    );
                }
            }
        }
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
        })
    }

    fn push_image(&mut self, texture: &Texture, instance: ImageInstance, blend_mode: BlendMode) {
        let bind_group = mipmap::image_bind_group(
            &self.device,
            &self.image_bind_group_layout,
            &texture.texture,
            &texture.state,
            instance.deepest_mip_level(),
            &mut self.mip_jobs,
        );
        match (blend_mode, instance.has_partial_coverage()) {
            (BlendMode::SourceOver, _) => self.push_image_instance(ImagePipeline::SourceOver, &bind_group, instance),
            (BlendMode::Source, false) => self.push_image_instance(ImagePipeline::Replace, &bind_group, instance),
            (BlendMode::Source, true) => {
                // As for fills, see push_fill(): the destination is scaled by 1 - coverage, then the image times the
                // coverage is added.
                self.push_image_instance(ImagePipeline::Erase, &bind_group, instance.erasing());
                self.push_image_instance(ImagePipeline::Add, &bind_group, instance);
            }
        }
    }

    /// Adds the instance to the last step if that step is a step of images with the same pipeline and bind group, and
    /// if the instance goes into the same instance buffer.
    fn push_image_instance(&mut self, pipeline: ImagePipeline, bind_group: &wgpu::BindGroup, instance: ImageInstance) {
        let index = self.images.len() as u32;
        self.images.push(instance);
        let starts_buffer = (index as usize).is_multiple_of(IMAGES_PER_BUFFER);
        if !starts_buffer
            && let Some(Step::Images {
                pipeline: last_pipeline,
                bind_group: last_bind_group,
                instances,
            }) = self.steps.last_mut()
            && *last_pipeline == pipeline
            && last_bind_group == bind_group
        {
            instances.end = index + 1;
            return;
        }
        self.steps.push(Step::Images {
            pipeline,
            bind_group: bind_group.clone(),
            instances: index..index + 1,
        });
    }

    /// Adds the quads of a path coverage. The solid quads need no coverage bytes. The other quads get their columns
    /// of coverage bytes copied into the alpha textures, and a quad that does not fit into the rest of a texture is
    /// cut at a column. If the bytes of all visible quads do not fit, the coverage is not drawn.
    fn add_coverage(&mut self, coverage: &Coverage, paint: Paint<'a>, opacity: f32) {
        if clamped_opacity(opacity) <= 0.0 {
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
        if color[3] <= 0.0 {
            return;
        }
        let target_size = self.target_size;
        for quad in coverage.quads() {
            let Some(rect) = target_rect(&quad) else {
                continue;
            };
            if !self.is_visible(rect) {
                continue;
            }
            let Some(column) = quad.alpha_column else {
                self.push_quad(
                    QuadInstance::new(rect, QuadKind::Solid, 0, color, paint, target_size),
                    None,
                    None,
                );
                continue;
            };
            let start = column as usize * 4;
            let Some(mut bytes) = coverage.alphas().get(start..start + usize::from(quad.width) * 4) else {
                continue;
            };
            let mut x = rect.x;
            while let Some((texture, first_column, columns)) = self.append_alpha_columns(bytes) {
                let part = IntRect::new(x, rect.y, columns as i32, rect.height);
                let instance = QuadInstance::new(part, QuadKind::AlphaColumns, first_column, color, paint, target_size);
                self.push_quad(instance, Some(texture), None);
                x += columns as i32;
                bytes = &bytes[columns * 4..];
            }
        }
    }

    /// Returns the premultiplied color of an instance and its paint: 0 for a solid color, or the first texel of a
    /// gradient plus 1. Returns None if nothing is drawn, as for a gradient whose data does not fit.
    fn paint(&mut self, paint: Paint<'a>, opacity: f32) -> Option<([f32; 4], u32)> {
        match paint {
            Paint::Color(color) => Some((premultiplied_with_opacity(color, opacity), 0)),
            Paint::Gradient(gradient) => match gradient.prepared() {
                Prepared::Nothing => None,
                Prepared::Solid(color) => Some((color.map(|channel| channel * clamped_opacity(opacity)), 0)),
                Prepared::Texels(texels) => {
                    let header = self.gradient_header(gradient, texels)?;
                    Some(([clamped_opacity(opacity); 4], header + 1))
                }
            },
        }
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

    /// Returns true if the rect has pixels inside the scissor rect.
    fn is_visible(&self, rect: IntRect) -> bool {
        let (x, y, width, height) = self.scissor;
        let (left, top) = (i64::from(rect.x), i64::from(rect.y));
        let (right, bottom) = (left + i64::from(rect.width), top + i64::from(rect.height));
        left < i64::from(x) + i64::from(width)
            && right > i64::from(x)
            && top < i64::from(y) + i64::from(height)
            && bottom > i64::from(y)
    }

    /// Adds the quad to the last step if that step is a step of quads that binds the same alpha texture and mask
    /// texture, or none where the quad needs one, and if the quad goes into the same instance buffer.
    fn push_quad(&mut self, quad: QuadInstance, alpha_texture: Option<u32>, mask: Option<&'a Texture>) {
        let index = self.quads.len() as u32;
        self.quads.push(quad);
        let starts_buffer = (index as usize).is_multiple_of(QUADS_PER_BUFFER);
        if !starts_buffer
            && let Some(Step::Quads {
                alpha_texture: last_alpha_texture,
                mask: last_mask,
                instances,
            }) = self.steps.last_mut()
            && (alpha_texture.is_none() || last_alpha_texture.is_none() || *last_alpha_texture == alpha_texture)
            && (mask.is_none()
                || last_mask.is_none()
                || last_mask.map(std::ptr::from_ref) == mask.map(std::ptr::from_ref))
        {
            *last_alpha_texture = last_alpha_texture.or(alpha_texture);
            *last_mask = last_mask.or(mask);
            instances.end = index + 1;
            return;
        }
        self.steps.push(Step::Quads {
            alpha_texture,
            mask,
            instances: index..index + 1,
        });
    }

    /// Adds the instance to the last draw step if that step uses the same pipeline and texture, and if the instance
    /// goes into the same instance buffer.
    fn push(&mut self, pipeline: Pipeline, texture: Option<&'a Texture>, instance: Instance) {
        let index = self.instances.len() as u32;
        self.instances.push(instance);
        let starts_buffer = (index as usize).is_multiple_of(INSTANCES_PER_BUFFER);
        if !starts_buffer
            && let Some(Step::Draw {
                pipeline: last_pipeline,
                texture: last_texture,
                instances,
            }) = self.steps.last_mut()
            && *last_pipeline == pipeline
            && last_texture.map(std::ptr::from_ref) == texture.map(std::ptr::from_ref)
        {
            instances.end = index + 1;
            return;
        }
        self.steps.push(Step::Draw {
            pipeline,
            texture,
            instances: index..index + 1,
        });
    }

    fn push_fill(&mut self, instance: Instance, blend_mode: BlendMode, antialias: bool) {
        match (blend_mode, antialias) {
            (BlendMode::SourceOver, _) => self.push(Pipeline::FillSourceOver, None, instance),
            (BlendMode::Source, false) => self.push(Pipeline::FillReplace, None, instance),
            (BlendMode::Source, true) => {
                // The result is source * coverage + destination * (1 - coverage). Fixed function blending cannot
                // scale the destination by the coverage while it adds the source, so this takes two quads. Each
                // pair gets its own steps, because a batch of such pairs is only right if the quads do not overlap.
                self.push(Pipeline::FillErase, None, instance.with_white_color());
                self.push(Pipeline::FillAdd, None, instance);
            }
        }
    }

    /// Adds the shadow instance to the last step if that step is a step of shadows that ends just before it, and if
    /// the instance goes into the same instance buffer.
    fn push_shadow(&mut self, index: u32) {
        let starts_buffer = (index as usize).is_multiple_of(SHADOWS_PER_BUFFER);
        if !starts_buffer
            && let Some(Step::Shadows { instances }) = self.steps.last_mut()
            && instances.end == index
        {
            instances.end = index + 1;
            return;
        }
        self.steps.push(Step::Shadows {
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
    ) -> ShadowPasses<'a> {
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
        let mut pages: Vec<ShadowPage<'a>> = Vec::new();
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

    /// Adds the draws of the shape of a job into `target`, a rect of texels of a page at the level of `scale`: the
    /// parts that are added, or with `subtract` those that are subtracted.
    fn draw_job_shape(
        &mut self,
        steps: &mut Vec<MaskStep<'a>>,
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
                if !subtract
                    && let Some(instance) = instance::fill(rect, radii, &to_page(&transform), white, 0, true, page_size)
                {
                    self.push_mask_fill(steps, false, instance);
                }
            }
            JobShape::Ring {
                outer,
                inner,
                transform,
            } => {
                let (rect, radii) = if subtract { inner } else { outer };
                if let Some(instance) = instance::fill(rect, radii, &to_page(&transform), white, 0, true, page_size) {
                    self.push_mask_fill(steps, subtract, instance);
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
                        let instance = QuadInstance::new(rect, QuadKind::Solid, 0, white, 0, page_size);
                        self.push_mask_quad(steps, instance, None, None);
                        continue;
                    };
                    let start = column as usize * 4;
                    let Some(mut bytes) = coverage.alphas().get(start..start + usize::from(quad.width) * 4) else {
                        continue;
                    };
                    let mut x = rect.x;
                    while let Some((texture, first_column, columns)) = self.append_alpha_columns(bytes) {
                        let part = IntRect::new(x, rect.y, columns as i32, rect.height);
                        let instance =
                            QuadInstance::new(part, QuadKind::AlphaColumns, first_column, white, 0, page_size);
                        self.push_mask_quad(steps, instance, Some(texture), None);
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
                    let instance = QuadInstance::new(rect, QuadKind::Mask, source, white, 0, page_size);
                    self.push_mask_quad(steps, instance, None, Some(texture));
                }
            }
        }
    }

    fn push_mask_fill(&mut self, steps: &mut Vec<MaskStep<'a>>, subtract: bool, instance: Instance) {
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

    fn push_mask_quad(
        &mut self,
        steps: &mut Vec<MaskStep<'a>>,
        quad: QuadInstance,
        alpha_texture: Option<u32>,
        mask: Option<&'a Texture>,
    ) {
        let index = self.quads.len() as u32;
        self.quads.push(quad);
        let starts_buffer = (index as usize).is_multiple_of(QUADS_PER_BUFFER);
        if !starts_buffer
            && let Some(MaskStep::Quads {
                alpha_texture: last_alpha_texture,
                mask: last_mask,
                instances,
            }) = steps.last_mut()
            && instances.end == index
            && (alpha_texture.is_none() || last_alpha_texture.is_none() || *last_alpha_texture == alpha_texture)
            && (mask.is_none()
                || last_mask.is_none()
                || last_mask.map(std::ptr::from_ref) == mask.map(std::ptr::from_ref))
        {
            *last_alpha_texture = last_alpha_texture.or(alpha_texture);
            *last_mask = last_mask.or(mask);
            instances.end = index + 1;
            return;
        }
        steps.push(MaskStep::Quads {
            alpha_texture,
            mask,
            instances: index..index + 1,
        });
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

fn clamp_to_target(rect: Option<IntRect>, target_size: (u32, u32)) -> (u32, u32, u32, u32) {
    let Some(rect) = rect else {
        return (0, 0, target_size.0, target_size.1);
    };
    let clamp = |start: i32, length: i32, limit: u32| {
        let start = i64::from(start);
        let end = start + i64::from(length.max(0));
        let limit = i64::from(limit);
        let clamped_start = start.clamp(0, limit);
        (
            clamped_start as u32,
            (end.clamp(0, limit) - clamped_start).max(0) as u32,
        )
    };
    let (x, width) = clamp(rect.x, rect.width, target_size.0);
    let (y, height) = clamp(rect.y, rect.height, target_size.1);
    (x, y, width, height)
}

fn create_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    fragment_entry: &str,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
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
            compilation_options: wgpu::PipelineCompilationOptions::default(),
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

fn create_image_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    blend: Option<wgpu::BlendState>,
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
            entry_point: Some("fragment_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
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

fn create_quad_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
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
            entry_point: Some("fragment_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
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

fn create_shadow_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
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
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: TEXTURE_FORMAT,
                blend: Pipeline::FillSourceOver.blend(),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}
