/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Video frames: the upload of planes in memory, and the render pass that converts the planes into a texture of the
//! format of targets, which draws then read as an opaque image. Planes in textures that the caller made, as those over
//! the memory of a hardware decoder, are read where they are, see `VideoPlanes::BiplanarTextures`.
//!
//! The pass interpolates a subsampled chroma plane linearly between its samples, at the places that `ChromaSiting`
//! gives them, and repeats the samples at the edges of the plane. The matrix of ITU-T H.273 converts Y'CbCr to R'G'B'
//! in floats, and the target rounds the result to 8 bits. Draws filter that texture and convert its color space to sRGB
//! after the filter, as Skia filters the RGB image of the frame. A frame with a tone map leaves the pass in sRGB: the
//! pass rounds R'G'B' to 8 bits, as the RGB image of the player holds it, decodes it to linear light, maps the light
//! into SDR and encodes it.
//!
//! The planes go into textures of 8-bit normalized formats with the bytes of the rows as they are: a sample of 8 bits
//! is one channel, and a sample of two bytes takes two channels, which the pass adds up. Every device filters and
//! gathers from these formats without features, and the uploads copy the rows without a change. Each pixel loads its
//! luma sample and gathers the four chroma samples around its place from each chroma plane. The parameters of the pass
//! are in a uniform buffer.
//!
//! A pool keeps the textures of the planes, so that the frames of a video that plays take no new textures: the
//! textures of one frame go back to the pool when its pass is recorded, and the next frame of the same layout and size
//! takes them. The uploads into them and the pass go into the pending frame in order, see frame.rs. A set of the pool
//! keeps the parameters that it holds, so the next frame of the same video writes none. The texture of a frame stays
//! its own, so that it can be drawn many times, in many tiles and while the video pauses, and
//! `Renderer::update_video_frame()` puts the next frame into it.

use crate::source_color::{self, ColorSpace, ParametricCurve, TransferFunction};
use ak::math::exp2;
use std::time::{Duration, Instant};

/// A frame of video.
#[derive(Clone, Copy, Debug)]
pub struct VideoFrame<'a> {
    pub width: u32,
    pub height: u32,
    /// The bits of each sample, from 8 to 16. A sample of more than 8 bits takes two bytes in native byte order.
    pub bit_depth: u32,
    /// Whether the chroma planes have half the luma samples along x and along y: 4:2:0 subsamples both, 4:2:2 only x,
    /// 4:4:0 only y. A chroma plane is (luma size + 1) / 2 samples along a subsampled axis.
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    /// Where the chroma samples of a subsampled axis lie.
    pub chroma_siting: ChromaSiting,
    pub planes: VideoPlanes<'a>,
    pub matrix: YuvMatrix,
    /// Full range uses all values of the samples. Limited range ("studio swing") puts black at 16 and white at 235 for
    /// luma, and the chroma between 16 and 240, at 8 bits, and at those values times 2^(bit depth - 8) for more bits.
    pub full_range: bool,
    /// The color space of the R'G'B' values. Draws convert it to sRGB, unless the frame has a tone map.
    pub color_space: &'a ColorSpace,
    /// A frame of high dynamic range, such as PQ and HLG, maps its light into SDR, see `ToneMap`.
    pub tone_map: Option<ToneMap>,
}

/// The planes of a frame.
#[derive(Clone, Copy, Debug)]
pub enum VideoPlanes<'a> {
    /// A plane of Y, of U and of V. Samples of more than 8 bits are in the low bits of their two bytes.
    Planar { y: Plane<'a>, u: Plane<'a>, v: Plane<'a> },
    /// A plane of Y and a plane of U and V that alternate, as NV12 and P010 hold them. Samples of more than 8 bits are
    /// in the high bits of their two bytes.
    Biplanar { y: Plane<'a>, uv: Plane<'a> },
    /// The planes of `Biplanar` in textures that the caller made, such as textures over the memory of a hardware
    /// decoder. The pass reads them where they are, with no copy. Each byte of a sample is a channel: `R8Unorm` for Y
    /// and `Rg8Unorm` for U and V with samples of 8 bits, else `Rg8Unorm` and `Rgba8Unorm`. Each texture has the size
    /// of its plane and `TEXTURE_BINDING`. wgpu keeps them until the GPU is done with the pass.
    BiplanarTextures {
        y: &'a wgpu::Texture,
        uv: &'a wgpu::Texture,
    },
}

