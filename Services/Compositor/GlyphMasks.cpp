/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/BitCast.h>
#include <AK/Math.h>
#include <AK/StdLibExtras.h>
#include <AK/Vector.h>
#include <Compositor/DisplayListRasterCache.h>
#include <Compositor/GlyphMasks.h>
#include <Compositor/SkiaUtils.h>
#include <LibGfx/Font/Font.h>
#include <LibGfx/Rect.h>

#include <core/SkCanvas.h>
#include <core/SkColorSpace.h>
#include <core/SkFont.h>
#include <core/SkFontMetrics.h>
#include <core/SkSurface.h>
#include <core/SkSurfaceProps.h>
#include <core/SkTextBlob.h>
#include <core/SkTypeface.h>

namespace Compositor {

// Skia draws the glyphs of text larger than this on the device as paths, and smaller text from masks. Skia switches at
// 256 pixels; the margin keeps clear of how it measures the size.
static constexpr float largest_text_size_drawn_from_masks = 255;

// A glyph mask larger than this on a side is not made.
static constexpr int largest_mask_side = 2048;

static bool typeface_has_color_glyphs(SkTypeface const& typeface)
{
    for (auto tag : { SkSetFourByteTag('C', 'O', 'L', 'R'), SkSetFourByteTag('C', 'B', 'D', 'T'), SkSetFourByteTag('s', 'b', 'i', 'x'), SkSetFourByteTag('S', 'V', 'G', ' ') }) {
        if (typeface.getTableSize(tag) > 0)
            return true;
    }
    return false;
}

RustFFI::FfiGlyphRunFont describe_glyph_run_font(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, SkSurfaceProps const& properties)
{
    RustFFI::FfiGlyphRunFont result {};
    result.ascent = font.pixel_metrics().ascent;
    // NB: A painter of the GPU never draws LCD text, see GpuComposition::paint().
    auto sk_font = glyph_run_skia_font(font, run.scale, run.font_smoothing, false);
    if (!sk_font.has_value()) {
        result.drawing = RustFFI::GlyphRunDrawing::Nothing;
        return result;
    }
    if (sk_font->getEdging() == SkFont::Edging::kSubpixelAntiAlias) {
        result.drawing = RustFFI::GlyphRunDrawing::SubpixelAntialiasing;
        return result;
    }
    // NB: How Skia places glyphs was measured with subpixel positions along x and the baseline snapped along y.
    if (!sk_font->isSubpixel() || !sk_font->isBaselineSnap()) {
        result.drawing = RustFFI::GlyphRunDrawing::UnmeasuredPlacement;
        return result;
    }
    auto const& typeface = *sk_font->getTypeface();
    if (typeface_has_color_glyphs(typeface)) {
        result.drawing = RustFFI::GlyphRunDrawing::ColorGlyphs;
        return result;
    }
    bool is_upright = run.matrix_skew_x == 0 && run.matrix_skew_y == 0 && run.matrix_scale_x > 0 && run.matrix_scale_y > 0;
#if defined(AK_OS_MACOS) || defined(AK_OS_WINDOWS)
    // NB: How Skia places glyphs under a matrix that turns, skews or flips was only measured with FreeType.
    if (!is_upright) {
        result.drawing = RustFFI::GlyphRunDrawing::UnmeasuredPlacement;
        return result;
    }
#endif
    // The longest that the matrix makes a unit of the font: the largest singular value of its linear part, with the
    // horizontal scale of the font.
    auto a = run.matrix_scale_x * sk_font->getScaleX();
    auto b = run.matrix_skew_y * sk_font->getScaleX();
    auto c = run.matrix_skew_x;
    auto d = run.matrix_scale_y;
    auto sum_of_squares = a * a + b * b + c * c + d * d;
    auto determinant = a * d - b * c;
    auto largest_scale = is_upright
        ? max(a, d)
        : AK::sqrt((sum_of_squares + AK::sqrt(max(0.0f, sum_of_squares * sum_of_squares - 4 * determinant * determinant))) / 2);
    if (sk_font->getSize() * largest_scale * (1 + AK::abs(sk_font->getSkewX())) > largest_text_size_drawn_from_masks) {
        result.drawing = RustFFI::GlyphRunDrawing::Paths;
        return result;
    }
    result.drawing = RustFFI::GlyphRunDrawing::Masks;
#if defined(AK_OS_MACOS) || defined(AK_OS_WINDOWS)
    // NB: Only the masks of FreeType were measured to depend on the luminance class of the color alone.
    result.masks_follow_luminance = false;
#else
    result.masks_follow_luminance = true;
#endif
    auto flags = static_cast<u32>(sk_font->getEdging())
        | static_cast<u32>(sk_font->getHinting()) << 2
        | static_cast<u32>(sk_font->isEmbolden()) << 4
        | static_cast<u32>(sk_font->isSubpixel()) << 5
        | static_cast<u32>(sk_font->isForceAutoHinting()) << 6
        | static_cast<u32>(sk_font->isLinearMetrics()) << 7
        | static_cast<u32>(sk_font->isBaselineSnap()) << 8
        | static_cast<u32>(sk_font->isEmbeddedBitmaps()) << 9
        | static_cast<u32>(result.masks_follow_luminance) << 10;
    u32 const strike[] = {
        typeface.uniqueID(),
        bit_cast<u32>(sk_font->getSize()),
        bit_cast<u32>(sk_font->getScaleX()),
        bit_cast<u32>(sk_font->getSkewX()),
        flags,
        bit_cast<u32>(run.matrix_scale_x),
        bit_cast<u32>(run.matrix_scale_y),
        bit_cast<u32>(properties.textContrast()),
        bit_cast<u32>(properties.textGamma()),
        properties.flags(),
        static_cast<u32>(properties.pixelGeometry()),
        bit_cast<u32>(run.matrix_skew_x),
        bit_cast<u32>(run.matrix_skew_y),
    };
    static_assert(sizeof(strike) == sizeof(result.strike));
    for (size_t i = 0; i < array_size(strike); ++i)
        result.strike[i] = strike[i];
    return result;
}

void make_glyph_masks(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, SkSurfaceProps const& properties, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, void* receiver, GlyphMaskReceiver receive)
{
    auto const no_mask = Gfx::IntRect { 0, 0, -1, -1 };
    auto sk_font = glyph_run_skia_font(font, run.scale, run.font_smoothing, false);
    if (!sk_font.has_value()) {
        for (size_t i = 0; i < requests.size(); ++i)
            receive(receiver, i, no_mask, {});
        return;
    }

    // The surface around a glyph spans its bounds, the bounds of all glyphs of the font where they are sane, and a
    // margin, as the bounds can be off by a few pixels after hinting. A glyph that touches an edge is drawn again with a
    // larger margin.
    SkFontMetrics metrics;
    sk_font->getMetrics(&metrics);
    auto font_bounds = SkRect::MakeLTRB(metrics.fXMin, metrics.fTop, metrics.fXMax, metrics.fBottom);
    auto largest_font_bounds = 4 * sk_font->getSize();
    if ((metrics.fFlags & SkFontMetrics::kBoundsInvalid_Flag) != 0 || !font_bounds.isFinite() || font_bounds.width() > largest_font_bounds || font_bounds.height() > largest_font_bounds)
        font_bounds = SkRect::MakeEmpty();
    auto device_matrix = SkMatrix::MakeAll(run.matrix_scale_x, run.matrix_skew_x, 0, run.matrix_skew_y, run.matrix_scale_y, 0, 0, 0, 1);

    SkPaint paint;
    paint.setColor(Gfx::to_skia_color(color.with_alpha(255)));
    Vector<u32> pixels;
    Vector<u8> mask;
    for (size_t i = 0; i < requests.size(); ++i) {
        SkGlyphID glyph = requests[i].glyph_id;
        SkRect glyph_bounds;
        sk_font->getBounds({ &glyph, 1 }, { &glyph_bounds, 1 }, nullptr);
        glyph_bounds.join(font_bounds);
        auto bounds = device_matrix.mapRect(glyph_bounds).roundOut();
        SkTextBlobBuilder builder;
        auto const& blob_run = builder.allocRunPos(*sk_font, 1);
        blob_run.glyphs[0] = glyph;
        blob_run.pos[0] = 0;
        blob_run.pos[1] = 0;
        auto blob = builder.make();

        auto made = no_mask;
        for (int margin = 4; margin <= 256; margin *= 4) {
            // The glyph is placed at the pixel (origin_x, origin_y) of the surface.
            auto origin_x = margin - bounds.left();
            auto origin_y = margin - bounds.top();
            auto width = bounds.width() + 2 * margin;
            auto height = bounds.height() + 2 * margin;
            if (!blob || width > largest_mask_side + 2 * margin || height > largest_mask_side + 2 * margin)
                break;
            pixels.resize(static_cast<size_t>(width) * height);
            auto info = SkImageInfo::Make(width, height, kBGRA_8888_SkColorType, kPremul_SkAlphaType, SkColorSpace::MakeSRGB());
            auto surface = SkSurfaces::WrapPixels(info, pixels.data(), static_cast<size_t>(width) * 4, &properties);
            if (!surface)
                break;
            auto& canvas = *surface->getCanvas();
            canvas.clear(SK_ColorTRANSPARENT);
            // A glyph at (0, 0) of the blob lands at the translation, so at the requested quarters of a pixel exactly.
            auto x = origin_x + requests[i].subpixel_x * 0.25f;
            auto y = origin_y + requests[i].subpixel_y * 0.25f;
            canvas.setMatrix(SkMatrix::MakeAll(run.matrix_scale_x, run.matrix_skew_x, x, run.matrix_skew_y, run.matrix_scale_y, y, 0, 0, 1));
            canvas.drawTextBlob(blob, 0, 0, paint);

            int left = width, top = height, right = -1, bottom = -1;
            for (int y = 0; y < height; ++y) {
                for (int x = 0; x < width; ++x) {
                    if ((pixels[y * width + x] >> 24) == 0)
                        continue;
                    left = min(left, x);
                    right = max(right, x);
                    top = min(top, y);
                    bottom = max(bottom, y);
                }
            }
            if (right < 0) {
                made = {};
                break;
            }
            if (left == 0 || top == 0 || right == width - 1 || bottom == height - 1)
                continue;
            made = { left - origin_x, top - origin_y, right - left + 1, bottom - top + 1 };
            mask.resize(static_cast<size_t>(made.width()) * made.height());
            for (int y = 0; y < made.height(); ++y) {
                for (int x = 0; x < made.width(); ++x)
                    mask[y * made.width() + x] = pixels[(top + y) * width + left + x] >> 24;
            }
            break;
        }
        if (made.width() <= 0)
            receive(receiver, i, made, {});
        else
            receive(receiver, i, made, mask.span());
    }
}

}
