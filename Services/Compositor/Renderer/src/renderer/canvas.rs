/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a draw list does for the draws that a 2D canvas adds to those of a page: fills with a pattern, and draws that
//! are composited as a layer.

use super::{Batches, RareInstance, RareSource};
use crate::blend::{Output, Program};
use crate::clip;
use crate::coverage::Coverage;
use crate::draw::{AlphaType, BlendMode, Color, Draw, Filter, IntRect, Paint, Pattern, Rect, Transform};
use crate::instance::{self, Fitted, Instance, QuadInstance, QuadKind};
use crate::shadow::Edges;

/// The flags of a pattern in the data texture. pattern.wgsl has the same values.
const PATTERN_BILINEAR: u32 = 1;
const PATTERN_REPEAT_X: u32 = 2;
const PATTERN_REPEAT_Y: u32 = 4;
const PATTERN_ALPHA_SHIFT: u32 = 3;

/// The texels of a pattern in the data texture.
const PATTERN_TEXELS: usize = 2;

impl<'a> Batches<'a> {
    /// The paint of a pattern: the opacity as the color of the instance, and the first texel of the data of the
    /// pattern plus 1 with `instance::PATTERN_PAINT`. The data of a pattern is added once for each list. Returns None
    /// if nothing is drawn.
    #[inline(never)]
    pub(super) fn pattern_paint(&mut self, pattern: &'a Pattern<'a>, opacity: f32) -> Option<([f32; 4], u32)> {
        let source = self.plain_source(pattern.texture)?;
        // The fills load the texels of the image through a bind group of the layout of quads. Only the images of
        // patterns need one, so the first list that fills with a texture makes it.
        let image = &pattern.texture;
        if image.mask_bind_group.is_none() {
            image.state.pattern_bind_group.get_or_init(|| {
                super::create_quad_bind_group(&self.device, &self.quad_bind_group_layout, &image.texture)
            });
        }
        let key = std::ptr::from_ref(pattern).addr();
        let header = match self.gradient_headers.get(&key) {
            Some(header) => *header,
            None => {
                let [row_x, row_y] = to_texels(pattern)?;
                if self.gradient_texels.len() + PATTERN_TEXELS > self.gradient_capacity {
                    self.dropped_draws += 1;
                    return None;
                }
                let alpha = match source.alpha {
                    AlphaType::Premultiplied => 0,
                    AlphaType::Unpremultiplied => 1,
                    AlphaType::Opaque => 2,
                };
                let flags = if pattern.filter == Filter::Nearest {
                    0
                } else {
                    PATTERN_BILINEAR
                } | if pattern.repeat_x { PATTERN_REPEAT_X } else { 0 }
                    | if pattern.repeat_y { PATTERN_REPEAT_Y } else { 0 }
                    | alpha << PATTERN_ALPHA_SHIFT;
                let header = self.gradient_texels.len() as u32;
                self.gradient_texels.push([row_x[0], row_x[1], row_x[2], flags as f32]);
                self.gradient_texels.push([row_y[0], row_y[1], row_y[2], 0.0]);
                self.gradient_headers.insert(key, header);
                header
            }
        };
        self.pattern = Some(pattern.texture);
        Some((
            [super::clamped_opacity(opacity); 4],
            (header + 1) | instance::PATTERN_PAINT,
        ))
    }

    /// Adds a fill whose paint is a pattern, which `pattern_paint()` returned for it, to the pipelines of patterns.
    pub(super) fn push_pattern_fill(
        &mut self,
        fitted: &Fitted<Instance>,
        blend_mode: BlendMode,
        bounds: impl FnOnce() -> Option<Edges>,
    ) {
        let Some(texture) = self.pattern else {
            return;
        };
        let route = if blend_mode == BlendMode::SourceOver {
            Some((Output::SourceOver, None))
        } else {
            self.rare_output(blend_mode, bounds)
        };
        if let Some((output, header)) = route {
            let instance = RareInstance::Shape(&fitted.instance);
            let source = RareSource::Pattern(texture);
            self.push_rare(
                Program::PatternFill,
                output,
                source,
                header,
                instance,
                fitted.needs_scissor,
            );
        }
    }
}