/// The samples of a plane: row r starts at `data[r * stride]`.
#[derive(Clone, Copy, Debug)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

/// Where the chroma samples of a subsampled axis lie relative to the two luma samples that each one covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromaPosition {
    /// On the first of the two luma samples.
    CoSited,
    /// Halfway between the two luma samples.
    Centered,
}

/// Where the chroma samples of a frame lie, along x and along y. An axis without subsampling has its chroma samples on
/// the luma samples, whatever its position says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChromaSiting {
    pub x: ChromaPosition,
    pub y: ChromaPosition,
}

impl ChromaSiting {
    /// Chroma420SampleLocType 0 of ITU-T H.273, section 8.7: co-sited along x and centered along y. H.264 and H.265
    /// take this location where a stream does not give one, and it is the usual location of video of standard and
    /// high definition. For 4:2:2, H.264 puts the chroma samples on the luma samples of even columns, which is
    /// co-sited along x too.
    pub const VIDEO: Self = Self {
        x: ChromaPosition::CoSited,
        y: ChromaPosition::Centered,
    };

    /// Chroma420SampleLocType 1: centered along both axes, as JPEG and MPEG-1 put the chroma samples.
    pub const CENTERED: Self = Self {
        x: ChromaPosition::Centered,
        y: ChromaPosition::Centered,
    };

    /// Chroma420SampleLocType 2: co-sited along both axes, as ITU-R BT.2020 and BT.2100 put the chroma samples of
    /// 4:2:0.
    pub const CO_SITED: Self = Self {
        x: ChromaPosition::CoSited,
        y: ChromaPosition::CoSited,
    };

    /// The siting of Chroma420SampleLocType of ITU-T H.273, table 8, from 0 to 3. Types 4 and 5 put the chroma samples
    /// on the second luma row, which this type cannot hold, so they give None, as other values do.
    pub const fn from_h273(location_type: u8) -> Option<Self> {
        let (x, y) = match location_type {
            0 => (ChromaPosition::CoSited, ChromaPosition::Centered),
            1 => (ChromaPosition::Centered, ChromaPosition::Centered),
            2 => (ChromaPosition::CoSited, ChromaPosition::CoSited),
            3 => (ChromaPosition::Centered, ChromaPosition::CoSited),
            _ => return None,
        };
        Some(Self { x, y })
    }
}

impl Default for ChromaSiting {
    /// `ChromaSiting::VIDEO`.
    fn default() -> Self {
        Self::VIDEO
    }
}

/// How the samples of a frame map to R'G'B', ITU-T H.273, section 8.3.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum YuvMatrix {
    /// Y'CbCr with the luma coefficients KR and KB of ITU-T H.273, table 4, such as KR = 0.2126 and KB = 0.0722 of
    /// BT.709.
    Coefficients { kr: f32, kb: f32 },
    /// MatrixCoefficients 0: the planes hold G, B and R. As the player does, full range takes the top 8 bits of each
    /// sample, and limited range clamps it to the range and scales it with rounding.
    Identity,
}

/// The map of the light of a frame of high dynamic range into SDR, after the one that the player makes for frames
/// without a tone map of their own: the light of the brightest channel of a pixel in the BT.2020 primaries sets one
/// gain for all channels. Up to the reference white, the gain is constant; above it, a curve takes the light to the
/// peak of the content, which maps to SDR white; brighter light also maps to SDR white. The gain and the end points
/// follow the player; the curve between them is an approximation of the curve of the player, see `roll_off()`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneMap {
    /// log2 of the luminance of the peak of the content over that of its reference white, the light that the transfer
    /// function of the frame maps to 1. At 0 or less, the light passes as it is.
    pub headroom: f32,
    /// The curve from encoded values to linear light, which encodes the mapped light. The result counts as sRGB.
    pub encoding: ParametricCurve,
}

/// Why a frame cannot be converted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameError {
    Invalid,
    TooLarge,
}

/// The textures of planes in the pool that wait for the next frame. More free sets go, the oldest first.
const MAX_FREE_SETS: usize = 2;

