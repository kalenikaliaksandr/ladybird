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
#include <LibGfx/Font/GlobalFontConfig.h>
#include <LibGfx/Forward.h>

namespace Compositor {

// Why FreeType does not make the mask of a glyph. On Linux, the glyph then draws nothing; on macOS, Skia makes its mask.
enum class FreeTypeMaskFallback : u8 {
    // The typeface has no font data of its own.
    NoFontData,
    // FreeType does not load the face, or its variations.
    FaceNotLoaded,
    // The glyph does not load, or has no outline or bitmap.
    GlyphNotLoaded,
    // A run of glyphs in color under a matrix that turns, skews or flips, for which the painter asks no masks.
    ColorGlyphsTransformed,
    Count,
};

struct FreeTypeMaskSettings {
    Gfx::FontHintingStyle hinting_style { Gfx::FontHintingStyle::Normal };
    bool force_autohinting { false };
    // Coverage is adjusted for the fixed text settings of tests, else for the text contrast and gamma of Linux.
    bool for_tests { false };
};

struct FreeTypeLeftOver {
    size_t request_index { 0 };
    FreeTypeMaskFallback reason { FreeTypeMaskFallback::GlyphNotLoaded };
};

// Makes the masks of the requests with FreeType, as make_glyph_masks() hands them to the receiver: the coverage of the
// outline of each glyph under the scale of the run, the matrix of the run and the synthesis of the font, at the
// quarters of a pixel of the request, adjusted for the luminance class of the color. A face of bitmaps only takes the
// bitmaps of the strike that suits the size best, resampled to the size, and a synthetic bold grows them by a pixel of
// the strike. Appends the requests that it does not make to `left_over`, and answers whether the face has bitmaps only.
// The GPU painter calls this on one thread only.
bool make_glyph_masks_with_freetype(Gfx::Font const&, RustFFI::FfiGlyphRun const&, FreeTypeMaskSettings, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver, Vector<FreeTypeLeftOver>& left_over);

// As make_glyph_masks_with_freetype(), but each mask has three bytes per pixel: the coverage of the red, the green and
// the blue part of the pixel, for parts in the order given. The coverage of each part is adjusted by the top 3 bits of
// the channel of the color, and kept to the steps of LCD text for the alpha of the color. FreeType filters the coverage
// with the LCD filter of fontconfig where its build has LCD filters; otherwise it renders each part from the outline at
// its place. A face of bitmaps only gets masks of one byte per pixel.
bool make_lcd_glyph_masks_with_freetype(Gfx::Font const&, RustFFI::FfiGlyphRun const&, FreeTypeMaskSettings, Gfx::FontSubpixelOrder, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver, Vector<FreeTypeLeftOver>& left_over);

// Makes the masks of a run of a font with glyphs in color, as make_glyph_masks() hands them to the receiver: each mask
// holds the glyph in its own colors as premultiplied BGRA. A glyph with a paint graph in the COLR table is painted on
// the CPU, see GlyphMasksColr.h. A glyph with a bitmap in a CBDT or sbix strike takes the bitmap of the strike that
// suits the size best, scaled as for a face of bitmaps only. Other glyphs, as those of an SVG table, are their outline
// in the color of the run. A synthetic oblique skews the glyphs, and a synthetic bold does not change them. Only runs
// under an upright matrix get masks.
void make_color_glyph_masks_with_freetype(Gfx::Font const&, RustFFI::FfiGlyphRun const&, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver, Vector<FreeTypeLeftOver>& left_over);

}
