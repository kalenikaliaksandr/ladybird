/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Antialiased fill coverage of paths, computed on the CPU in sparse strips by `vello_common`.
//!
//! [`PathRasterizer::fill`] turns a path into the [`Coverage`] of the pixels of a clip rect, and
//! `Draw::FillCoverage` draws it. Curves become lines here, within a tolerance that the caller can set, and
//! `vello_common` only gets lines. It sorts the lines into tiles of 4 by 4 pixels and computes the coverage of each
//! pixel in them from the signed area that the lines cut off. This is exact where the winding numbers in a pixel are 0
//! and one of 1 and -1. Where a pixel holds other mixes of winding numbers, for example where two edges lie on top of
//! each other, it is an approximation.

use crate::coverage::Coverage;
use crate::draw::IntRect;
use crate::flatten::DevicePath;
use vello_common::fearless_simd::Level;
use vello_common::flatten::{self, FlattenCtx, Line};
use vello_common::geometry::RectU16;
use vello_common::kurbo::Affine;
use vello_common::peniko::Fill;
use vello_common::strip;
use vello_common::tile::{MAX_LINES_PER_PATH, Tile, Tiles};

pub use crate::flatten::DEFAULT_TOLERANCE;

/// The largest width and height of a clip rect. A larger clip rect is cut to this size. The strip generator stores
/// pixel positions as u16 and needs room for one more tile.
pub const MAX_CLIP_SIZE: i32 = 16384;

/// How many samples each side of a pixel takes in `PathRasterizer::fill_supersampled()`: one pixel is one tile of the
/// strip generator at this scale.
const SAMPLES_PER_SIDE: i32 = 4;

/// The default for `PathRasterizer::set_max_lines()`.
pub const DEFAULT_MAX_LINES: usize = 1 << 18;

/// The most lines with a part left of the clip rect that can reach one row of tiles. The strip generator adds the
/// winding of each such line to a 16-bit sum per row, once per line and row.
pub const MAX_LINES_LEFT_OF_CLIP_PER_ROW: u32 = i16::MAX as u32;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// One step of a path. A segment starts at the end of the step before it. Before the first move, the path is at
/// (0, 0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathElement {
    /// Starts a new subpath.
    MoveTo(Point),
    LineTo(Point),
    /// A quadratic curve with a control point and an end point.
    QuadTo(Point, Point),
    /// A rational quadratic curve with a control point, an end point and the weight of the control point. A weight
    /// below 1 gives an ellipse arc, 1 a parabola, above 1 a hyperbola arc. A weight of 0 or less gives the straight
    /// line to the end point.
    ConicTo(Point, Point, f32),
    /// A cubic curve with two control points and an end point.
    CubicTo(Point, Point, Point),
    /// Ends the subpath with a line back to its start.
    Close,
}

/// An affine map from path coordinates to target pixels: x' = a * x + c * y + e and y' = b * x + d * y + f. This is
/// the layout of the Gfx affine transform.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AffineTransform {
    pub a: f32,
    pub b: f32,
    pub c: f32,
    pub d: f32,
    pub e: f32,
    pub f: f32,
}

impl AffineTransform {
    pub const IDENTITY: Self = Self::translation(0.0, 0.0);

    pub const fn translation(x: f32, y: f32) -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: x,
            f: y,
        }
    }
}

impl Default for AffineTransform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FillRule {
    /// A point is inside if the path winds around it at least once, in either direction.
    #[default]
    NonZero,
    /// A point is inside if the path crosses a ray from it an odd number of times.
    EvenOdd,
}

/// Why `PathRasterizer::fill()` did not compute a coverage. The caller can draw the path in another way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillRefusal {
    /// After flattening and after dropping the lines that cannot change a pixel of the clip rect, the path has more
    /// lines than the limit of `PathRasterizer::set_max_lines()`.
    TooManyLines { lines: usize, limit: usize },
    /// More than `MAX_LINES_LEFT_OF_CLIP_PER_ROW` lines with a part left of the clip rect reach the row of tiles that
    /// starts at pixel row `4 * row` of the clip rect.
    TooManyLinesLeftOfClip { row: u32, lines: u32 },
}