/// The texels of the parameters of a pass, see video.wgsl.
const PARAMETER_TEXELS: usize = 20;
/// The first texel of the data of the conversion of the color space to linear BT.2020, for a tone map.
const CONVERSION_TEXEL: usize = 8;
/// The texels of the map from the bytes of a sample to its value, of luma, and of the rows of the matrix.
const SAMPLE_TEXEL: usize = 14;
const LUMA_TEXEL: usize = 15;
const RED_TEXEL: usize = 16;
const GREEN_TEXEL: usize = 17;
const BLUE_TEXEL: usize = 18;
const CHROMA_SIZE_TEXEL: usize = 19;

type Parameters = [[f32; 4]; PARAMETER_TEXELS];

// The flags of a pass, as in video.wgsl.
const BIPLANAR: u32 = 1;
const IDENTITY: u32 = 1 << 1;
const FULL_RANGE: u32 = 1 << 2;
const TONE_MAP: u32 = 1 << 3;
const ROLL_OFF: u32 = 1 << 4;
const WIDE: u32 = 1 << 5;

// The pass reads three planes, a sampler and the parameters from one bind group.
const _: () = {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(3 <= limits.max_sampled_textures_per_shader_stage);
    assert!(1 <= limits.max_samplers_per_shader_stage);
    assert!(1 <= limits.max_uniform_buffers_per_shader_stage);
    assert!(1 <= limits.max_bind_groups);
    assert!((PARAMETER_TEXELS * 16) as u64 <= limits.max_uniform_buffer_binding_size);
    assert!(CONVERSION_TEXEL + source_color::CONVERSION_TEXELS <= SAMPLE_TEXEL);
    assert!(CHROMA_SIZE_TEXEL < PARAMETER_TEXELS);
};

/// What sets the textures of the planes apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlaneLayout {
    biplanar: bool,
    /// Two bytes per sample.
    wide: bool,
    luma: (u32, u32),
    chroma: (u32, u32),
}

impl PlaneLayout {
    fn sample_bytes(self) -> usize {
        if self.wide { 2 } else { 1 }
    }
}

/// What an upload of a video frame writes: the samples of a plane into a texture of a `PlaneSet`, or the parameters
/// into its buffer.
pub(crate) enum Upload<'f> {
    Plane(wgpu::Texture, Plane<'f>),
    Parameters(wgpu::Buffer, Box<Parameters>),
}

/// The textures of the planes of one layout and size, the buffer of the parameters of the pass with the parameters that
/// it holds, and the bind group of all of them.
pub(crate) struct PlaneSet {
    layout: PlaneLayout,
    planes: Vec<wgpu::Texture>,
    parameters: wgpu::Buffer,
    written: Option<Box<Parameters>>,
    bind_group: wgpu::BindGroup,
    /// The set binds textures of the caller for one pass. Only its buffer of the parameters goes back to the pool.
    of_caller: bool,
}

impl PlaneSet {
    fn bytes(&self) -> u64 {
        self.planes
            .iter()
            .map(|texture| {
                let texel = texture.format().block_copy_size(None).unwrap_or(1);
                u64::from(texture.width()) * u64::from(texture.height()) * u64::from(texel)
            })
            .sum::<u64>()
            + self.parameters.size()
    }
}

/// The pipeline of the pass, which the renderer makes on first use, and the pool of the textures of planes.
pub(crate) struct VideoConverter {
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    /// Nearest, with clamped edges: the gathers read the samples at the edge of a plane past it.
    sampler: wgpu::Sampler,
    free: Vec<PlaneSet>,
    /// The buffers of the parameters of sets over textures of the caller, with the parameters that each holds.
    free_parameters: Vec<(PlaneLayout, wgpu::Buffer, Box<Parameters>)>,
    /// When a frame last took a set, see `drop_idle()`.
    used_at: Instant,
}

