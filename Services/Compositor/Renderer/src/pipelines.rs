/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The render pipelines of the renderer and their shader modules, made on first use.
//!
//! The renderer makes a pipeline before the first list that uses it records its passes, and a shader module with the
//! first pipeline that needs it. At start, it makes only the pipelines that a first frame of plain content draws with,
//! see `Pipelines::new()`. So a renderer pays for no pipeline that it never uses.
//!
//! Where shader compiles are slow, threads can make the pipelines that pages often need ahead of their first use, see
//! `WarmUp`.

use crate::blend::{Program, RareKey, SourceOverAlpha};
use crate::blur::{BlurFormat, BlurInstance, BlurPass};
use crate::filter::{FilterInstance, FilterPipeline};
use crate::gpu;
use crate::image::{ImageInstance, ImageVariant};
use crate::instance::{Instance, QuadInstance};
use crate::renderer::{ImagePipeline, MaskQuads, Pipeline, TEXTURE_FORMAT};
use crate::shadow::ShadowInstance;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// A pipeline. A bool named `clipped` tells if it is the variant for draws with a clip, see clip.wgsl.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    /// Fills, which also draw path coverage and masks, and texture draws. The second bool tells if it is the variant of
    /// fills for batches with rings, see primitives.wgsl. Texture draws have no rings.
    Draw(Pipeline, bool, bool),
    Image(ImagePipeline, bool, ImageVariant),
    Shadow(bool),
    /// Fills into pages of one byte per texel, drawn over what the page holds, or with true subtracted from it.
    MaskFill(bool),
    /// Quads into pages of one byte per texel.
    MaskQuads(MaskQuads),
    /// The pipelines of blend modes, see blend.rs.
    Rare(RareKey),
    Filter(FilterPipeline),
    Blur(BlurPass),
    MipLevels,
    Video,
}

/// The shader modules, each made of WGSL files one after another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Module {
    /// Fills and texture draws.
    Primitives,
    Quads,
    Images,
    Shadows,
    /// Fills and quads of the pipelines of LCD masks, see lcd.wgsl. Only a device with dual-source blending makes them.
    LcdFills,
    LcdQuads,
    /// Images in another color space than sRGB, see source_color.rs.
    ConvertedImages,
    /// The entry points of the draws that read the destination, see blend.rs. The pipelines that the renderer makes at
    /// start leave them out, so that they cost nothing at start. The modules of patterns and of layers hold all their
    /// entry points.
    PrimitivesDestination,
    QuadsDestination,
    ImagesDestination,
    ConvertedImagesDestination,
    PatternFills,
    PatternQuads,
    LayerFills,
    LayerQuads,
    Blurs,
    Filters,
    MipLevels,
    Video,
}

const MODULES: usize = Module::Video as usize + 1;

/// The shader modules made so far, by `Module`, then the same modules with dual-source blending, see `Module::source()`.
type Modules = [Option<wgpu::ShaderModule>; 2 * MODULES];

const DESTINATION: &str = include_str!("destination.wgsl");

impl Module {
    /// The WGSL of the module. With dual-source blending, which only a device with it makes, dual.wgsl comes first and
    /// takes the place of destination.wgsl in a module of draws that read the destination.
    fn source(self, dual: bool) -> String {
        if !dual {
            return self.files().concat();
        }
        let files = self.files().iter().filter(|file| **file != DESTINATION);
        std::iter::once(include_str!("dual.wgsl"))
            .chain(files.copied())
            .collect()
    }

