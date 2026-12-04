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
            self.push_row_of_strips(strip_row, &sums, stride, tiles);
        }
        let end = (height.div_ceil(row_height) * row_height).min(usize::from(u16::MAX)) as u16;
        self.strips.push(Strip::sentinel(end, self.alphas.len() as u32));
    }

    /// Writes the strips of one row of strips from the sums of 16 samples of its pixels. A tile that has neither all
    /// pixels covered nor none is in a strip, and so is a fully covered tile beside one that is not. The other fully
    /// covered tiles are the gaps that the strip after them fills.
    fn push_row_of_strips(&mut self, strip_row: usize, sums: &[u16], stride: usize, tiles: usize) {
        let row_height = usize::from(ROW_HEIGHT);
        let alpha = |sum: u16| ((sum + 8) / 16) as u8;
        let tile_alphas = |tile: usize| {
            (0..row_height * row_height).map(move |index| {
                let (column, row) = (index / row_height, index % row_height);
                alpha(sums[row * stride + tile * row_height + column])
            })
        };
        let kind = |tile: usize| -> u8 {
            if tile >= tiles {
                return 0;
            }
            let (mut any, mut all) = (false, true);
            for value in tile_alphas(tile) {
                any |= value != 0;
                all &= value == 255;
            }
            match (any, all) {
                (false, _) => 0,
                (true, true) => 2,
                (true, false) => 1,
            }
        };
        let y = (strip_row * row_height) as u16;
        let mut previous = 0;
        let mut in_strip = false;
        let mut after_gap = false;
        for tile in 0..tiles {
            let current = kind(tile);
            let next = kind(tile + 1);
            let is_gap = current == 2 && previous != 0 && next != 0;
            previous = current;
            if current == 0 || is_gap {
                in_strip = false;
                after_gap = is_gap;
                continue;
            }
            if !in_strip {
                let x = (tile * row_height) as u16;
                self.strips.push(Strip::new(x, y, self.alphas.len() as u32, after_gap));
                in_strip = true;
                after_gap = false;
            }
            self.alphas.extend(tile_alphas(tile));
        }
    }

    pub(crate) fn reset(&mut self, clip: IntRect) {
        self.clip = clip;
        self.strips.clear();
        self.alphas.clear();
    }
}

fn mask_row(mask: &mut [u8], y: usize, stride: usize, width: usize) -> Option<&mut [u8]> {
    mask.get_mut(y * stride..)?.get_mut(..width)
}
