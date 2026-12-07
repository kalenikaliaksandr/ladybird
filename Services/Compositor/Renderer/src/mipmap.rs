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
use crate::frame;
use crate::gpu;
use crate::image::mip_level_count;
use crate::pipelines::{Key, Pipelines};
use crate::renderer::{LiveTexture, TEXTURE_FORMAT};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// What the clones of a texture share beyond the texture itself.
#[derive(Debug)]
pub(crate) struct TextureState {
    pub(crate) alpha: AlphaType,
    /// The data of the conversion of the texels to sRGB, see source_color.rs, or None for texels in sRGB.
    pub(crate) conversion: Option<Box<[[f32; 4]]>>,
    /// Grows each time the texels change, so that mip levels made before are made again.
    version: AtomicU64,
    mips: Mutex<Mips>,
    /// The texture in the layout that the fill and quad pipelines load texels through: for the pages of atlases, made
    /// with the page, and for the image of a pattern, made by the first list that fills with it.
    pub(crate) texel_bind_group: OnceLock<wgpu::BindGroup>,
    live: Arc<LiveTexture>,
}

#[derive(Debug)]
struct Mips {
    levels: Option<MipLevels>,
    filter_levels: Option<MipLevels>,
    /// The bind group of image draws: the base level, then the levels below it that are made, or the base level
    /// again.
    bind_group: Option<wgpu::BindGroup>,
}

/// The texture of the levels below the base level, the version of the texels that they were made from, and how many
/// of them are made, from the top.
#[derive(Debug)]
struct MipLevels {
    texture: wgpu::Texture,
    version: u64,
    made: u32,
}

/// Image draws and filter graphs use different filters to make their mip levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MipKind {
    Image,
    Filter,
}

/// Levels that a draw list makes before its draws run: `range` of the levels of `levels`.
pub(crate) struct MipJob {
    base: wgpu::Texture,
    levels: wgpu::Texture,
    range: std::ops::Range<u32>,
    kind: MipKind,
}

impl MipJob {
    pub(crate) fn pipeline(&self) -> Key {
        Key::MipLevels(self.kind)
    }
}

impl TextureState {
    pub(crate) fn new(live: Arc<LiveTexture>) -> Self {
        Self {
            alpha: AlphaType::Premultiplied,
            conversion: None,
            version: AtomicU64::new(0),
            mips: Mutex::new(Mips {
                levels: None,
                filter_levels: None,
                bind_group: None,
            }),
            texel_bind_group: OnceLock::new(),
            live,
        }
    }

    /// A state with another alpha type and conversion, for a texture that no draw read yet.
    pub(crate) fn with_source(&self, alpha: AlphaType, conversion: Option<Box<[[f32; 4]]>>) -> Self {
        let bind_group = self
            .mips
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bind_group
            .clone();
        Self {
            alpha,
            conversion,
            mips: Mutex::new(Mips {
                levels: None,
                filter_levels: None,
                bind_group,
            }),
            ..Self::new(self.live.clone())
        }
    }

    /// Tells that the texels change, so that the next draw that reads mip levels makes them again.
    pub(crate) fn texels_change(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// The bytes of the mip levels that the texture holds now.
    pub(crate) fn mip_bytes(&self) -> u64 {
        let mips = self.mips.lock().unwrap_or_else(PoisonError::into_inner);
        [&mips.levels, &mips.filter_levels]
            .into_iter()
            .flatten()
            .map(|levels| texture_bytes(&levels.texture))
            .sum()
    }
}

/// Makes mip levels with render passes, see `Key::MipLevels`.
pub(crate) struct MipGenerator {
    pub(crate) layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

impl MipGenerator {
    pub(crate) fn new(device: &wgpu::Device, sampler: &wgpu::Sampler) -> Self {
        let layout = gpu::bind_group_layout(
            device,
            "compositor_renderer mip level",
            &[
                gpu::texture_entry(0, true),
                gpu::sampler_entry(1, wgpu::SamplerBindingType::Filtering),
            ],
        );
        Self {
            layout,
            sampler: sampler.clone(),
        }
    }

