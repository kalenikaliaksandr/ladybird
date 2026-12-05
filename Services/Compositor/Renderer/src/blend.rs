/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Blend modes other than source-over and source: how each one reaches the target, the pipelines that the renderer
//! makes for them on first use, and the copies of the destination that the draws read.
//!
//! The blending of the GPU gives out = source * F + destination * G. Where a pixel is partly covered, Skia gives
//! destination + (result - destination) * coverage. For DestinationOver, DestinationOut, SourceAtop and Xor, the
//! result is linear in the source, so the shader multiplies the source by the coverage and the GPU blends the product.
//! Plus clamps the sum, and Skia multiplies the source by the coverage before the clamp, as the GPU does. Screen is
//! source + destination * (1 - source) in each channel, which is linear in the source too. Clear is the erase of the
//! fills with the source of Source. Every other mode reads a copy of the pixels below the draw in the shader, see
//! blend.wgsl.

use crate::blur::{self, Shelves};
use crate::draw::{BlendMode, IntRect};
use crate::pipelines::{Layouts, Module, Modules};
use crate::shadow::{Edges, intersect};
use std::collections::HashMap;

/// How a draw with a blend mode reaches the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// SourceOver, Source and Clear, with the pipelines that the renderer makes at start.
    Common,
    /// A pipeline with a blend state of the GPU, made on first use.
    Fixed(Output),
    /// A pipeline whose shader reads a copy of the destination, made on first use.
    ReadsDestination,
}

pub(crate) fn route(mode: BlendMode) -> Route {
    match mode {
        BlendMode::SourceOver | BlendMode::Source | BlendMode::Clear => Route::Common,
        BlendMode::DestinationOver => Route::Fixed(Output::DestinationOver),
        BlendMode::DestinationOut => Route::Fixed(Output::DestinationOut),
        BlendMode::SourceAtop => Route::Fixed(Output::SourceAtop),
        BlendMode::Xor => Route::Fixed(Output::Xor),
        BlendMode::Plus => Route::Fixed(Output::Plus),
        BlendMode::Screen => Route::Fixed(Output::Screen),
        _ => Route::ReadsDestination,
    }
}

/// Returns true if a draw in the mode with a transparent source leaves the destination as it is.
pub(crate) fn keeps_destination_under_transparent(mode: BlendMode) -> bool {
    !matches!(
        mode,
        BlendMode::Source
            | BlendMode::Clear
            | BlendMode::SourceIn
            | BlendMode::DestinationIn
            | BlendMode::SourceOut
            | BlendMode::DestinationAtop
    )
}

/// Returns true if a draw in the mode over a transparent destination gives what source-over gives: the source. The
/// blend modes of the colors, from Multiply on, do; the Porter-Duff modes do not all.
pub(crate) fn is_source_over_on_transparent(mode: BlendMode) -> bool {
    (BlendMode::Multiply as u32..=BlendMode::Luminosity as u32).contains(&(mode as u32))
}

// blend.wgsl has the values of the modes that it computes.
const _: () = {
    assert!(BlendMode::Source as u32 == 1);
    assert!(BlendMode::SourceIn as u32 == 4);
    assert!(BlendMode::DestinationAtop as u32 == 9);
    assert!(BlendMode::PlusLighter as u32 == 12);
    assert!(BlendMode::Multiply as u32 == 14);
    assert!(BlendMode::ColorDodge as u32 == 19);
    assert!(BlendMode::Luminosity as u32 == 28);
};

/// How the pipelines blend the alpha of source-over, see `source_over()`.
///
/// On a GPU of AMD, a draw that blends with the factors (1, 1 - source alpha) loses texels of alpha 1 now and then,
/// where the two triangles of a quad meet, when the same draw call also holds texels of a lower alpha. With those
/// factors its drivers let the GPU write a texel of alpha 1 without a read of the destination, and blend the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceOverAlpha {
    /// The factors (1, 1 - source alpha): a + d * (1 - a). The GPU can write an opaque texel without a read.
    FromSource,
    /// The factors (1 - destination alpha, 1): a * (1 - d) + d, the same value. The GPU reads the destination for
    /// every texel, so it has no choice between a write and a blend.
    ReadsDestination,
}

impl SourceOverAlpha {
    /// The choice for a device, which the renderer makes once: every blend state reads the destination on a GPU of
    /// AMD, where a Radeon 780M lost texels with two drivers of Mesa. The read costs GPU time where draws are opaque,
    /// 4 to 9 percent of a frame of scrolled tiles there, so the other devices, which lost no texel, do without it.
    pub(crate) fn for_device(device: &wgpu::Device) -> Self {
        if crate::frame::is_amd(device) {
            Self::ReadsDestination
        } else {
            Self::FromSource
        }
    }
}

