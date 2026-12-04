/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Mip levels of textures, which the renderer makes on the GPU the first time that a draw reads them after the texels
//! of the texture changed.
//!
//! The levels below the base level live in a second texture, which only textures that are drawn small enough get. Its
//! level k is level k + 1 of the texture. Each level is made from the level above it with one render pass, see
//! mipmap.wgsl. A draw list makes the levels down to the deepest one that its draws read, and a later list makes more
//! where it reads deeper ones.

use crate::draw::AlphaType;
use crate::image::mip_level_count;
use crate::renderer::TEXTURE_FORMAT;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

/// What the clones of a texture share beyond the texture itself.
#[derive(Debug)]
pub(crate) struct TextureState {
    pub(crate) alpha: AlphaType,
    /// The data of the conversion of the texels to sRGB, see source_color.rs, or None for texels in sRGB.
    pub(crate) conversion: Option<Box<[[f32; 4]]>>,
    /// Grows each time the texels change, so that mip levels made before are made again.
    version: AtomicU64,
    mips: Mutex<Mips>,
    /// The texture in the layout that the fill and quad pipelines load texels through, for the image of a pattern. The
    /// first list that fills with the texture makes it, so the other textures hold none.
    pub(crate) pattern_bind_group: OnceLock<wgpu::BindGroup>,
}

#[derive(Debug)]
struct Mips {
    levels: Option<MipLevels>,
    /// The bind group of image draws: the base level, then the levels below it that are made, or the base level
    /// again.
    bind_group: wgpu::BindGroup,
}

/// The texture of the levels below the base level, the version of the texels that they were made from, and how many
/// of them are made, from the top.
#[derive(Debug)]
struct MipLevels {
    texture: wgpu::Texture,
    version: u64,
    made: u32,
}

/// Levels that a draw list makes before its draws run: `range` of the levels of `levels`.
pub(crate) struct MipJob {
    base: wgpu::Texture,
    levels: wgpu::Texture,
    range: std::ops::Range<u32>,
}

impl TextureState {
    pub(crate) fn new(alpha: AlphaType, bind_group: wgpu::BindGroup) -> Self {
        Self {
            alpha,
            conversion: None,
            version: AtomicU64::new(0),
            mips: Mutex::new(Mips {
                levels: None,
                bind_group,
            }),
            pattern_bind_group: OnceLock::new(),
        }
    }

    /// A state with another alpha type and conversion, for a texture that no draw read yet.
    pub(crate) fn with_source(&self, alpha: AlphaType, conversion: Option<Box<[[f32; 4]]>>) -> Self {
        let mips = self.mips.lock().unwrap_or_else(PoisonError::into_inner);
        Self {
            conversion,
            ..Self::new(alpha, mips.bind_group.clone())
        }
    }

    /// Tells that the texels change, so that the next draw that reads mip levels makes them again.
    pub(crate) fn texels_change(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// The bytes of the mip levels that the texture holds now.
    pub(crate) fn mip_bytes(&self) -> u64 {
        let mips = self.mips.lock().unwrap_or_else(PoisonError::into_inner);
        mips.levels.as_ref().map_or(0, |levels| texture_bytes(&levels.texture))
    }
}

/// Makes mip levels with render passes. Its pipeline is made on first use.
pub(crate) struct MipGenerator {
    layout: wgpu::BindGroupLayout,
    pipeline: Option<wgpu::RenderPipeline>,
}

impl MipGenerator {
    /// The pipelines that the generator made: 0 or 1.
    pub(crate) fn pipelines(&self) -> usize {
        usize::from(self.pipeline.is_some())
    }

    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compositor_renderer mip level"),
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
        Self { layout, pipeline: None }
    }

