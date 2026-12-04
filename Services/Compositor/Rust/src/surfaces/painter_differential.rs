/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A developer mode that checks the painter of the GPU against Skia. With LADYBIRD_WGPU_PAINTING_CHECK_AGAINST_SKIA set
//! in the environment of the Compositor, every painting through the GPU painter also goes to a plain Skia painter on a
//! surface in memory that starts with the same pixels. At the end, the two results are compared pixel by pixel, and
//! the first paints that differ by more than one level are logged with what the painter did there.
//!
//! Each glyph run that the GPU draws is also checked alone: Skia draws the run in its color made opaque on a
//! transparent surface, under the same matrix, so that the alpha it leaves is its coverage. That coverage is compared
//! with the masks that the GPU drew, laid over each other, where the alpha of a mask in color is its coverage. Where
//! Skia covers a pixel fully or not at all, the masks must agree exactly, or a mask or its place is wrong. Elsewhere,
//! glyphs that overlap can round differently. Runs whose masks the host tells can differ from Skia's coverage, as those
//! that FreeType makes for a synthetic bold, are counted apart and not logged, and the pixels in their bounds are
//! counted apart from the other pixels of the paint. A run of LCD masks is drawn by Skia as LCD text in its own color
//! over black and over white instead, and each part of a pixel has the coverage 255 less the difference of the two;
//! that is compared with the LCD masks times the alpha of the color, part by part. Its pixels in the paint are compared
//! with the LCD text of Skia.
//!
//! The painter answers the queries of the replay from its own save stack. Unless the variable is set to "lazy", its
//! Skia painter starts with the paint, and each answer, the matrix and the clip of each GPU draw, and the bounds of each
//! layer of the GPU are compared with those of Skia. With "lazy", the Skia painter starts as without the check, which
//! checks the pixels of a paint whose Skia painter starts late.
//!
//! Each image command that the GPU draws is also checked alone: Skia draws the command on a transparent surface, under
//! the same matrix and clip, and the GPU draws its image draws on a transparent texture. A pixel more than one pixel
//! inside the area that a draw fills is an interior pixel, where only the filter and the rounding of the blend can
//! differ. The other pixels are edge pixels, where the coverage of an antialiased edge can differ too.
//!
//! Each shape command that the GPU draws, and each native draw under a clip of the renderer, is also checked alone, in
//! the same way: Skia draws the command under the clips that the draw is under, and the GPU draws its draws under the
//! clip that it gave the renderer. The pixels are split by masks of the shapes and of the clip, which the rasterizer of
//! paths makes: an edge pixel has a pixel around it, or is one, where a mask is neither empty nor full or where masks
//! differ. The other pixels are inside the shape and the clip, or outside one of them. Inside, the two may differ by
//! the rounding of the blend; outside, not at all. Where every mask is empty or full in every pixel, the draw is at
//! whole pixels, and its edges may differ as its inside may.
//!
//! Gradients and shadows are checked alone in the same way, with other classes of pixels. The inside of a gradient is
//! split into smooth pixels, which may differ by the rounding of the blend, and pixels next to a jump of the colors, as
//! at a hard stop, which a place a little apart can make differ. The pixels of a shadow are counted by the class of its
//! sigma in pixels, below 2, from 2 to 8, and above 8, and by where they are: outside the clip, away from its edges, at
//! its edges, and, where the sigma is below 8, within twice the sigma of the edges of the shape, where the coverage of
//! the edges of the shape shows through the blur. A draw that differs by more than
//! `VISIBLE_LEVELS` in more than `VISIBLE_PIXELS` smooth pixels, or pixels away from the edges, is logged, and where
//! LADYBIRD_WGPU_PAINTING_CHECK_DUMP_DIR names a directory, the pixels of both are written there.
//!
//! Where the painter answers a query from the bounds of a clip that only Skia knows exactly, the answer can be wider
//! than Skia's by a pixel. Those answers are counted apart, and the pixels that only the wider bounds hold are checked:
//! nothing that the replay draws for such an answer should show there.

use crate::raster_host::{GlyphMaskFormat, PaintingResources};
use crate::surfaces::canvas_state::{Edges, MatrixClass, normalized_perspective};
use crate::surfaces::glyph_masks::PlacedMask;
use crate::surfaces::gpu_composition::{GpuComposition, GpuSide, rect_of_size};
use crate::surfaces::gpu_painter::{PainterCounters, Scratch};
use crate::surfaces::image_draws::ImageDraw;
use crate::surfaces::native_clips::{NativeClip, NativeShape, affine_of};
use crate::surfaces::painter_calls::{self, CALL_ROW_COUNT, Call, row_name};
use crate::surfaces::painting_surface::PaintingSurface;
use crate::surfaces::shape_draws::{ShapeDraw, rounded_rect_path};
use compositor_renderer::{
    AffineTransform, ClipMode, Color as GpuColor, CornerRadii, Coverage, Draw, FillRule, PathElement, PathRasterizer,
    Point, Rect, Texture, Transform,
};
use libcompositing_rust::display_list::commands::{DisplayListCommandType, DrawGlyphRun};
use libcompositing_rust::host::{FfiRasterPainter, ResolvedFillRect};
use libgfx_rust::{Color, CompositingAndBlendingOperator, FloatMatrix4x4, IntRect};
use std::rc::Rc;

/// How many differing paints are logged.
const LOGGED_PAINT_COUNT: u64 = 40;
/// How many glyph runs whose masks differ from Skia's coverage are logged.
const LOGGED_GLYPH_RUN_COUNT: u64 = 40;
/// How many image commands are logged: those with interior pixels that differ by more than one level, and those whose
/// edges differ by more than any before.
const LOGGED_IMAGE_COMMAND_COUNT: u64 = 40;
/// How many answers that differ from Skia's are logged.
const LOGGED_ANSWER_COUNT: u64 = 40;
/// How many native draws that differ from Skia beyond what their pixels allow are logged, inside or outside, and how
/// many whose edges differ by more than any before for their command.
const LOGGED_NATIVE_DRAW_COUNT: u64 = 100;
const LOGGED_NATIVE_EDGE_COUNT: u64 = 60;

/// A pixel next to one that differs by more than this in a channel is next to a jump of the colors.
const JUMP_LEVELS: u8 = 16;
/// A draw that differs by more than this many levels in more than this many pixels away from edges is visibly different.
const VISIBLE_LEVELS: u8 = 8;
const VISIBLE_PIXELS: usize = 4;
/// How far a shadow with a sigma of 2 or more may differ from Skia away from the edges of its clip.
const SHADOW_LEVELS: u8 = 2;

/// What a check of native draws compares, which tells how its pixels are split and counted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CheckKind {
    Shapes,
    Gradient,
    /// Shadows whose largest sigma in pixels is this.
    Shadow {
        sigma: f32,
    },
}

/// The bucket of a difference: 0, 1, 2 to 3, 4 to 7, 8 to 15, 16 to 31, 32 to 63, 64 to 127, and more levels.
fn bucket_of(difference: u8) -> usize {
    if difference == 0 {
        0
    } else {
        (difference.ilog2() as usize + 1).min(8)
    }
}

/// Keeps the pixel that differs most.
fn note_worst(worst: &mut Option<WorstPixel>, x: usize, y: usize, difference: u8) {
    if difference > worst.map_or(0, |(_, _, d)| d) {
        *worst = Some((x as i32, y as i32, difference));
    }
}

/// What of the save stack of the GPU painter can differ from Skia.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnswerKind {
    CanvasMatrix,
    WouldBeFullyClipped,
    DeviceClipBounds,
    /// Whether the clip of a draw is one rect, and its bounds.
    DrawClip,
    /// The scale and the translation of the matrix of a draw.
    DrawMatrix,
    /// The pixels of a layer.
    LayerBounds,
}

impl AnswerKind {
    const ALL: [Self; 6] = [
        Self::CanvasMatrix,
        Self::WouldBeFullyClipped,
        Self::DeviceClipBounds,
        Self::DrawClip,
        Self::DrawMatrix,
        Self::LayerBounds,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::CanvasMatrix => "canvas_matrix",
            Self::WouldBeFullyClipped => "would_be_fully_clipped",
            Self::DeviceClipBounds => "device_clip_bounds",
            Self::DrawClip => "draw_clip",
            Self::DrawMatrix => "draw_matrix",
            Self::LayerBounds => "layer_bounds",
        }
    }
}

#[derive(Default)]
pub struct DifferentialCounters {
    compared: u64,
    identical: u64,
    within_one_level: u64,
    beyond_one_level: u64,
    /// Paints after which the scratch was not transparent.
    scratch_left_with_pixels: u64,
    /// Paints with glyph runs that the GPU drew, and of those, the paints that differ by more than one level. Then the
    /// pixels that differ by more than one level where the masks of those runs cover them.
    paints_with_native_text: u64,
    paints_with_native_text_beyond_one_level: u64,
    text_pixels_beyond_one_level: u64,
    /// Of those pixels: those that several glyph runs cover, and of the rest, those inside a native layer.
    text_pixels_beyond_one_level_under_several_runs: u64,
    text_pixels_beyond_one_level_in_native_layers: u64,
    /// Those pixels by how much they differ: two levels, three, and more.
    text_pixels_by_difference: [u64; 3],
    /// Paints whose first such pixel was logged: a pixel under one run outside native layers, or one that differs by more
    /// than three levels.
    text_paints_logged: u64,
    /// Glyph runs under a matrix that only scales by positive factors and translates, and under other matrices.
    glyph_runs: GlyphRunCounters,
    transformed_glyph_runs: GlyphRunCounters,
    /// Glyph runs of LCD masks, whose pixels count each part of a pixel apart.
    lcd_glyph_runs: GlyphRunCounters,
    /// Glyph runs whose masks can differ from Skia's coverage. Pixels in their bounds are not compared with the other
    /// pixels of a paint, but counted here: the paints with such pixels that differ by more than one level, those
    /// pixels, and the largest difference.
    glyph_runs_with_other_masks: GlyphRunCounters,
    paints_beyond_one_level_under_other_masks: u64,
    pixels_under_other_masks_differing: u64,
    largest_under_other_masks: u8,
    images: ImageDrawCounters,
    /// The same counts by the call, image commands, draw_surface and draw_composited_context, and by `MatrixClass::ALL`.
    images_by_call: [[ImageDrawCounters; MatrixClass::ALL.len()]; 3],
    /// Answers of the save stack of the GPU painter compared with Skia's, and those that differ by `AnswerKind::ALL`.
    answers_compared: u64,
    answers_differing: [u64; AnswerKind::ALL.len()],
    answers_logged: u64,
    /// Answers from the bounds of a clip, of would_be_fully_clipped and of device_clip_bounds: equal to Skia's, wider,
    /// and narrower.
    shape_bounds_answers: [[u64; 3]; 2],
    shape_bounds_answers_logged: u64,
    /// Layers whose bounds from the bounds of a clip contain Skia's and are larger.
    wider_layer_bounds: u64,
    /// The pixels that only the wider bounds hold, in the paints with such answers, and those that differ by more than
    /// one level, and the most they differ.
    wider_bounds_pixels: u64,
    wider_bounds_pixels_beyond_one_level: u64,
    wider_bounds_largest_difference: u8,
    /// By the row of the call, then by whether it was under a clip of the renderer.
    native_draws: Vec<NativeDrawCounters>,
    native_draws_logged: u64,
    native_edges_logged: u64,
    /// By the row of the call.
    gradient_draws: Vec<GradientDrawCounters>,
    gradient_draws_logged: u64,
    /// By the class of sigma: below 2, 2 to 8, above 8.
    shadow_draws: [ShadowDrawCounters; 3],
    shadow_draws_logged: u64,
    /// Draws whose pixels were written to the directory of dumps.
    dumps: u64,
}

