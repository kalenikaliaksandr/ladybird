/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! 2D contexts in page snapshots: the pixels of the canvas, the drawing states with their clipping regions, and the current
//! default path. A loaded context keeps its pixels until something draws or shows the canvas, as one whose Compositor is
//! gone does.

use ak::Utf16String;
use libcompositing_rust::display_list::canvas_2d_state::{CanvasStateStack, CanvasStateStep};
use libcompositing_rust::filter_bytes::{FfiFilterFunction, FfiFilterFunctionKind};
use libgfx_rust::path::Path;
use libgfx_rust::{AffineTransform, Color, ColorFilterType, WindingRule};
use libjs_rust::api::{DeferGc, Trace};
use libweb_rust::canvas_values::{CanvasFilterEntry, length_text_without_loss, parse_length};

use super::{BackingStorage, CanvasKind, Content, ContextParameters, ContextState, RenderingContext2D};
use crate::bindings::interface::{Interface, Ref};
use crate::canvas_2d::canvas::{Canvas, FontSelection, font_metrics_of};
use crate::canvas_2d::context_loss::register_context;
use crate::canvas_2d::drawing_state::{
    CanvasColor, DrawingState, FillOrStrokeStyle, Spacing, composite_operation_name, composite_operation_named,
};
use crate::html::canvas_filters::graph_or_operations;
use crate::html::canvas_gradient::CanvasGradient;
use crate::html::canvas_pattern::CanvasPattern;
use crate::html::canvas_rendering_context2d::{
    CanvasDirection, CanvasLineCap, CanvasLineJoin, CanvasTextAlign, CanvasTextBaseline, ImageSmoothingQuality,
};
use crate::html::canvas_rendering_context2d_settings::{CanvasColorType, CanvasRenderingContext2DSettings};
use crate::html::canvas_text_drawing_styles::{
    CanvasFontKerning, CanvasFontStretch, CanvasFontVariantCaps, CanvasTextRendering,
};
use crate::html::image_bitmap::SavedBitmap;
use crate::html::predefined_color_space::PredefinedColorSpace;
use crate::snapshot::canvas::{SavedCanvas, SavedColor, SavedMatrix, SavedPath, float};
use crate::snapshot::prelude::*;