/// Source-over of premultiplied colors into a target with an alpha channel: s + d * (1 - source alpha). The color has
/// the factors (1, 1 - source alpha), and the alpha those of `alpha`. `MaskQuads::blend()` has the factors for pages
/// of one byte per texel, which have no alpha channel.
pub(crate) fn source_over(alpha: SourceOverAlpha) -> wgpu::BlendState {
    use wgpu::BlendFactor::{One, OneMinusDstAlpha, OneMinusSrcAlpha};
    let component = |src_factor, dst_factor| wgpu::BlendComponent {
        src_factor,
        dst_factor,
        operation: wgpu::BlendOperation::Add,
    };
    wgpu::BlendState {
        color: component(One, OneMinusSrcAlpha),
        alpha: match alpha {
            SourceOverAlpha::FromSource => component(One, OneMinusSrcAlpha),
            SourceOverAlpha::ReadsDestination => component(OneMinusDstAlpha, One),
        },
    }
}

/// The blending of the pipelines of LCD masks, see lcd.wgsl: each color channel gets source + destination * (1 - the
/// channel of the second source), and the alpha the factors of source-over of `alpha`. A device without
/// `wgpu::Features::DUAL_SOURCE_BLENDING` cannot make such pipelines.
pub(crate) fn lcd(alpha: SourceOverAlpha) -> wgpu::BlendState {
    wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrc1,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: source_over(alpha).alpha,
    }
}

/// The blending of texture draws with Multiply through dual-source blending, see texture_multiply.wgsl: each color
/// channel gets source * (1 - destination alpha) + destination * the channel of the second source, and the alpha the
/// factors of source-over of `alpha`, which read the destination. A device without
/// `wgpu::Features::DUAL_SOURCE_BLENDING` cannot make such pipelines.
pub(crate) fn multiply(alpha: SourceOverAlpha) -> wgpu::BlendState {
    wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::OneMinusDstAlpha,
            dst_factor: wgpu::BlendFactor::Src1,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: source_over(alpha).alpha,
    }
}

/// How a pipeline that the renderer makes on first use writes its output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Output {
    SourceOver,
    DestinationOver,
    DestinationOut,
    SourceAtop,
    Xor,
    Plus,
    Screen,
    /// The shader computes the whole result, which replaces the pixel.
    ReadsDestination,
    /// The blend modes of `Draw::Layered` that the blending of the GPU gives where the shader writes the source times
    /// the coverage of its shape, and the clip has no coverage of its own.
    LayerSourceIn,
    LayerSourceOut,
    LayerDestinationIn,
    LayerDestinationAtop,
    /// Quads of LCD masks, and the quads with source-over that join their batches, see lcd.wgsl.
    Lcd,
    /// Texture draws with Multiply on a device with dual-source blending, see texture_multiply.wgsl.
    Multiply,
}

impl Output {
    /// The blend state of the output. `alpha` picks the factors of the two states whose factors let a GPU write a
    /// texel without a read of the destination, source-over and Screen. The other states read the destination for
    /// their source, or have a source factor of 0, with which the GPU of `SourceOverAlpha` lost no texel.
    pub(crate) fn blend(self, alpha: SourceOverAlpha) -> Option<wgpu::BlendState> {
        use wgpu::BlendFactor::{
            DstAlpha, One, OneMinusDst, OneMinusDstAlpha, OneMinusSrc, OneMinusSrcAlpha, SrcAlpha, Zero,
        };
        let (source, destination) = match self {
            Self::SourceOver => return Some(source_over(alpha)),
            Self::Lcd => return Some(lcd(alpha)),
            Self::Multiply => return Some(multiply(alpha)),
            Self::DestinationOver => (OneMinusDstAlpha, One),
            Self::DestinationOut => (Zero, OneMinusSrcAlpha),
            Self::SourceAtop => (DstAlpha, OneMinusSrcAlpha),
            Self::Xor => (OneMinusDstAlpha, OneMinusSrcAlpha),
            Self::Plus => (One, One),
            // s + d * (1 - s) in each channel, also in the alpha channel: the factor of the destination is 1 - source.
            // As s * (1 - d) + d, the same value, each channel reads the destination.
            Self::Screen => match alpha {
                SourceOverAlpha::FromSource => (One, OneMinusSrc),
                SourceOverAlpha::ReadsDestination => (OneMinusDst, One),
            },
            Self::ReadsDestination => return None,
            Self::LayerSourceIn => (DstAlpha, Zero),
            Self::LayerSourceOut => (OneMinusDstAlpha, Zero),
            Self::LayerDestinationIn => (Zero, SrcAlpha),
            Self::LayerDestinationAtop => (OneMinusDstAlpha, SrcAlpha),
        };
        let component = wgpu::BlendComponent {
            src_factor: source,
            dst_factor: destination,
            operation: wgpu::BlendOperation::Add,
        };
        Some(wgpu::BlendState {
            color: component,
            alpha: component,
        })
    }
}