/// A pixel that differs, for the log: x and y in the region, and the difference.
type WorstPixel = (i32, i32, u8);

/// What the check of native gradients alone found for the commands of one row.
#[derive(Clone, Copy, Default)]
struct GradientDrawCounters {
    commands: u64,
    /// The pixels in each class, and how much they differ, by `bucket_of()`.
    smooth_pixels: u64,
    smooth_by_difference: [u64; 9],
    jump_pixels: u64,
    jumps_by_difference: [u64; 9],
    edge_pixels: u64,
    edges_by_difference: [u64; 9],
    exterior_pixels: u64,
    exterior_differing: u64,
    /// Commands that differ visibly in smooth pixels.
    visible: u64,
}

/// What the check of native shadows alone found for the shadows of one class of sigma.
#[derive(Clone, Copy, Default)]
struct ShadowDrawCounters {
    draws: u64,
    /// By place: outside the clip, away from its edges, at its edges, at the edges of the shape.
    pixels: [u64; 4],
    by_difference: [[u64; 9]; 4],
    largest: [u8; 4],
    /// Draws that differ visibly away from edges.
    visible: u64,
}

/// What the check of native draws alone found for the commands of one row.
#[derive(Clone, Copy, Default)]
struct NativeDrawCounters {
    commands: u64,
    /// Commands whose masks are all empty or full in every pixel.
    whole_pixel_commands: u64,
    interior_pixels: u64,
    interior_beyond_one_level: u64,
    largest_interior: u8,
    exterior_pixels: u64,
    exterior_differing: u64,
    largest_exterior: u8,
    edge_pixels: u64,
    /// By how much they differ: 0, 1, 2 to 3, 4 to 7, 8 to 15, 16 to 31, 32 to 63, 64 to 127, and more levels.
    edges_by_difference: [u64; 9],
    whole_pixel_edges_beyond_one_level: u64,
    largest_edge: u8,
}

/// What the check of image commands alone found.
#[derive(Default)]
struct ImageDrawCounters {
    commands: u64,
    draws: u64,
    /// Commands by `DrawGeometry`.
    commands_by_geometry: [u64; 3],
    interior_pixels: u64,
    interior_differing: u64,
    interior_beyond_one_level: u64,
    largest_interior_difference: u8,
    edge_pixels: u64,
    /// Edge pixels by how much they differ: 0, 1, 2 to 3, 4 to 7, 8 to 15, 16 to 31, 32 to 63, and more levels.
    edges_by_difference: [u64; 8],
    /// Edge pixels of commands at whole pixels that differ, and of those, by more than one level.
    whole_pixel_edges_differing: u64,
    whole_pixel_edges_beyond_one_level: u64,
    /// By `DrawGeometry`.
    largest_edge_by_geometry: [u8; 3],
    commands_logged: u64,
}

impl ImageDrawCounters {
    fn add(&mut self, other: &Self) {
        self.commands += other.commands;
        self.draws += other.draws;
        for (count, other) in self.commands_by_geometry.iter_mut().zip(other.commands_by_geometry) {
            *count += other;
        }
        self.interior_pixels += other.interior_pixels;
        self.interior_differing += other.interior_differing;
        self.interior_beyond_one_level += other.interior_beyond_one_level;
        self.largest_interior_difference = self.largest_interior_difference.max(other.largest_interior_difference);
        self.edge_pixels += other.edge_pixels;
        for (count, other) in self.edges_by_difference.iter_mut().zip(other.edges_by_difference) {
            *count += other;
        }
        self.whole_pixel_edges_differing += other.whole_pixel_edges_differing;
        self.whole_pixel_edges_beyond_one_level += other.whole_pixel_edges_beyond_one_level;
        for (largest, other) in self
            .largest_edge_by_geometry
            .iter_mut()
            .zip(other.largest_edge_by_geometry)
        {
            *largest = (*largest).max(other);
        }
    }

    fn to_json(&self) -> String {
        format!(
            "{{\"commands\":{},\"draws\":{},\"commands_by_geometry\":{:?},\"interior_pixels\":{},\
             \"interior_differing\":{},\"interior_beyond_one_level\":{},\"largest_interior_difference\":{},\
             \"edge_pixels\":{},\"edges_by_difference\":{:?},\"whole_pixel_edges_differing\":{},\
             \"whole_pixel_edges_beyond_one_level\":{},\"largest_edge_by_geometry\":{:?}}}",
            self.commands,
            self.draws,
            self.commands_by_geometry,
            self.interior_pixels,
            self.interior_differing,
            self.interior_beyond_one_level,
            self.largest_interior_difference,
            self.edge_pixels,
            self.edges_by_difference,
            self.whole_pixel_edges_differing,
            self.whole_pixel_edges_beyond_one_level,
            self.largest_edge_by_geometry,
        )
    }
}

impl GlyphRunCounters {
    fn to_json(&self) -> String {
        format!(
            "{{\"runs\":{},\"runs_differing\":{},\"pixels\":{},\"pixels_differing\":{},\"pixels_beyond_one_level\":{},\
             \"pixels_differing_at_full_or_no_coverage\":{},\"of_those_where_masks_overlap\":{},\"largest_difference\":{}}}",
            self.runs,
            self.runs_differing,
            self.pixels,
            self.pixels_differing,
            self.pixels_beyond_one_level,
            self.pixels_differing_at_full_or_no_coverage,
            self.of_those_where_masks_overlap,
            self.largest_difference,
        )
    }
}

/// What the edges of the draws of an image command are, which tells how they can differ from Skia's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DrawGeometry {
    /// Rects with their edges on whole pixels, which have no partial coverage.
    WholePixels,
    /// Rects with their edges parallel to those of the target.
    AxisAligned,
    /// Anything else, as under a rotation.
    Transformed,
}

/// What the check of glyph runs alone found.
#[derive(Default)]
struct GlyphRunCounters {
    runs: u64,
    runs_differing: u64,
    pixels: u64,
    pixels_differing: u64,
    pixels_beyond_one_level: u64,
    /// Pixels that differ where Skia covers them fully or not at all, and of those, the pixels where masks overlap.
    pixels_differing_at_full_or_no_coverage: u64,
    of_those_where_masks_overlap: u64,
    largest_difference: u8,
    /// Runs that differ by more than one level, or where Skia covers pixels fully or not at all, which are logged.
    runs_logged: u64,
}

impl DifferentialCounters {
    /// Counts an answer that was compared with Skia's. Answers whether to log it, as it differs.
    pub fn count_answer(&mut self, mismatch: Option<AnswerKind>) -> bool {
        self.answers_compared += 1;
        let Some(kind) = mismatch else {
            return false;
        };
        self.answers_differing[kind as usize] += 1;
        self.answers_logged += 1;
        self.answers_logged <= LOGGED_ANSWER_COUNT
    }

    /// Counts the bounds of a layer that Skia opened, which `ours` gives where they are the same. Bounds from those of a
    /// clip can be wider.
    pub fn count_layer_bounds(&mut self, ours: Edges, skia: Edges, wider: bool) {
        if wider {
            self.wider_layer_bounds += 1;
            return;
        }
        if self.count_answer(Some(AnswerKind::LayerBounds)) {
            ak::warnln!("Compositor: wgpu paint check: a layer has the pixels {ours:?} where Skia has {skia:?}");
        }
    }

    /// Counts an answer from the bounds of a clip: 0 where it equals Skia's, 1 where it is wider, 2 where it is
    /// narrower. Answers whether to log it.
    pub fn count_shape_bounds_answer(&mut self, kind: AnswerKind, outcome: usize) -> bool {
        let index = usize::from(kind == AnswerKind::DeviceClipBounds);
        self.shape_bounds_answers[index][outcome] += 1;
        let logs = outcome == 2 || (outcome == 1 && self.shape_bounds_answers[index][1] <= 5);
        if logs {
            self.shape_bounds_answers_logged += 1;
        }
        logs && self.shape_bounds_answers_logged <= LOGGED_ANSWER_COUNT
    }

    fn native_draws_json(&self) -> String {
        let mut rows = Vec::new();
        for (index, counters) in self.native_draws.iter().enumerate() {
            if counters.commands == 0 {
                continue;
            }
            let (row, clipped) = (index / 2, index % 2 == 1);
            rows.push(format!(
                "\"{}{}\":{{\"commands\":{},\"whole_pixel_commands\":{},\"interior_pixels\":{},\
                 \"interior_beyond_one_level\":{},\"largest_interior\":{},\"exterior_pixels\":{},\
                 \"exterior_differing\":{},\"largest_exterior\":{},\"edge_pixels\":{},\"edges_by_difference\":{:?},\
                 \"whole_pixel_edges_beyond_one_level\":{},\"largest_edge\":{}}}",
                row_name(row),
                if clipped { "/clipped" } else { "" },
                counters.commands,
                counters.whole_pixel_commands,
                counters.interior_pixels,
                counters.interior_beyond_one_level,
                counters.largest_interior,
                counters.exterior_pixels,
                counters.exterior_differing,
                counters.largest_exterior,
                counters.edge_pixels,
                counters.edges_by_difference,
                counters.whole_pixel_edges_beyond_one_level,
                counters.largest_edge,
            ));
        }
        format!("{{{}}}", rows.join(","))
    }

    fn gradient_draws_json(&self) -> String {
        let rows: Vec<String> = self
            .gradient_draws
            .iter()
            .enumerate()
            .filter(|(_, counters)| counters.commands != 0)
            .map(|(row, counters)| {
                format!(
                    "\"{}\":{{\"commands\":{},\"smooth_pixels\":{},\"smooth_by_difference\":{:?},\"jump_pixels\":{},\
                     \"jumps_by_difference\":{:?},\"edge_pixels\":{},\"edges_by_difference\":{:?},\
                     \"exterior_pixels\":{},\"exterior_differing\":{},\"visible\":{}}}",
                    row_name(row),
                    counters.commands,
                    counters.smooth_pixels,
                    counters.smooth_by_difference,
                    counters.jump_pixels,
                    counters.jumps_by_difference,
                    counters.edge_pixels,
                    counters.edges_by_difference,
                    counters.exterior_pixels,
                    counters.exterior_differing,
                    counters.visible,
                )
            })
            .collect();
        format!("{{{}}}", rows.join(","))
    }

