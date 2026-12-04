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

// Why FreeType does not make the mask of a glyph, which Skia then makes.
enum class FreeTypeMaskFallback : u8 {
    // The typeface has no font data of its own.
    NoFontData,
    // FreeType does not load the face, or its variations.
    FaceNotLoaded,
    // The face has no outlines, as a font of bitmaps only.
    NotScalable,
    // The glyph does not load, or has no outline.
    GlyphNotLoaded,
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

// The luminance class of a color, which masks depend on: the top 3 bits of each channel, widened back to 8 bits,
// weighted as the luminance of Rec. 709, and the top 3 bits of that, as the glyph cache of the Rust core keys masks.
unsigned luminance_class_of(Gfx::Color);

// Makes the masks of the requests with FreeType, as make_glyph_masks() hands them to the receiver: the coverage of the
// outline of each glyph under the scale of the run, the matrix of the run and the synthesis of the font, at the
// quarters of a pixel of the request, adjusted for the luminance class of the color. Appends the requests that it does
// not make to `left_over`. The GPU painter calls this on one thread only.
void make_glyph_masks_with_freetype(Gfx::Font const&, RustFFI::FfiGlyphRun const&, FreeTypeMaskSettings, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver, Vector<FreeTypeLeftOver>& left_over);

// As make_glyph_masks_with_freetype(), but each mask has three bytes per pixel: the coverage of the red, the green and
// the blue part of the pixel, for parts in the order given. The coverage of each part is adjusted by the top 3 bits of
// the channel of the color, and kept to the steps of LCD text for the alpha of the color. FreeType filters the coverage
// with the LCD filter of fontconfig where its build has LCD filters; otherwise it renders each part from the outline at
// its place.
void make_lcd_glyph_masks_with_freetype(Gfx::Font const&, RustFFI::FfiGlyphRun const&, FreeTypeMaskSettings, Gfx::FontSubpixelOrder, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver, Vector<FreeTypeLeftOver>& left_over);

}