named_values!(PredefinedColorSpace {
    PredefinedColorSpace::Srgb => "srgb",
    PredefinedColorSpace::SrgbLinear => "srgb-linear",
    PredefinedColorSpace::DisplayP3 => "display-p3",
    PredefinedColorSpace::DisplayP3Linear => "display-p3-linear",
});
named_values!(CanvasColorType {
    CanvasColorType::Unorm8 => "unorm8",
    CanvasColorType::Float16 => "float16",
});
named_values!(CanvasLineCap {
    CanvasLineCap::Butt => "butt",
    CanvasLineCap::Round => "round",
    CanvasLineCap::Square => "square",
});
named_values!(CanvasLineJoin {
    CanvasLineJoin::Round => "round",
    CanvasLineJoin::Bevel => "bevel",
    CanvasLineJoin::Miter => "miter",
});
named_values!(CanvasTextAlign {
    CanvasTextAlign::Start => "start",
    CanvasTextAlign::End => "end",
    CanvasTextAlign::Left => "left",
    CanvasTextAlign::Right => "right",
    CanvasTextAlign::Center => "center",
});
named_values!(CanvasTextBaseline {
    CanvasTextBaseline::Top => "top",
    CanvasTextBaseline::Hanging => "hanging",
    CanvasTextBaseline::Middle => "middle",
    CanvasTextBaseline::Alphabetic => "alphabetic",
    CanvasTextBaseline::Ideographic => "ideographic",
    CanvasTextBaseline::Bottom => "bottom",
});
named_values!(CanvasDirection {
    CanvasDirection::Ltr => "ltr",
    CanvasDirection::Rtl => "rtl",
    CanvasDirection::Inherit => "inherit",
});
named_values!(ImageSmoothingQuality {
    ImageSmoothingQuality::Low => "low",
    ImageSmoothingQuality::Medium => "medium",
    ImageSmoothingQuality::High => "high",
});
named_values!(CanvasFontKerning {
    CanvasFontKerning::Auto => "auto",
    CanvasFontKerning::Normal => "normal",
    CanvasFontKerning::None => "none",
});
named_values!(CanvasFontStretch {
    CanvasFontStretch::UltraCondensed => "ultra-condensed",
    CanvasFontStretch::ExtraCondensed => "extra-condensed",
    CanvasFontStretch::Condensed => "condensed",
    CanvasFontStretch::SemiCondensed => "semi-condensed",
    CanvasFontStretch::Normal => "normal",
    CanvasFontStretch::SemiExpanded => "semi-expanded",
    CanvasFontStretch::Expanded => "expanded",
    CanvasFontStretch::ExtraExpanded => "extra-expanded",
    CanvasFontStretch::UltraExpanded => "ultra-expanded",
});
named_values!(CanvasFontVariantCaps {
    CanvasFontVariantCaps::Normal => "normal",
    CanvasFontVariantCaps::SmallCaps => "small-caps",
    CanvasFontVariantCaps::AllSmallCaps => "all-small-caps",
    CanvasFontVariantCaps::PetiteCaps => "petite-caps",
    CanvasFontVariantCaps::AllPetiteCaps => "all-petite-caps",
    CanvasFontVariantCaps::Unicase => "unicase",
    CanvasFontVariantCaps::TitlingCaps => "titling-caps",
});
named_values!(CanvasTextRendering {
    CanvasTextRendering::Auto => "auto",
    CanvasTextRendering::OptimizeSpeed => "optimizeSpeed",
    CanvasTextRendering::OptimizeLegibility => "optimizeLegibility",
    CanvasTextRendering::GeometricPrecision => "geometricPrecision",
});

/// https://html.spec.whatwg.org/multipage/canvas.html#canvasrenderingcontext2dsettings
#[derive(Snapshot)]
struct SavedSettings {
    #[snapshot("alpha")]
    alpha: bool,
    #[snapshot("desynchronized")]
    desynchronized: bool,
    #[snapshot("colorSpace")]
    color_space: PredefinedColorSpace,
    #[snapshot("colorType")]
    color_type: CanvasColorType,
    #[snapshot("willReadFrequently")]
    will_read_frequently: bool,
}

/// A color as the attributes serialize it, and the one that the context paints with.
#[derive(Snapshot, Clone, Copy)]
struct SavedCanvasColor {
    #[snapshot("in sRGB")]
    srgb: SavedColor,
    #[snapshot("in the color space of the context")]
    in_color_space: SavedColor,
}

impl From<CanvasColor> for SavedCanvasColor {
    fn from(color: CanvasColor) -> Self {
        let CanvasColor { srgb, in_color_space } = color;
        Self {
            srgb: srgb.into(),
            in_color_space: in_color_space.into(),
        }
    }
}

impl From<SavedCanvasColor> for CanvasColor {
    fn from(color: SavedCanvasColor) -> Self {
        Self {
            srgb: color.srgb.into(),
            in_color_space: color.in_color_space.into(),
        }
    }
}

/// https://html.spec.whatwg.org/multipage/canvas.html#dom-context-2d-fillstyle
#[derive(Snapshot, Trace)]
enum SavedStyle {
    #[snapshot("color")]
    Color {
        #[gc(untraced)]
        color: SavedCanvasColor,
    },
    #[snapshot("CanvasGradient")]
    Gradient { gradient: Ref<CanvasGradient> },
    #[snapshot("CanvasPattern")]
    Pattern { pattern: Ref<CanvasPattern> },
}

impl From<FillOrStrokeStyle> for SavedStyle {
    fn from(style: FillOrStrokeStyle) -> Self {
        match style {
            FillOrStrokeStyle::Color(color) => Self::Color { color: color.into() },
            FillOrStrokeStyle::Gradient(gradient) => Self::Gradient { gradient },
            FillOrStrokeStyle::Pattern(pattern) => Self::Pattern { pattern },
        }
    }
}

