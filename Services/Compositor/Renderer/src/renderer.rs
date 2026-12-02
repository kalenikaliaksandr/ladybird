/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::atlas::AtlasFormat;
use crate::coverage::{Coverage, CoverageQuad};
use crate::draw::{AlphaType, BlendMode, Color, Draw, IntRect, Paint, Rect, Transform};
use crate::gradient::{Gradient, Prepared};
use crate::image::{self, ImageInstance, SourceTexture};
use crate::instance::{self, Instance, QuadInstance, QuadKind};
use crate::mipmap::{self, MipGenerator, MipJob, TextureState};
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

/// Draws lists of rects, rounded rects, textures, path coverage and masks into textures.
///
/// It needs no device features and stays within `wgpu::Limits::downlevel_webgl2_defaults()`: it uses no storage
/// buffers, no uniform buffers and one vertex buffer. The texture pipelines use one bind group with one texture and one
/// sampler, the shape pipelines one bind group with the gradient texture, the quad pipeline three bind groups with
/// one texture each, and the image pipelines and the pipeline that makes mip levels one bind group with two textures
/// and one texture. Textures are only sampled through loads, except by `Draw::DrawTexture` and
/// `Draw::DrawMaskTransformed`, and the renderer only draws into textures of `TEXTURE_FORMAT`.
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
            let layout = if pipeline.samples_texture() {
                &texture_layout
            } else {
                &fill_layout
            };
            create_pipeline(device, &module, layout, pipeline)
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
        let quad_pipeline = create_quad_pipeline(device, &quad_module, &quad_layout);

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
        for draw in draws {
            batches.add(draw);
        }
        let mut stats = RenderStats {
            instances: batches.instances.len() as u32,
            quads: batches.quads.len() as u32,
            alpha_textures: batches.used_alpha_textures as u32,
            gradients: batches.gradient_headers.len() as u32,
            dropped_draws: batches.dropped_draws,
            image_instances: batches.images.len() as u32,
            ..RenderStats::default()
        };
        stats.upload_bytes += self.upload_instances(&batches.instances);
        stats.upload_bytes += self.upload_quads(&batches.quads);
        stats.upload_bytes += self.upload_alpha_bytes(&mut batches.alpha_bytes[..batches.used_alpha_textures]);
        stats.upload_bytes += self.upload_gradient_texels(&batches.gradient_texels);
        stats.upload_bytes += self.upload_images(&batches.images);
        let gradient_bind_group = self
            .gradient_texture
            .as_ref()
            .map_or(&self.empty_gradient_bind_group, |texture| &texture.bind_group);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        // The mip levels that the draws read are made first.
        stats.mip_levels_made = self.mip_generator.encode(&self.device, &mut encoder, &batches.mip_jobs);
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
                }
            }
        }
        self.queue.submit([encoder.finish()]);
        self.instances = batches.instances;
        self.quads = batches.quads;
        self.alpha_bytes = batches.alpha_bytes;
        self.gradient_texels = batches.gradient_texels;
        self.gradient_headers = batches.gradient_headers;
        self.images = batches.images;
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
        let width = GRADIENT_TEXTURE_WIDTH as usize;
        let rows = texels.len().div_ceil(width) as u32;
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
        // The whole rows, then the start of the last row.
        let whole_rows = texels.len() / width;
        let (whole, rest) = texels.split_at(whole_rows * width);
        for (y, part, part_width, part_rows) in [
            (0, whole, GRADIENT_TEXTURE_WIDTH, whole_rows as u32),
            (whole_rows as u32, rest, rest.len() as u32, 1),
        ] {
            if part.is_empty() {
                continue;
            }
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &gradient_texture.texture,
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
        size_of_val(texels) as u64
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
    steps: Vec<Step<'a>>,
    target_size: (u32, u32),
    /// The current scissor rect, as (x, y, width, height) in target pixels.
    scissor: (u32, u32, u32, u32),
    scissor_is_empty: bool,
    dropped_draws: u32,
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
    pipeline: Pipeline,
) -> wgpu::RenderPipeline {
    let fragment_entry = if pipeline.samples_texture() {
        "texture_fragment"
    } else {
        "fill_fragment"
    };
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
                format: TEXTURE_FORMAT,
                blend: pipeline.blend(),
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
) -> wgpu::RenderPipeline {
    let blend = Pipeline::FillSourceOver.blend();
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
                format: TEXTURE_FORMAT,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}
