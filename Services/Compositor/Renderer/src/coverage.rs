/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The sparse coverage of a clip rect, and the quads that draw it.

use crate::draw::IntRect;
use vello_common::strip::Strip;
use vello_common::tile::Tile;

/// The height of a row of strips in pixels, and the number of alpha bytes per column of pixels.
const ROW_HEIGHT: u16 = Tile::HEIGHT;
/// The alpha bytes of a tile of 4 by 4 pixels.
pub(crate) const TILE_BYTES: usize = (ROW_HEIGHT * ROW_HEIGHT) as usize;

/// How `Coverage::combine()` joins the coverages of two fills, pixel by pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageOp {
    /// max(a, b): the union, as for a shape grown by the outline of a stroke.
    Union,
    /// max(0, a - b): what lies in a and not in b, as for a shape shrunk by the outline of a stroke.
    Difference,
}

/// A rect of pixels inside one row of strips, relative to the top-left corner of the clip rect. It is at most 4
/// pixels high, and it never reaches outside the clip rect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverageQuad {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// `None` if all pixels are fully covered. Otherwise the coverage of pixel (x + i, y + j) is
    /// `alphas()[(column + i) * 4 + j]`.
    pub alpha_column: Option<u32>,
}

/// The coverage of the pixels of a clip rect, as `PathRasterizer::fill()` writes it.
///
/// It holds strips in the form that the strip generator of `vello_common` writes. The alphas hold one byte per pixel
/// in columns of 4 pixels, from top to bottom. A strip starts at a multiple of 4 pixels in x and y, and has one column
/// per pixel up to the column of the next strip. If the next strip of the same row has its `fill_gap()` flag, the
/// pixels between the two strips are fully covered. Strips are in the order of their rows and of x within a row, and
/// the last strip only marks the end. A strip holds whole tiles of 4 by 4 pixels, so it can reach past the right and
/// bottom sides of the clip rect, and it can hold pixels without coverage. `quads()` gives the rects to draw.
///
/// A coverage is scratch memory: each fill replaces its contents and keeps its allocations.
#[derive(Clone, Debug, Default)]
pub struct Coverage {
    clip: IntRect,
    pub(crate) strips: Vec<Strip>,
    pub(crate) alphas: Vec<u8>,
}

impl Coverage {
    pub fn new() -> Self {
        Self::default()
    }

    /// The clip rect of the fill. All positions are relative to its top-left corner.
    pub fn clip(&self) -> IntRect {
        self.clip
    }

    /// The coverage bytes of the quads that have an alpha column.
    pub fn alphas(&self) -> &[u8] {
        &self.alphas
    }

    /// Returns true if no pixel has coverage.
    pub fn is_empty(&self) -> bool {
        self.quads().next().is_none()
    }

    /// Moves the clip rect, and the coverage with it, so that it starts at (x, y). A path moved by whole pixels has the
    /// same coverage at the new place.
    pub fn set_position(&mut self, x: i32, y: i32) {
        self.clip.x = x;
        self.clip.y = y;
    }

    /// The bytes that the strips and the alphas take.
    pub fn memory_bytes(&self) -> usize {
        self.strips.len() * size_of::<Strip>() + self.alphas.len()
    }