impl From<SavedStyle> for FillOrStrokeStyle {
    fn from(style: SavedStyle) -> Self {
        match style {
            SavedStyle::Color { color } => Self::Color(color.into()),
            SavedStyle::Gradient { gradient } => Self::Gradient(gradient),
            SavedStyle::Pattern { pattern } => Self::Pattern(pattern),
        }
    }
}

/// An entry of a <filter-value-list>, with its lengths in CSS pixels, its angles in degrees and its colors resolved.
#[derive(Snapshot)]
enum SavedFilterEntry {
    #[snapshot("blur")]
    Blur { radius: f64 },
    #[snapshot("drop-shadow")]
    DropShadow {
        offset_x: f64,
        offset_y: f64,
        blur_radius: f64,
        color: SavedColor,
    },
    #[snapshot("hue-rotate")]
    HueRotate { angle: f64 },
    #[snapshot("color function")]
    Color { name: Utf16String, amount: f64 },
    #[snapshot("url")]
    Reference { url: Utf16String },
}

const COLOR_FUNCTIONS: [(ColorFilterType, &str); 7] = [
    (ColorFilterType::Brightness, "brightness"),
    (ColorFilterType::Contrast, "contrast"),
    (ColorFilterType::Grayscale, "grayscale"),
    (ColorFilterType::Invert, "invert"),
    (ColorFilterType::Opacity, "opacity"),
    (ColorFilterType::Saturate, "saturate"),
    (ColorFilterType::Sepia, "sepia"),
];

impl From<&CanvasFilterEntry> for SavedFilterEntry {
    fn from(entry: &CanvasFilterEntry) -> Self {
        let FfiFilterFunction {
            kind,
            amount,
            offset_x,
            offset_y,
            color,
            color_operation,
        } = match entry {
            CanvasFilterEntry::Function(function) => *function,
            CanvasFilterEntry::Reference(url) => return Self::Reference { url: url.clone() },
        };
        match kind {
            FfiFilterFunctionKind::Blur => Self::Blur { radius: amount.into() },
            FfiFilterFunctionKind::DropShadow => Self::DropShadow {
                offset_x: offset_x.into(),
                offset_y: offset_y.into(),
                blur_radius: amount.into(),
                color: color.into(),
            },
            FfiFilterFunctionKind::HueRotate => Self::HueRotate { angle: amount.into() },
            FfiFilterFunctionKind::Color => {
                let name = COLOR_FUNCTIONS
                    .iter()
                    .find(|(operation, _)| *operation == color_operation);
                Self::Color {
                    name: Utf16String::from_utf8(name.expect("every color function has a name").1),
                    amount: amount.into(),
                }
            }
        }
    }
}

impl SavedFilterEntry {
    fn into_entry(self) -> Result<CanvasFilterEntry, Refusal> {
        let plain = |kind, amount| FfiFilterFunction {
            kind,
            amount: float(amount),
            offset_x: 0.0,
            offset_y: 0.0,
            color: Color::default(),
            color_operation: ColorFilterType::Brightness,
        };
        Ok(CanvasFilterEntry::Function(match self {
            Self::Reference { url } => return Ok(CanvasFilterEntry::Reference(url)),
            Self::Blur { radius } => plain(FfiFilterFunctionKind::Blur, radius),
            Self::HueRotate { angle } => plain(FfiFilterFunctionKind::HueRotate, angle),
            Self::DropShadow {
                offset_x,
                offset_y,
                blur_radius,
                color,
            } => FfiFilterFunction {
                offset_x: float(offset_x),
                offset_y: float(offset_y),
                color: color.into(),
                ..plain(FfiFilterFunctionKind::DropShadow, blur_radius)
            },
            Self::Color { name, amount } => {
                let name = to_utf8(&name);
                let known = COLOR_FUNCTIONS.iter().find(|(_, known)| *known == name);
                FfiFilterFunction {
                    color_operation: known
                        .ok_or_else(|| Refusal::unknown_choice("filter function", &name))?
                        .0,
                    ..plain(FfiFilterFunctionKind::Color, amount)
                }
            }
        }))
    }
}