/// The shader programs that pipelines made on first use run, by the instances that they draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Program {
    /// `Instance`s of fills.
    Fill,
    /// `Instance`s of texture draws.
    Texture,
    /// `QuadInstance`s.
    Quads,
    /// `ImageInstance`s.
    Image,
    /// `ImageInstance`s of textures in another color space than sRGB, see source_color.rs.
    ConvertedImage,
    /// `Instance`s of fills with a pattern, see pattern.wgsl.
    PatternFill,
    /// `QuadInstance`s with a pattern.
    PatternQuads,
    /// `Instance`s of fills that are composited as a layer, see `Draw::Layered` and layer_fills.wgsl.
    LayerFill,
    /// `QuadInstance`s that are composited as a layer.
    LayerQuads,
}

impl Program {
    pub(crate) fn fragment_entry(self, output: Output) -> &'static str {
        if output == Output::Lcd {
            return "lcd_quad_fragment";
        }
        if output == Output::Multiply {
            return "texture_multiply_fragment";
        }
        let reads = output == Output::ReadsDestination;
        match (self, reads) {
            (Self::Fill, false) => "fill_fragment",
            (Self::Fill, true) => "fill_destination_fragment",
            (Self::Texture, false) => "texture_fragment",
            (Self::Texture, true) => "texture_destination_fragment",
            (Self::Quads | Self::Image, false) => "fragment_main",
            (Self::Quads | Self::Image, true) => "destination_fragment",
            (Self::ConvertedImage, false) => "converted_fragment",
            (Self::ConvertedImage, true) => "converted_destination_fragment",
            (Self::PatternFill | Self::PatternQuads, false) => "pattern_fragment",
            (Self::PatternFill | Self::PatternQuads, true) => "pattern_destination_fragment",
            (Self::LayerFill | Self::LayerQuads, false) => "layer_fragment",
            (Self::LayerFill | Self::LayerQuads, true) => "layer_destination_fragment",
        }
    }
}

impl Program {
    /// The index of the module of the entry points that read the destination. The module of a program of patterns or
    /// of layers holds all its entry points.
    fn destination_module(self) -> usize {
        match self {
            Self::Fill | Self::Texture => 0,
            Self::Quads => 1,
            Self::Image => 2,
            Self::ConvertedImage => 3,
            Self::PatternFill => 4,
            Self::PatternQuads => 5,
            Self::LayerFill => 6,
            Self::LayerQuads => 7,
        }
    }

    fn has_one_module(self) -> bool {
        matches!(
            self,
            Self::PatternFill | Self::PatternQuads | Self::LayerFill | Self::LayerQuads
        )
    }
}

/// The module with the entry points of the draws of the program that read the destination. The modules of the
/// pipelines that the renderer makes at start leave these entry points out, so that they cost nothing at start.
fn create_destination_module(device: &wgpu::Device, program: Program) -> wgpu::ShaderModule {
    let source = match program {
        Program::Fill | Program::Texture => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("primitives.wgsl"),
            include_str!("quad_coverage.wgsl"),
            include_str!("gradient.wgsl"),
            include_str!("primitives_destination.wgsl")
        ),
        Program::Quads => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("quads.wgsl"),
            include_str!("quad_coverage.wgsl"),
            include_str!("gradient.wgsl"),
            include_str!("quads_destination.wgsl")
        ),
        Program::Image => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("nearest.wgsl"),
            include_str!("images.wgsl"),
            include_str!("images_destination.wgsl")
        ),
        Program::ConvertedImage => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("nearest.wgsl"),
            include_str!("images.wgsl"),
            include_str!("source_color.wgsl"),
            include_str!("images_converted.wgsl"),
            include_str!("images_converted_destination.wgsl")
        ),
        Program::PatternFill => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("primitives.wgsl"),
            include_str!("quad_coverage.wgsl"),
            include_str!("gradient.wgsl"),
            include_str!("pattern.wgsl"),
            include_str!("pattern_fills.wgsl")
        ),
        Program::PatternQuads => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("quads.wgsl"),
            include_str!("quad_coverage.wgsl"),
            include_str!("gradient.wgsl"),
            include_str!("pattern.wgsl"),
            include_str!("pattern_quads.wgsl")
        ),
        Program::LayerFill => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("primitives.wgsl"),
            include_str!("quad_coverage.wgsl"),
            include_str!("gradient.wgsl"),
            include_str!("pattern.wgsl"),
            include_str!("layer_fills.wgsl")
        ),
        Program::LayerQuads => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("quads.wgsl"),
            include_str!("quad_coverage.wgsl"),
            include_str!("gradient.wgsl"),
            include_str!("pattern.wgsl"),
            include_str!("layer_quads.wgsl")
        ),
    };
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("compositor_renderer destination reads"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    })
}

