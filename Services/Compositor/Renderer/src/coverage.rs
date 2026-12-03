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

    pub(crate) fn reset(&mut self, clip: IntRect) {
        self.clip = clip;
        self.strips.clear();
        self.alphas.clear();
    }
}

fn mask_row(mask: &mut [u8], y: usize, stride: usize, width: usize) -> Option<&mut [u8]> {
    mask.get_mut(y * stride..)?.get_mut(..width)
}