    /// The rects to draw, in the order of the strips. They do not overlap.
    pub fn quads(&self) -> impl Iterator<Item = CoverageQuad> + '_ {
        let width = self.clip.width.max(0) as u16;
        let height = self.clip.height.max(0) as u16;
        self.strips.windows(2).flat_map(move |pair| {
            let (strip, next) = (pair[0], pair[1]);
            let rows = height.saturating_sub(strip.y).min(ROW_HEIGHT);
            let end = strip.x.saturating_add(strip.width_to(&next));
            let mut quads = [None, None];
            if rows > 0 {
                let alpha_end = end.min(width);
                if strip.x < alpha_end {
                    quads[0] = Some(CoverageQuad {
                        x: strip.x,
                        y: strip.y,
                        width: alpha_end - strip.x,
                        height: rows,
                        alpha_column: Some(strip.alpha_idx() / u32::from(ROW_HEIGHT)),
                    });
                }
                let fill_end = next.x.min(width);
                if next.fill_gap() && next.y == strip.y && end < fill_end {
                    quads[1] = Some(CoverageQuad {
                        x: end,
                        y: strip.y,
                        width: fill_end - end,
                        height: rows,
                        alpha_column: None,
                    });
                }
            }
            quads.into_iter().flatten()
        })
    }

    /// Writes the coverage of each pixel of the clip rect into a mask with one byte per pixel. Row y of the clip rect
    /// starts at `mask[y * stride]`. Rows that do not fit into the mask are left out.
    pub fn write_mask(&self, mask: &mut [u8], stride: usize) {
        let width = self.clip.width.max(0) as usize;
        if stride < width {
            return;
        }
        for y in 0..self.clip.height.max(0) as usize {
            match mask_row(mask, y, stride, width) {
                Some(pixels) => pixels.fill(0),
                None => break,
            }
        }
        for quad in self.quads() {
            let (x, quad_width) = (usize::from(quad.x), usize::from(quad.width));
            for j in 0..usize::from(quad.height) {
                let Some(pixels) = mask_row(mask, usize::from(quad.y) + j, stride, width) else {
                    continue;
                };
                let pixels = &mut pixels[x..x + quad_width];
                match quad.alpha_column {
                    None => pixels.fill(255),
                    Some(column) => {
                        for (i, pixel) in pixels.iter_mut().enumerate() {
                            let index = (column as usize + i) * usize::from(ROW_HEIGHT) + j;
                            *pixel = self.alphas.get(index).copied().unwrap_or(0);
                        }
                    }
                }
            }
        }
    }

    /// Sets each pixel of the clip rect to the mean of the 4 by 4 pixels of `samples` that it holds, where `samples` is
    /// the coverage of the clip rect scaled by 4. A pixel is then one tile of `samples`, and a row of strips is four rows
    /// of strips of `samples`.
    pub(crate) fn take_means_of_samples(&mut self, samples: &Coverage) {
        self.strips.clear();
        self.alphas.clear();
        let width = self.clip.width.max(0) as usize;
        let height = self.clip.height.max(0) as usize;
        let row_height = usize::from(ROW_HEIGHT);
        let tiles = width.div_ceil(row_height);
        // The sums of the 16 samples of each pixel of a row of strips, by row of pixels, and with room for whole tiles.
        let stride = tiles * row_height;
        let mut sums = vec![0u16; stride * row_height];
        let mut values = vec![0u8; stride * row_height];
        let mut quads = samples.quads().peekable();
        for strip_row in 0..height.div_ceil(row_height) {
            sums.fill(0);
            let end_of_samples = (strip_row + 1) * row_height * row_height;
            while let Some(quad) = quads.next_if(|quad| usize::from(quad.y) < end_of_samples) {
                // A quad lies within one row of strips of the samples, which is one row of pixels.
                let row = usize::from(quad.y) / row_height % row_height;
                let sums = &mut sums[row * stride..(row + 1) * stride];
                for i in 0..usize::from(quad.width) {
                    let x = usize::from(quad.x) + i;
                    let Some(sum) = sums.get_mut(x / row_height) else {
                        continue;
                    };
                    match quad.alpha_column {
                        None => *sum += 255 * quad.height,
                        Some(column) => {
                            let start = (column as usize + i) * row_height;
                            let alphas = samples.alphas.get(start..start + usize::from(quad.height));
                            *sum += alphas.map_or(0, |alphas| alphas.iter().map(|alpha| u16::from(*alpha)).sum());
                        }
                    }
                }
            }
            for (index, value) in values.iter_mut().enumerate() {
                let (x, row) = (index / row_height, index % row_height);
                *value = ((sums[row * stride + x] + 8) / 16) as u8;
            }
            self.push_row_of_strips(strip_row, 0..tiles, &values);
        }
        self.push_sentinel(height);
    }

    /// Sets this coverage to the union or the difference of the coverages of two fills of the same clip rect, pixel by
    /// pixel: max(a, b), or max(0, a - b), see `CoverageOp`. The fills can come from `PathRasterizer::fill()` or
    /// `PathRasterizer::fill_supersampled()`, with any paths and fill rules. Where only one of the two outlines crosses a
    /// pixel, this is the exact area of the union or the difference there, as far as the two coverages are exact. Where
    /// both cross it, the area can be larger than the union gives, and smaller than the difference gives.
    ///
    /// If the clip rects of `a` and `b` differ, nothing is combined: the coverage is empty, with the clip rect of `a`,
    /// and the result is false.
    pub fn combine(&mut self, a: &Coverage, b: &Coverage, op: CoverageOp) -> bool {
        self.reset(a.clip);
        if a.clip != b.clip {
            return false;
        }
        let width = self.clip.width.max(0) as usize;
        let height = self.clip.height.max(0) as usize;
        let row_height = usize::from(ROW_HEIGHT);
        let tiles = width.div_ceil(row_height);
        // The coverage of the pixels of a row of strips in a and in b, in the order of the alphas of strips: by column of
        // pixels, 4 per column.
        let mut rows = [vec![0u8; tiles * TILE_BYTES], vec![0u8; tiles * TILE_BYTES]];
        let mut quads = [a.quads().peekable(), b.quads().peekable()];
        let sources = [a, b];
        for strip_row in 0..height.div_ceil(row_height) {
            let end = (strip_row + 1) * row_height;
            // The tiles that a quad of either coverage reaches in this row of strips. The others hold no coverage.
            let (mut first_tile, mut end_tile) = (tiles, 0);
            for ((values, quads), source) in rows.iter_mut().zip(&mut quads).zip(sources) {
                while let Some(quad) = quads.next_if(|quad| usize::from(quad.y) < end) {
                    // A quad holds whole columns of 4 pixels; the rows past the clip rect are never drawn.
                    let (x, quad_width) = (usize::from(quad.x), usize::from(quad.width));
                    first_tile = first_tile.min(x / row_height);
                    end_tile = end_tile.max((x + quad_width).div_ceil(row_height));
                    let pixels = &mut values[x * row_height..(x + quad_width) * row_height];
                    match quad.alpha_column {
                        None => pixels.fill(255),
                        Some(column) => {
                            let start = column as usize * row_height;
                            match source.alphas.get(start..start + pixels.len()) {
                                Some(alphas) => pixels.copy_from_slice(alphas),
                                None => pixels.fill(0),
                            }
                        }
                    }
                }
            }
            if first_tile >= end_tile {
                continue;
            }
            let used = first_tile * TILE_BYTES..end_tile * TILE_BYTES;
            let [a_values, b_values] = &mut rows;
            for (a, b) in a_values[used.clone()].iter_mut().zip(&b_values[used.clone()]) {
                *a = match op {
                    CoverageOp::Union => (*a).max(*b),
                    CoverageOp::Difference => a.saturating_sub(*b),
                };
            }
            self.push_row_of_strips(strip_row, first_tile..end_tile, &rows[0]);
            // The next row of strips starts from no coverage in the tiles that this one used.
            for values in &mut rows {
                values[used.clone()].fill(0);
            }
        }
        self.push_sentinel(height);
        true
    }

    /// Writes the strips of one row of strips, of the tiles in `tiles`, from `values`: the coverage of the pixels of
    /// the row of strips in the order of the alphas of strips, by column of pixels, 4 per column.
    pub(crate) fn push_row_of_strips(&mut self, strip_row: usize, tiles: std::ops::Range<usize>, values: &[u8]) {
        self.push_row_of_tiles(strip_row, tiles, |tile| {
            let mut bytes = [0u8; TILE_BYTES];
            bytes.copy_from_slice(&values[tile * TILE_BYTES..(tile + 1) * TILE_BYTES]);
            bytes
        });
    }

    /// Writes the strips of one row of strips, of the tiles in `tiles`, whose alphas `tile_bytes(tile)` gives in the
    /// order of the alphas of strips. A tile that has neither all pixels covered nor none is in a strip, and so is a
    /// fully covered tile beside one that is not. The other fully covered tiles are the gaps that the strip after them
    /// fills. The tiles outside of `tiles` hold no coverage.
    pub(crate) fn push_row_of_tiles(
        &mut self,
        strip_row: usize,
        tiles: std::ops::Range<usize>,
        tile_bytes: impl Fn(usize) -> [u8; TILE_BYTES],
    ) {
        // 0 for a tile without coverage, 2 for a fully covered one, 1 for the others, with its bytes.
        let kind = |tile: usize| -> (u8, [u8; TILE_BYTES]) {
            if !tiles.contains(&tile) {
                return (0, [0; TILE_BYTES]);
            }
            let bytes = tile_bytes(tile);
            (tile_kind(&bytes), bytes)
        };
        let mut writer = RowWriter::new(strip_row);
        let mut current = kind(tiles.start);
        let mut previous = 0;
        for tile in tiles.clone() {
            let next = kind(tile + 1);
            let (this, bytes) = current;
            let is_gap = this == 2 && previous != 0 && next.0 != 0;
            previous = this;
            current = next;
            match (this, is_gap) {
                (0, _) => writer.empty(),
                (_, true) => writer.gap(),
                _ => writer.tile(self, tile, &bytes),
            }
        }
    }

    /// As `push_row_of_tiles()`, from runs of tiles in increasing order: tiles that only `TileRun::Full` holds are
    /// fully covered, and a run of them costs the same at any length. Tiles that no run holds have no coverage.
    pub(crate) fn push_row_of_runs(
        &mut self,
        strip_row: usize,
        runs: &[TileRun],
        tile_bytes: impl Fn(usize) -> [u8; TILE_BYTES],
    ) {
        let mut writer = RowWriter::new(strip_row);
        let mut end_of_previous = None;
        for (index, run) in runs.iter().enumerate() {
            let (start, end) = run.tiles();
            if end_of_previous != Some(start) {
                writer.empty();
            }
            end_of_previous = Some(end);
            match *run {
                TileRun::Partial(tile) => {
                    let bytes = tile_bytes(tile);
                    match tile_kind(&bytes) {
                        0 => writer.empty(),
                        _ => writer.tile(self, tile, &bytes),
                    }
                }
                TileRun::Full(..) => {
                    // A full tile is a gap where a tile with coverage lies on each side of it. The tiles of runs
                    // have coverage.
                    let before = index > 0 && runs[index - 1].tiles().1 == start;
                    let after = runs.get(index + 1).is_some_and(|next| next.tiles().0 == end);
                    let full = [255; TILE_BYTES];
                    let mut edge_tile = |writer: &mut RowWriter, tile: usize, is_gap: bool| match is_gap {
                        true => writer.gap(),
                        false => writer.tile(self, tile, &full),
                    };
                    if end - start == 1 {
                        edge_tile(&mut writer, start, before && after);
                        continue;
                    }
                    edge_tile(&mut writer, start, before);
                    if end - start > 2 {
                        writer.gap();
                    }
                    edge_tile(&mut writer, end - 1, after);
                }
            }
        }
    }

    /// Ends the strips: the last strip only marks the end of the rows.
    pub(crate) fn push_sentinel(&mut self, height: usize) {
        let row_height = usize::from(ROW_HEIGHT);
        let end = (height.div_ceil(row_height) * row_height).min(usize::from(u16::MAX)) as u16;
        self.strips.push(Strip::sentinel(end, self.alphas.len() as u32));
    }

    pub(crate) fn reset(&mut self, clip: IntRect) {
        self.clip = clip;
        self.strips.clear();
        self.alphas.clear();
    }
}