/// A pipeline that the renderer makes on first use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RareKey {
    pub(crate) program: Program,
    pub(crate) output: Output,
    /// The variant for draws with a clip.
    pub(crate) clipped: bool,
}

/// The pipelines that the renderer made on first use, and the modules that only they use.
pub(crate) struct RarePipelines {
    source_over_alpha: SourceOverAlpha,
    /// The module of the draws of images in another color space than sRGB, made on first use.
    converted_image_module: Option<wgpu::ShaderModule>,
    /// The modules with the entry points of the draws that read the destination, made on first use, as the pipelines.
    /// By `Program::destination_module()`.
    destination_modules: [Option<wgpu::ShaderModule>; 8],
    pipelines: HashMap<RareKey, wgpu::RenderPipeline>,
}

impl RarePipelines {
    pub(crate) fn new(source_over_alpha: SourceOverAlpha) -> Self {
        Self {
            source_over_alpha,
            converted_image_module: None,
            destination_modules: Default::default(),
            pipelines: HashMap::new(),
        }
    }

    /// The pipelines that `prepare()` made.
    pub(crate) fn count(&self) -> usize {
        self.pipelines.len()
    }

    /// Makes the pipeline if it does not exist yet, with the modules and layouts of the other pipelines that draw.
    /// Returns true if it made it.
    pub(crate) fn prepare(
        &mut self,
        device: &wgpu::Device,
        modules: &mut Modules,
        layouts: &Layouts,
        key: RareKey,
    ) -> bool {
        if self.pipelines.contains_key(&key) {
            return false;
        }
        let entry = key.program.fragment_entry(key.output);
        let blend = key.output.blend(self.source_over_alpha);
        let format = crate::renderer::TEXTURE_FORMAT;
        let module = if key.output == Output::Lcd {
            modules.get(device, Module::LcdQuads).clone()
        } else if key.output == Output::Multiply {
            modules.get(device, Module::LcdFills).clone()
        } else if key.output == Output::ReadsDestination || key.program.has_one_module() {
            let index = key.program.destination_module();
            self.destination_modules[index]
                .get_or_insert_with(|| create_destination_module(device, key.program))
                .clone()
        } else {
            match key.program {
                Program::Fill | Program::Texture => modules.get(device, Module::Primitives).clone(),
                Program::Quads => modules.get(device, Module::Quads).clone(),
                Program::Image => modules.get(device, Module::Images).clone(),
                Program::PatternFill | Program::PatternQuads | Program::LayerFill | Program::LayerQuads => {
                    unreachable!("handled above")
                }
                Program::ConvertedImage => self
                    .converted_image_module
                    .get_or_insert_with(|| {
                        device.create_shader_module(wgpu::ShaderModuleDescriptor {
                            label: Some("compositor_renderer converted images"),
                            source: wgpu::ShaderSource::Wgsl(
                                concat!(
                                    include_str!("coverage.wgsl"),
                                    include_str!("clip.wgsl"),
                                    include_str!("nearest.wgsl"),
                                    include_str!("images.wgsl"),
                                    include_str!("source_color.wgsl"),
                                    include_str!("images_converted.wgsl")
                                )
                                .into(),
                            ),
                        })
                    })
                    .clone(),
            }
        };
        let pipeline = match key.program {
            Program::Fill => {
                let options = crate::renderer::primitives_options(key.clipped, true);
                crate::renderer::create_pipeline(device, &module, &layouts.fill, entry, format, blend, options)
            }
            Program::PatternFill | Program::LayerFill => {
                let options = crate::renderer::primitives_options(key.clipped, false);
                crate::renderer::create_pipeline(device, &module, &layouts.fill, entry, format, blend, options)
            }
            Program::Texture => {
                let options = crate::renderer::primitives_options(key.clipped, false);
                crate::renderer::create_pipeline(device, &module, &layouts.texture, entry, format, blend, options)
            }
            Program::Quads | Program::PatternQuads | Program::LayerQuads => crate::renderer::create_quad_pipeline(
                device,
                &module,
                &layouts.quads,
                entry,
                format,
                blend,
                key.clipped,
            ),
            Program::Image | Program::ConvertedImage => crate::renderer::create_image_pipeline(
                device,
                &module,
                &layouts.images,
                entry,
                blend,
                crate::renderer::fragment_options(key.clipped),
            ),
        };
        self.pipelines.insert(key, pipeline);
        true
    }

