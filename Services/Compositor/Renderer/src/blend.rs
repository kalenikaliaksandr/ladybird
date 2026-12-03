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
//! Plus clamps the sum, and Skia multiplies the source by the coverage before the clamp, as the GPU does. Clear is the
//! erase of the fills with the source of Source. Every other mode reads a copy of the pixels below the draw in the
//! shader, see blend.wgsl.

use crate::blur::{self, Shelves};
use crate::draw::{BlendMode, IntRect};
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

/// How a pipeline that the renderer makes on first use writes its output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Output {
    SourceOver,
    DestinationOver,
    DestinationOut,
    SourceAtop,
    Xor,
    Plus,
    /// The shader computes the whole result, which replaces the pixel.
    ReadsDestination,
}

impl Output {
    pub(crate) fn blend(self) -> Option<wgpu::BlendState> {
        use wgpu::BlendFactor::{DstAlpha, One, OneMinusDstAlpha, OneMinusSrcAlpha, Zero};
        let (source, destination) = match self {
            Self::SourceOver => (One, OneMinusSrcAlpha),
            Self::DestinationOver => (OneMinusDstAlpha, One),
            Self::DestinationOut => (Zero, OneMinusSrcAlpha),
            Self::SourceAtop => (DstAlpha, OneMinusSrcAlpha),
            Self::Xor => (OneMinusDstAlpha, OneMinusSrcAlpha),
            Self::Plus => (One, One),
            Self::ReadsDestination => return None,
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
}

impl Program {
    pub(crate) fn fragment_entry(self, output: Output) -> &'static str {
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
        }
    }
}

impl Program {
    /// The index of the module of the entry points that read the destination.
    fn destination_module(self) -> usize {
        match self {
            Self::Fill | Self::Texture => 0,
            Self::Quads => 1,
            Self::Image => 2,
            Self::ConvertedImage => 3,
        }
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
            include_str!("gradient.wgsl"),
            include_str!("primitives_destination.wgsl")
        ),
        Program::Quads => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("quads.wgsl"),
            include_str!("gradient.wgsl"),
            include_str!("quads_destination.wgsl")
        ),
        Program::Image => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("images.wgsl"),
            include_str!("images_destination.wgsl")
        ),
        Program::ConvertedImage => concat!(
            include_str!("coverage.wgsl"),
            include_str!("clip.wgsl"),
            include_str!("blend.wgsl"),
            include_str!("destination.wgsl"),
            include_str!("images.wgsl"),
            include_str!("source_color.wgsl"),
            include_str!("images_converted.wgsl"),
            include_str!("images_converted_destination.wgsl")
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

/// The pipelines that the renderer made on first use, and what it needs to make more.
pub(crate) struct RarePipelines {
    primitives_module: wgpu::ShaderModule,
    quad_module: wgpu::ShaderModule,
    image_module: wgpu::ShaderModule,
    /// The module of the draws of images in another color space than sRGB, made on first use.
    converted_image_module: Option<wgpu::ShaderModule>,
    /// The modules with the entry points of the draws that read the destination, made on first use, as the pipelines.
    /// By `Program::destination_module()`.
    destination_modules: [Option<wgpu::ShaderModule>; 4],
    fill_layout: wgpu::PipelineLayout,
    texture_layout: wgpu::PipelineLayout,
    quad_layout: wgpu::PipelineLayout,
    image_layout: wgpu::PipelineLayout,
    pipelines: HashMap<RareKey, wgpu::RenderPipeline>,
}

impl RarePipelines {
    pub(crate) fn new(modules: [wgpu::ShaderModule; 3], layouts: [wgpu::PipelineLayout; 4]) -> Self {
        let [primitives_module, quad_module, image_module] = modules;
        let [fill_layout, texture_layout, quad_layout, image_layout] = layouts;
        Self {
            primitives_module,
            quad_module,
            image_module,
            converted_image_module: None,
            destination_modules: [None, None, None, None],
            fill_layout,
            texture_layout,
            quad_layout,
            image_layout,
            pipelines: HashMap::new(),
        }
    }

    /// Makes the pipeline if it does not exist yet. Returns true if it made it.
    pub(crate) fn prepare(&mut self, device: &wgpu::Device, key: RareKey) -> bool {
        if self.pipelines.contains_key(&key) {
            return false;
        }
        let entry = key.program.fragment_entry(key.output);
        let blend = key.output.blend();
        let format = crate::renderer::TEXTURE_FORMAT;
        let module = if key.output == Output::ReadsDestination {
            let index = key.program.destination_module();
            self.destination_modules[index]
                .get_or_insert_with(|| create_destination_module(device, key.program))
                .clone()
        } else {
            match key.program {
                Program::Fill | Program::Texture => self.primitives_module.clone(),
                Program::Quads => self.quad_module.clone(),
                Program::Image => self.image_module.clone(),
                Program::ConvertedImage => self
                    .converted_image_module
                    .get_or_insert_with(|| {
                        device.create_shader_module(wgpu::ShaderModuleDescriptor {
                            label: Some("compositor_renderer converted images"),
                            source: wgpu::ShaderSource::Wgsl(
                                concat!(
                                    include_str!("coverage.wgsl"),
                                    include_str!("clip.wgsl"),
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
                crate::renderer::create_pipeline(device, &module, &self.fill_layout, entry, format, blend, key.clipped)
            }
            Program::Texture => crate::renderer::create_pipeline(
                device,
                &module,
                &self.texture_layout,
                entry,
                format,
                blend,
                key.clipped,
            ),
            Program::Quads => crate::renderer::create_quad_pipeline(
                device,
                &module,
                &self.quad_layout,
                entry,
                format,
                blend,
                key.clipped,
            ),
            Program::Image | Program::ConvertedImage => {
                crate::renderer::create_image_pipeline(device, &module, &self.image_layout, entry, blend, key.clipped)
            }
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
