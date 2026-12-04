/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A developer mode that compares the paints of the GPU with those of Skia. With `LADYBIRD_WGPU_PAINTING_COMPARE` set,
//! each paint that a painter of the GPU draws whole is also painted by Skia, into a copy in memory of the target with
//! the pixels that the target had before the paint. The pixels of the two within the clip of the target are then
//! compared. A pixel is beyond the tolerance where a channel differs by more than the value of the variable, or by
//! more than `DEFAULT_TOLERANCE` where the value is not a number. The totals go to the standard error with those of the
//! composition, and the first targets with pixels beyond the tolerance are logged, as are the first paints that the
//! GPU gave up.

use crate::raster_host::FfiCanvasState;
use crate::surfaces::gpu_composition::{GpuComposition, rect_of_size};
use crate::surfaces::painting_surface::PaintingSurface;
use libgfx_rust::IntRect;
use std::cell::RefCell;
use std::rc::Rc;

const DEFAULT_TOLERANCE: u8 = 16;
const MOST_LOGGED_TARGETS: u64 = 32;

#[derive(Default)]
struct Totals {
    given_up: u64,
    compared: u64,
    beyond_tolerance: u64,
    pixels_beyond_tolerance: u64,
    largest: u8,
    largest_at: String,
}

pub struct PaintCheck {
    tolerance: u8,
    totals: RefCell<Totals>,
}

/// A copy of a target in memory, with the pixels that the target had before the paint.
pub struct TargetCopy(Rc<PaintingSurface>);

impl PaintCheck {
    pub fn from_environment() -> Option<Self> {
        let value = std::env::var("LADYBIRD_WGPU_PAINTING_COMPARE").ok()?;
        Some(Self {
            tolerance: value.parse().unwrap_or(DEFAULT_TOLERANCE),
            totals: RefCell::default(),
        })
    }

    /// Copies the pixels that the texture of the target holds now into a surface in memory made like the target.
    pub fn copy_target(&self, composition: &GpuComposition, target: &Rc<PaintingSurface>) -> Option<TargetCopy> {
        let texture = GpuComposition::texture_of(target)?;
        let host = composition.host();
        // SAFETY: The host outlives the composition, the target is live, and the host hands over a new surface or null.
        let copy = unsafe {
            PaintingSurface::adopted_from_ffi((host.create_surface)(
                host.host,
                target.size(),
                Rc::as_ptr(target),
                true,
                target.pixel_range(),
            ))
        }?;
        let (pixels, stride) = composition.memory_pixels(&copy, true)?;
        composition.read_back_pixels(&texture, rect_of_size(target.size()), pixels, stride);
        Some(TargetCopy(copy))
    }

    /// Has `paint_with_skia` paint the copy under the matrix and the clip of the target, and compares the result with
    /// the pixels that the GPU painted into the target.
    pub fn compare(
        &self,
        composition: &GpuComposition,
        TargetCopy(copy): TargetCopy,
        target: &Rc<PaintingSurface>,
        state: &FfiCanvasState,
        paint_with_skia: impl FnOnce(&Rc<PaintingSurface>),
    ) {
        let host = composition.host();
        // SAFETY: The host outlives the composition, and the copy is live. A new surface has no matrix and no clip.
        let save_count = unsafe {
            let save_count = (host.surface_save)(Rc::as_ptr(&copy));
            (host.surface_clip_rect)(Rc::as_ptr(&copy), state.device_clip);
            (host.surface_translate)(Rc::as_ptr(&copy), state.translate_x, state.translate_y);
            (host.surface_scale)(Rc::as_ptr(&copy), state.scale_x, state.scale_y);
            save_count
        };
        paint_with_skia(&copy);
        // SAFETY: As above.
        unsafe { (host.surface_restore_to_count)(Rc::as_ptr(&copy), save_count) };
        let clip = state.device_clip.intersected(rect_of_size(target.size()));
        let Some(texture) = GpuComposition::texture_of(target).filter(|_| !clip.is_empty()) else {
            return;
        };
        let row_bytes = clip.width as usize * 4;
        let mut gpu = vec![0u8; row_bytes * clip.height as usize];
        composition.read_back_pixels(&texture, clip, &mut gpu, row_bytes);
        let Some((skia, stride)) = composition.memory_pixels(&copy, false) else {
            return;
        };
        let (mut beyond, mut largest, mut largest_at) = (0u64, 0u8, (0, 0));
        for y in 0..clip.height as usize {
            let gpu_row = &gpu[y * row_bytes..(y + 1) * row_bytes];
            let start = (clip.y as usize + y) * stride + clip.x as usize * 4;
            let skia_row = &skia[start..start + row_bytes];
            for (x, (a, b)) in gpu_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(skia_row.as_chunks::<4>().0)
                .enumerate()
            {
                let difference = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                beyond += u64::from(difference > self.tolerance);
                if difference > largest {
                    (largest, largest_at) = (difference, (clip.x + x as i32, clip.y + y as i32));
                }
            }
        }
        self.note(target, clip, beyond, largest, largest_at);
    }

    fn note(&self, target: &PaintingSurface, clip: IntRect, beyond: u64, largest: u8, (x, y): (i32, i32)) {
        let mut totals = self.totals.borrow_mut();
        totals.compared += 1;
        let size = target.size();
        let place = format!(
            "({x}, {y}) of a target of {}x{} within {clip:?}",
            size.width, size.height
        );
        if largest > totals.largest {
            totals.largest = largest;
            totals.largest_at = place.clone();
        }
        if beyond == 0 {
            return;
        }
        totals.beyond_tolerance += 1;
        totals.pixels_beyond_tolerance += beyond;
        if totals.beyond_tolerance <= MOST_LOGGED_TARGETS {
            ak::warnln!(
                "Compositor: wgpu paint differs from Skia: {beyond} pixels beyond {}, the most by {largest} at {place}",
                self.tolerance
            );
        }
    }

    /// Logs a paint that the GPU gave up, and why.
    pub fn note_give_up(&self, target: &PaintingSurface, why: &str) {
        let mut totals = self.totals.borrow_mut();
        totals.given_up += 1;
        if totals.given_up <= MOST_LOGGED_TARGETS {
            let size = target.size();
            ak::warnln!(
                "Compositor: wgpu paint given up: {why}, a target of {}x{}",
                size.width,
                size.height
            );
        }
    }

    pub fn to_json(&self) -> String {
        let totals = self.totals.borrow();
        format!(
            "{{\"tolerance\":{},\"given_up\":{},\"compared\":{},\"beyond_tolerance\":{},\
             \"pixels_beyond_tolerance\":{},\"largest\":{},\"largest_at\":\"{}\"}}",
            self.tolerance,
            totals.given_up,
            totals.compared,
            totals.beyond_tolerance,
            totals.pixels_beyond_tolerance,
            totals.largest,
            totals.largest_at
        )
    }
}