impl VideoConverter {
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let texture = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compositor_renderer video planes"),
            entries: &[
                texture(0),
                texture(1),
                texture(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::NonFiltering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new((PARAMETER_TEXELS * 16) as u64),
                    },
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_renderer video"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor_renderer video"),
            source: wgpu::ShaderSource::Wgsl(
                concat!(include_str!("source_color.wgsl"), include_str!("video.wgsl")).into(),
            ),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("video"),
            layout: Some(&layout),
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
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("compositor_renderer video planes"),
            ..Default::default()
        });
        Self {
            bind_group_layout,
            pipeline,
            sampler,
            free: Vec::new(),
            free_parameters: Vec::new(),
            used_at: Instant::now(),
        }
    }

    /// Takes the textures of the planes of the frame's layout and size from the pool, or makes them. Returns them with
    /// the uploads that the frame needs: the samples of each plane, and the parameters of the pass where the set does
    /// not hold them yet. The frame was checked with `output_conversion()`.
    pub(crate) fn take_set<'f>(
        &mut self,
        device: &wgpu::Device,
        frame: &VideoFrame<'f>,
    ) -> Result<(PlaneSet, Vec<Upload<'f>>), FrameError> {
        let layout = plane_layout(frame)?;
        let parameters = parameters(frame, layout)?;
        self.used_at = Instant::now();
        let mut set = match frame.planes {
            VideoPlanes::BiplanarTextures { y, uv } => self.create_set_of_caller(device, layout, [y, uv]),
            _ => match self.free.iter().position(|set| set.layout == layout) {
                Some(index) => self.free.remove(index),
                None => self.create_set(device, layout),
            },
        };
        let planes = match &frame.planes {
            VideoPlanes::Planar { y, u, v } => [Some(*y), Some(*u), Some(*v)],
            VideoPlanes::Biplanar { y, uv } => [Some(*y), Some(*uv), None],
            VideoPlanes::BiplanarTextures { .. } => [None, None, None],
        };
        let mut uploads: Vec<Upload<'f>> = set
            .planes
            .iter()
            .zip(planes.into_iter().flatten())
            .map(|(texture, plane)| Upload::Plane(texture.clone(), plane))
            .collect();
        if set.written.as_deref() != Some(&parameters) {
            let parameters = Box::new(parameters);
            uploads.push(Upload::Parameters(set.parameters.clone(), parameters.clone()));
            set.written = Some(parameters);
        }
        Ok((set, uploads))
    }

    /// Records the pass that converts the planes of the set into `target`, which has the size of the frame, after the
    /// uploads into the planes. Gives the set back to the pool.
    pub(crate) fn record_pass(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        set: PlaneSet,
        target: &wgpu::TextureView,
    ) {
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("compositor_renderer video"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &set.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        // wgpu keeps the textures of the caller until the GPU is done with the pass, and lets go of them after. The
        // buffer of the parameters goes back to the pool.
        if set.of_caller {
            if let Some(written) = set.written {
                self.free_parameters.push((set.layout, set.parameters, written));
                if self.free_parameters.len() > MAX_FREE_SETS {
                    self.free_parameters.remove(0);
                }
            }
            return;
        }
        // The uploads and the pass of the next frame that takes these textures come after this pass in the frame.
        self.free.push(set);
        if self.free.len() > MAX_FREE_SETS {
            self.free.remove(0);
        }
    }

    fn create_set(&self, device: &wgpu::Device, layout: PlaneLayout) -> PlaneSet {
        let create = |label, (width, height), format| {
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
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let (single, double) = plane_formats(layout.wide);
        let mut planes = vec![create("compositor_renderer video luma", layout.luma, single)];
        if layout.biplanar {
            planes.push(create("compositor_renderer video chroma", layout.chroma, double));
        } else {
            planes.push(create("compositor_renderer video chroma", layout.chroma, single));
            planes.push(create("compositor_renderer video chroma", layout.chroma, single));
        }
        let parameters = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("compositor_renderer video parameters"),
            size: (PARAMETER_TEXELS * 16) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = self.bind_group(device, &planes, &parameters);
        PlaneSet {
            layout,
            planes,
            parameters,
            written: None,
            bind_group,
            of_caller: false,
        }
    }

    /// A set for one pass over the textures of the caller, with a buffer of the parameters from the pool, or a new one.
    fn create_set_of_caller(
        &mut self,
        device: &wgpu::Device,
        layout: PlaneLayout,
        planes: [&wgpu::Texture; 2],
    ) -> PlaneSet {
        let (buffer, written) = match self.free_parameters.iter().position(|(free, ..)| *free == layout) {
            Some(index) => {
                let (_, buffer, written) = self.free_parameters.remove(index);
                (buffer, Some(written))
            }
            None => {
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("compositor_renderer video parameters"),
                    size: (PARAMETER_TEXELS * 16) as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                (buffer, None)
            }
        };
        let bind_group = self.bind_group(device, &planes.map(Clone::clone), &buffer);
        PlaneSet {
            layout,
            planes: Vec::new(),
            parameters: buffer,
            written,
            bind_group,
            of_caller: true,
        }
    }

    /// The bind group of the textures of the planes, of the sampler and of the parameters.
    fn bind_group(
        &self,
        device: &wgpu::Device,
        planes: &[wgpu::Texture],
        parameters: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        let views: Vec<wgpu::TextureView> = planes
            .iter()
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()))
            .collect();
        // A frame of two planes reads its second plane at the binding of the third as well.
        let view_of_binding = [0, 1, views.len() - 1];
        let mut entries: Vec<wgpu::BindGroupEntry<'_>> = view_of_binding
            .iter()
            .enumerate()
            .map(|(binding, view)| wgpu::BindGroupEntry {
                binding: binding as u32,
                resource: wgpu::BindingResource::TextureView(&views[*view]),
            })
            .collect();
        entries.push(wgpu::BindGroupEntry {
            binding: 3,
            resource: wgpu::BindingResource::Sampler(&self.sampler),
        });
        entries.push(wgpu::BindGroupEntry {
            binding: 4,
            resource: parameters.as_entire_binding(),
        });
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("compositor_renderer video planes"),
            layout: &self.bind_group_layout,
            entries: &entries,
        })
    }

    /// The bytes of the textures of planes that the pool holds.
    pub(crate) fn pool_bytes(&self) -> u64 {
        self.free.iter().map(PlaneSet::bytes).sum::<u64>()
            + self
                .free_parameters
                .iter()
                .map(|(_, buffer, _)| buffer.size())
                .sum::<u64>()
    }

    /// Drops the textures of planes that the pool holds.
    pub(crate) fn trim(&mut self) {
        self.free.clear();
        self.free_parameters.clear();
    }

    /// Drops the textures of planes and the buffers of parameters that the pool holds where no frame took a set for
    /// `keep`.
    pub(crate) fn drop_idle(&mut self, keep: Duration) {
        if self.used_at.elapsed() >= keep {
            self.trim();
        }
    }
}