/// Computes the coverage of filled paths. It keeps its memory between fills, so once its buffers are large enough,
/// a fill allocates nothing.
#[derive(Debug)]
pub struct PathRasterizer {
    level: Level,
    path: DevicePath,
    lines: Vec<Line>,
    flatten_context: FlattenCtx,
    tiles: Tiles,
    max_lines: usize,
    /// For each row of tiles, the change in the number of lines left of the clip rect that reach it.
    line_count_changes: Vec<i32>,
    /// The coverage of the samples of `fill_supersampled()`.
    samples: Coverage,
}

impl Default for PathRasterizer {
    fn default() -> Self {
        Self::new()
    }
}

impl PathRasterizer {
    /// Uses the best SIMD instructions that the CPU has.
    pub fn new() -> Self {
        let level = Level::new();
        Self {
            level,
            path: DevicePath::default(),
            lines: Vec::new(),
            flatten_context: FlattenCtx::default(),
            tiles: Tiles::new(level, 0, 0),
            max_lines: DEFAULT_MAX_LINES,
            line_count_changes: Vec::new(),
            samples: Coverage::new(),
        }
    }

    /// Sets the largest distance in pixels between a curve and the chords of the lines that replace it, see
    /// `DEFAULT_TOLERANCE`. The points between the chords move out so that the lines keep the area of the curve, and
    /// then lie within about 0.7 of the tolerance on both sides of it. The error of the coverage of a pixel on a curved
    /// edge is about 200 levels times the tolerance at most. A smaller tolerance gives more lines: their number grows
    /// with 1 over the square root of the tolerance. Values below 0.001 count as 0.001, and NaN as the default.
    pub fn set_tolerance(&mut self, tolerance: f64) {
        self.path.tolerance = if tolerance.is_nan() {
            DEFAULT_TOLERANCE
        } else {
            tolerance.max(0.001)
        };
    }

    /// Sets the most lines that a path can have after flattening and after dropping the lines that cannot change a
    /// pixel of the clip rect. The time of a fill grows with the number of lines and with their lengths in tiles.
    pub fn set_max_lines(&mut self, lines: usize) {
        self.max_lines = lines.clamp(1, MAX_LINES_PER_PATH as usize);
    }

    /// Writes the coverage of the path in the pixels of the clip rect into `out`. Open subpaths close with a line, as
    /// fills do. A path or transform with a value that is not finite draws nothing. A clip rect is cut to at most
    /// `MAX_CLIP_SIZE` pixels on each side.
    ///
    /// The fill is refused, and `out` is empty, in two cases:
    /// - The path has more lines than the limit of `set_max_lines()`, `DEFAULT_MAX_LINES` by default.
    /// - More than `MAX_LINES_LEFT_OF_CLIP_PER_ROW` lines with a part left of the clip rect reach one row of 4 pixel
    ///   rows. A path where no row has more such lines is never refused for this reason.
    pub fn fill(
        &mut self,
        path: impl IntoIterator<Item = PathElement>,
        transform: &AffineTransform,
        fill_rule: FillRule,
        clip: IntRect,
        out: &mut Coverage,
    ) -> Result<(), FillRefusal> {
        let clip = IntRect {
            width: clip.width.min(MAX_CLIP_SIZE),
            height: clip.height.min(MAX_CLIP_SIZE),
            ..clip
        };
        out.reset(clip);
        if clip.width <= 0 || clip.height <= 0 || !self.path.build(path, transform, clip) {
            return Ok(());
        }
        let (width, height) = (clip.width as u16, clip.height as u16);
        flatten::fill(
            self.level,
            self.path.elements.iter().copied(),
            Affine::IDENTITY,
            &mut self.lines,
            &mut self.flatten_context,
            RectU16::new(0, 0, width, height),
        );
        if self.lines.len() > self.max_lines {
            return Err(FillRefusal::TooManyLines {
                lines: self.lines.len(),
                limit: self.max_lines,
            });
        }
        self.check_lines_left_of_clip(height)?;
        self.tiles
            .make_tiles_analytic_aa(self.level, &self.lines, width, height);
        self.tiles.sort_tiles();
        let fill = match fill_rule {
            FillRule::NonZero => Fill::NonZero,
            FillRule::EvenOdd => Fill::EvenOdd,
        };
        strip::render(
            self.level,
            &self.tiles,
            &mut out.strips,
            &mut out.alphas,
            fill,
            None,
            &self.lines,
        );
        Ok(())
    }

