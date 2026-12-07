/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Span.h>
#include <AK/Vector.h>
#include <Compositor/CompositorCoreRustFFI.h>
#include <Compositor/GlyphMasks.h>
#include <LibGfx/Forward.h>

namespace Compositor {

// Why DirectWrite does not make the mask of a glyph, which Skia then makes.
enum class DirectWriteMaskFallback : u8 {
    // The typeface has no font data of its own.
    NoFontData,
    // DirectWrite does not load the face or its variations, or FreeType, which renders a synthetic bold and glyphs in
    // color, does not start.
    FaceNotLoaded,
    // DirectWrite does not render the glyph.
    GlyphNotRendered,
    // A run of glyphs in color under a matrix that turns, skews or flips, for which the painter asks no masks.
    ColorGlyphsTransformed,
    // A glyph in color that is a bitmap of a CBDT or sbix strike.
    ColorBitmaps,
    Count,
};

struct DirectWriteLeftOver {
    size_t request_index { 0 };
    DirectWriteMaskFallback reason { DirectWriteMaskFallback::GlyphNotRendered };
};

// Makes the masks of the requests with DirectWrite, as make_glyph_masks() hands them to the receiver: the grayscale
// coverage of each glyph alone, from the font data of the typeface with the variations that shaping uses, at the size
// and under the matrix of the run, with the oblique of the font, at the quarters of a pixel of the request. The
// coverage is then adjusted for the luminance class of the color, see default_text_coverage. A synthetic bold grows the
// outline of each glyph that HarfBuzz gives by the share of its size that the other platforms grow it by, and FreeType
// renders the outline without hinting. Appends the requests that it does not make to `left_over`. The GPU painter
// calls this on one thread only, which keeps the objects of DirectWrite.
void make_glyph_masks_with_direct_write(Gfx::Font const&, RustFFI::FfiGlyphRun const&, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver, Vector<DirectWriteLeftOver>& left_over);

// As make_glyph_masks_with_direct_write(), for fonts with glyphs in color, as emoji: each mask holds the glyph in its
// own colors as premultiplied BGRA. A glyph with a paint graph in the COLR table is painted on the CPU, see
// GlyphMasksColr.h, as on Linux, and a glyph that is no bitmap is its outline in the color of the run. A synthetic
// oblique skews the glyphs, and a synthetic bold does not change them. Only runs under an upright matrix get masks.
void make_color_glyph_masks_with_direct_write(Gfx::Font const&, RustFFI::FfiGlyphRun const&, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver, Vector<DirectWriteLeftOver>& left_over);

}