/// The data of the conversion of the texels that the pass writes to sRGB, which draws apply: that of the color space of
/// the frame, or None for a frame in sRGB or with a tone map, whose pass writes sRGB.
pub(crate) fn output_conversion(frame: &VideoFrame<'_>, max_side: u32) -> Result<Option<Vec<[f32; 4]>>, FrameError> {
    plane_layout(frame)?;
    if frame.width > max_side || frame.height > max_side {
        return Err(FrameError::TooLarge);
    }
    if frame.tone_map.is_some() {
        return Ok(None);
    }
    source_color::conversion_to_srgb(frame.color_space).map_err(|_| FrameError::Invalid)
}

/// The layout and the sizes of the planes of the frame, which must fit the memory of each plane.
fn plane_layout(frame: &VideoFrame<'_>) -> Result<PlaneLayout, FrameError> {
    if frame.width == 0 || frame.height == 0 || !(8..=16).contains(&frame.bit_depth) {
        return Err(FrameError::Invalid);
    }
    let subsampled = |size: u32, subsampled: bool| (size + u32::from(subsampled)) >> u32::from(subsampled);
    let layout = PlaneLayout {
        biplanar: !matches!(frame.planes, VideoPlanes::Planar { .. }),
        wide: frame.bit_depth > 8,
        luma: (frame.width, frame.height),
        chroma: (
            subsampled(frame.width, frame.subsampling_x),
            subsampled(frame.height, frame.subsampling_y),
        ),
    };
    let sample = layout.sample_bytes();
    let fits = |plane: &Plane<'_>, (width, height): (u32, u32), samples_per_texel: usize| {
        let row = width as usize * samples_per_texel * sample;
        plane.stride >= row
            && u32::try_from(plane.stride).is_ok()
            && plane
                .stride
                .checked_mul(height as usize - 1)
                .and_then(|rows| rows.checked_add(row))
                .is_some_and(|needed| plane.data.len() >= needed)
    };
    let all_fit = match &frame.planes {
        VideoPlanes::Planar { y, u, v } => {
            fits(y, layout.luma, 1) && fits(u, layout.chroma, 1) && fits(v, layout.chroma, 1)
        }
        VideoPlanes::Biplanar { y, uv } => fits(y, layout.luma, 1) && fits(uv, layout.chroma, 2),
        VideoPlanes::BiplanarTextures { y, uv } => {
            let (single, double) = plane_formats(layout.wide);
            let holds = |texture: &wgpu::Texture, format, (width, height)| {
                texture.format() == format
                    && (texture.width(), texture.height()) == (width, height)
                    && texture.dimension() == wgpu::TextureDimension::D2
                    && texture.sample_count() == 1
                    && texture.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)
            };
            holds(y, single, layout.luma) && holds(uv, double, layout.chroma)
        }
    };
    if !all_fit {
        return Err(FrameError::Invalid);
    }
    Ok(layout)
}