    fn shadow_draws_json(&self) -> String {
        let classes: Vec<String> = ["below_2", "2_to_8", "above_8"]
            .iter()
            .zip(&self.shadow_draws)
            .map(|(name, counters)| {
                let places: Vec<String> = ["outside_clip", "away_from_edges", "at_clip_edges", "at_shape_edges"]
                    .iter()
                    .enumerate()
                    .map(|(place, place_name)| {
                        format!(
                            "\"{place_name}\":{{\"pixels\":{},\"by_difference\":{:?},\"largest\":{}}}",
                            counters.pixels[place], counters.by_difference[place], counters.largest[place]
                        )
                    })
                    .collect();
                format!(
                    "\"{name}\":{{\"draws\":{},\"visible\":{},{}}}",
                    counters.draws,
                    counters.visible,
                    places.join(",")
                )
            })
            .collect();
        format!("{{{}}}", classes.join(","))
    }

    pub fn to_json(&self) -> String {
        let answers: Vec<String> = AnswerKind::ALL
            .iter()
            .zip(self.answers_differing)
            .map(|(kind, count)| format!("\"{}\":{count}", kind.name()))
            .collect();
        let mut images_by_call = Vec::new();
        for (call, classes) in ["image_commands", "draw_surface", "draw_composited_context"]
            .iter()
            .zip(&self.images_by_call)
        {
            for (class, counters) in MatrixClass::ALL.iter().zip(classes) {
                if counters.commands != 0 {
                    images_by_call.push(format!("\"{call}/{}\":{}", class.name(), counters.to_json()));
                }
            }
        }
        format!(
            "{{\"compared\":{},\"identical\":{},\"within_one_level\":{},\"beyond_one_level\":{},\
             \"scratch_left_with_pixels\":{},\"paints_with_native_text\":{},\
             \"paints_with_native_text_beyond_one_level\":{},\"text_pixels_beyond_one_level\":{},\
             \"text_pixels_beyond_one_level_under_several_runs\":{},\"text_pixels_beyond_one_level_in_native_layers\":{},\
             \"text_pixels_by_difference\":{:?},\"glyph_runs\":{},\"transformed_glyph_runs\":{},\"lcd_glyph_runs\":{},\
             \"glyph_runs_with_other_masks\":{},\"paints_beyond_one_level_under_other_masks\":{},\
             \"pixels_under_other_masks_differing\":{},\"largest_under_other_masks\":{},\"image_draws\":{},\
             \"image_draws_by_call\":{{{}}},\"answers_compared\":{},\"answers_differing\":{{{}}},\
             \"shape_bounds_answers\":{{\"would_be_fully_clipped\":{:?},\"device_clip_bounds\":{:?}}},\
             \"wider_layer_bounds\":{},\"wider_bounds_pixels\":{},\"wider_bounds_pixels_beyond_one_level\":{},\
             \"wider_bounds_largest_difference\":{},\"native_draws\":{},\"gradient_draws\":{},\"shadow_draws\":{},\
             \"dumps\":{}}}",
            self.compared,
            self.identical,
            self.within_one_level,
            self.beyond_one_level,
            self.scratch_left_with_pixels,
            self.paints_with_native_text,
            self.paints_with_native_text_beyond_one_level,
            self.text_pixels_beyond_one_level,
            self.text_pixels_beyond_one_level_under_several_runs,
            self.text_pixels_beyond_one_level_in_native_layers,
            self.text_pixels_by_difference,
            self.glyph_runs.to_json(),
            self.transformed_glyph_runs.to_json(),
            self.lcd_glyph_runs.to_json(),
            self.glyph_runs_with_other_masks.to_json(),
            self.paints_beyond_one_level_under_other_masks,
            self.pixels_under_other_masks_differing,
            self.largest_under_other_masks,
            self.images.to_json(),
            images_by_call.join(","),
            self.answers_compared,
            answers.join(","),
            self.shape_bounds_answers[0],
            self.shape_bounds_answers[1],
            self.wider_layer_bounds,
            self.wider_bounds_pixels,
            self.wider_bounds_pixels_beyond_one_level,
            self.wider_bounds_largest_difference,
            self.native_draws_json(),
            self.gradient_draws_json(),
            self.shadow_draws_json(),
            self.dumps,
        )
    }
}

/// A Skia painting of the same calls as a painting of the GPU painter.
pub struct Reference {
    surface: Rc<PaintingSurface>,
    painter: FfiRasterPainter,
    save_count: i32,
    /// What the GPU painter drew where, in order: a kind, the row of the call, and the rect.
    notes: Vec<(&'static str, usize, IntRect)>,
    /// For each pixel of the target, how many glyph runs that the GPU drew cover it, made at the first run.
    glyph_runs_at: Vec<u8>,
    /// For each pixel of the target, whether the bound of a glyph run whose masks can differ from Skia's coverage holds
    /// it, made at the first such run.
    other_masks_at: Vec<bool>,
    /// Where Skia draws each such run, and each image command that the GPU drew, alone, made at the first.
    run_surface: Option<Rc<PaintingSurface>>,
    /// Where the GPU draws each image command alone, made at the first.
    image_texture: Option<Texture>,
    /// Bounds of clips from which the painter answered, with Skia's bounds where they were wider.
    wider_bounds: Vec<(IntRect, IntRect)>,
    /// Makes the masks of the check of native draws.
    rasterizer: Option<PathRasterizer>,
}

impl Reference {
    pub fn begin(
        composition: &Rc<GpuComposition>,
        target: &Rc<PaintingSurface>,
        context_id: u64,
        resources: PaintingResources,
        allows_lcd_text: bool,
    ) -> Option<Self> {
        let host = composition.host();
        let size = target.size();
        // SAFETY: The host outlives this, the target is live, and the host hands over a new surface or null.
        let surface = unsafe {
            PaintingSurface::adopted_from_ffi((host.create_surface)(host.host, size, Rc::as_ptr(target), true))
        }?;
        let (pixels, stride) = composition.memory_pixels(&surface, true)?;
        let texture = match &*target.gpu_side().borrow() {
            GpuSide::Texture(side) => side.texture().clone(),
            _ => return None,
        };
        composition.flush_painters();
        composition.read_back_pixels(&texture, rect_of_size(size), pixels, stride);
        let state = composition.canvas_state(target);
        let surface_pointer = Rc::as_ptr(&surface);
        // SAFETY: The host outlives this, and the surface is live.
        let save_count = unsafe {
            let save_count = (host.surface_save)(surface_pointer);
            (host.surface_clip_rect)(surface_pointer, state.device_clip);
            (host.surface_translate)(surface_pointer, state.translate_x, state.translate_y);
            (host.surface_scale)(surface_pointer, state.scale_x, state.scale_y);
            save_count
        };
        let painter = composition.begin_painting(context_id, &surface, resources, allows_lcd_text);
        Some(Self {
            surface,
            painter,
            save_count,
            notes: Vec::new(),
            glyph_runs_at: Vec::new(),
            other_masks_at: Vec::new(),
            run_surface: None,
            image_texture: None,
            wider_bounds: Vec::new(),
            rasterizer: None,
        })
    }

    pub fn forward(&mut self, call: Call<'_>) {
        painter_calls::forward(&self.painter, call);
    }

    pub fn note(&mut self, kind: &'static str, row: usize, rect: IntRect) {
        self.notes.push((kind, row, rect));
    }

    /// Notes an answer from bounds of a clip that are wider than Skia's.
    pub fn note_wider_bounds(&mut self, ours: IntRect, skia: IntRect) {
        if !self.wider_bounds.contains(&(ours, skia)) {
            self.wider_bounds.push((ours, skia));
        }
    }