    /// Makes the pipeline if it does not exist yet. Returns true if it made it.
    pub(crate) fn make_pipeline(&mut self, device: &wgpu::Device) -> bool {
        if self.pipeline.is_some() {
            return false;
        }
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor_renderer mip levels"),
            source: wgpu::ShaderSource::Wgsl(include_str!("mipmap.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer mip levels"),
            bind_group_layouts: &[Some(&self.layout)],
            immediate_size: 0,
        });
        self.pipeline = Some(device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("mip levels"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vertex_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fragment_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: TEXTURE_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        }));
        true
    }

    /// Records the render passes of the jobs. Returns the number of levels made.
    pub(crate) fn encode(&self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder, jobs: &[MipJob]) -> u32 {
        let Some(pipeline) = &self.pipeline else {
            return 0;
        };
        let mut made = 0;
        for job in jobs {
            for level in job.range.clone() {
                let above = match level {
                    0 => job.base.create_view(&wgpu::TextureViewDescriptor::default()),
                    _ => level_view(&job.levels, level - 1),
                };
                let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("compositor_renderer mip level"),
                    layout: &self.layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&above),
                    }],
                });
                let target = level_view(&job.levels, level);
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("compositor_renderer mip level"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &target,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.draw(0..3, 0..1);
                made += 1;
            }
        }
        made
    }
}

/// Returns the bind group of image draws from `texture`, with the levels below the base level down to level
/// `deepest`, which the draw list makes first unless they are up to date. With `deepest` 0, the draw reads only the
/// base level.
pub(crate) fn image_bind_group(
    device: &wgpu::Device,
    image_layout: &wgpu::BindGroupLayout,
    texture: &wgpu::Texture,
    state: &TextureState,
    deepest: u32,
    jobs: &mut Vec<MipJob>,
) -> wgpu::BindGroup {
    let mut mips = state.mips.lock().unwrap_or_else(PoisonError::into_inner);
    let needed = deepest.min(mip_level_count(texture.width(), texture.height()));
    let version = state.version.load(Ordering::Relaxed);
    let up_to_date = |levels: &MipLevels| levels.version == version && levels.made >= needed;
    if needed == 0 || mips.levels.as_ref().is_some_and(up_to_date) {
        return mips.bind_group.clone();
    }
    // Levels made from the current texels stay, and the job makes those below them.
    let (levels, first) = match mips.levels.take() {
        Some(levels) if levels.version == version => (levels.texture, levels.made),
        Some(levels) => (levels.texture, 0),
        None => (create_levels(device, texture), 0),
    };
    jobs.push(MipJob {
        base: texture.clone(),
        levels: levels.clone(),
        range: first..needed,
    });
    let view = levels.create_view(&wgpu::TextureViewDescriptor {
        mip_level_count: Some(needed),
        ..Default::default()
    });
    mips.bind_group = create_image_bind_group(device, image_layout, texture, &view);
    mips.levels = Some(MipLevels {
        texture: levels,
        version,
        made: needed,
    });
    mips.bind_group.clone()
}

/// The texture of the levels below the base level of a texture, whose levels from the top are made or will be made
/// by the jobs of the list, see `image_bind_group()`, or None where the texture has none.
pub(crate) fn levels_texture(state: &TextureState) -> Option<wgpu::Texture> {
    let mips = state.mips.lock().unwrap_or_else(PoisonError::into_inner);
    mips.levels.as_ref().map(|levels| levels.texture.clone())
}

/// The bind group of image draws from a texture, with a view of its levels below the base level, or of its base level
/// where it has none.
pub(crate) fn create_image_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    texture: &wgpu::Texture,
    levels: &wgpu::TextureView,
) -> wgpu::BindGroup {
    let base = texture.create_view(&wgpu::TextureViewDescriptor::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("compositor_renderer image"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&base),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(levels),
            },
        ],
    })
}

/// A texture for the levels below the base level of `texture`. Its base level is level 1 of the texture.
fn create_levels(device: &wgpu::Device, texture: &wgpu::Texture) -> wgpu::Texture {
    let (width, height) = (texture.width(), texture.height());
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("compositor_renderer mip levels"),
        size: wgpu::Extent3d {
            width: (width / 2).max(1),
            height: (height / 2).max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: mip_level_count(width, height),
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: TEXTURE_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

fn level_view(texture: &wgpu::Texture, level: u32) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        base_mip_level: level,
        mip_level_count: Some(1),
        ..Default::default()
    })
}

/// The bytes of all levels of a texture.
pub(crate) fn texture_bytes(texture: &wgpu::Texture) -> u64 {
    let texel = u64::from(texture.format().block_copy_size(None).unwrap_or(4));
    (0..texture.mip_level_count())
        .map(|level| {
            let width = u64::from((texture.width() >> level).max(1));
            let height = u64::from((texture.height() >> level).max(1));
            width * height * texel
        })
        .sum()
}