/// The formats of the textures of a plane of one sample per texel and of a plane of U and V: the bytes of a sample are
/// the channels of a texel.
fn plane_formats(wide: bool) -> (wgpu::TextureFormat, wgpu::TextureFormat) {
    if wide {
        (wgpu::TextureFormat::Rg8Unorm, wgpu::TextureFormat::Rgba8Unorm)
    } else {
        (wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm)
    }
}

/// The texels of the parameters of the pass, see video.wgsl.
fn parameters(frame: &VideoFrame<'_>, layout: PlaneLayout) -> Result<Parameters, FrameError> {
    let mut flags = 0;
    if layout.biplanar {
        flags |= BIPLANAR;
    }
    if layout.wide {
        flags |= WIDE;
    }
    let (kr, kb) = match frame.matrix {
        YuvMatrix::Coefficients { kr, kb } => (kr, kb),
        YuvMatrix::Identity => {
            flags |= IDENTITY;
            (0.0, 0.0)
        }
    };
    if !(kr.is_finite() && kb.is_finite() && kr + kb < 1.0) {
        return Err(FrameError::Invalid);
    }
    if frame.full_range {
        flags |= FULL_RANGE;
    }
    let mut texels = [[0.0; 4]; PARAMETER_TEXELS];
    if let Some(tone_map) = frame.tone_map {
        flags |= TONE_MAP;
        let ColorSpace::Rgb { to_xyz_d50, transfer } = frame.color_space else {
            return Err(FrameError::Invalid);
        };
        // The texels of a table do not fit the parameters.
        if matches!(transfer, TransferFunction::Table(_)) {
            return Err(FrameError::Invalid);
        }
        let to_rec2020 = source_color::conversion_texels(to_xyz_d50, transfer, &source_color::rec2020_to_xyz_d50())
            .ok_or(FrameError::Invalid)?;
        texels[CONVERSION_TEXEL..CONVERSION_TEXEL + to_rec2020.len()].copy_from_slice(&to_rec2020);
        if let Some(curve) = roll_off(tone_map.headroom) {
            flags |= ROLL_OFF;
            texels[2] = curve;
        }
        let rec2020_to_srgb = source_color::invert(&source_color::srgb_to_xyz_d50())
            .map(|inverse| source_color::multiply(&inverse, &source_color::rec2020_to_xyz_d50()))
            .ok_or(FrameError::Invalid)?;
        for (row, values) in rec2020_to_srgb.iter().enumerate() {
            texels[3 + row] = [values[0] as f32, values[1] as f32, values[2] as f32, 0.0];
        }
        let encoding = tone_map.encoding.inverse().ok_or(FrameError::Invalid)?;
        texels[6] = [encoding.g, encoding.a, encoding.b, encoding.c];
        texels[7] = [encoding.d, encoding.e, encoding.f, 0.0];
    }
    texels[0] = [flags as f32, frame.bit_depth as f32, 0.0, 0.0];
    // The place of a pixel center p in texels of the chroma planes is p * scale + bias. Along a subsampled axis, chroma
    // sample i lies at luma sample 2i, or halfway to the next, and texel centers are at i + 0.5.
    let placement = |subsampled: bool, position: ChromaPosition| match (subsampled, position) {
        (false, _) => (1.0, 0.0),
        (true, ChromaPosition::Centered) => (0.5, 0.0),
        (true, ChromaPosition::CoSited) => (0.5, 0.25),
    };
    let (scale_x, bias_x) = placement(frame.subsampling_x, frame.chroma_siting.x);
    let (scale_y, bias_y) = placement(frame.subsampling_y, frame.chroma_siting.y);
    texels[1] = [scale_x, scale_y, bias_x, bias_y];
    texels[CHROMA_SIZE_TEXEL] = [1.0 / layout.chroma.0 as f32, 1.0 / layout.chroma.1 as f32, 0.0, 0.0];
    // A normalized channel holds byte / 255. Samples of two bytes are in native byte order, and those of a plane of U
    // and V in the high bits of their two bytes.
    let shift = if layout.biplanar && layout.wide {
        16 - frame.bit_depth
    } else {
        0
    };
    let divisor = f64::from(1u32 << shift);
    let (low, high) = if !layout.wide {
        (255.0, 0.0)
    } else if cfg!(target_endian = "little") {
        (255.0 / divisor, 255.0 * 256.0 / divisor)
    } else {
        (255.0 * 256.0 / divisor, 255.0 / divisor)
    };
    texels[SAMPLE_TEXEL] = [low as f32, high as f32, 0.0, 0.0];
    // ITU-T H.273, equations 23 to 31, as luma = max(Y * scale + offset, 0) and each of R', G' and B' as luma plus a
    // row times (Cb, Cr, 1). As the player does, luma below black counts as black in limited range.
    let scale = f64::from(1u32 << (frame.bit_depth - 8));
    let maximum = f64::from((1u32 << frame.bit_depth) - 1);
    let (luma_scale, luma_offset, chroma_span) = if frame.full_range {
        (1.0 / maximum, 0.0, maximum)
    } else {
        (1.0 / (219.0 * scale), -16.0 / 219.0, 224.0 * scale)
    };
    texels[LUMA_TEXEL] = [luma_scale as f32, luma_offset as f32, 0.0, 0.0];
    let (kr, kb) = (f64::from(kr), f64::from(kb));
    let middle = 128.0 * scale;
    let to_red = 2.0 * (1.0 - kr) / chroma_span;
    let to_blue = 2.0 * (1.0 - kb) / chroma_span;
    let green_of_red = -kr * to_red / (1.0 - kr - kb);
    let green_of_blue = -kb * to_blue / (1.0 - kr - kb);
    let row = |cb: f64, cr: f64| [cb as f32, cr as f32, (-(cb + cr) * middle) as f32, 0.0];
    texels[RED_TEXEL] = row(0.0, to_red);
    texels[GREEN_TEXEL] = row(green_of_blue, green_of_red);
    texels[BLUE_TEXEL] = row(to_blue, 0.0);
    Ok(texels)
}