    /// Compares the masks of a glyph run that the GPU drew with the coverage that Skia draws for the run alone, within
    /// the bound of the run and the masks, and the clip. `like` is the scratch of the GPU painter, whose text settings
    /// Skia draws with. `masks_differ_from_skia` tells that the masks can differ from that coverage.
    #[allow(clippy::too_many_arguments)]
    pub fn check_glyph_run(
        &mut self,
        composition: &Rc<GpuComposition>,
        like: &Rc<PaintingSurface>,
        context_id: u64,
        resources: PaintingResources,
        call: Call<'_>,
        matrix: &FloatMatrix4x4,
        bound: IntRect,
        clip: IntRect,
        masks: &[PlacedMask],
        masks_differ_from_skia: bool,
    ) {
        let (
            Some(run),
            Call::PlayCommand {
                command_type, payload, ..
            },
        ) = (call.command::<DrawGlyphRun>(), call)
        else {
            return;
        };
        let rect_of =
            |mask: &PlacedMask| IntRect::new(mask.x, mask.y, mask.location.rect.width, mask.location.rect.height);
        let drawn = masks
            .iter()
            .fold(IntRect::default(), |drawn, mask| drawn.united(rect_of(mask)));
        let size = like.size();
        let region = bound.united(drawn).intersected(clip).intersected(rect_of_size(size));
        if region.is_empty() {
            return;
        }
        let Some(surface) = self.transparent_surface(composition, like) else {
            return;
        };
        if masks.iter().any(|mask| mask.format == GlyphMaskFormat::Lcd) {
            let run = LcdRunToCheck {
                command_type,
                command: &run,
                payload,
                matrix,
                region,
                masks,
                masks_differ_from_skia,
            };
            self.check_lcd_glyph_run(composition, &surface, context_id, resources, &run);
            return;
        }

        // Only the region is compared and set back to transparent, so Skia draws nothing outside it.
        let host = composition.host();
        // SAFETY: The host outlives this, and the surface is live.
        let save_count = unsafe {
            let save_count = (host.surface_save)(Rc::as_ptr(&surface));
            (host.surface_clip_rect)(Rc::as_ptr(&surface), region);
            save_count
        };
        let painter = composition.begin_painting(context_id, &surface, resources, false);
        painter_calls::forward(&painter, Call::SetMatrix(matrix));
        let opaque = DrawGlyphRun {
            color: run.color.with_alpha(255),
            ..run
        };
        painter_calls::forward(
            &painter,
            Call::PlayCommand {
                command_type,
                command: (&raw const opaque).cast(),
                payload,
            },
        );
        composition.end_painting();
        // SAFETY: The host outlives this, and the surface is live.
        unsafe { (host.surface_restore_to_count)(Rc::as_ptr(&surface), save_count) };

        // The masks laid over each other, as Skia lays glyphs of one opaque color over each other.
        let (width, height) = (region.width as usize, region.height as usize);
        let mut coverage = vec![0u8; width * height];
        let mut layers = vec![0u8; width * height];
        for mask in masks {
            let Some(bytes) = composition.glyph_coverage(mask) else {
                continue;
            };
            // NB: The alpha of a mask in color is its coverage.
            let (bytes_per_pixel, offset) = match mask.format {
                GlyphMaskFormat::Color => (4, 3),
                _ => (1, 0),
            };
            let rect = rect_of(mask);
            let overlap = rect.intersected(region);
            for y in overlap.y..overlap.bottom() {
                for x in overlap.x..overlap.right() {
                    let pixel = ((y - rect.y) * rect.width + x - rect.x) as usize;
                    let value = u32::from(bytes[pixel * bytes_per_pixel + offset]);
                    let index = (y - region.y) as usize * width + (x - region.x) as usize;
                    let below = u32::from(coverage[index]);
                    coverage[index] = ((value * 255 + below * (255 - value) + 127) / 255) as u8;
                    layers[index] = layers[index].saturating_add(u8::from(value != 0));
                }
            }
        }

        let Some((pixels, stride)) = composition.memory_pixels(&surface, true) else {
            return;
        };
        if self.glyph_runs_at.is_empty() {
            self.glyph_runs_at = vec![0; size.width as usize * size.height as usize];
        }
        if masks_differ_from_skia {
            if self.other_masks_at.is_empty() {
                self.other_masks_at = vec![false; size.width as usize * size.height as usize];
            }
            for y in region.y..region.bottom() {
                let row = y as usize * size.width as usize;
                self.other_masks_at[row + region.x as usize..row + region.right() as usize].fill(true);
            }
        }
        for y in 0..height {
            let row = (region.y as usize + y) * size.width as usize + region.x as usize;
            for (runs, covered) in self.glyph_runs_at[row..row + width]
                .iter_mut()
                .zip(&coverage[y * width..][..width])
            {
                *runs = runs.saturating_add(u8::from(*covered != 0));
            }
        }
        let mut totals = composition.differential_counters();
        let m = &normalized_perspective(matrix).elements;
        let upright = MatrixClass::of(matrix) == MatrixClass::ScaleTranslate && m[0][0] > 0.0 && m[1][1] > 0.0;
        let counters = if masks_differ_from_skia {
            &mut totals.glyph_runs_with_other_masks
        } else if upright {
            &mut totals.glyph_runs
        } else {
            &mut totals.transformed_glyph_runs
        };
        counters.runs += 1;
        counters.pixels += (width * height) as u64;
        let mut first_bad_difference = None;
        let mut differing = 0;
        let (mut skia_sum, mut ours_sum) = (0u64, 0u64);
        for y in 0..height {
            let row = (region.y as usize + y) * stride + region.x as usize * 4;
            for x in 0..width {
                let skia = pixels[row + x * 4 + 3];
                let ours = coverage[y * width + x];
                skia_sum += u64::from(skia);
                ours_sum += u64::from(ours);
                let difference = skia.abs_diff(ours);
                if difference == 0 {
                    continue;
                }
                differing += 1;
                counters.largest_difference = counters.largest_difference.max(difference);
                counters.pixels_beyond_one_level += u64::from(difference > 1);
                let at_full_or_no_coverage = skia == 0 || skia == 255;
                if at_full_or_no_coverage {
                    counters.pixels_differing_at_full_or_no_coverage += 1;
                    counters.of_those_where_masks_overlap += u64::from(layers[y * width + x] > 1);
                }
                if (at_full_or_no_coverage || difference > 1) && first_bad_difference.is_none() {
                    first_bad_difference = Some((region.x + x as i32, region.y + y as i32, skia, ours));
                }
            }
            pixels[row..row + width * 4].fill(0);
        }
        counters.pixels_differing += differing;
        counters.runs_differing += u64::from(differing != 0);
        let logs =
            first_bad_difference.is_some() && !masks_differ_from_skia && counters.runs_logged < LOGGED_GLYPH_RUN_COUNT;
        counters.runs_logged += u64::from(logs);
        drop(totals);
        if logs && let Some((x, y, skia, ours)) = first_bad_difference {
            ak::warnln!(
                "Compositor: wgpu paint check: glyph run of font {} of context {context_id} with {} masks at scale {} \
                 and {:?} in {:?} (clip {clip:?}, bound {bound:?}) differs from Skia in {} pixels; at ({}, {}) Skia \
                 covers {} and the masks {}; coverage in all: Skia {skia_sum}, masks {ours_sum}; matrix scale {} {} \
                 translate {} {}",
                run.font_id.0,
                masks.len(),
                run.scale,
                (run.translation.x, run.translation.y),
                region,
                differing,
                x,
                y,
                skia,
                ours,
                matrix.elements[0][0],
                matrix.elements[1][1],
                matrix.elements[0][3],
                matrix.elements[1][3],
            );
        }
    }

    /// Compares the LCD masks of a glyph run with the coverage of each part of a pixel that Skia draws for the run
    /// alone, see the docs at the top. Skia draws LCD text over the background of a fill of the whole surface, which
    /// the clip of the region limits.
    fn check_lcd_glyph_run(
        &mut self,
        composition: &Rc<GpuComposition>,
        surface: &Rc<PaintingSurface>,
        context_id: u64,
        resources: PaintingResources,
        run: &LcdRunToCheck<'_>,
    ) {
        let host = composition.host();
        let region = run.region;
        let size = surface.size();
        let (width, height) = (region.width as usize, region.height as usize);
        // Per part of each pixel of the region, in the order blue, green, red: over black, then over white.
        let mut drawn = [vec![0u8; width * height * 3], vec![0u8; width * height * 3]];
        for (background, out) in [Color::from_rgb(0, 0, 0), Color::from_rgb(255, 255, 255)]
            .into_iter()
            .zip(&mut drawn)
        {
            // SAFETY: The host outlives this, and the surface is live.
            let save_count = unsafe {
                let save_count = (host.surface_save)(Rc::as_ptr(surface));
                (host.surface_clip_rect)(Rc::as_ptr(surface), region);
                save_count
            };
            let painter = composition.begin_painting(context_id, surface, resources, true);
            let fill = ResolvedFillRect {
                rect: rect_of_size(size),
                color: background,
                compositing_and_blending_operator: CompositingAndBlendingOperator::Normal,
            };
            painter_calls::forward(&painter, Call::FillRect(&fill));
            painter_calls::forward(&painter, Call::SetMatrix(run.matrix));
            painter_calls::forward(
                &painter,
                Call::PlayCommand {
                    command_type: run.command_type,
                    command: (&raw const *run.command).cast(),
                    payload: run.payload,
                },
            );
            composition.end_painting();
            // SAFETY: The host outlives this, and the surface is live.
            unsafe { (host.surface_restore_to_count)(Rc::as_ptr(surface), save_count) };
            let Some((pixels, stride)) = composition.memory_pixels(surface, true) else {
                return;
            };
            for y in 0..height {
                let row = (region.y as usize + y) * stride + region.x as usize * 4;
                for x in 0..width {
                    out[(y * width + x) * 3..][..3].copy_from_slice(&pixels[row + x * 4..][..3]);
                }
                pixels[row..row + width * 4].fill(0);
            }
        }

        // The masks laid over each other, part by part, in the order red, green, blue, times the alpha.
        let alpha = u32::from(run.command.color.alpha());
        let mut coverage = vec![0u8; width * height * 3];
        for mask in run.masks {
            let Some(bytes) = composition.glyph_coverage(mask) else {
                continue;
            };
            let rect = IntRect::new(mask.x, mask.y, mask.location.rect.width, mask.location.rect.height);
            let overlap = rect.intersected(region);
            for y in overlap.y..overlap.bottom() {
                for x in overlap.x..overlap.right() {
                    let source = ((y - rect.y) * rect.width + x - rect.x) as usize * 3;
                    let index = ((y - region.y) as usize * width + (x - region.x) as usize) * 3;
                    for part in 0..3 {
                        let value = (u32::from(bytes[source + part]) * alpha + 127) / 255;
                        let below = u32::from(coverage[index + part]);
                        coverage[index + part] = ((value * 255 + below * (255 - value) + 127) / 255) as u8;
                    }
                }
            }
        }

        if self.glyph_runs_at.is_empty() {
            self.glyph_runs_at = vec![0; size.width as usize * size.height as usize];
        }
        if run.masks_differ_from_skia {
            if self.other_masks_at.is_empty() {
                self.other_masks_at = vec![false; size.width as usize * size.height as usize];
            }
            for y in region.y..region.bottom() {
                let row = y as usize * size.width as usize;
                self.other_masks_at[row + region.x as usize..row + region.right() as usize].fill(true);
            }
        }
        let mut totals = composition.differential_counters();
        let counters = if run.masks_differ_from_skia {
            &mut totals.glyph_runs_with_other_masks
        } else {
            &mut totals.lcd_glyph_runs
        };
        counters.runs += 1;
        counters.pixels += (width * height) as u64;
        let mut differing = 0;
        let mut first_bad_difference = None;
        for y in 0..height {
            for x in 0..width {
                let index = (y * width + x) * 3;
                let ours = [coverage[index], coverage[index + 1], coverage[index + 2]];
                let (black, white) = (&drawn[0][index..][..3], &drawn[1][index..][..3]);
                // In memory, the parts are blue, green, red.
                let skia = [2, 1, 0].map(|part| 255 - white[part].saturating_sub(black[part]));
                let covered = ours.iter().chain(&skia).any(|value| *value != 0);
                let runs =
                    &mut self.glyph_runs_at[(region.y as usize + y) * size.width as usize + region.x as usize + x];
                *runs = runs.saturating_add(u8::from(covered));
                let difference = skia.iter().zip(&ours).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                if difference == 0 {
                    continue;
                }
                differing += 1;
                counters.largest_difference = counters.largest_difference.max(difference);
                counters.pixels_beyond_one_level += u64::from(difference > 1);
                let at_full_or_no_coverage = skia.iter().any(|value| *value == 0 || *value == 255);
                if at_full_or_no_coverage && difference > 1 {
                    counters.pixels_differing_at_full_or_no_coverage += 1;
                }
                if difference > 2 && first_bad_difference.is_none() {
                    first_bad_difference = Some((region.x + x as i32, region.y + y as i32, skia, ours));
                }
            }
        }
        counters.pixels_differing += differing;
        counters.runs_differing += u64::from(differing != 0);
        let logs = first_bad_difference.is_some()
            && !run.masks_differ_from_skia
            && counters.runs_logged < LOGGED_GLYPH_RUN_COUNT;
        counters.runs_logged += u64::from(logs);
        drop(totals);
        if logs && let Some((x, y, skia, ours)) = first_bad_difference {
            ak::warnln!(
                "Compositor: wgpu paint check: LCD glyph run of font {} of context {context_id} with {} masks in \
                 {region:?} differs from Skia in {differing} pixels; at ({x}, {y}) Skia covers the parts {skia:?} and \
                 the masks {ours:?}",
                run.command.font_id.0,
                run.masks.len(),
            );
        }
    }

