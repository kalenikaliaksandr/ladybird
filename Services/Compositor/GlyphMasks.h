/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Span.h>
#include <Compositor/CompositorCoreRustFFI.h>
#include <LibGfx/Forward.h>

namespace Compositor {

// How the glyphs of a run of the font are drawn, under a canvas matrix that scales by the factors of the run and
// translates.
RustFFI::FfiGlyphRunFont describe_glyph_run_font(Gfx::Font const&, RustFFI::FfiGlyphRun const&);

using GlyphMaskReceiver = void (*)(void*, size_t, Gfx::IntRect, ReadonlyBytes);

// A glyph mask larger than this on a side is not made.
constexpr int largest_mask_side = 2048;

// The luminance class of a color, which masks depend on: the top 3 bits of each channel, widened back to 8 bits,
// weighted as the luminance of Rec. 709, and the top 3 bits of that, as the glyph cache of the Rust core keys masks.
unsigned luminance_class_of(Gfx::Color);

// The coverage of a mask for each coverage that a rasterizer renders, by the luminance class of the color of the text,
// for the default text contrast and gamma of surfaces, which tests use. Dark text gets thinner and light text gets
// thicker, so that text keeps its weight where it is blended with its background in sRGB. The table was measured
// against the masks of Skia.
extern u8 const default_text_coverage[8][256];

// Makes the masks of the glyphs of such a run that is drawn from masks: the coverage of each glyph alone, in the color,
// which is opaque except for LCD masks, at a whole pixel plus the quarters of a pixel that the request asks for. On
// Linux, FreeType makes them, with HarfBuzz for glyphs in color, see GlyphMasksFreeType.h; on macOS, CoreText, see
// GlyphMasksCoreText.h; elsewhere, Skia draws each glyph alone. The coverage goes to the receiver, see
// `make_glyph_masks` of `FfiRasterHost`.
void make_glyph_masks(Gfx::Font const&, RustFFI::FfiGlyphRun const&, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver);

// Logs the totals of the masks made since they were last logged, before the process ends.
void log_glyph_mask_totals_before_exit();

}
