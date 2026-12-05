/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The pipelines that draw into targets, and into the pages of shadows and of masks of clips.
//!
//! The renderer makes a pipeline before the first list that uses it records its passes, and a shader module with the
//! first pipeline that needs it. At start, it makes only the pipelines that a first frame of plain content draws with,
//! see `Pipelines::new()`. So a renderer pays for no pipeline that it never uses.
//!
//! Where shader compiles are slow, threads can make the pipelines that pages often need ahead of their first use, see
//! `WarmUp`.

use crate::blend::SourceOverAlpha;
use crate::gpu;
use crate::image::{ImageInstance, ImageVariant};
use crate::instance::{Instance, QuadInstance};
use crate::renderer::{ImagePipeline, MaskQuads, Pipeline, TEXTURE_FORMAT};
use crate::shadow::ShadowInstance;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// A pipeline that draws. The bool of a variant tells if it is the one for draws with a clip, see clip.wgsl.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

/// The shader modules of the pipelines that draw.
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
}

impl Module {
    fn source(self) -> &'static str {
        match self {
            Self::Primitives => concat!(
                include_str!("coverage.wgsl"),
                include_str!("clip.wgsl"),
                include_str!("primitives.wgsl"),
                include_str!("quad_coverage.wgsl"),
                include_str!("gradient.wgsl")
            ),
            Self::Quads => concat!(
                include_str!("coverage.wgsl"),
                include_str!("clip.wgsl"),
                include_str!("quads.wgsl"),
                include_str!("quad_coverage.wgsl"),
                include_str!("gradient.wgsl")
            ),
            Self::Images => concat!(
                include_str!("coverage.wgsl"),
                include_str!("clip.wgsl"),
                include_str!("nearest.wgsl"),
                include_str!("images.wgsl")
            ),
            Self::Shadows => concat!(
                include_str!("coverage.wgsl"),
                include_str!("clip.wgsl"),
                include_str!("region.wgsl"),
                include_str!("shadow.wgsl")
            ),
            Self::LcdFills => concat!(
                include_str!("lcd.wgsl"),
                include_str!("coverage.wgsl"),
                include_str!("clip.wgsl"),
                include_str!("primitives.wgsl"),
                include_str!("quad_coverage.wgsl"),
                include_str!("gradient.wgsl"),
                include_str!("lcd_fills.wgsl"),
                include_str!("texture_multiply.wgsl")
            ),
            Self::LcdQuads => concat!(
                include_str!("lcd.wgsl"),
                include_str!("coverage.wgsl"),
                include_str!("clip.wgsl"),
                include_str!("quads.wgsl"),
                include_str!("quad_coverage.wgsl"),
                include_str!("gradient.wgsl"),
                include_str!("lcd_quads.wgsl")
            ),
        }
    }
}

/// The shader modules of the pipelines that draw, made on first use. The pipelines of blend modes use them too.
#[derive(Default)]
pub(crate) struct Modules {
    /// By `Module`.
    modules: [Option<wgpu::ShaderModule>; 6],
}

impl Modules {
    pub(crate) fn get(&mut self, device: &wgpu::Device, module: Module) -> &wgpu::ShaderModule {
        self.modules[module as usize].get_or_insert_with(|| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("compositor_renderer draws"),
                source: wgpu::ShaderSource::Wgsl(module.source().into()),
            })
        })
    }
}

/// The layouts of the pipelines that draw. Group 0 of each is the clip, see clip.wgsl.
#[derive(Clone)]
pub(crate) struct Layouts {
    /// Group 1 is the gradient texture, groups 2 and 3 the mask texture and the alpha texture of quads.
    pub(crate) fill: wgpu::PipelineLayout,
    /// Group 1 is the texture.
    pub(crate) texture: wgpu::PipelineLayout,
    /// Group 1 is the texture, group 2 the mask.
    pub(crate) masked_texture: wgpu::PipelineLayout,
    /// Group 1 is the alpha texture, group 2 the mask texture and group 3 the gradient texture.
    pub(crate) quads: wgpu::PipelineLayout,
    /// Group 1 is the base level and the mip levels of the image.
    pub(crate) images: wgpu::PipelineLayout,
    /// Group 1 is the page of the region of a shadow, group 2 the page of its clip.
    pub(crate) shadows: wgpu::PipelineLayout,
}

