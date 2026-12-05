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

// Why CoreText does not make the mask of a glyph, which Skia then makes.
enum class CoreTextMaskFallback : u8 {
    // The typeface has no font data, and is not a font that CoreText gives.
    NoFont,
    // CoreText does not load the face, or its variations.
    FaceNotLoaded,
    // A run of glyphs in color under a matrix that turns, skews or flips, for which the painter asks no masks.
    ColorGlyphsTransformed,
    Count,
};

struct CoreTextLeftOver {
    size_t request_index { 0 };
    CoreTextMaskFallback reason { CoreTextMaskFallback::NoFont };
};

// Whether CoreGraphics smooths the glyphs of runs with this font smoothing: all but antialiased text, as the text drawn
// before did.
bool core_text_smooths_glyphs(u8 font_smoothing);

// The class of a color that the coverage of a mask depends on: where CoreGraphics smooths the glyphs, one of 4 that the
// top 2 bits of each channel give, else one of the 8 luminance classes of the glyph cache of the Rust core.
unsigned core_text_color_class(Gfx::Color, bool smooths_glyphs);

// Makes the masks of the requests with CoreText, as make_glyph_masks() hands them to the receiver: CoreGraphics draws each
// glyph alone in black, with the size, the synthesis and the matrix of the run, at the quarters of a pixel of the
// request, with font smoothing where core_text_smooths_glyphs() says, and without antialiasing for runs that ask for
// none. The coverage is then adjusted for the class of the color. Appends the requests that it does not make to
// `left_over`. The GPU painter calls this on one thread only.
void make_glyph_masks_with_core_text(Gfx::Font const&, RustFFI::FfiGlyphRun const&, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver, Vector<CoreTextLeftOver>& left_over);

// As make_glyph_masks_with_core_text(), for fonts with glyphs in color, as emoji: each mask holds the glyph in its own
// colors as premultiplied BGRA, and the glyphs that are not in color take the color of the run. A synthetic bold does not
// change such glyphs, and a synthetic oblique skews them, as Skia was measured to draw them.
void make_color_glyph_masks_with_core_text(Gfx::Font const&, RustFFI::FfiGlyphRun const&, Gfx::Color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest>, void* receiver, GlyphMaskReceiver, Vector<CoreTextLeftOver>& left_over);

}