    /// As `fill()`, but each pixel takes the mean of 4 by 4 samples, which are the pixels of a fill under the transform
    /// scaled by 4. A pixel where the winding numbers mix more than 0 and one of 1 and -1, as where subpaths of a nonzero
    /// fill overlap, then gets about the exact area instead of the sum of the areas, within 1/16 of the pixel for each
    /// edge in it. This takes about 4 times the time of `fill()`. The clip rect is cut to `MAX_CLIP_SIZE / 4` pixels on
    /// each side. Where its corner is too far away to scale, this is `fill()`.
    pub fn fill_supersampled(
        &mut self,
        path: impl IntoIterator<Item = PathElement>,
        transform: &AffineTransform,
        fill_rule: FillRule,
        clip: IntRect,
        out: &mut Coverage,
    ) -> Result<(), FillRefusal> {
        let n = SAMPLES_PER_SIDE;
        let clip = IntRect {
            width: clip.width.min(MAX_CLIP_SIZE / n),
            height: clip.height.min(MAX_CLIP_SIZE / n),
            ..clip
        };
        let (Some(x), Some(y)) = (clip.x.checked_mul(n), clip.y.checked_mul(n)) else {
            return self.fill(path, transform, fill_rule, clip, out);
        };
        let scale = n as f32;
        let scaled = AffineTransform {
            a: transform.a * scale,
            b: transform.b * scale,
            c: transform.c * scale,
            d: transform.d * scale,
            e: transform.e * scale,
            f: transform.f * scale,
        };
        let sample_clip = IntRect {
            x,
            y,
            width: clip.width.max(0) * n,
            height: clip.height.max(0) * n,
        };
        let mut samples = std::mem::take(&mut self.samples);
        let result = self.fill(path, &scaled, fill_rule, sample_clip, &mut samples);
        out.reset(clip);
        if result.is_ok() {
            out.take_means_of_samples(&samples);
        }
        self.samples = samples;
        result
    }

    /// Counts, for each row of tiles, the lines with a part left of the clip rect that reach the row. A line adds to
    /// the 16-bit winding sum of a row only if it has a part left of the clip rect in that row, and at most once. So
    /// with at most `MAX_LINES_LEFT_OF_CLIP_PER_ROW` such lines in each row, no partial sum can overflow, in any order
    /// of the lines.
    fn check_lines_left_of_clip(&mut self, height: u16) -> Result<(), FillRefusal> {
        let rows = usize::from(height.div_ceil(Tile::HEIGHT));
        let changes = &mut self.line_count_changes;
        changes.clear();
        changes.resize(rows + 1, 0);
        let tile_height = f32::from(Tile::HEIGHT);
        let mut any = false;
        for line in &self.lines {
            if line.p0.x.min(line.p1.x) >= 0.0 {
                continue;
            }
            // The rows that the strip generator visits for the line. The casts saturate at 0.
            let first = ((line.p0.y.min(line.p1.y) / tile_height).floor() as usize).min(rows);
            let end = ((line.p0.y.max(line.p1.y) / tile_height).ceil() as usize).min(rows);
            if first < end {
                changes[first] += 1;
                changes[end] -= 1;
                any = true;
            }
        }
        if !any {
            return Ok(());
        }
        let mut lines = 0;
        for (row, change) in changes[..rows].iter().enumerate() {
            lines += change;
            if lines > MAX_LINES_LEFT_OF_CLIP_PER_ROW as i32 {
                return Err(FillRefusal::TooManyLinesLeftOfClip {
                    row: row as u32,
                    lines: lines as u32,
                });
            }
        }
        Ok(())
    }
}