    /// Records the render passes of the jobs. Returns the number of levels made.
    pub(crate) fn encode(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        pipelines: &Pipelines,
        jobs: &[MipJob],
    ) -> u32 {
        let mut made = 0;
        for job in jobs {
            let pipeline = pipelines.get(job.pipeline()).unwrap();
            for level in job.range.clone() {
                let above = match level {
                    0 => job.base.create_view(&wgpu::TextureViewDescriptor::default()),
                    _ => level_view(&job.levels, level - 1),
                };
                let label = "compositor_renderer mip level";
                let bind_group = gpu::texture_bind_group(device, label, &self.layout, &above, Some(&self.sampler));
                let target = level_view(&job.levels, level);
                let clear = wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT);
                let mut pass = frame::begin_render_pass(encoder, label, &target, clear, false);
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.draw(0..3, 0..1);
                made += 1;
            }
        }
        made
    }
}

/// The layout and shared samplers of image draws.
#[derive(Clone)]
pub(crate) struct ImageBindings {
    pub(crate) layout: wgpu::BindGroupLayout,
    samplers: [wgpu::Sampler; 4],
}

impl ImageBindings {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let layout = gpu::bind_group_layout(
            device,
            "compositor_renderer image",
            &[
                gpu::texture_entry(0, true),
                gpu::texture_entry(1, true),
                gpu::sampler_entry(2, wgpu::SamplerBindingType::Filtering),
                gpu::sampler_entry(3, wgpu::SamplerBindingType::Filtering),
                gpu::sampler_entry(4, wgpu::SamplerBindingType::Filtering),
                gpu::sampler_entry(5, wgpu::SamplerBindingType::Filtering),
            ],
        );
        use wgpu::AddressMode::{ClampToEdge, Repeat};
        let samplers = [
            (ClampToEdge, ClampToEdge),
            (Repeat, ClampToEdge),
            (ClampToEdge, Repeat),
            (Repeat, Repeat),
        ]
        .map(|(address_mode_u, address_mode_v)| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("compositor_renderer image"),
                address_mode_u,
                address_mode_v,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::MipmapFilterMode::Linear,
                ..Default::default()
            })
        });
        Self { layout, samplers }
    }

    /// The bind group of image draws, with mip levels down to `deepest`. The draw list makes any levels it needs.
    pub(crate) fn for_texture(
        &self,
        device: &wgpu::Device,
        texture: &wgpu::Texture,
        state: &TextureState,
        deepest: u32,
        jobs: &mut Vec<MipJob>,
    ) -> wgpu::BindGroup {
        let mut mips = state.mips.lock().unwrap_or_else(PoisonError::into_inner);
        let needed = deepest.min(mip_level_count(texture.width(), texture.height()));
        let version = state.version.load(Ordering::Relaxed);
        if prepare_levels(device, texture, &mut mips.levels, version, needed, MipKind::Image, jobs) {
            let levels = &mips.levels.as_ref().unwrap().texture;
            let view = levels.create_view(&wgpu::TextureViewDescriptor {
                mip_level_count: Some(needed),
                ..Default::default()
            });
            mips.bind_group = Some(self.bind_group(device, texture, &view));
        }
        mips.bind_group
            .get_or_insert_with(|| {
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                self.bind_group(device, texture, &view)
            })
            .clone()
    }

    /// The bind group of image draws with a view of the mip levels, or of the base level if it has no mip levels.
    pub(crate) fn bind_group(
        &self,
        device: &wgpu::Device,
        texture: &wgpu::Texture,
        levels: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        let base = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let resources = [
            (0, wgpu::BindingResource::TextureView(&base)),
            (1, wgpu::BindingResource::TextureView(levels)),
            (2, wgpu::BindingResource::Sampler(&self.samplers[0])),
            (3, wgpu::BindingResource::Sampler(&self.samplers[1])),
            (4, wgpu::BindingResource::Sampler(&self.samplers[2])),
            (5, wgpu::BindingResource::Sampler(&self.samplers[3])),
        ];
        gpu::bind_group(device, "compositor_renderer image", &self.layout, &resources)
    }
}

/// The mip levels of a filter image, which the draw list makes before the filter runs.
pub(crate) fn filter_levels(
    device: &wgpu::Device,
    texture: &wgpu::Texture,
    state: &TextureState,
    needed: u32,
    jobs: &mut Vec<MipJob>,
) -> Option<wgpu::Texture> {
    let mut mips = state.mips.lock().unwrap_or_else(PoisonError::into_inner);
    let version = state.version.load(Ordering::Relaxed);
    prepare_levels(
        device,
        texture,
        &mut mips.filter_levels,
        version,
        needed,
        MipKind::Filter,
        jobs,
    );
    mips.filter_levels.as_ref().map(|levels| levels.texture.clone())
}

/// Adds a job for the missing levels. Returns true if the view of the made levels must change.
fn prepare_levels(
    device: &wgpu::Device,
    texture: &wgpu::Texture,
    cached: &mut Option<MipLevels>,
    version: u64,
    needed: u32,
    kind: MipKind,
    jobs: &mut Vec<MipJob>,
) -> bool {
    if needed == 0
        || cached
            .as_ref()
            .is_some_and(|levels| levels.version == version && levels.made >= needed)
    {
        return false;
    }
    // Levels made from the current texels stay, and the job makes those below them.
    let (levels, first) = match cached.take() {
        Some(levels) if levels.version == version => (levels.texture, levels.made),
        Some(levels) => (levels.texture, 0),
        None => (create_levels(device, texture), 0),
    };
    jobs.push(MipJob {
        base: texture.clone(),
        levels: levels.clone(),
        range: first..needed,
        kind,
    });
    *cached = Some(MipLevels {
        texture: levels,
        version,
        made: needed,
    });
    true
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