/// https://html.spec.whatwg.org/multipage/canvas.html#filters
#[derive(Snapshot)]
struct SavedFilter {
    #[snapshot("filter")]
    value: Utf16String,
    #[snapshot("entries")]
    entries: Vec<SavedFilterEntry>,
}

impl SavedFilter {
    fn of(writer: &mut Writer<'_>, canvas: Canvas, state: &DrawingState) -> Option<Self> {
        let value = state.filter_string.clone()?;
        // NB: A state keeps what its filter came to rather than the functions, which are those of the value unless a length
        //     or color in it was relative to something that is different now.
        let entries = canvas.parse_filter(&value, font_metrics_of(state.font.as_ref()));
        let saved: Vec<_> = entries.iter().flatten().map(SavedFilterEntry::from).collect();
        let (graph, operations) = entries.map(graph_or_operations).unwrap_or_default();
        let is_same_operation = |(now, then): (&CanvasFilterEntry, &CanvasFilterEntry)| match (now, then) {
            (CanvasFilterEntry::Function(now), CanvasFilterEntry::Function(then)) => now == then,
            (CanvasFilterEntry::Reference(now), CanvasFilterEntry::Reference(then)) => now == then,
            _ => false,
        };
        let are_same_operations = match (&operations, &state.filter_operations) {
            (None, None) => true,
            (Some(now), Some(then)) => now.len() == then.len() && now.iter().zip(then.iter()).all(is_same_operation),
            _ => false,
        };
        if graph != state.filter || !are_same_operations {
            writer.refuse("a canvas filter that was relative to something that is different now");
        }
        Some(Self { value, entries: saved })
    }
}

/// A path that the clipping region was intersected with, in the coordinates of the matrix.
#[derive(Snapshot)]
struct SavedClip {
    #[snapshot("path")]
    path: SavedPath,
    #[snapshot("fill rule is evenodd")]
    is_even_odd: bool,
    #[snapshot("transformation matrix")]
    transform: SavedMatrix,
}

/// https://html.spec.whatwg.org/multipage/canvas.html#drawing-state
#[derive(Snapshot, Trace)]
struct SavedDrawingState {
    #[gc(untraced)]
    #[snapshot("transformation matrix")]
    transform: SavedMatrix,
    /// What the state clips more than the one below it on the stack.
    #[gc(untraced)]
    #[snapshot("clipping region")]
    clips: Vec<SavedClip>,
    #[snapshot("fillStyle")]
    fill_style: SavedStyle,
    #[snapshot("strokeStyle")]
    stroke_style: SavedStyle,
    #[snapshot("shadowOffsetX")]
    shadow_offset_x: f64,
    #[snapshot("shadowOffsetY")]
    shadow_offset_y: f64,
    #[snapshot("shadowBlur")]
    shadow_blur: f64,
    #[gc(untraced)]
    #[snapshot("shadowColor")]
    shadow_color: SavedCanvasColor,
    #[gc(untraced)]
    #[snapshot("filter")]
    filter: Option<SavedFilter>,
    #[snapshot("lineWidth")]
    line_width: f64,
    #[gc(untraced)]
    #[snapshot("lineCap")]
    line_cap: CanvasLineCap,
    #[gc(untraced)]
    #[snapshot("lineJoin")]
    line_join: CanvasLineJoin,
    #[snapshot("miterLimit")]
    miter_limit: f64,
    #[snapshot("dash list")]
    dash_list: Vec<f64>,
    #[snapshot("lineDashOffset")]
    line_dash_offset: f64,
    #[snapshot("imageSmoothingEnabled")]
    image_smoothing_enabled: bool,
    #[gc(untraced)]
    #[snapshot("imageSmoothingQuality")]
    image_smoothing_quality: ImageSmoothingQuality,
    #[snapshot("globalAlpha")]
    global_alpha: f64,
    #[snapshot("globalCompositeOperation")]
    global_composite_operation: Utf16String,
    /// None before the context needed a font.
    #[snapshot("font")]
    font: Option<Utf16String>,
    #[gc(untraced)]
    #[snapshot("textAlign")]
    text_align: CanvasTextAlign,
    #[gc(untraced)]
    #[snapshot("textBaseline")]
    text_baseline: CanvasTextBaseline,
    #[gc(untraced)]
    #[snapshot("direction")]
    direction: CanvasDirection,
    #[snapshot("lang")]
    language: Utf16String,
    #[snapshot("letterSpacing")]
    letter_spacing: Option<Utf16String>,
    #[snapshot("wordSpacing")]
    word_spacing: Option<Utf16String>,
    #[gc(untraced)]
    #[snapshot("fontKerning")]
    font_kerning: CanvasFontKerning,
    #[gc(untraced)]
    #[snapshot("fontStretch")]
    font_stretch: CanvasFontStretch,
    #[gc(untraced)]
    #[snapshot("fontVariantCaps")]
    font_variant_caps: CanvasFontVariantCaps,
    #[gc(untraced)]
    #[snapshot("textRendering")]
    text_rendering: CanvasTextRendering,
}