    fn files(self) -> &'static [&'static str] {
        const BLEND: &str = include_str!("blend.wgsl");
        const BLUR: &str = include_str!("blur.wgsl");
        const CLIP: &str = include_str!("clip.wgsl");
        // colors.wgsl reads linear_to_srgb() of source_color.wgsl.
        const COLORS: &str = concat!(include_str!("source_color.wgsl"), include_str!("colors.wgsl"));
        const COVERAGE: &str = include_str!("coverage.wgsl");
        const FILTER: &str = include_str!("filter.wgsl");
        const GRADIENT: &str = include_str!("gradient.wgsl");
        const IMAGES: &str = include_str!("images.wgsl");
        const IMAGES_CONVERTED: &str = include_str!("images_converted.wgsl");
        const LCD: &str = include_str!("lcd.wgsl");
        const NEAREST: &str = include_str!("nearest.wgsl");
        const PATTERN: &str = include_str!("pattern.wgsl");
        const PRIMITIVES: &str = include_str!("primitives.wgsl");
        const QUAD_COVERAGE: &str = include_str!("quad_coverage.wgsl");
        const QUADS: &str = include_str!("quads.wgsl");
        const REGION: &str = include_str!("region.wgsl");
        const SOURCE_COLOR: &str = include_str!("source_color.wgsl");
        match self {
            Self::Primitives => &[COVERAGE, CLIP, PRIMITIVES, QUAD_COVERAGE, GRADIENT, COLORS],
            Self::Quads => &[COVERAGE, CLIP, QUADS, QUAD_COVERAGE, GRADIENT],
            Self::Images => &[COVERAGE, CLIP, NEAREST, IMAGES],
            Self::Shadows => &[COVERAGE, CLIP, REGION, include_str!("shadow.wgsl")],
            Self::LcdFills => &[
                LCD,
                COVERAGE,
                CLIP,
                PRIMITIVES,
                QUAD_COVERAGE,
                GRADIENT,
                COLORS,
                include_str!("lcd_fills.wgsl"),
            ],
            Self::LcdQuads => &[
                LCD,
                COVERAGE,
                CLIP,
                QUADS,
                QUAD_COVERAGE,
                GRADIENT,
                include_str!("lcd_quads.wgsl"),
            ],
            Self::ConvertedImages => &[COVERAGE, CLIP, NEAREST, IMAGES, SOURCE_COLOR, IMAGES_CONVERTED],
            Self::PrimitivesDestination => &[
                COVERAGE,
                CLIP,
                BLEND,
                DESTINATION,
                PRIMITIVES,
                QUAD_COVERAGE,
                GRADIENT,
                COLORS,
                include_str!("primitives_destination.wgsl"),
            ],
            Self::QuadsDestination => &[
                COVERAGE,
                CLIP,
                BLEND,
                DESTINATION,
                QUADS,
                QUAD_COVERAGE,
                GRADIENT,
                include_str!("quads_destination.wgsl"),
            ],
            Self::ImagesDestination => &[
                COVERAGE,
                CLIP,
                BLEND,
                DESTINATION,
                NEAREST,
                IMAGES,
                include_str!("images_destination.wgsl"),
            ],
            Self::ConvertedImagesDestination => &[
                COVERAGE,
                CLIP,
                BLEND,
                DESTINATION,
                NEAREST,
                IMAGES,
                SOURCE_COLOR,
                IMAGES_CONVERTED,
                include_str!("images_converted_destination.wgsl"),
            ],
            Self::PatternFills => &[
                COVERAGE,
                CLIP,
                BLEND,
                DESTINATION,
                PRIMITIVES,
                QUAD_COVERAGE,
                GRADIENT,
                COLORS,
                PATTERN,
                include_str!("pattern_fills.wgsl"),
            ],
            Self::PatternQuads => &[
                COVERAGE,
                CLIP,
                BLEND,
                DESTINATION,
                QUADS,
                QUAD_COVERAGE,
                GRADIENT,
                PATTERN,
                include_str!("pattern_quads.wgsl"),
            ],
            Self::LayerFills => &[
                COVERAGE,
                CLIP,
                BLEND,
                DESTINATION,
                PRIMITIVES,
                QUAD_COVERAGE,
                GRADIENT,
                COLORS,
                PATTERN,
                include_str!("layer_fills.wgsl"),
            ],
            Self::LayerQuads => &[
                COVERAGE,
                CLIP,
                BLEND,
                DESTINATION,
                QUADS,
                QUAD_COVERAGE,
                GRADIENT,
                PATTERN,
                include_str!("layer_quads.wgsl"),
            ],
            Self::Blurs => &[REGION, BLUR],
            Self::Filters => &[BLEND, COLORS, NEAREST, FILTER],
            Self::MipLevels => &[include_str!("mipmap.wgsl")],
            Self::Video => &[SOURCE_COLOR, include_str!("video.wgsl")],
        }
    }
}