impl<'a> Batches<'a> {
    /// Adds a draw that is composited as a layer, see `Draw::Layered`.
    pub(super) fn add_layered(&mut self, draw: &Draw<'a>) {
        let Some(mode) = blend_mode_of(draw) else {
            return;
        };
        match mode {
            // The source replaces all pixels: out = source * coverage, mixed with the destination by the coverage c
            // of the clip. The erase leaves destination * (1 - c), and Plus adds source * coverage * c.
            BlendMode::Source => {
                self.erase_region();
                self.add(&with_blend_mode(draw, BlendMode::Plus));
            }
            BlendMode::SourceIn | BlendMode::SourceOut | BlendMode::DestinationIn | BlendMode::DestinationAtop => {
                match *draw {
                    Draw::FillRect {
                        rect,
                        transform,
                        paint,
                        antialias,
                        ..
                    } => self.add_layered_fill(rect, None, &transform, paint, antialias, mode),
                    Draw::FillRoundedRect {
                        rect,
                        radii,
                        transform,
                        paint,
                        ..
                    } => {
                        let radii = instance::clamped_radii(radii, rect);
                        self.add_layered_fill(rect, radii, &transform, paint, true, mode);
                    }
                    Draw::FillCoverage {
                        coverage,
                        paint,
                        opacity,
                        ..
                    } => self.add_layered_coverage(coverage, paint, opacity, mode),
                    _ => {}
                }
            }
            _ => self.add(draw),
        }
    }

    /// Makes every pixel inside the scissor rect and the clip transparent: what a layer without content leaves with
    /// the blend modes of `Draw::Layered`.
    fn erase_region(&mut self) {
        let [left, top, right, bottom] = self.space.map(|edge| edge as f32);
        self.add(&Draw::FillRect {
            rect: Rect::new(left, top, right - left, bottom - top),
            transform: Transform::IDENTITY,
            paint: Paint::Color(Color::default()),
            blend_mode: BlendMode::Clear,
            antialias: false,
        });
    }

    /// How the draws of a layer with the blend mode reach the target: with the blending of the GPU where the clip is
    /// only the scissor rect, or else through a copy of the destination, with the header of the draw. The layer changes
    /// every pixel inside the scissor rect. Returns None if the draw draws nothing.
    fn layer_route(&mut self, mode: BlendMode) -> Option<(Output, Option<u32>)> {
        if self.is_clipped() {
            let header = self.read_destination(Some(self.scissor_edges()), mode)?;
            return Some((Output::ReadsDestination, Some(header)));
        }
        let output = match mode {
            BlendMode::SourceIn => Output::LayerSourceIn,
            BlendMode::SourceOut => Output::LayerSourceOut,
            BlendMode::DestinationIn => Output::LayerDestinationIn,
            _ => Output::LayerDestinationAtop,
        };
        Some((output, None))
    }

    /// Adds a fill of a rect or a rounded rect that is composited as a layer: one quad over the scissor rect, whose
    /// shader gives the pixels around the shape a transparent source. `radii` must be clamped already.
    fn add_layered_fill(
        &mut self,
        rect: Rect,
        radii: Option<([f32; 4], [f32; 4])>,
        transform: &Transform,
        paint: Paint<'a>,
        antialias: bool,
        mode: BlendMode,
    ) {
        let region = self.scissor_edges();
        let target = self.draw_target;
        let instance = self
            .paint(paint, 1.0)
            .and_then(|paint| instance::fill_over(rect, radii, transform, paint, antialias, &target, region));
        // A fill that covers no pixel is a layer without content.
        let Some(instance) = instance else {
            self.erase_region();
            return;
        };
        let source = match self.pattern {
            Some(texture) if instance.has_pattern() => RareSource::Pattern(texture),
            _ => RareSource::Gradients,
        };
        if let Some((output, header)) = self.layer_route(mode) {
            let instance = RareInstance::Shape(&instance);
            self.push_rare(Program::LayerFill, output, source, header, instance, true);
        }
    }