fn spacing_of(text: Option<Utf16String>) -> Result<Option<Spacing>, Refusal> {
    text.map(|text| match parse_length(&text) {
        Some((length, serialized)) if length_text_without_loss(&length) == text => Ok(Spacing { length, serialized }),
        _ => Err(Refusal::new(
            "this build does not read the spacing of the text of a canvas",
        )),
    })
    .transpose()
}

impl SavedDrawingState {
    fn of(writer: &mut Writer<'_>, canvas: Canvas, state: &DrawingState, clips: Vec<SavedClip>) -> Self {
        let filter = SavedFilter::of(writer, canvas, state);
        let DrawingState {
            transform,
            fill_style,
            stroke_style,
            shadow_offset_x,
            shadow_offset_y,
            shadow_blur,
            shadow_color,
            filter: in_part!("SavedDrawingState: filter"),
            filter_operations: in_part!("SavedDrawingState: filter"),
            filter_string: in_part!("SavedDrawingState: filter"),
            line_width,
            line_cap,
            line_join,
            miter_limit,
            dash_list,
            line_dash_offset,
            image_smoothing_enabled,
            image_smoothing_quality,
            global_alpha,
            current_compositing_and_blending_operator,
            font,
            text_align,
            text_baseline,
            direction,
            language,
            letter_spacing,
            word_spacing,
            font_kerning,
            font_stretch,
            font_variant_caps,
            text_rendering,
        } = state;
        let text_of = |spacing: &Option<Spacing>| {
            let spacing = spacing.as_ref();
            spacing.map(|spacing| length_text_without_loss(&spacing.length))
        };
        Self {
            transform: (*transform).into(),
            clips,
            fill_style: (*fill_style).into(),
            stroke_style: (*stroke_style).into(),
            shadow_offset_x: (*shadow_offset_x).into(),
            shadow_offset_y: (*shadow_offset_y).into(),
            shadow_blur: (*shadow_blur).into(),
            shadow_color: (*shadow_color).into(),
            filter,
            line_width: (*line_width).into(),
            line_cap: *line_cap,
            line_join: *line_join,
            miter_limit: (*miter_limit).into(),
            dash_list: dash_list.clone(),
            line_dash_offset: (*line_dash_offset).into(),
            image_smoothing_enabled: *image_smoothing_enabled,
            image_smoothing_quality: *image_smoothing_quality,
            global_alpha: (*global_alpha).into(),
            global_composite_operation: Utf16String::from_utf8(composite_operation_name(
                *current_compositing_and_blending_operator,
            )),
            font: font
                .as_ref()
                .map(|font| font.text_without_loss.as_ref().unwrap_or(&font.serialized).clone()),
            text_align: *text_align,
            text_baseline: *text_baseline,
            direction: *direction,
            language: language.clone(),
            letter_spacing: text_of(letter_spacing),
            word_spacing: text_of(word_spacing),
            font_kerning: *font_kerning,
            font_stretch: *font_stretch,
            font_variant_caps: *font_variant_caps,
            text_rendering: *text_rendering,
        }
    }