/// The layouts of the pipelines. Group 0 of each pipeline that draws into a target or into a page is the clip, see
/// clip.wgsl.
#[derive(Clone)]
pub(crate) struct Layouts {
    /// Group 1 has the layout of `texture` and fills do not read it, groups 2 and 3 hold the mask texture and the alpha
    /// texture of quads.
    pub(crate) fill: wgpu::PipelineLayout,
    /// Group 1 is the texture.
    pub(crate) texture: wgpu::PipelineLayout,
    /// Group 1 is the texture, group 2 the mask.
    pub(crate) masked_texture: wgpu::PipelineLayout,
    /// Group 1 is the alpha texture, group 2 the mask texture.
    pub(crate) quads: wgpu::PipelineLayout,
    /// Group 1 is the base level and the mip levels of the image.
    pub(crate) images: wgpu::PipelineLayout,
    /// Group 1 is the page of the region of a shadow, group 2 the page of its clip.
    pub(crate) shadows: wgpu::PipelineLayout,
    /// The passes of blurs read a texture, and the passes along an axis also the kernels.
    pub(crate) blur: wgpu::PipelineLayout,
    pub(crate) blur_copy: wgpu::PipelineLayout,
    /// Two inputs and the data texture.
    pub(crate) filters: wgpu::PipelineLayout,
    pub(crate) mip_levels: wgpu::PipelineLayout,
    pub(crate) video: wgpu::PipelineLayout,
    /// The bind group of the pass of video frames, see video.rs.
    pub(crate) video_planes: wgpu::BindGroupLayout,
}