    /// The pipeline, which `prepare()` made.
    pub(crate) fn get(&self, key: RareKey) -> Option<&wgpu::RenderPipeline> {
        self.pipelines.get(&key)
    }
}

/// One copy of a rect of the target into the texture of the copies.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DestinationCopy {
    /// In target pixels.
    pub(crate) source: IntRect,
    /// The top-left corner in the texture of the copies.
    pub(crate) place: (u32, u32),
}

/// The copies of the destination that the draws of a list read. The list breaks before each run of such draws; the
/// copies of a break are made at the break. All breaks place their copies from the top-left corner of one texture,
/// which the GPU writes again at each break, after the draws of the break before have read it.
#[derive(Default)]
pub(crate) struct DestinationReads {
    /// The copies of each break.
    pub(crate) breaks: Vec<Vec<DestinationCopy>>,
    shelves: Option<Shelves>,
    /// The size that the texture of the copies needs.
    pub(crate) size: (u32, u32),
    /// The number of steps of the list after the last draw that reads the destination.
    pub(crate) steps_after_last_read: usize,
}

impl DestinationReads {
    /// Places the copy of `region`, in target pixels, for a draw that reads it. It joins the copies of the last break
    /// if `joins` and if it shares no pixel with them; else it starts a break, which the caller records. Returns the
    /// place in the texture of the copies, and whether it starts a break.
    pub(crate) fn place(
        &mut self,
        region: Edges,
        joins: bool,
        width: u32,
        max_side: u32,
    ) -> Option<((u32, u32), bool)> {
        let size = ((region[2] - region[0]) as u32, (region[3] - region[1]) as u32);
        let overlaps = |copies: &[DestinationCopy]| {
            copies.iter().any(|copy| {
                let source = copy.source;
                let edges = [
                    i64::from(source.x),
                    i64::from(source.y),
                    i64::from(source.x) + i64::from(source.width),
                    i64::from(source.y) + i64::from(source.height),
                ];
                intersect(edges, region).is_some()
            })
        };
        let mut placed = None;
        if joins
            && let (Some(copies), Some(shelves)) = (self.breaks.last(), self.shelves.as_mut())
            && !overlaps(copies)
        {
            placed = shelves.allocate(size.0, size.1).map(|place| (place, false));
        }
        if placed.is_none() {
            let width = blur::pool_side(width).min(max_side);
            let mut shelves = Shelves::new(width, max_side);
            placed = shelves.allocate(size.0, size.1).map(|place| (place, true));
            if placed.is_some() {
                self.breaks.push(Vec::new());
                self.shelves = Some(shelves);
            }
        }
        let (place, starts_break) = placed?;
        let source = IntRect::new(region[0] as i32, region[1] as i32, size.0 as i32, size.1 as i32);
        let copies = self.breaks.last_mut()?;
        // A region right of the last one, of the same rows, that lands right of it in the texture too, extends its copy,
        // as the masks of the glyphs of a line do.
        match copies.last_mut() {
            Some(last)
                if last.source.y == source.y
                    && last.source.height == source.height
                    && last.source.x + last.source.width == source.x
                    && last.place.0 + last.source.width as u32 == place.0
                    && last.place.1 == place.1 =>
            {
                last.source.width += source.width;
            }
            _ => copies.push(DestinationCopy { source, place }),
        }
        let used_height = self.shelves.as_ref().map_or(0, Shelves::used_height);
        let width = self.shelves.as_ref().map_or(0, Shelves::width);
        self.size = (self.size.0.max(width), self.size.1.max(used_height));
        Some((place, starts_break))
    }
}
