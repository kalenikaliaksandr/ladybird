/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The coverage of quads of whole target pixels: the quads of path coverage and the regions of mask atlases. The
// renderer puts this file into the modules of quads.wgsl and primitives.wgsl, which declare alpha_texture and
// mask_texture.

// The kinds of quads. They must match QuadKind in instance.rs.
const SOLID: u32 = 0u;
// The coverage of pixel (x + i, y + j) is byte (source + i) * 4 + j of the alpha texture.
const ALPHA_COLUMNS: u32 = 1u;
// The coverage of pixel (x + i, y + j) is texel (source_x + i, source_y + j) of the mask texture.
const MASK: u32 = 2u;
// Kind 3 is an LCD mask, see lcd_quads.wgsl.
// Pixel (x + i, y + j) gets the premultiplied texel (source_x + i, source_y + j) of the mask texture times the alpha of
// the color: a color glyph.
const COLOR_MASK: u32 = 4u;

// The alpha texture is 2^11 = 2048 texels wide, as ALPHA_TEXTURE_WIDTH in renderer.rs.
const ALPHA_WIDTH_BITS: u32 = 11u;

// The coverage of the pixel at `offset` from the top-left corner of a quad that is not solid. `source` is the first
// column of the quad in the alpha texture, or the texel of its top-left corner in the mask texture.
fn whole_pixel_coverage(kind: u32, offset: vec2<u32>, source: vec2<u32>) -> f32 {
    if kind == ALPHA_COLUMNS {
        let index = (source.x + offset.x) * 4u + offset.y;
        let width_mask = (1u << ALPHA_WIDTH_BITS) - 1u;
        return textureLoad(alpha_texture, vec2<u32>(index & width_mask, index >> ALPHA_WIDTH_BITS), 0).r;
    }
    return textureLoad(mask_texture, source + offset, 0).r;
}