    /// A transparent surface made like `like`, which a check sets back to transparent where Skia drew.
    fn transparent_surface(
        &mut self,
        composition: &Rc<GpuComposition>,
        like: &Rc<PaintingSurface>,
    ) -> Option<Rc<PaintingSurface>> {
        if self.run_surface.is_none() {
            let host = composition.host();
            // SAFETY: The host outlives this, the surface is live, and the host hands over a new surface or null.
            let surface = unsafe {
                PaintingSurface::adopted_from_ffi((host.create_surface)(host.host, like.size(), Rc::as_ptr(like), true))
            }?;
            let (pixels, _) = composition.memory_pixels(&surface, true)?;
            pixels.fill(0);
            self.run_surface = Some(surface);
        }
        self.run_surface.clone()
    }

    /// Compares the image draws that the GPU made for an image command with what Skia draws for the command alone,
    /// within the bound of the command and of the draws, and the clip. `like` is the scratch of the GPU painter.
    #[allow(clippy::too_many_arguments)]
    pub fn check_image_draws(
        &mut self,
        composition: &Rc<GpuComposition>,
        like: &Rc<PaintingSurface>,
        context_id: u64,
        resources: PaintingResources,
        call: Call<'_>,
        matrix: &FloatMatrix4x4,
        bound: IntRect,
        clip: IntRect,
        scissor: IntRect,
        draws: &[ImageDraw],
    ) {
        let size = like.size();
        // The pixels that each draw fills, as a quad of pixel positions, where all its corners are in front.
        let quads: Vec<Option<[[f64; 2]; 4]>> = draws
            .iter()
            .map(|draw| draw.local_rect().and_then(|rect| device_quad(&draw.transform, rect)))
            .collect();
        let drawn = quads.iter().fold(IntRect::default(), |drawn, quad| match quad {
            Some(quad) => drawn.united(bounds_of_quad(quad).inflated(4, 4)),
            None => drawn.united(scissor),
        });
        let region = bound.united(drawn).intersected(clip).intersected(rect_of_size(size));
        if region.is_empty() {
            return;
        }
        let Some(surface) = self.transparent_surface(composition, like) else {
            return;
        };
        if self.image_texture.is_none() {
            self.image_texture = Some(composition.take_layer_texture(size));
        }
        let Some(texture) = self.image_texture.clone() else {
            return;
        };

        // Skia draws the command alone, within the region only, which is compared and set back to transparent.
        let host = composition.host();
        // SAFETY: The host outlives this, and the surface is live.
        let save_count = unsafe {
            let save_count = (host.surface_save)(Rc::as_ptr(&surface));
            (host.surface_clip_rect)(Rc::as_ptr(&surface), region);
            save_count
        };
        let painter = composition.begin_painting(context_id, &surface, resources, false);
        painter_calls::forward(&painter, Call::SetMatrix(matrix));
        painter_calls::forward(&painter, call);
        composition.end_painting();
        // SAFETY: The host outlives this, and the surface is live.
        unsafe { (host.surface_restore_to_count)(Rc::as_ptr(&surface), save_count) };

        // The GPU draws the draws alone.
        let mut gpu_draws = Vec::with_capacity(draws.len() + 2);
        gpu_draws.push(Draw::Clear(GpuColor::default()));
        gpu_draws.push(Draw::SetScissor(Some(compositor_renderer::IntRect::new(
            scissor.x,
            scissor.y,
            scissor.width,
            scissor.height,
        ))));
        gpu_draws.extend(draws.iter().map(ImageDraw::as_draw));
        composition.render(&texture, &gpu_draws);
        let row_size = region.width as usize * 4;
        let mut gpu = vec![0u8; row_size * region.height as usize];
        composition.read_back_pixels(&texture, region, &mut gpu, row_size);

        // A pixel is an interior pixel where the square of three pixels around it lies inside the quad of a draw.
        let (width, height) = (region.width as usize, region.height as usize);
        let mut interior = vec![false; width * height];
        for quad in quads.iter().flatten() {
            let inside = bounds_of_quad(quad).intersected(region).intersected(scissor);
            for y in inside.y..inside.bottom() {
                for x in inside.x..inside.right() {
                    let (x0, y0, x1, y1) = (f64::from(x - 1), f64::from(y - 1), f64::from(x + 2), f64::from(y + 2));
                    if [[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
                        .iter()
                        .all(|point| is_inside_quad(quad, *point))
                    {
                        interior[(y - region.y) as usize * width + (x - region.x) as usize] = true;
                    }
                }
            }
        }
        let geometry = quads.iter().fold(DrawGeometry::WholePixels, |geometry, quad| {
            match (geometry, quad.as_ref().map(geometry_of_quad)) {
                (DrawGeometry::Transformed, _) | (_, None | Some(DrawGeometry::Transformed)) => {
                    DrawGeometry::Transformed
                }
                (DrawGeometry::AxisAligned, _) | (_, Some(DrawGeometry::AxisAligned)) => DrawGeometry::AxisAligned,
                _ => DrawGeometry::WholePixels,
            }
        });
        let whole_pixels = geometry == DrawGeometry::WholePixels;

        let Some((pixels, stride)) = composition.memory_pixels(&surface, true) else {
            return;
        };
        let mut command = ImageDrawCounters {
            commands: 1,
            draws: draws.len() as u64,
            ..Default::default()
        };
        let counters = &mut command;
        counters.commands_by_geometry[geometry as usize] += 1;
        let mut largest_interior = 0u8;
        let mut largest_edge = 0u8;
        let mut first_interior = None;
        let mut first_largest_edge = None;
        for y in 0..height {
            let skia_row = &mut pixels[(region.y as usize + y) * stride + region.x as usize * 4..][..row_size];
            let gpu_row = &gpu[y * row_size..][..row_size];
            for x in 0..width {
                let (a, b) = (&gpu_row[x * 4..][..4], &skia_row[x * 4..][..4]);
                let difference = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                let point = (
                    region.x + x as i32,
                    region.y + y as i32,
                    [a[0], a[1], a[2], a[3]],
                    [b[0], b[1], b[2], b[3]],
                );
                if interior[y * width + x] {
                    counters.interior_pixels += 1;
                    counters.interior_differing += u64::from(difference != 0);
                    counters.interior_beyond_one_level += u64::from(difference > 1);
                    if difference > 1 && first_interior.is_none() {
                        first_interior = Some(point);
                    }
                    largest_interior = largest_interior.max(difference);
                } else {
                    counters.edge_pixels += 1;
                    let bucket = if difference == 0 {
                        0
                    } else {
                        (difference.ilog2() as usize + 1).min(7)
                    };
                    counters.edges_by_difference[bucket] += 1;
                    if whole_pixels {
                        counters.whole_pixel_edges_differing += u64::from(difference != 0);
                        counters.whole_pixel_edges_beyond_one_level += u64::from(difference > 1);
                    }
                    if difference > largest_edge {
                        largest_edge = difference;
                        first_largest_edge = Some(point);
                    }
                }
            }
            skia_row.fill(0);
        }
        counters.largest_interior_difference = largest_interior;
        counters.largest_edge_by_geometry[geometry as usize] = largest_edge;
        let call_kind = match call {
            Call::DrawSurface(_) => 1,
            Call::DrawCompositedContext(_) => 2,
            _ => 0,
        };
        let mut totals = composition.differential_counters();
        totals.images_by_call[call_kind][MatrixClass::of(matrix) as usize].add(&command);
        let counters = &mut totals.images;
        let largest_of_geometry = counters.largest_edge_by_geometry[geometry as usize];
        counters.add(&command);
        // The edges of a draw at whole pixels have no partial coverage, so they differ as the interior does.
        let logs_edge = largest_edge > 1 && (whole_pixels || largest_edge > largest_of_geometry);
        let logs = (first_interior.is_some() || logs_edge) && counters.commands_logged < LOGGED_IMAGE_COMMAND_COUNT;
        counters.commands_logged += u64::from(logs);
        drop(totals);
        if !logs {
            return;
        }
        let (kind, (x, y, gpu_pixel, skia_pixel)) = match (first_interior, first_largest_edge) {
            (Some(point), _) => ("an interior pixel", point),
            (None, Some(point)) => ("an edge pixel", point),
            (None, None) => return,
        };
        let geometry: Vec<String> = draws
            .iter()
            .zip(&quads)
            .take(4)
            .map(|(draw, quad)| format!("{} quad {:?}", draw.describe(), quad))
            .collect();
        ak::warnln!(
            "Compositor: wgpu paint check: image command {} differs from Skia at {kind} ({x}, {y}) by {} levels \
             (largest interior {largest_interior}, edge {largest_edge}): GPU {gpu_pixel:?} Skia {skia_pixel:?} (BGRA); \
             region {region:?} scissor {scissor:?} clip {clip:?}; {} draws: {}",
            row_name(call.row()),
            gpu_pixel
                .iter()
                .zip(skia_pixel)
                .map(|(a, b)| a.abs_diff(b))
                .max()
                .unwrap_or(0),
            draws.len(),
            geometry.join("; "),
        );
    }

    /// The masks of shapes over the region and a border of one pixel around it, see the module comment.
    pub fn masks(&mut self, region: IntRect, sources: &[(MaskRole, MaskSource<'_>)]) -> Vec<CheckMask> {
        let rasterizer = self.rasterizer.get_or_insert_with(PathRasterizer::new);
        let outer = region.inflated(4, 4);
        let size = outer.width.max(0) as usize * outer.height.max(0) as usize;
        let clip = compositor_renderer::IntRect::new(outer.x, outer.y, outer.width, outer.height);
        sources
            .iter()
            .map(|(role, source)| {
                let mut values = vec![0u8; size];
                let mut coverage = Coverage::new();
                let write = |coverage: &Coverage, values: &mut Vec<u8>| copy_coverage(coverage, outer, values);
                match source {
                    MaskSource::RoundedRect { rect, radii, transform } => {
                        match affine_of(&libgfx_rust::FloatMatrix4x4 {
                            elements: transform.elements,
                        }) {
                            Some(affine) => {
                                if rasterizer
                                    .fill(
                                        rounded_rect_path(*rect, *radii),
                                        &affine,
                                        FillRule::NonZero,
                                        clip,
                                        &mut coverage,
                                    )
                                    .is_ok()
                                {
                                    write(&coverage, &mut values);
                                } else {
                                    values.fill(128);
                                }
                            }
                            // The masks are not made under perspective, so every pixel counts as an edge pixel.
                            None => values.fill(128),
                        }
                    }
                    MaskSource::Coverage(source) => write(source, &mut values),
                    MaskSource::Polygon(points) => {
                        let mut elements: Vec<PathElement> =
                            points.iter().map(|point| PathElement::LineTo(*point)).collect();
                        if let Some(first) = points.first() {
                            elements.insert(0, PathElement::MoveTo(*first));
                        }
                        if rasterizer
                            .fill(
                                elements,
                                &AffineTransform::IDENTITY,
                                FillRule::NonZero,
                                clip,
                                &mut coverage,
                            )
                            .is_ok()
                        {
                            write(&coverage, &mut values);
                        }
                    }
                    MaskSource::Bytes { rect, bytes } => {
                        for y in rect.y.max(outer.y)..rect.bottom().min(outer.bottom()) {
                            for x in rect.x.max(outer.x)..rect.right().min(outer.right()) {
                                values[((y - outer.y) * outer.width + x - outer.x) as usize] =
                                    bytes[((y - rect.y) * rect.width + x - rect.x) as usize];
                            }
                        }
                    }
                }
                CheckMask { role: *role, values }
            })
            .collect()
    }

    /// Compares what the GPU draws for a native draw alone with what Skia draws for its call alone, within the region,
    /// see the module comment. `replay` makes the calls of the clips and the call on a Skia painter. `gpu` are the draws
    /// of the renderer, which set their scissor rect and clips themselves. `masks` come from `masks()` for the region.
    #[allow(clippy::too_many_arguments)]
    pub fn check_native_draws(
        &mut self,
        composition: &Rc<GpuComposition>,
        like: &Rc<PaintingSurface>,
        context_id: u64,
        resources: PaintingResources,
        row: usize,
        clipped: bool,
        region: IntRect,
        replay: &dyn Fn(&FfiRasterPainter),
        gpu: &[Draw<'_>],
        masks: &[CheckMask],
        kind: CheckKind,
        describe: &dyn Fn() -> String,
    ) {
        let size = like.size();
        let region = region.intersected(rect_of_size(size));
        if region.is_empty() {
            return;
        }
        let Some(surface) = self.transparent_surface(composition, like) else {
            return;
        };
        if self.image_texture.is_none() {
            self.image_texture = Some(composition.take_layer_texture(size));
        }
        let Some(texture) = self.image_texture.clone() else {
            return;
        };
        let host = composition.host();
        // SAFETY: The host outlives this, and the surface is live.
        let save_count = unsafe {
            let save_count = (host.surface_save)(Rc::as_ptr(&surface));
            (host.surface_clip_rect)(Rc::as_ptr(&surface), region);
            save_count
        };
        let painter = composition.begin_painting(context_id, &surface, resources, false);
        replay(&painter);
        composition.end_painting();
        // SAFETY: The host outlives this, and the surface is live.
        unsafe { (host.surface_restore_to_count)(Rc::as_ptr(&surface), save_count) };

        let mut gpu_draws = Vec::with_capacity(gpu.len() + 1);
        gpu_draws.push(Draw::Clear(GpuColor::default()));
        gpu_draws.extend_from_slice(gpu);
        composition.render(&texture, &gpu_draws);
        let row_size = region.width as usize * 4;
        let mut gpu_pixels = vec![0u8; row_size * region.height as usize];
        composition.read_back_pixels(&texture, region, &mut gpu_pixels, row_size);

        // The classes of the pixels: 0 outside, 1 inside, 2 edge.
        let outer_width = (region.width + 4) as usize;
        let whole_pixels = masks
            .iter()
            .all(|mask| mask.values.iter().all(|value| *value == 0 || *value == 255));
        // Whether a mask has an edge at the pixel: a pixel around it or the pixel itself is neither empty nor full, or the
        // mask differs around it.
        let has_edge = |mask: &CheckMask, x: usize, y: usize| {
            let center = mask.values[(y + 2) * outer_width + x + 2];
            (center != 0 && center != 255)
                || (1..=3).any(|dy| (1..=3).any(|dx| mask.values[(y + dy) * outer_width + x + dx] != center))
        };
        // The pixels near an edge of the shape of a shadow whose blur does not hide it: within twice the sigma.
        let near_shadow_shape_edge = match kind {
            CheckKind::Shadow { sigma } if masks.iter().any(|mask| mask.role == MaskRole::ShadowShape) => {
                let (width, height) = (region.width as usize, region.height as usize);
                let reach = (2.0 * sigma).ceil() as usize;
                // A pixel near an edge along x, then along y.
                let mut along_x = vec![false; width * height];
                for y in 0..height {
                    for x in 0..width {
                        let edge = masks
                            .iter()
                            .any(|mask| mask.role == MaskRole::ShadowShape && has_edge(mask, x, y));
                        if edge {
                            for near in x.saturating_sub(reach)..(x + reach + 1).min(width) {
                                along_x[y * width + near] = true;
                            }
                        }
                    }
                }
                let mut near = vec![false; width * height];
                for y in 0..height {
                    for x in 0..width {
                        if along_x[y * width + x] {
                            for near_y in y.saturating_sub(reach)..(y + reach + 1).min(height) {
                                near[near_y * width + x] = true;
                            }
                        }
                    }
                }
                near
            }
            _ => Vec::new(),
        };
        let class_of = |x: usize, y: usize| -> u8 {
            // (x, y) is in the region; the masks start two pixels up and left.
            let mut shape = masks
                .iter()
                .all(|mask| !matches!(mask.role, MaskRole::Shape | MaskRole::CutShape));
            let (mut cut_shape, mut in_cutout) = (false, false);
            let mut inside_clip = true;
            for mask in masks.iter().filter(|mask| mask.role != MaskRole::ShadowShape) {
                let center = mask.values[(y + 2) * outer_width + x + 2];
                for dy in 1..=3 {
                    for dx in 1..=3 {
                        if mask.values[(y + dy) * outer_width + x + dx] != center {
                            return 2;
                        }
                    }
                }
                if center != 0 && center != 255 {
                    return 2;
                }
                match mask.role {
                    MaskRole::Shape => shape |= center == 255,
                    MaskRole::CutShape => cut_shape |= center == 255,
                    MaskRole::Cutout => in_cutout |= center == 255,
                    MaskRole::Intersect => inside_clip &= center == 255,
                    MaskRole::Difference => inside_clip &= center == 0,
                    MaskRole::ShadowShape => {}
                }
            }
            u8::from((shape || (cut_shape && !in_cutout)) && inside_clip)
        };

        let Some((pixels, stride)) = composition.memory_pixels(&surface, true) else {
            return;
        };
        // What Skia drew in the region, which is set back to transparent.
        let mut skia_pixels = vec![0u8; row_size * region.height as usize];
        for y in 0..region.height as usize {
            let skia_row = &mut pixels[(region.y as usize + y) * stride + region.x as usize * 4..][..row_size];
            skia_pixels[y * row_size..][..row_size].copy_from_slice(skia_row);
            skia_row.fill(0);
        }
        let (width, height) = (region.width as usize, region.height as usize);
        let difference_at = |x: usize, y: usize| {
            let index = y * row_size + x * 4;
            let (a, b) = (&gpu_pixels[index..][..4], &skia_pixels[index..][..4]);
            a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0)
        };
        let pixel_at = |pixels: &[u8], x: usize, y: usize| {
            let index = y * row_size + x * 4;
            [pixels[index], pixels[index + 1], pixels[index + 2], pixels[index + 3]]
        };
        // A pixel next to a jump of the colors, as at a hard stop of a gradient: a pixel beside it differs by more than
        // JUMP_LEVELS in a channel, in what the GPU or Skia drew.
        let next_to_jump = |x: usize, y: usize| {
            let neighbors = [(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)];
            [&gpu_pixels, &skia_pixels].iter().any(|pixels| {
                let here = pixel_at(pixels, x, y);
                neighbors.iter().any(|&(nx, ny)| {
                    nx < width
                        && ny < height
                        && pixel_at(pixels, nx, ny)
                            .iter()
                            .zip(here)
                            .any(|(a, b)| a.abs_diff(b) > JUMP_LEVELS)
                })
            })
        };

        let mut totals = composition.differential_counters();
        let worst = match kind {
            CheckKind::Shapes => {
                if totals.native_draws.is_empty() {
                    totals.native_draws = vec![NativeDrawCounters::default(); CALL_ROW_COUNT * 2];
                }
                let counters = &mut totals.native_draws[row * 2 + usize::from(clipped)];
                let largest_edge_before = counters.largest_edge;
                counters.commands += 1;
                counters.whole_pixel_commands += u64::from(whole_pixels);
                let mut worst: [Option<WorstPixel>; 3] = [None; 3];
                for y in 0..height {
                    for x in 0..width {
                        let difference = difference_at(x, y);
                        let class = class_of(x, y);
                        match class {
                            0 => {
                                counters.exterior_pixels += 1;
                                counters.exterior_differing += u64::from(difference != 0);
                                counters.largest_exterior = counters.largest_exterior.max(difference);
                            }
                            1 => {
                                counters.interior_pixels += 1;
                                counters.interior_beyond_one_level += u64::from(difference > 1);
                                counters.largest_interior = counters.largest_interior.max(difference);
                            }
                            _ => {
                                counters.edge_pixels += 1;
                                counters.edges_by_difference[bucket_of(difference)] += 1;
                                if whole_pixels {
                                    counters.whole_pixel_edges_beyond_one_level += u64::from(difference > 1);
                                }
                                counters.largest_edge = counters.largest_edge.max(difference);
                            }
                        }
                        note_worst(&mut worst[usize::from(class)], x, y, difference);
                    }
                }
                let bad_inside = worst[1].is_some_and(|(_, _, d)| d > 1) || worst[0].is_some_and(|(_, _, d)| d > 0);
                let bad_edge = worst[2].is_some_and(|(_, _, d)| d > 1 && (whole_pixels || d > largest_edge_before));
                let logs = if bad_inside {
                    totals.native_draws_logged += 1;
                    totals.native_draws_logged <= LOGGED_NATIVE_DRAW_COUNT
                } else if bad_edge {
                    totals.native_edges_logged += 1;
                    totals.native_edges_logged <= LOGGED_NATIVE_EDGE_COUNT
                } else {
                    false
                };
                logs.then(|| (worst.to_vec(), vec!["outside", "inside", "edge"], false))
            }
            CheckKind::Gradient => {
                if totals.gradient_draws.is_empty() {
                    totals.gradient_draws = vec![GradientDrawCounters::default(); CALL_ROW_COUNT];
                }
                let counters = &mut totals.gradient_draws[row];
                counters.commands += 1;
                let mut worst: [Option<WorstPixel>; 4] = [None; 4];
                let mut visible = 0;
                for y in 0..height {
                    for x in 0..width {
                        let difference = difference_at(x, y);
                        let class = match class_of(x, y) {
                            1 if next_to_jump(x, y) => 3,
                            class => class,
                        };
                        match class {
                            0 => {
                                counters.exterior_pixels += 1;
                                counters.exterior_differing += u64::from(difference != 0);
                            }
                            1 => {
                                counters.smooth_pixels += 1;
                                counters.smooth_by_difference[bucket_of(difference)] += 1;
                                visible += usize::from(difference > VISIBLE_LEVELS);
                            }
                            3 => {
                                counters.jump_pixels += 1;
                                counters.jumps_by_difference[bucket_of(difference)] += 1;
                            }
                            _ => {
                                counters.edge_pixels += 1;
                                counters.edges_by_difference[bucket_of(difference)] += 1;
                            }
                        }
                        note_worst(&mut worst[usize::from(class)], x, y, difference);
                    }
                }
                let visible = visible > VISIBLE_PIXELS;
                counters.visible += u64::from(visible);
                let bad = worst[1].is_some_and(|(_, _, d)| d > 1) || worst[0].is_some_and(|(_, _, d)| d > 0);
                let logs = (bad || visible) && {
                    totals.gradient_draws_logged += 1;
                    totals.gradient_draws_logged <= LOGGED_NATIVE_DRAW_COUNT || visible
                };
                logs.then(|| {
                    (
                        worst.to_vec(),
                        vec!["outside", "smooth", "edge", "next to a jump"],
                        visible,
                    )
                })
            }
            CheckKind::Shadow { sigma } => {
                let sigma_class = if sigma < 2.0 {
                    0
                } else if sigma <= 8.0 {
                    1
                } else {
                    2
                };
                let counters = &mut totals.shadow_draws[sigma_class];
                counters.draws += 1;
                let mut worst: [Option<WorstPixel>; 4] = [None; 4];
                let mut visible = 0;
                for y in 0..height {
                    for x in 0..width {
                        let difference = difference_at(x, y);
                        // Outside the clip, inside away from its edges, at its edges, and at an edge of a shape that
                        // the blur does not hide.
                        let place = match class_of(x, y) {
                            1 if near_shadow_shape_edge.get(y * width + x) == Some(&true) => 3,
                            class => usize::from(class),
                        };
                        counters.pixels[place] += 1;
                        counters.by_difference[place][bucket_of(difference)] += 1;
                        counters.largest[place] = counters.largest[place].max(difference);
                        visible += usize::from(place == 1 && difference > VISIBLE_LEVELS);
                        note_worst(&mut worst[place], x, y, difference);
                    }
                }
                let visible = visible > VISIBLE_PIXELS;
                counters.visible += u64::from(visible);
                // The bounds of the background of the module comment of the renderer: 1 level from sigma 2 up away
                // from the edges of clips.
                let bad = worst[0].is_some_and(|(_, _, d)| d > 0)
                    || (sigma_class > 0 && worst[1].is_some_and(|(_, _, d)| d > SHADOW_LEVELS));
                let logs = (bad || visible) && {
                    totals.shadow_draws_logged += 1;
                    totals.shadow_draws_logged <= LOGGED_NATIVE_DRAW_COUNT || visible
                };
                logs.then(|| {
                    (
                        worst.to_vec(),
                        vec![
                            "outside the clip",
                            "away from clip edges",
                            "at clip edges",
                            "at shape edges",
                        ],
                        visible,
                    )
                })
            }
        };
        let dump = match &worst {
            Some((_, _, true)) => {
                totals.dumps += 1;
                Some(totals.dumps)
            }
            _ => None,
        };
        drop(totals);
        let Some((worst, class_names, _)) = worst else {
            return;
        };
        let dumped = dump.and_then(|index| {
            let directory = std::env::var_os("LADYBIRD_WGPU_PAINTING_CHECK_DUMP_DIR")?;
            let directory = std::path::Path::new(&directory);
            let name = |side: &str| directory.join(format!("{index}-{side}-{}x{}.bgra", region.width, region.height));
            std::fs::write(name("gpu"), &gpu_pixels).ok()?;
            std::fs::write(name("skia"), &skia_pixels).ok()?;
            Some(name("gpu").display().to_string())
        });
        let worst: Vec<String> = worst
            .iter()
            .zip(class_names)
            .filter_map(|(worst, name)| {
                worst.map(|(x, y, d)| {
                    let (gpu, skia) = (
                        pixel_at(&gpu_pixels, x as usize, y as usize),
                        pixel_at(&skia_pixels, x as usize, y as usize),
                    );
                    format!(
                        "{name} ({}, {}) by {d}: GPU {gpu:?} Skia {skia:?}",
                        region.x + x,
                        region.y + y
                    )
                })
            })
            .collect();
        ak::warnln!(
            "Compositor: wgpu paint check: native {}{} {:?} differs from Skia{}{}: {}; region {region:?}{}; {}",
            row_name(row),
            if clipped { " under a clip" } else { "" },
            kind,
            if whole_pixels { " at whole pixels" } else { "" },
            if dump.is_some() { " visibly" } else { "" },
            worst.join("; "),
            dumped.map_or(String::new(), |path| format!(
                "; pictures {path} and the same with skia"
            )),
            describe()
        );
    }

    /// Ends the Skia painting, which began after the painting of the shadow.
    pub fn end(self, composition: &GpuComposition) -> Self {
        composition.end_painting();
        // SAFETY: The host outlives this, and the surface is live.
        unsafe { (composition.host().surface_restore_to_count)(Rc::as_ptr(&self.surface), self.save_count) };
        self
    }

    /// Compares what the GPU painter left in the texture of the target with what Skia painted.
    pub fn compare(
        self,
        composition: &Rc<GpuComposition>,
        target: &Rc<PaintingSurface>,
        scratch: Option<&Scratch>,
        counters: &PainterCounters,
    ) {
        let size = target.size();
        let rect = rect_of_size(size);
        let row_size = size.width as usize * 4;
        let mut gpu = vec![0u8; row_size * size.height as usize];
        let texture = match &*target.gpu_side().borrow() {
            GpuSide::Texture(side) => side.texture().clone(),
            _ => return,
        };
        composition.flush_painters();
        composition.read_back_pixels(&texture, rect, &mut gpu, row_size);
        let Some((skia, stride)) = composition.memory_pixels(&self.surface, false) else {
            return;
        };
        let skia_pixels: &[u8] = skia;
        let mut largest = 0u8;
        let mut differing = 0u64;
        // The pixels under glyph runs whose masks can differ from Skia's coverage, which are counted apart.
        let mut largest_under_other_masks = 0u8;
        let mut differing_under_other_masks = 0u64;
        let other_masks_at = &self.other_masks_at;
        let mut first = None;
        let mut worst = None;
        let mut bounds = IntRect::default();
        for y in 0..size.height as usize {
            let gpu_row = &gpu[y * row_size..][..row_size];
            let skia_row = &skia[y * stride..][..row_size];
            if gpu_row == skia_row {
                continue;
            }
            for x in 0..size.width as usize {
                let (a, b) = (&gpu_row[x * 4..][..4], &skia_row[x * 4..][..4]);
                let difference = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                if difference == 0 {
                    continue;
                }
                if other_masks_at
                    .get(y * size.width as usize + x)
                    .is_some_and(|other| *other)
                {
                    differing_under_other_masks += 1;
                    largest_under_other_masks = largest_under_other_masks.max(difference);
                    continue;
                }
                differing += 1;
                if difference > largest {
                    worst = Some((x, y, [a[0], a[1], a[2], a[3]], [b[0], b[1], b[2], b[3]]));
                }
                largest = largest.max(difference);
                let point = IntRect::new(x as i32, y as i32, 1, 1);
                bounds = bounds.united(point);
                if difference > 1 && first.is_none() {
                    first = Some((x, y, [a[0], a[1], a[2], a[3]], [b[0], b[1], b[2], b[3]]));
                }
            }
        }

        let scratch_left_with_pixels = scratch.is_some_and(|scratch| {
            composition
                .memory_pixels(&scratch.surface, false)
                .is_some_and(|(pixels, _)| pixels.iter().any(|byte| *byte != 0))
        });

        // Pixels that differ by more than one level where the masks of glyph runs of the GPU cover them, by how many runs
        // cover them and whether a native layer holds them. Each blend can round by one level.
        let mut text_pixels = [0u64; 3];
        let mut text_pixels_by_difference = [0u64; 3];
        let mut first_suspicious_text_pixel = None;
        if !self.glyph_runs_at.is_empty() {
            let width = size.width as usize;
            let runs_at = &self.glyph_runs_at;
            let layers: Vec<IntRect> = self
                .notes
                .iter()
                .filter(|(kind, _, _)| *kind == "native layer")
                .map(|(_, _, rect)| *rect)
                .collect();
            for y in 0..size.height as usize {
                for x in 0..width {
                    let runs = runs_at[y * width + x];
                    if runs == 0 || other_masks_at.get(y * width + x).is_some_and(|other| *other) {
                        continue;
                    }
                    let (a, b) = (&gpu[y * row_size + x * 4..][..4], &skia[y * stride + x * 4..][..4]);
                    let difference = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                    if difference <= 1 {
                        continue;
                    }
                    text_pixels_by_difference[usize::from(difference.min(4) - 2)] += 1;
                    let point = IntRect::new(x as i32, y as i32, 1, 1);
                    let in_layer = layers.iter().any(|layer| layer.contains_rect(point));
                    let kind = if runs > 1 {
                        1
                    } else if in_layer {
                        2
                    } else {
                        0
                    };
                    text_pixels[kind] += 1;
                    if (kind == 0 || difference > 3) && first_suspicious_text_pixel.is_none() {
                        let pixels = ([a[0], a[1], a[2], a[3]], [b[0], b[1], b[2], b[3]]);
                        first_suspicious_text_pixel = Some((x, y, difference, kind, pixels));
                    }
                }
            }
        }

        // The pixels that only wider bounds of clips hold, where nothing that the replay drew for them should show.
        let mut wider_pixels = (0u64, 0u64, 0u8);
        let mut wider_pixel_seen = vec![false; 0];
        if !self.wider_bounds.is_empty() {
            wider_pixel_seen = vec![false; size.width as usize * size.height as usize];
        }
        for (ours, skia) in &self.wider_bounds {
            let ours = ours.intersected(rect);
            for y in ours.y..ours.bottom() {
                for x in ours.x..ours.right() {
                    if skia.contains_rect(IntRect::new(x, y, 1, 1)) {
                        continue;
                    }
                    let index = y as usize * size.width as usize + x as usize;
                    if std::mem::replace(&mut wider_pixel_seen[index], true) {
                        continue;
                    }
                    let (a, b) = (
                        &gpu[y as usize * row_size + x as usize * 4..][..4],
                        &skia_pixels_of(skia_pixels, stride, x, y),
                    );
                    let difference = a.iter().zip(b.iter()).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                    wider_pixels.0 += 1;
                    wider_pixels.1 += u64::from(difference > 1);
                    wider_pixels.2 = wider_pixels.2.max(difference);
                }
            }
        }

        let mut totals = composition.differential_counters();
        totals.compared += 1;
        totals.scratch_left_with_pixels += u64::from(scratch_left_with_pixels);
        if largest_under_other_masks > 1 {
            totals.paints_beyond_one_level_under_other_masks += 1;
            totals.pixels_under_other_masks_differing += differing_under_other_masks;
            totals.largest_under_other_masks = totals.largest_under_other_masks.max(largest_under_other_masks);
        }
        totals.wider_bounds_pixels += wider_pixels.0;
        totals.wider_bounds_pixels_beyond_one_level += wider_pixels.1;
        totals.wider_bounds_largest_difference = totals.wider_bounds_largest_difference.max(wider_pixels.2);
        if !self.glyph_runs_at.is_empty() {
            totals.paints_with_native_text += 1;
            totals.paints_with_native_text_beyond_one_level += u64::from(largest > 1);
            totals.text_pixels_beyond_one_level += text_pixels.iter().sum::<u64>();
            totals.text_pixels_beyond_one_level_under_several_runs += text_pixels[1];
            totals.text_pixels_beyond_one_level_in_native_layers += text_pixels[2];
            for (total, count) in totals
                .text_pixels_by_difference
                .iter_mut()
                .zip(text_pixels_by_difference)
            {
                *total += count;
            }
        }
        let logs_text = first_suspicious_text_pixel.is_some() && totals.text_paints_logged < LOGGED_PAINT_COUNT;
        totals.text_paints_logged += u64::from(logs_text);
        match largest {
            0 => totals.identical += 1,
            1 => totals.within_one_level += 1,
            _ => totals.beyond_one_level += 1,
        }
        let logs = largest > 1 && totals.beyond_one_level <= LOGGED_PAINT_COUNT;
        drop(totals);
        if scratch_left_with_pixels {
            ak::warnln!(
                "Compositor: wgpu paint check: the scratch of a {}x{} paint was left with pixels",
                size.width,
                size.height
            );
        }
        if logs_text && let Some((x, y, difference, kind, (gpu_pixel, skia_pixel))) = first_suspicious_text_pixel {
            let place = [
                "one glyph run outside native layers",
                "several glyph runs",
                "one glyph run in a native layer",
            ][kind];
            let point = IntRect::new(x as i32, y as i32, 1, 1);
            let mut there = String::new();
            for (kind, row, rect) in self
                .notes
                .iter()
                .rev()
                .filter(|(_, _, rect)| rect.contains_rect(point))
                .take(8)
            {
                there.push_str(&format!(" [{kind} {} {:?}]", row_name(*row), rect));
            }
            ak::warnln!(
                "Compositor: wgpu paint check: a pixel of {place} differs by {difference} levels at ({x}, {y}): GPU \
                 {gpu_pixel:?} Skia {skia_pixel:?} (BGRA); the GPU drew there, last first:{there}"
            );
        }
        if !logs {
            return;
        }
        let Some((x, y, gpu_pixel, skia_pixel)) = first else {
            return;
        };
        let point = IntRect::new(x as i32, y as i32, 1, 1);
        let mut there = String::new();
        for (kind, row, rect) in self
            .notes
            .iter()
            .rev()
            .filter(|(_, _, rect)| rect.contains_rect(point))
            .take(6)
        {
            there.push_str(&format!(" [{kind} {} {:?}]", row_name(*row), rect));
        }
        ak::warnln!(
            "Compositor: wgpu paint check: {}x{} paint differs in {} pixels by up to {} within {:?}; first beyond one \
             level at ({}, {}): GPU {:?} Skia {:?} (BGRA); the GPU drew there, last first:{}; most at {:?}; paint: {}",
            size.width,
            size.height,
            differing,
            largest,
            bounds,
            x,
            y,
            gpu_pixel,
            skia_pixel,
            there,
            worst,
            counters.to_json()
        );
    }
}

fn skia_pixels_of(pixels: &[u8], stride: usize, x: i32, y: i32) -> [u8; 4] {
    let start = y as usize * stride + x as usize * 4;
    [pixels[start], pixels[start + 1], pixels[start + 2], pixels[start + 3]]
}

/// A glyph run of LCD masks to check, see `Reference::check_lcd_glyph_run()`.
struct LcdRunToCheck<'a> {
    command_type: DisplayListCommandType,
    command: &'a DrawGlyphRun,
    payload: &'a [u8],
    matrix: &'a FloatMatrix4x4,
    region: IntRect,
    masks: &'a [PlacedMask],
    masks_differ_from_skia: bool,
}

/// What a mask of the check of native draws stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaskRole {
    /// A shape that the draws fill. A pixel is inside where one shape covers it.
    Shape,
    /// A shape that a draw fills under the cutout, which covers a pixel only where the cutout does not.
    CutShape,
    Cutout,
    /// A shape of the clip that intersects.
    Intersect,
    /// A shape of the clip that subtracts.
    Difference,
    /// The shape of a shadow whose blur leaves its edges, which only tells where those are.
    ShadowShape,
}

/// Where a mask comes from.
pub enum MaskSource<'a> {
    RoundedRect {
        rect: Rect,
        radii: CornerRadii,
        transform: Transform,
    },
    Coverage(&'a Coverage),
    Polygon(&'a [Point]),
    /// One byte per pixel of the rect.
    Bytes {
        rect: IntRect,
        bytes: Vec<u8>,
    },
}

impl<'a> MaskSource<'a> {
    /// The masks of the shapes of a clip.
    pub fn of_clip(clip: &'a NativeClip, out: &mut Vec<(MaskRole, MaskSource<'a>)>) {
        for element in &clip.elements {
            let role = match element.mode {
                ClipMode::Intersect => MaskRole::Intersect,
                ClipMode::Difference => MaskRole::Difference,
            };
            let source = match &element.shape {
                NativeShape::RoundedRect { rect, radii, transform } => MaskSource::RoundedRect {
                    rect: *rect,
                    radii: *radii,
                    transform: *transform,
                },
                NativeShape::Coverage(coverage) => MaskSource::Coverage(coverage),
                NativeShape::Polygon(points) => MaskSource::Polygon(points),
            };
            out.push((role, source));
        }
    }

    /// The mask of the shape that a shape draw fills.
    pub fn of_shape(draw: &'a ShapeDraw) -> Self {
        match draw {
            ShapeDraw::FillRect { rect, transform, .. } => MaskSource::RoundedRect {
                rect: *rect,
                radii: CornerRadii::default(),
                transform: *transform,
            },
            ShapeDraw::FillRoundedRect {
                rect, radii, transform, ..
            } => MaskSource::RoundedRect {
                rect: *rect,
                radii: *radii,
                transform: *transform,
            },
            ShapeDraw::FillCoverage { coverage, .. } => MaskSource::Coverage(coverage),
        }
    }
}

/// A mask over the region of a check and a border of two pixels around it.
pub struct CheckMask {
    role: MaskRole,
    values: Vec<u8>,
}

/// Copies the coverage into a mask of the pixels of `outer`.
fn copy_coverage(coverage: &Coverage, outer: IntRect, values: &mut [u8]) {
    let clip = coverage.clip();
    let (width, height) = (clip.width.max(0) as usize, clip.height.max(0) as usize);
    if width == 0 || height == 0 {
        return;
    }
    let mut all = vec![0u8; width * height];
    coverage.write_mask(&mut all, width);
    let rect = IntRect::new(clip.x, clip.y, clip.width, clip.height);
    let overlap = rect.intersected(outer);
    for y in overlap.y..overlap.bottom() {
        for x in overlap.x..overlap.right() {
            values[((y - outer.y) * outer.width + x - outer.x) as usize] =
                all[((y - rect.y) as usize) * width + (x - rect.x) as usize];
        }
    }
}

/// The corners of a rect under a transform, in pixel positions, in order around the rect. None where a corner is not in
/// front.
fn device_quad(transform: &Transform, rect: compositor_renderer::Rect) -> Option<[[f64; 2]; 4]> {
    let m = transform.elements.map(|row| row.map(f64::from));
    let (left, top) = (f64::from(rect.x), f64::from(rect.y));
    let (right, bottom) = (left + f64::from(rect.width), top + f64::from(rect.height));
    let map = |x: f64, y: f64| {
        let w = m[3][0] * x + m[3][1] * y + m[3][3];
        (w > 1e-6).then(|| {
            [
                (m[0][0] * x + m[0][1] * y + m[0][3]) / w,
                (m[1][0] * x + m[1][1] * y + m[1][3]) / w,
            ]
        })
    };
    Some([
        map(left, top)?,
        map(right, top)?,
        map(right, bottom)?,
        map(left, bottom)?,
    ])
}

/// The pixels that a quad touches.
fn bounds_of_quad(quad: &[[f64; 2]; 4]) -> IntRect {
    let clamp = |value: f64| value.clamp(-1e8, 1e8) as i32;
    let left = clamp(quad.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min).floor());
    let top = clamp(quad.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min).floor());
    let right = clamp(quad.iter().map(|p| p[0]).fold(f64::NEG_INFINITY, f64::max).ceil());
    let bottom = clamp(quad.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max).ceil());
    IntRect::new(left, top, right - left, bottom - top)
}

/// Whether a point lies inside a convex quad, or on its edge.
fn is_inside_quad(quad: &[[f64; 2]; 4], point: [f64; 2]) -> bool {
    let sides = (0..4).map(|index| {
        let (a, b) = (quad[index], quad[(index + 1) % 4]);
        (b[0] - a[0]) * (point[1] - a[1]) - (b[1] - a[1]) * (point[0] - a[0])
    });
    let (mut positive, mut negative) = (false, false);
    for side in sides {
        positive |= side > 1e-9;
        negative |= side < -1e-9;
    }
    !(positive && negative)
}

fn geometry_of_quad(quad: &[[f64; 2]; 4]) -> DrawGeometry {
    let axis_aligned = (quad[0][1] == quad[1][1] && quad[1][0] == quad[2][0])
        && (quad[2][1] == quad[3][1] && quad[3][0] == quad[0][0]);
    let whole = |value: f64| (value - value.round()).abs() < 1e-4;
    if !axis_aligned {
        DrawGeometry::Transformed
    } else if quad.iter().all(|point| whole(point[0]) && whole(point[1])) {
        DrawGeometry::WholePixels
    } else {
        DrawGeometry::AxisAligned
    }
}