/// The headroom of the content, and the slope at its peak of the curve that maps its light into SDR, times the peak.
/// These come from black-box measurements of the tone map of the player: between them, the slope follows a line, and
/// past the last, it stays.
const PEAK_SLOPES: [(f64, f64); 9] = [
    (0.0, 0.135),
    (1.0, 0.186),
    (2.0, 0.242),
    (2.3, 0.262),
    (3.0, 0.216),
    (4.0, 0.176),
    (5.0, 0.128),
    (6.0, 0.032),
    (7.0, 0.0),
];

/// The curve that maps the light above the reference white into SDR, for a headroom above 0: the gain below the
/// reference white, the light of the peak, and the control point of the quadratic Bezier curve from (1, gain) to
/// (peak, 1), whose tangents there are the line of the gain and the slope of `PEAK_SLOPES`.
fn roll_off(headroom: f32) -> Option<[f32; 4]> {
    let headroom = f64::from(headroom);
    // A headroom that is not a number maps nothing either.
    if headroom.is_nan() || headroom <= 0.0 {
        return None;
    }
    // The player halves the light at the reference white for a headroom of 2.3 stops and more, and scales it less for
    // less headroom.
    let gain = (1.0 - headroom / 4.6).max(0.5);
    let peak = exp2(headroom.min(16.0));
    let slope_times_peak = PEAK_SLOPES
        .windows(2)
        .find(|pair| headroom <= pair[1].0)
        .map_or(0.0, |pair| {
            let ((h0, s0), (h1, s1)) = (pair[0], pair[1]);
            s0 + (s1 - s0) * (headroom - h0) / (h1 - h0)
        });
    let slope = slope_times_peak / peak;
    // The tangents meet where gain * x = 1 + slope * (x - peak).
    let mut control_x = (1.0 - slope * peak) / (gain - slope);
    if !(control_x > 1.0 && control_x < peak) {
        control_x = (1.0 + peak) / 2.0;
    }
    let control_y = (gain * control_x).min(1.0);
    Some([gain, peak, control_x, control_y].map(|value| value as f32))
}
