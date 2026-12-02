/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A developer mode that checks the painter of the GPU against Skia. With LADYBIRD_WGPU_PAINTING_CHECK_AGAINST_SKIA set
//! in the environment of the Compositor, every painting through the GPU painter also goes to a plain Skia painter on a
//! surface in memory that starts with the same pixels. At the end, the two results are compared pixel by pixel, and
//! the first paints that differ by more than one level are logged with what the painter did there.

use crate::raster_host::PaintingResources;
use crate::surfaces::gpu_composition::{GpuComposition, GpuSide, rect_of_size};
use crate::surfaces::gpu_painter::{PainterCounters, Scratch};
use crate::surfaces::painter_calls::{self, Call, row_name};
use crate::surfaces::painting_surface::PaintingSurface;
use libcompositing_rust::host::FfiRasterPainter;
use libgfx_rust::IntRect;
use std::rc::Rc;

/// How many differing paints are logged.
const LOGGED_PAINT_COUNT: u64 = 40;

#[derive(Default)]
pub struct DifferentialCounters {
    compared: u64,
    identical: u64,
    within_one_level: u64,
    beyond_one_level: u64,
    /// Paints after which the scratch was not transparent.
    scratch_left_with_pixels: u64,
}

impl DifferentialCounters {
    pub fn to_json(&self) -> String {
        format!(
            "{{\"compared\":{},\"identical\":{},\"within_one_level\":{},\"beyond_one_level\":{},\
             \"scratch_left_with_pixels\":{}}}",
            self.compared, self.identical, self.within_one_level, self.beyond_one_level, self.scratch_left_with_pixels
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
        })
    }

    pub fn forward(&mut self, call: Call<'_>) {
        painter_calls::forward(&self.painter, call);
    }

    pub fn note(&mut self, kind: &'static str, row: usize, rect: IntRect) {
        self.notes.push((kind, row, rect));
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
        scratch: &Scratch,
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
        let mut largest = 0u8;
        let mut differing = 0u64;
        let mut first = None;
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
                differing += 1;
                largest = largest.max(difference);
                let point = IntRect::new(x as i32, y as i32, 1, 1);
                bounds = bounds.united(point);
                if difference > 1 && first.is_none() {
                    first = Some((x, y, [a[0], a[1], a[2], a[3]], [b[0], b[1], b[2], b[3]]));
                }
            }
        }

        let scratch_left_with_pixels = composition
            .memory_pixels(&scratch.surface, false)
            .is_some_and(|(pixels, _)| pixels.iter().any(|byte| *byte != 0));

        let mut totals = composition.differential_counters();
        totals.compared += 1;
        totals.scratch_left_with_pixels += u64::from(scratch_left_with_pixels);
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
             level at ({}, {}): GPU {:?} Skia {:?} (BGRA); the GPU drew there, last first:{}; paint: {}",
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
            counters.to_json()
        );
    }
}
