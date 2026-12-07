/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Vector.h>
#include <LibGfx/AffineTransform.h>
#include <LibGfx/Color.h>
#include <LibGfx/Size.h>

#include <ft2build.h>
#include FT_FREETYPE_H

struct hb_font_t;

namespace Compositor {

// Whether the glyph has a paint graph in the COLR table of the font, of version 0 or 1.
bool has_colr_glyph(hb_font_t*, u32 glyph_id);

// Paints a glyph on the CPU into premultiplied BGRA pixels of the size, row by row: the paint graph of the glyph in the
// COLR table where it has one, as HarfBuzz walks it, and else the outline of the glyph in the foreground color. The
// matrix maps font units, with y up, to the pixels, with y down. FreeType renders the coverage of the outlines and clip
// rectangles. The palette is the default one. Answers false where the glyph goes past a bound of the painter, as one
// with too many stops in a color line, and then the pixels are not the glyph.
bool paint_color_glyph(FT_Library, hb_font_t*, u32 glyph_id, Gfx::AffineTransform const&, Gfx::Color foreground, Gfx::IntSize, Vector<u8>& bgra);

}