/// 0 for a tile without coverage, 2 for a fully covered one, 1 for the others.
fn tile_kind(bytes: &[u8; TILE_BYTES]) -> u8 {
    match u128::from_ne_bytes(*bytes) {
        0 => 0,
        u128::MAX => 2,
        _ => 1,
    }
}

/// Tiles of a row of strips for `Coverage::push_row_of_runs()`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TileRun {
    /// Fully covered tiles, from the first to before the second.
    Full(usize, usize),
    /// A tile whose bytes the caller gives.
    Partial(usize),
}

impl TileRun {
    fn tiles(&self) -> (usize, usize) {
        match self {
            Self::Full(start, end) => (*start, *end),
            Self::Partial(tile) => (*tile, tile + 1),
        }
    }
}

/// Writes the strips of a row of strips, tile by tile, from left to right.
struct RowWriter {
    y: u16,
    in_strip: bool,
    after_gap: bool,
}

impl RowWriter {
    fn new(strip_row: usize) -> Self {
        Self {
            y: strip_row as u16 * ROW_HEIGHT,
            in_strip: false,
            after_gap: false,
        }
    }

    /// A tile without coverage.
    fn empty(&mut self) {
        self.in_strip = false;
        self.after_gap = false;
    }

    /// A fully covered tile that the next strip fills.
    fn gap(&mut self) {
        self.in_strip = false;
        self.after_gap = true;
    }

    /// A tile of a strip.
    fn tile(&mut self, coverage: &mut Coverage, tile: usize, bytes: &[u8; TILE_BYTES]) {
        if !self.in_strip {
            let x = tile as u16 * ROW_HEIGHT;
            coverage
                .strips
                .push(Strip::new(x, self.y, coverage.alphas.len() as u32, self.after_gap));
            self.in_strip = true;
            self.after_gap = false;
        }
        coverage.alphas.extend_from_slice(bytes);
    }
}

fn mask_row(mask: &mut [u8], y: usize, stride: usize, width: usize) -> Option<&mut [u8]> {
    mask.get_mut(y * stride..)?.get_mut(..width)
}
