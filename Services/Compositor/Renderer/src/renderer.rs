/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::draw::{BlendMode, Draw, IntRect, Rect, Transform};
use crate::instance::{self, Instance};
use std::ops::Range;

/// The format of every texture: BGRA, 8 bits per channel, premultiplied alpha. The renderer does not use an sRGB
/// format, so it blends the stored values as they are.
pub const TEXTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// The number of instances in one instance buffer. A longer draw list fills several buffers.
const INSTANCES_PER_BUFFER: usize = 4096;

/// A texture that the renderer can draw into and sample from. A new texture is transparent black. A clone is another
/// handle to the same texture.
#[derive(Clone, Debug)]
pub struct Texture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
}

impl Texture {
    pub fn width(&self) -> u32 {
        self.texture.width()
    }

    pub fn height(&self) -> u32 {
        self.texture.height()
    }

    pub fn wgpu_texture(&self) -> &wgpu::Texture {
        &self.texture
    }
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
}

/// Draws lists of rects, rounded rects and textures into textures.
///
/// It needs no device features and stays within `wgpu::Limits::downlevel_webgl2_defaults()`: it uses no storage
/// buffers, no uniform buffers, one vertex buffer, and one bind group with one texture and one sampler.
pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    texture_bind_group_layout: wgpu::BindGroupLayout,
    bilinear_sampler: wgpu::Sampler,
    pipelines: [wgpu::RenderPipeline; Pipeline::ALL.len()],
    /// Each holds INSTANCES_PER_BUFFER instances. The renderer keeps the ones that the last draw list used.
    instance_buffers: Vec<wgpu::Buffer>,
    instances: Vec<Instance>,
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

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor_renderer primitives"),
            source: wgpu::ShaderSource::Wgsl(include_str!("primitives.wgsl").into()),
        });
        let fill_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer fill"),
            bind_group_layouts: &[],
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

        Self {
            device: device.clone(),
            queue: queue.clone(),
            texture_bind_group_layout,
            bilinear_sampler,
            pipelines,
            instance_buffers: Vec::new(),
            instances: Vec::new(),
        }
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
        Texture {
            texture,
            view,
            bind_group,
        }
    }

    /// Writes pixels into a rect of the texture. Row y of the rect starts at `pixels[y * stride]`.
    pub fn upload(&self, texture: &Texture, rect: IntRect, pixels: &[u8], stride: usize) {
        let Some(copy) = TexelCopy::new(texture, rect, pixels.len(), stride) else {
            return;
        };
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
        let row_size = copy.width as usize * 4;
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

    /// Runs a draw list on the target and submits it to the GPU. Later draw lists may sample the target.
    pub fn render(&mut self, target: &Texture, draws: &[Draw]) {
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

        let mut batches = Batches {
            instances: std::mem::take(&mut self.instances),
            steps: Vec::new(),
            target_size: (target.width(), target.height()),
            scissor_is_empty: false,
        };
        batches.instances.clear();
        for draw in draws {
            batches.add(draw);
        }
        self.upload_instances(&batches.instances);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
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
            let mut current_pipeline = None;
            let mut current_texture = None;
            let mut current_buffer = None;
            for step in &batches.steps {
                match step {
                    Step::Scissor { x, y, width, height } => pass.set_scissor_rect(*x, *y, *width, *height),
                    Step::Draw {
                        pipeline,
                        texture,
                        instances,
                    } => {
                        if current_pipeline != Some(*pipeline) {
                            pass.set_pipeline(&self.pipelines[*pipeline as usize]);
                            current_pipeline = Some(*pipeline);
                        }
                        if let Some(texture) = texture
                            && current_texture != Some(std::ptr::from_ref(*texture))
                        {
                            pass.set_bind_group(0, &texture.bind_group, &[]);
                            current_texture = Some(std::ptr::from_ref(*texture));
                        }
                        // A step never spans two buffers, see Batches::push().
                        let buffer = instances.start as usize / INSTANCES_PER_BUFFER;
                        if current_buffer != Some(buffer) {
                            pass.set_vertex_buffer(0, self.instance_buffers[buffer].slice(..));
                            current_buffer = Some(buffer);
                        }
                        let first = (buffer * INSTANCES_PER_BUFFER) as u32;
                        pass.draw(0..6, instances.start - first..instances.end - first);
                    }
                }
            }
        }
        self.queue.submit([encoder.finish()]);
        self.instances = batches.instances;
    }

    fn upload_instances(&mut self, instances: &[Instance]) {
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
    }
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
        let row_size = width as usize * 4;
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
    steps: Vec<Step<'a>>,
    target_size: (u32, u32),
    scissor_is_empty: bool,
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
                    instance::fill(rect, None, &Transform::IDENTITY, premultiplied, false, target_size)
                {
                    self.push(Pipeline::FillReplace, None, instance);
                }
            }
            Draw::SetScissor(rect) => {
                let (x, y, width, height) = clamp_to_target(rect, target_size);
                // Draws under an empty scissor rect are skipped, so the empty rect never reaches the GPU.
                self.scissor_is_empty = width == 0 || height == 0;
                if !self.scissor_is_empty {
                    self.steps.push(Step::Scissor { x, y, width, height });
                }
            }
            Draw::FillRect {
                rect,
                transform,
                color,
                blend_mode,
                antialias,
            } => {
                let premultiplied = color.premultiplied();
                if let Some(instance) = instance::fill(rect, None, &transform, premultiplied, antialias, target_size) {
                    self.push_fill(instance, blend_mode, antialias);
                }
            }
            Draw::FillRoundedRect {
                rect,
                radii,
                transform,
                color,
                blend_mode,
            } => {
                let radii = instance::clamped_radii(radii, rect);
                let premultiplied = color.premultiplied();
                if let Some(instance) = instance::fill(rect, radii, &transform, premultiplied, true, target_size) {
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
        }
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