/// Hashes the few small numbers of a `Key`, one multiply each.
#[derive(Default)]
pub(crate) struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.write_u64(u64::from(value));
    }

    fn write_isize(&mut self, value: isize) {
        self.write_u64(value as u64);
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

/// The pipelines and the shader modules that the renderer made.
pub(crate) struct Pipelines {
    modules: Modules,
    pub(crate) layouts: Layouts,
    /// How the pipelines of source-over blend their alpha, which the device tells.
    source_over_alpha: SourceOverAlpha,
    pipelines: HashMap<Key, wgpu::RenderPipeline, BuildHasherDefault<KeyHasher>>,
    /// The pipelines that threads make ahead of their first use, if the renderer started them.
    warm_up: Option<Arc<WarmUp>>,
}

impl Pipelines {
    /// The pipelines without clips that a first frame draws with: fills (rects, rounded rects, path coverage, glyph
    /// masks, and clears that do not cover the whole target), the composites of tiles and layers, and images.
    const FIRST_FRAME: [Key; 6] = [
        Key::Draw(Pipeline::FillSourceOver, false, false),
        Key::Draw(Pipeline::FillReplace, false, false),
        Key::Draw(Pipeline::TextureSourceOver, false, false),
        Key::Draw(Pipeline::TextureReplace, false, false),
        Key::Image(ImagePipeline::SourceOver, false, ImageVariant::General),
        Key::Image(ImagePipeline::SourceOver, false, ImageVariant::Simple),
    ];

    /// Makes the pipelines of a first frame, so that it does not wait for them. With `warm_up`, threads make them and
    /// the pipelines of `WARM_UP` instead, and this returns at once, see `WarmUp`.
    pub(crate) fn new(
        device: &wgpu::Device,
        layouts: Layouts,
        source_over_alpha: SourceOverAlpha,
        warm_up: bool,
    ) -> Self {
        let mut pipelines = Self {
            warm_up: warm_up.then(|| WarmUp::start(device, &layouts, source_over_alpha)),
            modules: std::array::from_fn(|_| None),
            layouts,
            source_over_alpha,
            pipelines: HashMap::default(),
        };
        if pipelines.warm_up.is_none() {
            for key in Self::FIRST_FRAME {
                pipelines.make(device, key);
            }
        }
        pipelines
    }

    /// The pipelines that `make()` made.
    pub(crate) fn count(&self) -> usize {
        self.pipelines.len()
    }

    /// The pipeline, if `make()` made it.
    pub(crate) fn get(&self, key: Key) -> Option<&wgpu::RenderPipeline> {
        self.pipelines.get(&key)
    }

    /// Makes the pipeline if it does not exist yet, or takes it from the threads of the warm-up. Returns true if it did.
    pub(crate) fn make(&mut self, device: &wgpu::Device, key: Key) -> bool {
        if self.pipelines.contains_key(&key) {
            return false;
        }
        let pipeline = match self.warm_up.as_ref().and_then(|warm_up| warm_up.take(key)) {
            Some(pipeline) => pipeline,
            None => create(device, &mut self.modules, &self.layouts, self.source_over_alpha, key),
        };
        self.pipelines.insert(key, pipeline);
        true
    }
}

impl Drop for Pipelines {
    fn drop(&mut self) {
        // The threads finish the pipeline that each makes, and then stop.
        if let Some(warm_up) = &self.warm_up {
            warm_up.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// The pipelines that the threads of a warm-up make, in this order: the fill of a first frame of plain content, and at
/// once the fill with clips and rings, which takes the longest (2.6 s with FXC): a batch of borders with rounded corners
/// and of draws under a rounded clip needs it. Then the other pipelines of a first frame (`Pipelines::FIRST_FRAME`),
/// and those of borders with rounded corners, box shadows, rounded clips and other clips. Pipelines that differ only in
/// their blend state from one in this list are not in it: D3D12 compiles no shader for them once it compiled that one,
/// and a thread that made one before then would compile the shader a second time.
const WARM_UP: [Key; 14] = [
    Key::Draw(Pipeline::FillSourceOver, false, false),
    Key::Draw(Pipeline::FillSourceOver, true, true),
    Key::Draw(Pipeline::TextureSourceOver, false, false),
    Key::Image(ImagePipeline::SourceOver, false, ImageVariant::Simple),
    Key::Image(ImagePipeline::SourceOver, false, ImageVariant::General),
    Key::Draw(Pipeline::FillSourceOver, false, true),
    Key::Draw(Pipeline::FillSourceOver, true, false),
    Key::Shadow(false),
    Key::Image(ImagePipeline::SourceOver, true, ImageVariant::Simple),
    Key::Draw(Pipeline::TextureSourceOver, true, false),
    Key::MaskQuads(MaskQuads::ClipShapes),
    Key::Image(ImagePipeline::SourceOver, false, ImageVariant::SimpleMipmaps),
    Key::Image(ImagePipeline::SourceOver, true, ImageVariant::General),
    Key::Shadow(true),
];

/// The most threads that a warm-up starts.
const WARM_UP_THREADS: usize = 3;

/// The state of a pipeline of `WARM_UP`.
enum Slot {
    /// No thread has started it.
    Waiting,
    /// A thread of the warm-up makes it.
    Making,
    Made(wgpu::RenderPipeline),
    /// The renderer took it, or makes it itself.
    Taken,
}

/// Threads that make the pipelines of `WARM_UP` before the renderer needs them.
///
/// D3D12 compiles the HLSL of each shader in each process again, which takes seconds for the largest shaders of the
/// renderer with FXC. The threads take the pipelines in order, each the first that no thread has started. Where the
/// renderer needs a pipeline that a thread makes, it waits for that pipeline; where it needs one that no thread has
/// started, it makes it itself, and the threads leave it out.
struct WarmUp {
    /// By the index in `WARM_UP`.
    slots: Mutex<[Slot; WARM_UP.len()]>,
    /// Signals each pipeline that a thread made or gave up.
    changed: Condvar,
    /// Set when the renderer goes: the threads then stop.
    stop: AtomicBool,
}

impl WarmUp {
    fn start(device: &wgpu::Device, layouts: &Layouts, alpha: SourceOverAlpha) -> Arc<Self> {
        let warm_up = Arc::new(Self {
            slots: Mutex::new(std::array::from_fn(|_| Slot::Waiting)),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let threads = std::thread::available_parallelism().map_or(1, |cores| cores.get().saturating_sub(1));
        for _ in 0..threads.clamp(1, WARM_UP_THREADS) {
            let (warm_up, device, layouts) = (warm_up.clone(), device.clone(), layouts.clone());
            // Without the thread, the renderer makes each pipeline on first use, as it does without a warm-up.
            let _ = std::thread::Builder::new()
                .name("Pipeline warm-up".to_string())
                .spawn(move || warm_up.run(&device, &layouts, alpha));
        }
        warm_up
    }

    fn lock(&self) -> MutexGuard<'_, [Slot; WARM_UP.len()]> {
        self.slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Makes the pipelines that no thread has started, one after the other, until none is left.
    fn run(&self, device: &wgpu::Device, layouts: &Layouts, alpha: SourceOverAlpha) {
        let mut modules: Modules = std::array::from_fn(|_| None);
        loop {
            let index = {
                let mut slots = self.lock();
                let Some(index) = slots.iter().position(|slot| matches!(slot, Slot::Waiting)) else {
                    return;
                };
                if self.stop.load(Ordering::Relaxed) {
                    return;
                }
                slots[index] = Slot::Making;
                index
            };
            // If the thread unwinds, the slot goes back to Waiting, so that the renderer does not wait for it.
            let mut claim = Claim {
                warm_up: self,
                index,
                pipeline: None,
            };
            claim.pipeline = Some(create(device, &mut modules, layouts, alpha, WARM_UP[index]));
        }
    }

    /// The pipeline of `key` if a thread made it, after a wait while a thread makes it. None if `key` is not in
    /// `WARM_UP` or no thread started it: the caller then makes it, and the threads leave it out.
    fn take(&self, key: Key) -> Option<wgpu::RenderPipeline> {
        let index = WARM_UP.iter().position(|warm| *warm == key)?;
        let mut slots = self.lock();
        loop {
            match std::mem::replace(&mut slots[index], Slot::Taken) {
                Slot::Made(pipeline) => return Some(pipeline),
                Slot::Waiting | Slot::Taken => return None,
                Slot::Making => {
                    slots[index] = Slot::Making;
                    slots = self
                        .changed
                        .wait(slots)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
        }
    }
}

/// A pipeline of `WARM_UP` that a thread makes. Its drop puts the pipeline into the slot, or gives the slot back if the
/// thread unwinds before it made the pipeline.
struct Claim<'a> {
    warm_up: &'a WarmUp,
    index: usize,
    pipeline: Option<wgpu::RenderPipeline>,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut slots = self.warm_up.lock();
        slots[self.index] = match self.pipeline.take() {
            Some(pipeline) => Slot::Made(pipeline),
            None => Slot::Waiting,
        };
        self.warm_up.changed.notify_all();
    }
}

/// Makes the pipeline of `key`, with the shader modules of `modules`.
fn create(
    device: &wgpu::Device,
    modules: &mut Modules,
    layouts: &Layouts,
    alpha: SourceOverAlpha,
    key: Key,
) -> wgpu::RenderPipeline {
    let replace = |format| (format, None);
    let (module, layout, instances, entry, target, constants) = match key {
        Key::Draw(pipeline, clipped, rings) => {
            let (layout, entry, module) = match pipeline {
                Pipeline::MaskedTexture => (&layouts.masked_texture, "masked_texture_fragment", Module::Primitives),
                Pipeline::FillLcd => (&layouts.fill, "lcd_fill_fragment", Module::LcdFills),
                _ if pipeline.samples_texture() => (&layouts.texture, "texture_fragment", Module::Primitives),
                _ => (&layouts.fill, "fill_fragment", Module::Primitives),
            };
            let target = (TEXTURE_FORMAT, pipeline.blend(alpha));
            (
                module,
                layout,
                Some(Instance::LAYOUT),
                entry,
                target,
                constants(clipped, rings),
            )
        }
        Key::Image(pipeline, clipped, image_variant) => (
            Module::Images,
            &layouts.images,
            Some(ImageInstance::LAYOUT),
            "fragment_main",
            (TEXTURE_FORMAT, pipeline.blend(alpha)),
            image_constants(clipped, image_variant),
        ),
        Key::Shadow(clipped) => (
            Module::Shadows,
            &layouts.shadows,
            Some(ShadowInstance::LAYOUT),
            "fragment_main",
            (TEXTURE_FORMAT, Pipeline::FillSourceOver.blend(alpha)),
            constants(clipped, true),
        ),
        Key::MaskFill(subtract) => {
            // The shapes of shadows are drawn in white into a page of one byte per texel, which takes the red
            // channel, with source-over blending. The inner part of a ring is subtracted. See
            // `MaskQuads::blend()` for the factors of source-over in a page.
            let blend = if subtract {
                let component = wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::ReverseSubtract,
                };
                Some(wgpu::BlendState {
                    color: component,
                    alpha: component,
                })
            } else {
                MaskQuads::Over.blend()
            };
            let target = (wgpu::TextureFormat::R8Unorm, blend);
            let instances = Some(Instance::LAYOUT);
            (
                Module::Primitives,
                &layouts.fill,
                instances,
                "fill_fragment",
                target,
                constants(false, false),
            )
        }
        Key::MaskQuads(pipeline) => (
            Module::Quads,
            &layouts.quads,
            Some(QuadInstance::LAYOUT),
            pipeline.fragment_entry(),
            (wgpu::TextureFormat::R8Unorm, pipeline.blend()),
            constants(false, true),
        ),
        Key::Rare(rare) => {
            let (layout, instances, rings) = match rare.program {
                Program::Fill => (&layouts.fill, Instance::LAYOUT, true),
                Program::PatternFill | Program::LayerFill => (&layouts.fill, Instance::LAYOUT, false),
                Program::Texture | Program::FilteredTexture => (&layouts.texture, Instance::LAYOUT, false),
                Program::Quads | Program::PatternQuads | Program::LayerQuads => {
                    (&layouts.quads, QuadInstance::LAYOUT, true)
                }
                Program::Image | Program::ConvertedImage => (&layouts.images, ImageInstance::LAYOUT, true),
            };
            (
                rare.program.module(rare.output),
                layout,
                Some(instances),
                rare.program.fragment_entry(rare.output),
                (TEXTURE_FORMAT, rare.output.blend(alpha)),
                constants(rare.clipped, rings),
            )
        }
        Key::Filter(pipeline) => {
            let blend = (pipeline == FilterPipeline::CopyOver).then(|| crate::blend::source_over(alpha));
            let instances = Some(FilterInstance::LAYOUT);
            (
                Module::Filters,
                &layouts.filters,
                instances,
                pipeline.entry(),
                (TEXTURE_FORMAT, blend),
                &[][..],
            )
        }
        Key::Blur(pass) => {
            let (layout, entry, format) = match pass {
                BlurPass::Prepare(format) => (&layouts.blur_copy, "prepare_fragment", format),
                BlurPass::Blur(format) => (&layouts.blur, "blur_fragment", format),
                BlurPass::Output => (&layouts.blur_copy, "output_fragment", BlurFormat::Color),
            };
            let target = replace(format.texture_format());
            (
                Module::Blurs,
                layout,
                Some(BlurInstance::LAYOUT),
                entry,
                target,
                &[][..],
            )
        }
        Key::MipLevels => {
            let target = replace(TEXTURE_FORMAT);
            (
                Module::MipLevels,
                &layouts.mip_levels,
                None,
                "fragment_main",
                target,
                &[][..],
            )
        }
        Key::Video => (
            Module::Video,
            &layouts.video,
            None,
            "fragment_main",
            replace(TEXTURE_FORMAT),
            &[][..],
        ),
    };
    let dual = matches!(key, Key::Rare(rare) if rare.output.dual_mode().is_some());
    let module = modules[module as usize + usize::from(dual) * MODULES].get_or_insert_with(|| {
        device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor_renderer"),
            source: wgpu::ShaderSource::Wgsl(module.source(dual).into()),
        })
    });
    let mut constants = constants.to_vec();
    if let Key::Rare(rare) = key {
        if rare.program == Program::FilteredTexture {
            constants.push(("COLORS", 1.0));
        }
        if let Some(mode) = rare.output.dual_mode() {
            constants.push(("DUAL_MODE", f64::from(mode as u32)));
        }
        if rare.program == Program::Fill && rare.output.reads() {
            constants.push(("ANALYTIC_SHADOWS", 0.0));
        }
    }
    gpu::pipeline(device, module, layout, instances, entry, target, &constants)
}

/// The override constants of the fragment stage of a pipeline that draws. Without a clip, the shaders hold no code of
/// clips, see CLIPPED in clip.wgsl. Without rings, the fills and texture draws hold no code of rings, see RINGS in
/// primitives.wgsl; the other modules have no rings, so their pipelines pass true.
pub(crate) fn constants(clipped: bool, rings: bool) -> &'static [(&'static str, f64)] {
    match (clipped, rings) {
        (true, true) => &[],
        (false, true) => &[("CLIPPED", 0.0)],
        (true, false) => &[("RINGS", 0.0)],
        (false, false) => &[("CLIPPED", 0.0), ("RINGS", 0.0)],
    }
}

/// The override constants of the fragment stage of an image pipeline, see CLIPPED in clip.wgsl, and SIMPLE_ONLY and
/// SIMPLE_MIPMAPS in images.wgsl.
fn image_constants(clipped: bool, image_variant: ImageVariant) -> &'static [(&'static str, f64)] {
    const WITHOUT_CLIP: [&[(&str, f64)]; 3] = [
        &[("CLIPPED", 0.0), ("SIMPLE_ONLY", 1.0), ("SIMPLE_MIPMAPS", 0.0)],
        &[("CLIPPED", 0.0), ("SIMPLE_ONLY", 1.0)],
        &[("CLIPPED", 0.0)],
    ];
    const WITH_CLIP: [&[(&str, f64)]; 3] = [
        &[("SIMPLE_ONLY", 1.0), ("SIMPLE_MIPMAPS", 0.0)],
        &[("SIMPLE_ONLY", 1.0)],
        &[],
    ];
    let constants = if clipped { WITH_CLIP } else { WITHOUT_CLIP };
    constants[image_variant as usize]
}