/// The pipelines that draw, made on first use.
pub(crate) struct Pipelines {
    pub(crate) modules: Modules,
    pub(crate) layouts: Layouts,
    /// How the pipelines of source-over blend their alpha, which the device tells.
    source_over_alpha: SourceOverAlpha,
    /// By the variant: for draws with a clip, and for the draw pipelines, for batches with rings, see `variant()`. Then
    /// by `Pipeline` or `ImagePipeline`.
    draws: [[Option<wgpu::RenderPipeline>; Pipeline::ALL.len()]; 4],
    /// By whether the pipeline is for draws with a clip, and by `ImageVariant`.
    images: [[[Option<wgpu::RenderPipeline>; ImagePipeline::ALL.len()]; ImageVariant::ALL.len()]; 2],
    shadows: [Option<wgpu::RenderPipeline>; 2],
    /// By whether the fill subtracts.
    mask_fills: [Option<wgpu::RenderPipeline>; 2],
    /// By `MaskQuads`.
    mask_quads: [Option<wgpu::RenderPipeline>; MaskQuads::ALL.len()],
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
            modules: Modules::default(),
            layouts,
            source_over_alpha,
            draws: Default::default(),
            images: Default::default(),
            shadows: Default::default(),
            mask_fills: Default::default(),
            mask_quads: Default::default(),
        };
        if pipelines.warm_up.is_none() {
            for key in Self::FIRST_FRAME {
                pipelines.make(device, key);
            }
        }
        pipelines
    }

    /// Makes the pipeline if it does not exist yet, or takes it from the threads of the warm-up. Returns true if it did.
    pub(crate) fn make(&mut self, device: &wgpu::Device, key: Key) -> bool {
        if self.get(key).is_some() {
            return false;
        }
        let pipeline = match self.warm_up.as_ref().and_then(|warm_up| warm_up.take(key)) {
            Some(pipeline) => pipeline,
            None => make_pipeline(device, &mut self.modules, &self.layouts, self.source_over_alpha, key),
        };
        *self.slot(key) = Some(pipeline);
        true
    }

    /// The pipelines that `make()` made.
    pub(crate) fn count(&self) -> usize {
        let draws = self
            .draws
            .iter()
            .flatten()
            .chain(self.images.iter().flatten().flatten());
        let others = self.shadows.iter().chain(&self.mask_fills).chain(&self.mask_quads);
        draws.chain(others).filter(|pipeline| pipeline.is_some()).count()
    }

    /// The pipeline, if `make()` made it.
    pub(crate) fn get(&self, key: Key) -> Option<&wgpu::RenderPipeline> {
        match key {
            Key::Draw(pipeline, clipped, rings) => self.draws[variant(clipped, rings)][pipeline as usize].as_ref(),
            Key::Image(pipeline, clipped, image_variant) => {
                self.images[usize::from(clipped)][image_variant as usize][pipeline as usize].as_ref()
            }
            Key::Shadow(clipped) => self.shadows[usize::from(clipped)].as_ref(),
            Key::MaskFill(subtract) => self.mask_fills[usize::from(subtract)].as_ref(),
            Key::MaskQuads(pipeline) => self.mask_quads[pipeline as usize].as_ref(),
        }
    }

    fn slot(&mut self, key: Key) -> &mut Option<wgpu::RenderPipeline> {
        match key {
            Key::Draw(pipeline, clipped, rings) => &mut self.draws[variant(clipped, rings)][pipeline as usize],
            Key::Image(pipeline, clipped, image_variant) => {
                &mut self.images[usize::from(clipped)][image_variant as usize][pipeline as usize]
            }
            Key::Shadow(clipped) => &mut self.shadows[usize::from(clipped)],
            Key::MaskFill(subtract) => &mut self.mask_fills[usize::from(subtract)],
            Key::MaskQuads(pipeline) => &mut self.mask_quads[pipeline as usize],
        }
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
        let mut modules = Modules::default();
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
            claim.pipeline = Some(make_pipeline(device, &mut modules, layouts, alpha, WARM_UP[index]));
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
fn make_pipeline(
    device: &wgpu::Device,
    modules: &mut Modules,
    layouts: &Layouts,
    alpha: SourceOverAlpha,
    key: Key,
) -> wgpu::RenderPipeline {
    match key {
        Key::Draw(pipeline, clipped, rings) => {
            let (layout, entry, module) = match pipeline {
                Pipeline::MaskedTexture => (&layouts.masked_texture, "masked_texture_fragment", Module::Primitives),
                Pipeline::FillLcd => (&layouts.fill, "lcd_fill_fragment", Module::LcdFills),
                _ if pipeline.samples_texture() => (&layouts.texture, "texture_fragment", Module::Primitives),
                _ => (&layouts.fill, "fill_fragment", Module::Primitives),
            };
            let module = modules.get(device, module);
            let target = (TEXTURE_FORMAT, pipeline.blend(alpha));
            gpu::pipeline(
                device,
                module,
                layout,
                Some(Instance::LAYOUT),
                entry,
                target,
                constants(clipped, rings),
            )
        }
        Key::Image(pipeline, clipped, image_variant) => gpu::pipeline(
            device,
            modules.get(device, Module::Images),
            &layouts.images,
            Some(ImageInstance::LAYOUT),
            "fragment_main",
            (TEXTURE_FORMAT, pipeline.blend(alpha)),
            image_constants(clipped, image_variant),
        ),
        Key::Shadow(clipped) => gpu::pipeline(
            device,
            modules.get(device, Module::Shadows),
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
            let module = modules.get(device, Module::Primitives);
            let target = (wgpu::TextureFormat::R8Unorm, blend);
            let constants = constants(false, false);
            gpu::pipeline(
                device,
                module,
                &layouts.fill,
                Some(Instance::LAYOUT),
                "fill_fragment",
                target,
                constants,
            )
        }
        Key::MaskQuads(pipeline) => gpu::pipeline(
            device,
            modules.get(device, Module::Quads),
            &layouts.quads,
            Some(QuadInstance::LAYOUT),
            pipeline.fragment_entry(),
            (wgpu::TextureFormat::R8Unorm, pipeline.blend()),
            constants(false, true),
        ),
    }
}

/// The index of the variant of a draw pipeline.
fn variant(clipped: bool, rings: bool) -> usize {
    usize::from(clipped) | usize::from(rings) << 1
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