    /// The drawing state, and what it does not have yet: the paths that it clips more, and its font.
    fn into_state(self) -> Result<(DrawingState, Vec<SavedClip>, Option<Utf16String>), Refusal> {
        let operator = composite_operation_named(&self.global_composite_operation).ok_or_else(|| {
            Refusal::unknown_choice("globalCompositeOperation", &to_utf8(&self.global_composite_operation))
        })?;
        let (mut filter, mut filter_operations, mut filter_string) = (None, None, None);
        if let Some(saved) = self.filter {
            let entries = saved.entries.into_iter().map(SavedFilterEntry::into_entry);
            (filter, filter_operations) = graph_or_operations(entries.collect::<Result<_, _>>()?);
            filter_string = Some(saved.value);
        }
        let state = DrawingState {
            transform: self.transform.into(),
            fill_style: self.fill_style.into(),
            stroke_style: self.stroke_style.into(),
            shadow_offset_x: float(self.shadow_offset_x),
            shadow_offset_y: float(self.shadow_offset_y),
            shadow_blur: float(self.shadow_blur),
            shadow_color: self.shadow_color.into(),
            filter,
            filter_operations,
            filter_string,
            line_width: float(self.line_width),
            line_cap: self.line_cap,
            line_join: self.line_join,
            miter_limit: float(self.miter_limit),
            dash_list: self.dash_list,
            line_dash_offset: float(self.line_dash_offset),
            image_smoothing_enabled: self.image_smoothing_enabled,
            image_smoothing_quality: self.image_smoothing_quality,
            global_alpha: float(self.global_alpha),
            current_compositing_and_blending_operator: operator,
            font: None,
            text_align: self.text_align,
            text_baseline: self.text_baseline,
            direction: self.direction,
            language: self.language,
            letter_spacing: spacing_of(self.letter_spacing)?,
            word_spacing: spacing_of(self.word_spacing)?,
            font_kerning: self.font_kerning,
            font_stretch: self.font_stretch,
            font_variant_caps: self.font_variant_caps,
            text_rendering: self.text_rendering,
        };
        Ok((state, self.clips, self.font))
    }
}

/// https://html.spec.whatwg.org/multipage/canvas.html#output-bitmap
#[derive(Snapshot)]
enum SavedPixels {
    /// Nothing was drawn since the canvas got its size.
    #[snapshot("untouched")]
    Untouched,
    /// Each pixel is as clearing the canvas makes it.
    #[snapshot("cleared")]
    Cleared,
    #[snapshot("pixels")]
    Pixels { bitmap: SavedBitmap },
}

/// https://html.spec.whatwg.org/multipage/canvas.html#2dcontext
#[derive(Snapshot, Trace)]
pub(crate) struct SavedContext2D {
    #[snapshot("canvas")]
    canvas: SavedCanvas,
    #[gc(untraced)]
    #[snapshot("context attributes")]
    settings: SavedSettings,
    #[snapshot("context lost")]
    context_lost: bool,
    #[snapshot("origin-clean")]
    origin_clean: bool,
    #[gc(untraced)]
    #[snapshot("output bitmap")]
    pixels: SavedPixels,
    /// With the current drawing state as the last one.
    #[snapshot("drawing state stack")]
    states: Vec<SavedDrawingState>,
    #[gc(untraced)]
    #[snapshot("current default path")]
    path: SavedPath,
    /// That of the drawing state, unless it has no inverse.
    #[gc(untraced)]
    #[snapshot("transformation matrix of the current default path")]
    path_transform: SavedMatrix,
}

