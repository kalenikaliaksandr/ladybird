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

use crate::blend::SourceOverAlpha;
use crate::image::ImageVariant;
use crate::renderer::{
    ImagePipeline, MaskQuads, Pipeline, TEXTURE_FORMAT, create_image_pipeline, create_pipeline, create_quad_pipeline,
    create_shadow_pipeline, primitives_options,
};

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

    /// Makes the pipelines of a first frame, so that it does not wait for them.
    pub(crate) fn new(device: &wgpu::Device, layouts: Layouts, source_over_alpha: SourceOverAlpha) -> Self {
        let mut pipelines = Self {
            modules: Modules::default(),
            layouts,
            source_over_alpha,
            draws: Default::default(),
            images: Default::default(),
            shadows: Default::default(),
            mask_fills: Default::default(),
            mask_quads: Default::default(),
        };
        for key in Self::FIRST_FRAME {
            pipelines.make(device, key);
        }
        pipelines
    }

    /// Makes the pipeline if it does not exist yet. Returns true if it made it.
    pub(crate) fn make(&mut self, device: &wgpu::Device, key: Key) -> bool {
        if self.get(key).is_some() {
            return false;
        }
        let alpha = self.source_over_alpha;
        let Self { modules, layouts, .. } = self;
        let pipeline = match key {
            Key::Draw(pipeline, clipped, rings) => {
                let (layout, entry, module) = match pipeline {
                    Pipeline::MaskedTexture => (&layouts.masked_texture, "masked_texture_fragment", Module::Primitives),
                    Pipeline::FillLcd => (&layouts.fill, "lcd_fill_fragment", Module::LcdFills),
                    _ if pipeline.samples_texture() => (&layouts.texture, "texture_fragment", Module::Primitives),
                    _ => (&layouts.fill, "fill_fragment", Module::Primitives),
                };
                let module = modules.get(device, module);
                let options = primitives_options(clipped, rings);
                create_pipeline(
                    device,
                    module,
                    layout,
                    entry,
                    TEXTURE_FORMAT,
                    pipeline.blend(alpha),
                    options,
                )
            }
            Key::Image(pipeline, clipped, image_variant) => {
                let module = modules.get(device, Module::Images);
                create_image_pipeline(
                    device,
                    module,
                    &layouts.images,
                    "fragment_main",
                    pipeline.blend(alpha),
                    image_options(clipped, image_variant),
                )
            }
            Key::Shadow(clipped) => {
                let module = modules.get(device, Module::Shadows);
                create_shadow_pipeline(device, module, &layouts.shadows, clipped, alpha)
            }
            Key::MaskFill(subtract) => {
                // The shapes of shadows are drawn in white into a page of one byte per texel, which takes the red
                // channel, with source-over blending, as Skia draws the glyphs of a text shadow into a layer. The inner
                // part of a ring is subtracted. See `MaskQuads::blend()` for the factors of source-over in a page.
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
                let format = wgpu::TextureFormat::R8Unorm;
                let options = primitives_options(false, false);
                create_pipeline(device, module, &layouts.fill, "fill_fragment", format, blend, options)
            }
            Key::MaskQuads(pipeline) => {
                let module = modules.get(device, Module::Quads);
                let (entry, format) = (pipeline.fragment_entry(), wgpu::TextureFormat::R8Unorm);
                create_quad_pipeline(device, module, &layouts.quads, entry, format, pipeline.blend(), false)
            }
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

/// The index of the variant of a draw pipeline.
fn variant(clipped: bool, rings: bool) -> usize {
    usize::from(clipped) | usize::from(rings) << 1
}

/// The options of the fragment stage of an image pipeline, see CLIPPED in clip.wgsl, and SIMPLE_ONLY and SIMPLE_MIPMAPS
/// in images.wgsl.
fn image_options(clipped: bool, image_variant: ImageVariant) -> wgpu::PipelineCompilationOptions<'static> {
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
    wgpu::PipelineCompilationOptions {
        constants: constants[image_variant as usize],
        ..Default::default()
    }
}