    /// Adds path coverage that is composited as a layer: its quads, as `add_coverage()` adds them, and solid quads in
    /// a transparent color over the pixels of the scissor rect around them.
    fn add_layered_coverage(&mut self, coverage: &Coverage, paint: Paint<'a>, opacity: f32, mode: BlendMode) {
        let clip = coverage.clip();
        let target_rect = |x: u16, y: u16, width: u16, height: u16| {
            let x = i32::try_from(i64::from(clip.x) + i64::from(x)).ok()?;
            let y = i32::try_from(i64::from(clip.y) + i64::from(y)).ok()?;
            Some(IntRect::new(x, y, i32::from(width), i32::from(height)))
        };
        let needed: usize = coverage
            .quads()
            .filter(|quad| quad.alpha_column.is_some())
            .map(|quad| usize::from(quad.width) * 4)
            .sum();
        if needed > self.free_alpha_bytes() {
            self.dropped_draws += 1;
            return;
        }
        let Some((color, paint)) = self.paint(paint, opacity) else {
            self.erase_region();
            return;
        };
        let Some((output, header)) = self.layer_route(mode) else {
            return;
        };
        // The image of a pattern takes the place of the mask.
        let mask = self.pattern.filter(|_| paint & instance::PATTERN_PAINT != 0);
        let target = self.draw_target;
        let push = |batches: &mut Self, quad: Option<QuadInstance>, alpha_texture: Option<u32>| {
            if let Some(quad) = quad {
                let source = RareSource::Quads { alpha_texture, mask };
                batches.push_rare(
                    Program::LayerQuads,
                    output,
                    source,
                    header,
                    RareInstance::Quad(&quad),
                    false,
                );
            }
        };
        for quad in coverage.quads() {
            let Some(rect) = target_rect(quad.x, quad.y, quad.width, quad.height) else {
                continue;
            };
            let Some(inside) = self.place_in_scissor(rect) else {
                continue;
            };
            let Some(column) = quad.alpha_column else {
                let solid = QuadInstance::new(rect, QuadKind::Solid, 0, color, paint, &target, inside);
                push(self, solid, None);
                continue;
            };
            let start = column as usize * 4;
            let Some(mut bytes) = coverage.alphas().get(start..start + usize::from(quad.width) * 4) else {
                continue;
            };
            let mut x = rect.x;
            while let Some((texture, first_column, columns)) = self.append_alpha_columns(bytes) {
                let part = IntRect::new(x, rect.y, columns as i32, rect.height);
                let kind = QuadKind::AlphaColumns;
                let columns_quad = QuadInstance::new(part, kind, first_column, color, paint, &target, inside);
                push(self, columns_quad, Some(texture));
                x += columns as i32;
                bytes = &bytes[columns * 4..];
            }
        }
        // The pixels that no quad of the coverage covers hold nothing of the layer.
        let mut uncovered = Vec::new();
        clip::uncovered_rects(coverage, self.scissor_edges(), &mut uncovered);
        for rect in uncovered {
            let transparent = QuadInstance::new(rect, QuadKind::Solid, 0, [0.0; 4], 0, &target, true);
            push(self, transparent, None);
        }
    }
}

/// The blend mode of a draw that `Draw::Layered` takes.
fn blend_mode_of(draw: &Draw<'_>) -> Option<BlendMode> {
    match *draw {
        Draw::FillRect { blend_mode, .. }
        | Draw::FillRoundedRect { blend_mode, .. }
        | Draw::FillCoverage { blend_mode, .. }
        | Draw::DrawImage { blend_mode, .. }
        | Draw::DrawTexture { blend_mode, .. } => Some(blend_mode),
        _ => None,
    }
}

/// The same draw with another blend mode.
fn with_blend_mode<'a>(draw: &Draw<'a>, mode: BlendMode) -> Draw<'a> {
    let mut draw = *draw;
    match &mut draw {
        Draw::FillRect { blend_mode, .. }
        | Draw::FillRoundedRect { blend_mode, .. }
        | Draw::FillCoverage { blend_mode, .. }
        | Draw::DrawImage { blend_mode, .. }
        | Draw::DrawTexture { blend_mode, .. } => *blend_mode = mode,
        _ => {}
    }
    draw
}

/// The two rows of the map from the space where a draw fills to the texels of its pattern: the inverse of the
/// transform of the pattern. None if the transform cannot be inverted.
fn to_texels(pattern: &Pattern<'_>) -> Option<[[f32; 3]; 2]> {
    let t = pattern.transform;
    let [a, b, c, d, e, f] = [t.a, t.b, t.c, t.d, t.e, t.f].map(f64::from);
    let determinant = a * d - b * c;
    if determinant == 0.0 || !determinant.is_finite() {
        return None;
    }
    // The transform maps a texel (u, v) to x = a * u + c * v + e and y = b * u + d * v + f.
    let rows = [
        [d / determinant, -c / determinant, (c * f - d * e) / determinant],
        [-b / determinant, a / determinant, (b * e - a * f) / determinant],
    ];
    rows.iter()
        .flatten()
        .all(|value| value.is_finite())
        .then(|| rows.map(|row| row.map(|value| value as f32)))
}