/// The paths that each drawing state clips more than the one below it.
fn clips_by_state(stack: &CanvasStateStack) -> Vec<Vec<SavedClip>> {
    let mut clips = vec![Vec::new()];
    stack.for_each_step(|step| match step {
        CanvasStateStep::SetMatrix(_) => {}
        CanvasStateStep::Save => clips.push(Vec::new()),
        CanvasStateStep::Clip(clip) => clips.last_mut().expect("there is one state").push(SavedClip {
            path: SavedPath::from(&Path::from_serialized_bytes(&clip.path_bytes)),
            is_even_odd: clip.winding_rule == WindingRule::EvenOdd,
            transform: clip.matrix.into(),
        }),
    });
    clips
}

impl ContextState {
    fn saved_pixels(&self, writer: &mut Writer<'_>) -> (SavedPixels, CanvasStateStack) {
        self.take_picture();
        let color = self.clear_color();
        let cleared_pixel = [color.blue(), color.green(), color.red(), color.alpha()];
        let mut saved_picture = |picture: Option<&_>| match picture {
            Some(picture) if !SavedBitmap::has_only(picture, cleared_pixel) => SavedPixels::Pixels {
                bitmap: SavedBitmap::of(writer, picture),
            },
            _ => SavedPixels::Cleared,
        };
        match &*self.content.borrow() {
            Content::NeverDrawn => (SavedPixels::Untouched, CanvasStateStack::default()),
            Content::Kept { picture, state } => (saved_picture(picture.as_ref()), state.clone()),
            Content::InCompositor(BackingStorage {
                recorder,
                picture: Some(picture),
            }) => (saved_picture(Some(picture)), recorder.state().clone()),
            Content::InCompositor(BackingStorage { picture: None, .. }) | Content::Lost => {
                writer.refuse("a canvas whose pixels cannot be read back");
                (SavedPixels::Untouched, CanvasStateStack::default())
            }
        }
    }

    /// The fonts of the drawing states, which are found again by their descriptions once the document has its style.
    fn restore_fonts(&self, loader: &mut Loader<'_>, fonts: Vec<Option<Utf16String>>) -> Result<(), Refusal> {
        for (index, font) in fonts.into_iter().enumerate() {
            let Some(font) = font else {
                continue;
            };
            let selection = self.states.borrow().get(index).map(FontSelection::of);
            let selection = selection.ok_or_else(|| Refusal::damaged("two contexts are of one canvas"))?;
            let resolved = self
                .canvas
                .parse_font(&font)
                .and_then(|parsed| self.canvas.resolve_font(&parsed, selection))
                .filter(|resolved| *resolved.text_without_loss.as_ref().unwrap_or(&resolved.serialized) == font)
                .ok_or_else(|| Refusal::new(format!("this build reads another font in \"{}\"", to_utf8(&font))))?;
            self.states.borrow_mut(loader.vm())[index].font = Some(resolved);
        }
        Ok(())
    }
}

impl<K: CanvasKind> SavedInterface for RenderingContext2D<K>
where
    Self: Interface,
{
    type Saved = SavedContext2D;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        let ContextState {
            canvas_cell: in_part!("SavedContext2D: canvas"),
            canvas,
            context_attributes,
            size,
            origin_clean,
            context_lost,
            states,
            path,
            path_transform,
            content: in_part!("SavedContext2D: output bitmap"),
            loss_pending: made_again!("taking the picture of the canvas finishes the loss"),
            backing_storage_memory: made_again!("counts the memory of the new context"),
            cached_readback: made_again!("a cache"),
            color_cache: made_again!("a cache"),
            font_cache: made_again!("a cache"),
        } = &self.state;
        let CanvasRenderingContext2DSettings {
            alpha,
            desynchronized,
            color_space,
            color_type,
            will_read_frequently,
        } = *context_attributes;
        if size.get() != canvas.bitmap_size() {
            writer.refuse("a 2D context whose bitmap has not the size of its canvas");
        }
        let (pixels, stack) = self.state.saved_pixels(writer);
        let mut clips = clips_by_state(&stack);
        let states = states.borrow();
        if matches!(pixels, SavedPixels::Untouched) {
            clips.resize_with(states.len(), Vec::new);
        }
        if clips.len() != states.len() {
            writer.refuse("a 2D context whose drawing states are not those of its canvas");
        }
        let saved_states = states
            .iter()
            .zip(clips)
            .map(|(state, clips)| SavedDrawingState::of(writer, *canvas, state, clips));
        SavedContext2D {
            canvas: (*canvas).into(),
            settings: SavedSettings {
                alpha,
                desynchronized,
                color_space,
                color_type,
                will_read_frequently,
            },
            context_lost: context_lost.get(),
            origin_clean: origin_clean.get(),
            pixels,
            states: saved_states.collect(),
            path: SavedPath::from(&*path.borrow()),
            path_transform: path_transform.get().into(),
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        let SavedContext2D {
            canvas,
            settings,
            context_lost,
            origin_clean,
            pixels,
            states,
            path,
            path_transform,
        } = saved;
        let canvas = canvas.into_canvas()?;
        let parameters = ContextParameters {
            canvas,
            context_attributes: CanvasRenderingContext2DSettings {
                alpha: settings.alpha,
                desynchronized: settings.desynchronized,
                color_space: settings.color_space,
                color_type: settings.color_type,
                will_read_frequently: settings.will_read_frequently,
            },
            // NB: after_load() asks the canvas, which does not have its state yet.
            size: libgfx_rust::IntSize::default(),
        };
        let state = DeferGc::scope(loader.vm(), |defer_gc| ContextState::new(defer_gc, parameters));

        let mut stack = CanvasStateStack::default();
        let (mut drawing_states, mut fonts) = (Vec::with_capacity(states.len()), Vec::with_capacity(states.len()));
        for saved_state in states {
            if !drawing_states.is_empty() {
                stack.save();
            }
            let (drawing_state, clips, font) = saved_state.into_state()?;
            for clip in clips {
                stack.set_matrix(clip.transform.into());
                let rule = match clip.is_even_odd {
                    true => WindingRule::EvenOdd,
                    false => WindingRule::Nonzero,
                };
                stack.clip(&clip.path.into_path()?.serialize_to_bytes(), rule);
            }
            stack.set_matrix(drawing_state.transform);
            drawing_states.push(drawing_state);
            fonts.push(font);
        }
        let current = drawing_states
            .last()
            .ok_or_else(|| Refusal::damaged("a 2D context has no drawing state"))?;
        let is_as_new = drawing_states.len() == 1 && !stack.is_clipped() && current.transform.is_identity();
        let is_untouched = matches!(pixels, SavedPixels::Untouched);
        let picture = match pixels {
            SavedPixels::Pixels { bitmap } => Some(bitmap.into_frame()?),
            SavedPixels::Untouched | SavedPixels::Cleared => None,
        };
        if !context_lost && !(is_as_new && is_untouched) {
            state.content.replace(Content::Kept { picture, state: stack });
        }
        state.context_lost.set(context_lost);
        state.origin_clean.set(origin_clean);
        state.states.replace(drawing_states);
        state.path.replace(path.into_path()?);
        state.path_transform.set(AffineTransform::from(path_transform));

        if fonts.iter().any(Option::is_some) {
            after_insertion(loader, Stage::Interaction, move |loader| {
                let context = K::context_of(canvas).ok_or_else(|| Refusal::damaged("a canvas lacks its context"))?;
                context.state.restore_fonts(loader, fonts)
            });
        }
        Ok(Self {
            state,
            kind: core::marker::PhantomData,
        })
    }

    fn after_load(this: Ref<Self>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let state = &this.state;
        let size = state.canvas.bitmap_size();
        state.size.set(size);
        if size.is_empty() {
            state.content.take();
        }
        if let Content::Kept {
            picture: Some(picture), ..
        } = &*state.content.borrow()
            && picture.size() != size
        {
            return Err(Refusal::damaged("a canvas has pixels of another size"));
        }
        register_context(loader.vm(), K::context_ref(this));
        if state.has_backing_storage() {
            after_insertion(loader, Stage::Elements, move |_| {
                this.state.canvas.did_change_content();
                Ok(())
            });
        }
        Ok(())
    }
}
