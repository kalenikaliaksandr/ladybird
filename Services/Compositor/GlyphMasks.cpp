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
#include <Compositor/FontSkia.h>
#include <Compositor/GlyphMasks.h>
#include <Compositor/SkiaUtils.h>
#include <LibGfx/Font/Font.h>
#include <LibGfx/Rect.h>

#if (defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)) || defined(AK_OS_MACOS) || defined(AK_OS_WINDOWS)
#    include <AK/Array.h>
#    include <AK/ByteString.h>
#    include <AK/HashMap.h>
#    include <AK/NeverDestroyed.h>
#    include <AK/StringBuilder.h>
#    include <AK/Time.h>
#    include <LibCore/Environment.h>
#    include <LibCore/File.h>
#    include <LibCore/Timer.h>
#endif

#if defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)
#    include <Compositor/GlyphMasksFreeType.h>
#    include <LibGfx/Font/FontTable.h>
#    include <LibGfx/Font/GlobalFontConfig.h>
#elif defined(AK_OS_MACOS)
#    include <Compositor/GlyphMasksCoreText.h>
#    include <Compositor/GlyphMasksFreeType.h>
#    include <LibCompositing/DisplayList/DisplayListResources.h>
#elif defined(AK_OS_WINDOWS)
#    include <Compositor/GlyphMasksDirectWrite.h>
#    include <LibGfx/Font/FontTable.h>
#endif

#include <core/SkCanvas.h>
#include <core/SkColorSpace.h>
#include <core/SkFont.h>
#include <core/SkFontMetrics.h>
#include <core/SkSurface.h>
#include <core/SkSurfaceProps.h>
#include <core/SkTextBlob.h>

namespace Compositor {

// Skia draws the glyphs of text larger than this on the device as paths, and smaller text from masks. Skia switches at
// 256 pixels; the margin keeps clear of how it measures the size.
static constexpr float largest_text_size_drawn_from_masks = 255;

#if (defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)) || defined(AK_OS_MACOS)
static bool freetype_makes_masks();
static FreeTypeMaskSettings freetype_settings_of_run(Gfx::Font const&, RustFFI::FfiGlyphRun const&);
#elif defined(AK_OS_WINDOWS)
static bool direct_write_makes_masks();
#endif

// The font that the glyphs of the run are drawn with: as the Skia player of a page sets it up, or for the text of a 2D
// canvas, as Canvas2DCommandPlayer does: without hinting and without a snap to the baseline.
static Optional<SkFont> skia_font_of_run(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run)
{
    if (!run.canvas_text)
        return glyph_run_skia_font(font, run.scale, run.font_smoothing, false);
    if (font.is_invisible())
        return {};
    auto sk_font = skia_font(font, 1);
    if (!sk_font.has_value())
        return {};
    sk_font->setHinting(SkFontHinting::kNone);
    sk_font->setForceAutoHinting(false);
    sk_font->setBaselineSnap(false);
    return sk_font;
}

RustFFI::FfiGlyphRunFont describe_glyph_run_font(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run)
{
    RustFFI::FfiGlyphRunFont result {};
    result.ascent = font.pixel_metrics().ascent;
    // NB: A typeface without font data of its own is drawn only where CoreText gives it.
    auto const& typeface = font.typeface();
    if (font.is_invisible() || (!typeface.font_data_backing() && !typeface.is_core_text())) {
        result.drawing = RustFFI::GlyphRunDrawing::Nothing;
        return result;
    }
#if defined(AK_OS_MACOS)
    // NB: Text with this font smoothing is LCD text, of which CoreText makes no masks.
    if (!run.canvas_text && static_cast<Compositing::FontSmoothing>(run.font_smoothing) == Compositing::FontSmoothing::SubpixelAntialiased) {
        result.drawing = RustFFI::GlyphRunDrawing::SubpixelAntialiasing;
        return result;
    }
#endif
    bool has_color_glyphs = font_has_color_glyphs(font);
    // NB: Only FreeType makes LCD masks, and not for fonts with glyphs in color. Where it does not, the run draws gray
    //     coverage.
    [[maybe_unused]] bool draws_lcd_text = false;
#if defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)
    draws_lcd_text = run.lcd && !has_color_glyphs && freetype_makes_masks() && font_draws_lcd_text(font, run.scale);
#endif
    bool is_upright = run.matrix_skew_x == 0 && run.matrix_skew_y == 0 && run.matrix_scale_x > 0 && run.matrix_scale_y > 0;
    // NB: Masks in color are drawn at whole pixels of an upright matrix only.
    if (has_color_glyphs && !is_upright) {
        result.drawing = RustFFI::GlyphRunDrawing::ColorGlyphs;
        return result;
    }
#if defined(AK_OS_WINDOWS)
    // NB: How Skia places glyphs under a matrix that turns, skews or flips was only measured on Linux and macOS, so such
    //     runs are drawn from masks only where DirectWrite makes them.
    if (!is_upright && !direct_write_makes_masks()) {
        result.drawing = RustFFI::GlyphRunDrawing::UnmeasuredPlacement;
        return result;
    }
#endif
    auto size = font.pixel_size() * run.scale;
    // NB: The y axis runs down, so a slant that tips the tops of the glyphs toward the end of the line is a negative
    //     skew.
    auto synthesis = font.synthesis();
    auto skew = synthesis.oblique_angle != 0 ? -AK::tan(AK::to_radians(synthesis.oblique_angle)) : 0.0f;
    // The longest that the matrix makes a unit of the font: the largest singular value of its linear part.
    auto a = run.matrix_scale_x;
    auto b = run.matrix_skew_y;
    auto c = run.matrix_skew_x;
    auto d = run.matrix_scale_y;
    auto sum_of_squares = a * a + b * b + c * c + d * d;
    auto determinant = a * d - b * c;
    auto largest_scale = is_upright
        ? max(a, d)
        : AK::sqrt((sum_of_squares + AK::sqrt(max(0.0f, sum_of_squares * sum_of_squares - 4 * determinant * determinant))) / 2);
    if (size * largest_scale * (1 + AK::abs(skew)) > largest_text_size_drawn_from_masks) {
        result.drawing = RustFFI::GlyphRunDrawing::Paths;
        return result;
    }
    result.drawing = RustFFI::GlyphRunDrawing::Masks;
    if (draws_lcd_text)
        result.mask_format = RustFFI::GlyphMaskFormat::Lcd;
#if defined(AK_OS_MACOS)
    // NB: The masks of CoreText depend on a class of the color, see core_text_color_class(), and so do those that Skia
    //     draws with CoreText. Those that FreeType makes for the fonts of fontconfig depend on the luminance class, as
    //     on Linux. Those that Skia draws with FreeType on macOS were not measured.
    if (font_rasterizer() == FontRasterizer::Platform)
        result.mask_color_key = core_text_smooths_glyphs(run.font_smoothing) ? RustFFI::GlyphMaskColorKey::TopTwoBitsOfChannels : RustFFI::GlyphMaskColorKey::Luminance;
    else
        result.mask_color_key = freetype_makes_masks() ? RustFFI::GlyphMaskColorKey::Luminance : RustFFI::GlyphMaskColorKey::Rgb;
#elif defined(AK_OS_WINDOWS)
    // NB: The masks of DirectWrite depend on the luminance class of the color. Those that Skia draws were not measured
    //     to depend on a class of the color alone.
    result.mask_color_key = direct_write_makes_masks() ? RustFFI::GlyphMaskColorKey::Luminance : RustFFI::GlyphMaskColorKey::Rgb;
#else
    result.mask_color_key = RustFFI::GlyphMaskColorKey::Luminance;
#endif
    // The masks are in color, see make_glyph_masks(). The glyphs that are not in color take the color of the run.
    if (has_color_glyphs) {
        result.mask_format = RustFFI::GlyphMaskFormat::Color;
        result.mask_color_key = RustFFI::GlyphMaskColorKey::Rgb;
    }
    // NB: The text settings of the surfaces and the order of the parts of LCD pixels are the same for all runs.
    auto flags = static_cast<u32>(draws_lcd_text)
        | static_cast<u32>(synthesis.bold) << 1
        | static_cast<u32>(run.canvas_text) << 2
        | static_cast<u32>(to_underlying(result.mask_color_key)) << 3;
#if defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)
    auto settings = freetype_settings_of_run(font, run);
    flags |= static_cast<u32>(to_underlying(settings.hinting_style)) << 5 | static_cast<u32>(settings.force_autohinting) << 7;
#elif defined(AK_OS_MACOS)
    flags |= static_cast<u32>(run.font_smoothing) << 5;
#endif
    // A font with variations is a face of its own.
    auto face_id = typeface.id();
    auto variations_id = font.variation_settings().is_empty() ? 0 : font.id();
    u32 const strike[] = {
        static_cast<u32>(face_id),
        static_cast<u32>(face_id >> 32),
        static_cast<u32>(variations_id),
        static_cast<u32>(variations_id >> 32),
        bit_cast<u32>(size),
        bit_cast<u32>(skew),
        flags,
        bit_cast<u32>(run.matrix_scale_x),
        bit_cast<u32>(run.matrix_scale_y),
        bit_cast<u32>(run.matrix_skew_x),
        bit_cast<u32>(run.matrix_skew_y),
    };
    static_assert(sizeof(strike) == sizeof(result.strike));
    for (size_t i = 0; i < array_size(strike); ++i)
        result.strike[i] = strike[i];
    return result;
}

// Makes masks of coverage, or with `in_color`, masks of premultiplied BGRA for glyphs in color.
static void make_glyph_masks_with_skia(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, void* receiver, GlyphMaskReceiver receive, bool in_color = false)
{
    auto const no_mask = Gfx::IntRect { 0, 0, -1, -1 };
    // NB: Skia makes no LCD masks, so the subpixel order of the surface does not change them.
    auto properties = skia_text_surface_properties(SkSurfaceProps::kDefault_Flag, false);
    auto sk_font = skia_font_of_run(font, run);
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
            size_t bytes_per_pixel = in_color ? 4 : 1;
            mask.resize(static_cast<size_t>(made.width()) * made.height() * bytes_per_pixel);
            for (int y = 0; y < made.height(); ++y) {
                for (int x = 0; x < made.width(); ++x) {
                    auto pixel = pixels[(top + y) * width + left + x];
                    auto* out = &mask[(static_cast<size_t>(y) * made.width() + x) * bytes_per_pixel];
                    if (in_color)
                        __builtin_memcpy(out, &pixel, 4);
                    else
                        *out = pixel >> 24;
                }
            }
            break;
        }
        if (made.width() <= 0)
            receive(receiver, i, made, {});
        else
            receive(receiver, i, made, mask.span());
    }
}

#if (defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)) || defined(AK_OS_MACOS) || defined(AK_OS_WINDOWS)
// Masks come from the producer of the platform: FreeType on Linux, CoreText on macOS, and FreeType for the fonts of
// fontconfig on macOS, which tests use, and DirectWrite on Windows, where Skia makes those of the fonts of tests. Where
// LADYBIRD_GLYPH_MASKS is "skia", they come from Skia; where it is "differential", both make each mask, the masks of
// the platform are drawn, and how they differ is logged. On Linux, where LADYBIRD_GLYPH_MASKS_LCD_DUMP_DIR names a
// directory, FreeType also makes masks of three channels for LCD text, which are compared with those of one channel,
// and the first of them are written to the directory.

namespace {

#    if defined(AK_OS_MACOS)
using PlatformMaskFallback = CoreTextMaskFallback;
// The name of the producer of the platform in the totals, and the reasons why it leaves masks to Skia.
constexpr StringView platform_producer = "core_text"sv;
constexpr Array<StringView, to_underlying(CoreTextMaskFallback::Count)> fallback_names { "no_font"sv, "face_not_loaded"sv, "color_glyphs_transformed"sv };
constexpr StringView color_classes_name = "by_color_class"sv;
#    elif defined(AK_OS_WINDOWS)
using PlatformMaskFallback = DirectWriteMaskFallback;
constexpr StringView platform_producer = "direct_write"sv;
constexpr Array<StringView, to_underlying(DirectWriteMaskFallback::Count)> fallback_names { "no_font_data"sv, "face_not_loaded"sv, "glyph_not_rendered"sv, "color_glyphs_transformed"sv, "color_bitmaps"sv };
constexpr StringView color_classes_name = "by_luminance_class"sv;
#    else
using PlatformMaskFallback = FreeTypeMaskFallback;
constexpr StringView platform_producer = "freetype"sv;
constexpr Array<StringView, to_underlying(FreeTypeMaskFallback::Count)> fallback_names { "no_font_data"sv, "face_not_loaded"sv, "glyph_not_loaded"sv, "color_glyphs_transformed"sv };
constexpr StringView color_classes_name = "by_luminance_class"sv;
#    endif

enum class MaskProducer : u8 {
    Platform,
    Skia,
    Differential,
};

MaskProducer mask_producer()
{
    static auto const producer = [] {
        auto value = Core::Environment::get("LADYBIRD_GLYPH_MASKS"sv);
        if (value == "skia"sv)
            return MaskProducer::Skia;
        if (value == "differential"sv)
            return MaskProducer::Differential;
        return MaskProducer::Platform;
    }();
    return producer;
}

// How the masks of the two producers differ.
struct MaskDifferences {
    u64 compared { 0 };
    u64 identical { 0 };
    // Masks that cover other pixels, or of which only one could be made.
    u64 placement_differs { 0 };
    u64 pixels { 0 };
    u64 pixels_differing { 0 };
    u64 sum_of_differences { 0 };
    u8 largest { 0 };

    void add(MaskDifferences const& other)
    {
        compared += other.compared;
        identical += other.identical;
        placement_differs += other.placement_differs;
        pixels += other.pixels;
        pixels_differing += other.pixels_differing;
        sum_of_differences += other.sum_of_differences;
        largest = max(largest, other.largest);
    }

    void append_json(StringBuilder& builder) const
    {
        auto mean = pixels == 0 ? 0.0 : static_cast<double>(sum_of_differences) / static_cast<double>(pixels);
        builder.appendff("{{\"compared\":{},\"identical\":{},\"placement_differs\":{},\"pixels\":{},\"pixels_differing\":{},\"sum_abs\":{},\"largest\":{},\"mean_abs\":{:.5}}}",
            compared, identical, placement_differs, pixels, pixels_differing, sum_of_differences, largest, mean);
    }
};

struct LcdCheck {
    u64 masks { 0 };
    u64 pixels { 0 };
    u64 sum_of_differences { 0 };
    u64 one_channel_ink { 0 };
    u64 three_channel_ink { 0 };
    u64 dumped { 0 };
};

struct GlyphMaskTotals {
    u64 runs { 0 };
    u64 masks_from_platform { 0 };
    u64 masks_left_to_skia[to_underlying(PlatformMaskFallback::Count)] {};
#    if defined(AK_OS_MACOS)
    // The masks that FreeType makes for the fonts of fontconfig, and those that it leaves to Skia.
    u64 masks_from_freetype { 0 };
    u64 masks_left_by_freetype { 0 };
#    elif defined(AK_OS_LINUX)
    // Of all masks, those of fonts with glyphs in color and those of faces of bitmaps only, by who made them.
    u64 color_masks_from_platform { 0 };
    u64 color_masks_left_to_skia { 0 };
    u64 bitmap_masks_from_platform { 0 };
    u64 bitmap_masks_left_to_skia { 0 };
#    else
    // Of all masks, those of fonts with glyphs in color, by who made them.
    u64 color_masks_from_platform { 0 };
    u64 color_masks_left_to_skia { 0 };
    // The runs of the fonts of tests, which Skia draws with FreeType, and the masks of those runs.
    u64 runs_of_test_fonts { 0 };
    u64 masks_of_test_fonts { 0 };
#    endif
    // In the differential mode, the time that each producer took for the masks of runs that the platform made whole.
    AK::Duration platform_time;
    AK::Duration skia_time;
    u64 timed_masks { 0 };
    // By the luminance class of the color on Linux, and by core_text_color_class() on macOS.
    MaskDifferences by_color_class[8];
    OrderedHashMap<ByteString, MaskDifferences> by_settings;
    LcdCheck lcd;
    u64 changes { 0 };
    u64 changes_logged { 0 };
    MonotonicTime logged_at { MonotonicTime::now_coarse() };
};

GlyphMaskTotals& totals()
{
    static NeverDestroyed<GlyphMaskTotals> totals;
    return *totals;
}

void log_totals()
{
    auto& totals = ::Compositor::totals();
    totals.changes_logged = totals.changes;
    totals.logged_at = MonotonicTime::now_coarse();
    StringBuilder builder;
    builder.appendff("{{\"runs\":{},\"masks_from_{}\":{},\"masks_left_to_skia\":{{", totals.runs, platform_producer, totals.masks_from_platform);
    for (size_t i = 0; i < fallback_names.size(); ++i)
        builder.appendff("{}\"{}\":{}", i == 0 ? ""sv : ","sv, fallback_names[i], totals.masks_left_to_skia[i]);
    builder.append('}');
#    if defined(AK_OS_MACOS)
    builder.appendff(",\"masks_from_freetype\":{},\"masks_left_by_freetype\":{}", totals.masks_from_freetype, totals.masks_left_by_freetype);
#    elif defined(AK_OS_LINUX)
    builder.appendff(",\"color_masks\":{{\"from_freetype\":{},\"left_to_skia\":{}}},\"bitmap_masks\":{{\"from_freetype\":{},\"left_to_skia\":{}}}",
        totals.color_masks_from_platform, totals.color_masks_left_to_skia, totals.bitmap_masks_from_platform, totals.bitmap_masks_left_to_skia);
#    else
    builder.appendff(",\"color_masks\":{{\"from_direct_write\":{},\"left_to_skia\":{}}},\"test_fonts\":{{\"runs\":{},\"masks\":{}}}",
        totals.color_masks_from_platform, totals.color_masks_left_to_skia, totals.runs_of_test_fonts, totals.masks_of_test_fonts);
#    endif
    if (totals.timed_masks > 0) {
        builder.appendff(",\"timed_masks\":{},\"{}_us_per_mask\":{:.3},\"skia_us_per_mask\":{:.3}", totals.timed_masks, platform_producer,
            static_cast<double>(totals.platform_time.to_nanoseconds()) / 1000.0 / static_cast<double>(totals.timed_masks),
            static_cast<double>(totals.skia_time.to_nanoseconds()) / 1000.0 / static_cast<double>(totals.timed_masks));
    }
    MaskDifferences all;
    for (auto const& differences : totals.by_color_class)
        all.add(differences);
    if (all.compared > 0) {
        builder.append(",\"differences\":"sv);
        all.append_json(builder);
        builder.appendff(",\"{}\":[", color_classes_name);
        for (size_t i = 0; i < 8; ++i) {
            if (i > 0)
                builder.append(',');
            totals.by_color_class[i].append_json(builder);
        }
        builder.append("],\"by_settings\":{"sv);
        bool first = true;
        for (auto const& [settings, differences] : totals.by_settings) {
            builder.appendff("{}\"{}\":", first ? ""sv : ","sv, settings);
            differences.append_json(builder);
            first = false;
        }
        builder.append('}');
    }
    if (totals.lcd.masks > 0) {
        builder.appendff(",\"lcd_check\":{{\"masks\":{},\"pixels\":{},\"mean_abs_of_channel_mean\":{:.4},\"ink_ratio\":{:.5},\"dumped\":{}}}", totals.lcd.masks, totals.lcd.pixels,
            totals.lcd.pixels == 0 ? 0.0 : static_cast<double>(totals.lcd.sum_of_differences) / static_cast<double>(totals.lcd.pixels),
            totals.lcd.one_channel_ink == 0 ? 0.0 : static_cast<double>(totals.lcd.three_channel_ink) / static_cast<double>(totals.lcd.one_channel_ink),
            totals.lcd.dumped);
    }
    builder.append('}');
    warnln("Compositor: glyph masks: {}", builder.string_view());
}

Optional<StringView> lcd_dump_directory()
{
    static auto const directory = Core::Environment::get("LADYBIRD_GLYPH_MASKS_LCD_DUMP_DIR"sv);
    return directory;
}

// Whether a check of the masks runs, whose totals are logged.
bool checks_masks()
{
    return mask_producer() == MaskProducer::Differential || lcd_dump_directory().has_value();
}

// With a check of the masks, logs the totals a while after they change: every quarter of a second while they change,
// as the processes of tests live for a short time, and once after the last change.
void log_totals_if_due()
{
    if (!checks_masks())
        return;
    auto& totals = ::Compositor::totals();
    ++totals.changes;
    auto interval = AK::Duration::from_milliseconds(250);
    static RefPtr<Core::Timer> timer;
    if (!timer) {
        timer = Core::Timer::create_single_shot(interval, [] {
            if (::Compositor::totals().changes != ::Compositor::totals().changes_logged)
                log_totals();
        });
    }
    if (MonotonicTime::now_coarse() - totals.logged_at >= interval)
        log_totals();
    else if (!timer->is_active())
        timer->start();
}

struct CapturedMask {
    bool received { false };
    Gfx::IntRect rect;
    Vector<u8> bytes;
};

void capture_mask(void* receiver, size_t index, Gfx::IntRect rect, ReadonlyBytes bytes)
{
    auto& masks = *static_cast<Vector<CapturedMask>*>(receiver);
    if (index >= masks.size())
        return;
    masks[index] = { true, rect, Vector<u8> { bytes } };
}

#    if defined(AK_OS_MACOS) || defined(AK_OS_WINDOWS)
// Hands masks made for some of the requests to the receiver of all requests.
struct RequestSubset {
    ReadonlySpan<size_t> indices;
    void* receiver;
    GlyphMaskReceiver receive;
};

void receive_for_subset(void* receiver, size_t index, Gfx::IntRect rect, ReadonlyBytes bytes)
{
    auto& subset = *static_cast<RequestSubset*>(receiver);
    if (index < subset.indices.size())
        subset.receive(subset.receiver, subset.indices[index], rect, bytes);
}
#    endif

#    if !defined(AK_OS_WINDOWS)
ByteString settings_label(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, FreeTypeMaskSettings settings)
{
    StringBuilder builder;
    switch (settings.hinting_style) {
    case Gfx::FontHintingStyle::None:
        builder.append("none"sv);
        break;
    case Gfx::FontHintingStyle::Slight:
        builder.append("slight"sv);
        break;
    case Gfx::FontHintingStyle::Normal:
        builder.append("normal"sv);
        break;
    case Gfx::FontHintingStyle::Full:
        builder.append("full"sv);
        break;
    }
    if (settings.force_autohinting)
        builder.append("+autohint"sv);
    if (font.synthesis().bold)
        builder.append("+bold"sv);
    if (font.synthesis().oblique_angle != 0)
        builder.append("+oblique"sv);
    if (run.matrix_skew_x != 0 || run.matrix_skew_y != 0 || run.matrix_scale_x <= 0 || run.matrix_scale_y <= 0)
        builder.append("+transformed"sv);
    return builder.to_byte_string();
}
#    endif

// Compares two masks of a glyph with the bytes per pixel, and answers the largest difference of a byte, or 255 where
// only one could be made.
u8 compare_masks(CapturedMask const& skia, CapturedMask const& ours, size_t bytes_per_pixel, MaskDifferences& by_class, MaskDifferences& by_settings)
{
    MaskDifferences differences;
    differences.compared = 1;
    // A rect with a negative width tells that no mask could be made.
    bool skia_made = skia.rect.width() >= 0;
    bool ours_made = ours.rect.width() >= 0;
    if (!skia_made || !ours_made) {
        if (skia_made == ours_made)
            differences.identical = 1;
        else
            differences.placement_differs = 1;
    } else {
        bool same_rect = skia.rect == ours.rect || (skia.rect.is_empty() && ours.rect.is_empty());
        if (!same_rect)
            differences.placement_differs = 1;
        auto area = skia.rect.is_empty() ? ours.rect : (ours.rect.is_empty() ? skia.rect : skia.rect.united(ours.rect));
        auto value_at = [&](CapturedMask const& mask, int x, int y, size_t byte) -> int {
            if (!mask.rect.contains(x, y))
                return 0;
            return mask.bytes[((y - mask.rect.y()) * mask.rect.width() + (x - mask.rect.x())) * bytes_per_pixel + byte];
        };
        for (int y = area.y(); y < area.bottom(); ++y) {
            for (int x = area.x(); x < area.right(); ++x) {
                for (size_t byte = 0; byte < bytes_per_pixel; ++byte) {
                    auto difference = static_cast<u8>(abs(value_at(skia, x, y, byte) - value_at(ours, x, y, byte)));
                    if (difference == 0)
                        continue;
                    ++differences.pixels_differing;
                    differences.sum_of_differences += difference;
                    differences.largest = max(differences.largest, difference);
                }
            }
        }
        differences.pixels = static_cast<u64>(area.width()) * static_cast<u64>(area.height()) * bytes_per_pixel;
        if (same_rect && differences.pixels_differing == 0)
            differences.identical = 1;
    }
    by_class.add(differences);
    by_settings.add(differences);
    return skia.rect.width() >= 0 && ours.rect.width() >= 0 ? differences.largest : 255;
}

// Hands the receiver of all requests what is drawn for the requests that the producer of the platform left over.
template<typename LeftOver>
void receive_left_over_masks([[maybe_unused]] Gfx::Font const& font, [[maybe_unused]] RustFFI::FfiGlyphRun const& run, [[maybe_unused]] Gfx::Color color, [[maybe_unused]] ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, Vector<LeftOver> const& left_over, void* receiver, GlyphMaskReceiver receive, [[maybe_unused]] bool in_color = false)
{
#    if defined(AK_OS_LINUX)
    // NB: A face or a glyph that FreeType does not load draws nothing. The painter asks no masks of glyphs in color
    //     under a matrix that turns, skews or flips.
    for (auto const& left : left_over)
        receive(receiver, left.request_index, {}, {});
#    else
    // NB: On macOS and Windows, Skia makes them, as how to draw them without Skia was not checked there.
    if (left_over.is_empty())
        return;
    Vector<RustFFI::FfiGlyphMaskRequest> subset;
    Vector<size_t> indices;
    for (auto const& left : left_over) {
        subset.append(requests[left.request_index]);
        indices.append(left.request_index);
    }
    RequestSubset remap { indices.span(), receiver, receive };
    make_glyph_masks_with_skia(font, run, color, subset.span(), &remap, receive_for_subset, in_color);
#    endif
}

// Makes the masks with the producer of the platform, which answers whether it made all, and with Skia, compares them,
// and hands those of the platform to the receiver where it made them, else those of Skia.
template<typename MakeWithPlatform>
void make_glyph_masks_differentially(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, bool in_color, unsigned color_class, ByteString const& settings, StringView platform, MakeWithPlatform make_with_platform, void* receiver, GlyphMaskReceiver receive)
{
    auto& totals = ::Compositor::totals();
    Vector<CapturedMask> ours;
    Vector<CapturedMask> skias;
    ours.resize(requests.size());
    skias.resize(requests.size());
    auto start = MonotonicTime::now();
    bool made_all = make_with_platform(&ours, capture_mask);
    auto middle = MonotonicTime::now();
    make_glyph_masks_with_skia(font, run, color, requests, &skias, capture_mask, in_color);
    auto end = MonotonicTime::now();
    if (made_all) {
        totals.platform_time += middle - start;
        totals.skia_time += end - middle;
        totals.timed_masks += requests.size();
    }
    auto& by_class = totals.by_color_class[color_class];
    auto& by_settings = totals.by_settings.ensure(settings);
    for (size_t i = 0; i < requests.size(); ++i) {
        auto const& mask = ours[i].received ? ours[i] : skias[i];
        if (ours[i].received && skias[i].received) {
            // The first masks that differ by much are logged with what they were made with, apart from those of a
            // synthetic bold, which the platform makes in its own way.
            static constexpr u8 logged_difference = 64;
            static constexpr u64 most_logged = 20;
            static u64 logged = 0;
            auto largest = compare_masks(skias[i], ours[i], in_color ? 4 : 1, by_class, by_settings);
            if (largest > logged_difference && !font.synthesis().bold && logged < most_logged) {
                ++logged;
                warnln("Compositor: glyph masks: the mask of glyph {} at quarters ({}, {}) of '{}' at {}px x {} under [{} {} {} {}] ({}, class {}) differs by {}; {} {} Skia {}",
                    requests[i].glyph_id, requests[i].subpixel_x, requests[i].subpixel_y, font.family(), font.pixel_size(), run.scale,
                    run.matrix_scale_x, run.matrix_skew_x, run.matrix_skew_y, run.matrix_scale_y, settings,
                    color_class, largest, platform, ours[i].rect, skias[i].rect);
            }
        }
        if (mask.received)
            receive(receiver, i, mask.rect, mask.bytes.span());
        else
            receive(receiver, i, { 0, 0, -1, -1 }, {});
    }
}

#    if defined(AK_OS_LINUX)
// Makes the masks of three channels of the requests too, compares the mean of their channels with the masks of one
// channel, and writes the first ones to the directory.
void check_lcd_masks(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, FreeTypeMaskSettings settings, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, StringView directory)
{
    static constexpr u64 most_dumped = 200;
    auto order = Gfx::GlobalFontConfig::the().subpixel_order();
    if (order == Gfx::FontSubpixelOrder::None)
        order = Gfx::FontSubpixelOrder::RGB;
    Vector<CapturedMask> one_channel;
    Vector<CapturedMask> three_channels;
    one_channel.resize(requests.size());
    three_channels.resize(requests.size());
    Vector<FreeTypeLeftOver> left_over;
    // NB: A face of bitmaps only makes no masks of three channels.
    if (make_glyph_masks_with_freetype(font, run, settings, color, requests, &one_channel, capture_mask, left_over))
        return;
    make_lcd_glyph_masks_with_freetype(font, run, settings, order, color, requests, &three_channels, capture_mask, left_over);
    auto& check = totals().lcd;
    for (size_t i = 0; i < requests.size(); ++i) {
        auto const& grey = one_channel[i];
        auto const& lcd = three_channels[i];
        if (!grey.received || !lcd.received || grey.rect.width() < 0 || lcd.rect.width() < 0)
            continue;
        ++check.masks;
        auto area = grey.rect.is_empty() ? lcd.rect : (lcd.rect.is_empty() ? grey.rect : grey.rect.united(lcd.rect));
        for (int y = area.y(); y < area.bottom(); ++y) {
            for (int x = area.x(); x < area.right(); ++x) {
                int grey_value = grey.rect.contains(x, y) ? grey.bytes[(y - grey.rect.y()) * grey.rect.width() + (x - grey.rect.x())] : 0;
                int sum = 0;
                if (lcd.rect.contains(x, y)) {
                    auto offset = ((y - lcd.rect.y()) * lcd.rect.width() + (x - lcd.rect.x())) * 3;
                    sum = lcd.bytes[offset] + lcd.bytes[offset + 1] + lcd.bytes[offset + 2];
                }
                ++check.pixels;
                check.sum_of_differences += abs((sum + 1) / 3 - grey_value);
                check.one_channel_ink += grey_value * 3;
                check.three_channel_ink += sum;
            }
        }
        if (check.dumped >= most_dumped || grey.rect.is_empty() || lcd.rect.is_empty())
            continue;
        auto write = [&](StringView kind, CapturedMask const& mask, bool is_color) {
            auto path = ByteString::formatted("{}/{:04}-glyph{}-q{}{}-{}.{}", directory, check.dumped, requests[i].glyph_id, requests[i].subpixel_x, requests[i].subpixel_y, kind, is_color ? "ppm"sv : "pgm"sv);
            auto file = Core::File::open(path, Core::File::OpenMode::Write);
            if (file.is_error())
                return;
            auto header = ByteString::formatted("{}\n{} {}\n255\n", is_color ? "P6"sv : "P5"sv, mask.rect.width(), mask.rect.height());
            (void)file.value()->write_until_depleted(header.bytes());
            (void)file.value()->write_until_depleted(mask.bytes.span());
        };
        write("grey"sv, grey, false);
        write("lcd"sv, lcd, true);
        ++check.dumped;
    }
}
#    endif

}

#endif

#if (defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)) || defined(AK_OS_MACOS)
// FreeType makes the masks, but where LADYBIRD_GLYPH_MASKS is "skia". On macOS, it makes those of the fonts that come
// from fontconfig, as Skia draws them with FreeType.
static bool freetype_makes_masks()
{
#    if defined(AK_OS_MACOS)
    if (font_rasterizer() != FontRasterizer::FreeType)
        return false;
#    endif
    return mask_producer() != MaskProducer::Skia;
}

// The settings of FreeType for the run, as skia_font_of_run() sets up its font.
static FreeTypeMaskSettings freetype_settings_of_run([[maybe_unused]] Gfx::Font const& font, RustFFI::FfiGlyphRun const& run)
{
#    if defined(AK_OS_LINUX)
    auto options = font_rendering_options(font, run.scale);
    bool for_tests = uses_test_font_rendering();
#    else
    // NB: Without fontconfig, Skia hints in its normal style, and the surfaces have the text settings of tests.
    Gfx::FontRenderingOptions options;
    bool for_tests = true;
#    endif
    if (run.canvas_text) {
        options.hinting_style = Gfx::FontHintingStyle::None;
        options.force_autohinting = false;
    }
    return {
        .hinting_style = options.hinting_style,
        .force_autohinting = options.force_autohinting,
        .for_tests = for_tests,
    };
}

#    if defined(AK_OS_LINUX)

enum class MaskKind : u8 {
    Outlines,
    Bitmaps,
    Color,
};

// Counts the masks of a run that FreeType made, and those that it left to Skia.
static void count_freetype_masks(MaskKind kind, size_t requested, Vector<FreeTypeLeftOver> const& left_over)
{
    auto& totals = ::Compositor::totals();
    for (auto const& left : left_over)
        ++totals.masks_left_to_skia[to_underlying(left.reason)];
    auto made = requested - left_over.size();
    totals.masks_from_platform += made;
    if (kind == MaskKind::Bitmaps) {
        totals.bitmap_masks_from_platform += made;
        totals.bitmap_masks_left_to_skia += left_over.size();
    } else if (kind == MaskKind::Color) {
        totals.color_masks_from_platform += made;
        totals.color_masks_left_to_skia += left_over.size();
    }
}

// Makes LCD masks with FreeType, in the order of the parts of the pixels of the surfaces that draw LCD text.
static void make_lcd_glyph_masks_from_freetype(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, void* receiver, GlyphMaskReceiver receive)
{
    auto settings = freetype_settings_of_run(font, run);
    ++totals().runs;
    Vector<FreeTypeLeftOver> left_over;
    auto order = lcd_subpixel_order();
    bool from_bitmaps = make_lcd_glyph_masks_with_freetype(font, run, settings, order == Gfx::FontSubpixelOrder::None ? Gfx::FontSubpixelOrder::RGB : order, color, requests, receiver, receive, left_over);
    receive_left_over_masks(font, run, color, requests, left_over, receiver, receive);
    count_freetype_masks(from_bitmaps ? MaskKind::Bitmaps : MaskKind::Outlines, requests.size(), left_over);
    log_totals_if_due();
}

static ByteString color_settings_label(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run)
{
    StringBuilder builder;
    builder.append("color"sv);
    for (auto tag : { "COLR"sv, "CBDT"sv, "sbix"sv, "SVG "sv }) {
        if (Gfx::face_has_table(font.typeface().harfbuzz_typeface(), Gfx::FourCC { tag.characters_without_null_termination() }))
            builder.appendff("+{}", tag.trim_whitespace());
    }
    if (font.synthesis().bold)
        builder.append("+bold"sv);
    if (font.synthesis().oblique_angle != 0)
        builder.append("+oblique"sv);
    if (run.matrix_scale_x != 1 || run.matrix_scale_y != 1)
        builder.append("+scaled"sv);
    return builder.to_byte_string();
}

// Makes the masks of glyphs in color with FreeType and HarfBuzz. Answers false where Skia makes all.
static bool make_color_glyph_masks_from_freetype(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, void* receiver, GlyphMaskReceiver receive)
{
    if (!freetype_makes_masks())
        return false;
    ++totals().runs;
    Vector<FreeTypeLeftOver> left_over;
    if (mask_producer() == MaskProducer::Platform) {
        make_color_glyph_masks_with_freetype(font, run, color, requests, receiver, receive, left_over);
        receive_left_over_masks(font, run, color, requests, left_over, receiver, receive, true);
    } else {
        auto make_with_freetype = [&](void* masks, GlyphMaskReceiver capture) {
            make_color_glyph_masks_with_freetype(font, run, color, requests, masks, capture, left_over);
            return left_over.is_empty();
        };
        make_glyph_masks_differentially(font, run, color, requests, true, 0, color_settings_label(font, run), "FreeType"sv, make_with_freetype, receiver, receive);
    }
    count_freetype_masks(MaskKind::Color, requests.size(), left_over);
    log_totals_if_due();
    return true;
}

#    endif

// Makes the masks with FreeType. Answers false where Skia makes all.
static bool make_glyph_masks_from_freetype(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, void* receiver, GlyphMaskReceiver receive)
{
    if (!freetype_makes_masks())
        return false;
    auto& totals = ::Compositor::totals();
    auto settings = freetype_settings_of_run(font, run);
    ++totals.runs;

    Vector<FreeTypeLeftOver> left_over;
    [[maybe_unused]] bool from_bitmaps = false;
    if (mask_producer() == MaskProducer::Platform) {
        from_bitmaps = make_glyph_masks_with_freetype(font, run, settings, color, requests, receiver, receive, left_over);
        receive_left_over_masks(font, run, color, requests, left_over, receiver, receive);
    } else {
        auto make_with_freetype = [&](void* masks, GlyphMaskReceiver capture) {
            from_bitmaps = make_glyph_masks_with_freetype(font, run, settings, color, requests, masks, capture, left_over);
            return left_over.is_empty();
        };
        make_glyph_masks_differentially(font, run, color, requests, false, luminance_class_of(color), settings_label(font, run, settings), "FreeType"sv, make_with_freetype, receiver, receive);
    }
#    if defined(AK_OS_LINUX)
    count_freetype_masks(from_bitmaps ? MaskKind::Bitmaps : MaskKind::Outlines, requests.size(), left_over);
    if (auto directory = lcd_dump_directory(); directory.has_value())
        check_lcd_masks(font, run, settings, color, requests, *directory);
#    else
    totals.masks_left_by_freetype += left_over.size();
    totals.masks_from_freetype += requests.size() - left_over.size();
#    endif
    log_totals_if_due();
    return true;
}

#    if defined(AK_OS_MACOS)
// CoreText makes the masks where the fonts are those of CoreText, which they are unless they come from fontconfig.
static bool core_text_makes_masks()
{
    return mask_producer() != MaskProducer::Skia && font_rasterizer() == FontRasterizer::Platform;
}

static ByteString core_text_settings_label(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, bool in_color)
{
    StringBuilder builder;
    if (in_color)
        builder.append("color"sv);
    else if (static_cast<Compositing::FontSmoothing>(run.font_smoothing) == Compositing::FontSmoothing::None)
        builder.append("aliased"sv);
    else
        builder.append(core_text_smooths_glyphs(run.font_smoothing) ? "smoothed"sv : "antialiased"sv);
    if (font.synthesis().bold)
        builder.append("+bold"sv);
    if (font.synthesis().oblique_angle != 0)
        builder.append("+oblique"sv);
    if (run.matrix_skew_x != 0 || run.matrix_skew_y != 0 || run.matrix_scale_x <= 0 || run.matrix_scale_y <= 0)
        builder.append("+transformed"sv);
    else if (run.matrix_scale_x != run.matrix_scale_y)
        builder.append("+unequal_scales"sv);
    else if (run.matrix_scale_x != 1 || run.matrix_scale_y != 1)
        builder.append("+scaled"sv);
    return builder.to_byte_string();
}

// Makes the masks with CoreText, and those that CoreText leaves over with Skia. Answers false where Skia makes all.
static bool make_glyph_masks_from_core_text(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, bool in_color, void* receiver, GlyphMaskReceiver receive)
{
    if (!core_text_makes_masks())
        return false;
    auto& totals = ::Compositor::totals();
    ++totals.runs;
    auto* make_with_core_text = in_color ? make_color_glyph_masks_with_core_text : make_glyph_masks_with_core_text;
    Vector<CoreTextLeftOver> left_over;
    if (mask_producer() == MaskProducer::Platform) {
        make_with_core_text(font, run, color, requests, receiver, receive, left_over);
        receive_left_over_masks(font, run, color, requests, left_over, receiver, receive, in_color);
    } else {
        auto make_with_platform = [&](void* masks, GlyphMaskReceiver capture) {
            make_with_core_text(font, run, color, requests, masks, capture, left_over);
            return left_over.is_empty();
        };
        auto color_class = in_color ? 0 : core_text_color_class(color, core_text_smooths_glyphs(run.font_smoothing));
        make_glyph_masks_differentially(font, run, color, requests, in_color, color_class, core_text_settings_label(font, run, in_color), "CoreText"sv, make_with_platform, receiver, receive);
    }
    for (auto const& left : left_over)
        ++totals.masks_left_to_skia[to_underlying(left.reason)];
    totals.masks_from_platform += requests.size() - left_over.size();
    log_totals_if_due();
    return true;
}
#    endif
#elif defined(AK_OS_WINDOWS)
// DirectWrite makes the masks where the fonts are those of the platform, which they are unless tests ask for the fonts
// of fontconfig, which Skia draws with FreeType.
static bool direct_write_makes_masks()
{
    return mask_producer() != MaskProducer::Skia && font_rasterizer() == FontRasterizer::Platform;
}

static ByteString direct_write_settings_label(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, bool in_color)
{
    StringBuilder builder;
    if (in_color) {
        builder.append("color"sv);
        for (auto tag : { "COLR"sv, "CBDT"sv, "sbix"sv, "SVG "sv }) {
            if (Gfx::face_has_table(font.typeface().harfbuzz_typeface(), Gfx::FourCC { tag.characters_without_null_termination() }))
                builder.appendff("+{}", tag.trim_whitespace());
        }
    } else {
        builder.append(run.canvas_text ? "canvas"sv : "page"sv);
    }
    if (font.synthesis().bold)
        builder.append("+bold"sv);
    if (font.synthesis().oblique_angle != 0)
        builder.append("+oblique"sv);
    if (run.matrix_skew_x != 0 || run.matrix_skew_y != 0 || run.matrix_scale_x <= 0 || run.matrix_scale_y <= 0)
        builder.append("+transformed"sv);
    else if (run.matrix_scale_x != 1 || run.matrix_scale_y != 1)
        builder.append("+scaled"sv);
    return builder.to_byte_string();
}

// Makes the masks with DirectWrite, or with HarfBuzz for glyphs in color, and those that are left over with Skia.
// Answers false where Skia makes all.
static bool make_glyph_masks_from_direct_write(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, bool in_color, void* receiver, GlyphMaskReceiver receive)
{
    auto& totals = ::Compositor::totals();
    if (!direct_write_makes_masks()) {
        if (font_rasterizer() == FontRasterizer::FreeType) {
            ++totals.runs_of_test_fonts;
            totals.masks_of_test_fonts += requests.size();
            log_totals_if_due();
        }
        return false;
    }
    ++totals.runs;
    auto* make_with_direct_write = in_color ? make_color_glyph_masks_with_direct_write : make_glyph_masks_with_direct_write;
    Vector<DirectWriteLeftOver> left_over;
    if (mask_producer() == MaskProducer::Platform) {
        make_with_direct_write(font, run, color, requests, receiver, receive, left_over);
        receive_left_over_masks(font, run, color, requests, left_over, receiver, receive, in_color);
    } else {
        auto make_with_platform = [&](void* masks, GlyphMaskReceiver capture) {
            make_with_direct_write(font, run, color, requests, masks, capture, left_over);
            return left_over.is_empty();
        };
        auto color_class = in_color ? 0 : luminance_class_of(color);
        make_glyph_masks_differentially(font, run, color, requests, in_color, color_class, direct_write_settings_label(font, run, in_color), "DirectWrite"sv, make_with_platform, receiver, receive);
    }
    for (auto const& left : left_over)
        ++totals.masks_left_to_skia[to_underlying(left.reason)];
    totals.masks_from_platform += requests.size() - left_over.size();
    if (in_color) {
        totals.color_masks_from_platform += requests.size() - left_over.size();
        totals.color_masks_left_to_skia += left_over.size();
    }
    log_totals_if_due();
    return true;
}
#endif

u8 const default_text_coverage[8][256] = {
    { 0, 1, 1, 2, 3, 3, 4, 5, 5, 6, 7, 7, 8, 9, 9, 10, 11, 11, 12, 13, 13, 14, 15, 15, 16, 17, 17, 18, 19, 19, 20, 21, 21, 22, 23, 23, 24, 25, 26, 26, 27, 28, 28, 29, 30, 30, 31, 32, 32, 33, 34, 34, 35, 36, 37, 37, 38, 39, 39, 40, 41, 41, 42, 43, 44, 44, 45, 46, 46, 47, 48, 48, 49, 50, 51, 51, 52, 53, 53, 54, 55, 56, 56, 57, 58, 59, 59, 60, 61, 61, 62, 63, 64, 64, 65, 66, 67, 67, 68, 69, 69, 70, 71, 72, 72, 73, 74, 75, 75, 76, 77, 78, 78, 79, 80, 81, 81, 82, 83, 84, 85, 85, 86, 87, 88, 88, 89, 90, 91, 92, 92, 93, 94, 95, 95, 96, 97, 98, 99, 99, 100, 101, 102, 103, 103, 104, 105, 106, 107, 108, 108, 109, 110, 111, 112, 113, 113, 114, 115, 116, 117, 118, 118, 119, 120, 121, 122, 123, 124, 125, 125, 126, 127, 128, 129, 130, 131, 132, 133, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 162, 163, 164, 166, 167, 168, 169, 170, 171, 173, 174, 175, 176, 177, 179, 180, 181, 183, 184, 185, 187, 188, 190, 191, 192, 194, 196, 197, 199, 200, 202, 204, 206, 208, 210, 212, 214, 216, 218, 221, 224, 226, 230, 233, 237, 242, 249, 255 },
    { 0, 1, 1, 2, 3, 4, 4, 5, 6, 6, 7, 8, 8, 9, 10, 11, 11, 12, 13, 13, 14, 15, 16, 16, 17, 18, 18, 19, 20, 21, 21, 22, 23, 24, 24, 25, 26, 26, 27, 28, 29, 29, 30, 31, 32, 32, 33, 34, 35, 35, 36, 37, 38, 38, 39, 40, 40, 41, 42, 43, 43, 44, 45, 46, 46, 47, 48, 49, 50, 50, 51, 52, 53, 53, 54, 55, 56, 56, 57, 58, 59, 60, 60, 61, 62, 63, 63, 64, 65, 66, 67, 67, 68, 69, 70, 71, 71, 72, 73, 74, 75, 75, 76, 77, 78, 79, 79, 80, 81, 82, 83, 83, 84, 85, 86, 87, 88, 88, 89, 90, 91, 92, 93, 93, 94, 95, 96, 97, 98, 98, 99, 100, 101, 102, 103, 104, 105, 105, 106, 107, 108, 109, 110, 111, 112, 112, 113, 114, 115, 116, 117, 118, 119, 120, 121, 122, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 163, 164, 165, 166, 167, 168, 169, 170, 172, 173, 174, 175, 176, 178, 179, 180, 181, 183, 184, 185, 186, 188, 189, 190, 192, 193, 194, 196, 197, 198, 200, 201, 203, 204, 206, 207, 209, 210, 212, 214, 215, 217, 219, 220, 222, 224, 226, 228, 229, 231, 233, 236, 238, 240, 242, 245, 247, 250, 252, 255 },
    { 0, 1, 2, 2, 3, 4, 5, 6, 6, 7, 8, 9, 10, 10, 11, 12, 13, 14, 14, 15, 16, 17, 18, 18, 19, 20, 21, 22, 23, 23, 24, 25, 26, 27, 27, 28, 29, 30, 31, 32, 32, 33, 34, 35, 36, 37, 37, 38, 39, 40, 41, 42, 42, 43, 44, 45, 46, 47, 47, 48, 49, 50, 51, 52, 53, 53, 54, 55, 56, 57, 58, 58, 59, 60, 61, 62, 63, 64, 65, 65, 66, 67, 68, 69, 70, 71, 72, 72, 73, 74, 75, 76, 77, 78, 79, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 111, 112, 113, 114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 163, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 175, 176, 177, 178, 179, 180, 181, 182, 183, 185, 186, 187, 188, 189, 190, 192, 193, 194, 195, 196, 197, 199, 200, 201, 202, 204, 205, 206, 207, 208, 210, 211, 212, 213, 215, 216, 217, 219, 220, 221, 222, 224, 225, 226, 228, 229, 231, 232, 233, 235, 236, 237, 239, 240, 242, 243, 245, 246, 247, 249, 250, 252, 253, 255 },
    { 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 162, 163, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 174, 175, 176, 177, 178, 179, 180, 181, 182, 183, 184, 185, 186, 187, 188, 189, 190, 191, 192, 193, 194, 195, 196, 197, 198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 210, 211, 212, 213, 214, 215, 216, 217, 218, 219, 220, 221, 222, 223, 224, 225, 226, 227, 228, 229, 230, 231, 232, 233, 234, 235, 236, 237, 238, 239, 240, 241, 243, 244, 245, 246, 247, 248, 249, 250, 251, 252, 253, 254, 255 },
    { 0, 1, 3, 4, 5, 7, 8, 9, 10, 12, 13, 14, 15, 17, 18, 19, 21, 22, 23, 24, 26, 27, 28, 29, 31, 32, 33, 34, 35, 37, 38, 39, 40, 41, 43, 44, 45, 46, 47, 49, 50, 51, 52, 53, 55, 56, 57, 58, 59, 60, 62, 63, 64, 65, 66, 67, 68, 70, 71, 72, 73, 74, 75, 76, 77, 79, 80, 81, 82, 83, 84, 85, 86, 87, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100, 101, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 158, 159, 160, 161, 162, 163, 164, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 174, 175, 176, 177, 177, 178, 179, 180, 181, 182, 183, 184, 185, 186, 186, 187, 188, 189, 190, 191, 192, 193, 194, 195, 195, 196, 197, 198, 199, 200, 201, 202, 202, 203, 204, 205, 206, 207, 208, 208, 209, 210, 211, 212, 213, 214, 214, 215, 216, 217, 218, 219, 219, 220, 221, 222, 223, 224, 224, 225, 226, 227, 228, 229, 229, 230, 231, 232, 233, 234, 234, 235, 236, 237, 238, 238, 239, 240, 241, 242, 242, 243, 244, 245, 246, 246, 247, 248, 249, 250, 250, 251, 252, 253, 253, 254, 255 },
    { 0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 19, 21, 23, 25, 26, 28, 30, 32, 33, 35, 37, 38, 40, 41, 43, 45, 46, 48, 49, 51, 52, 54, 55, 57, 58, 59, 61, 62, 64, 65, 67, 68, 69, 71, 72, 73, 75, 76, 77, 79, 80, 81, 82, 84, 85, 86, 87, 89, 90, 91, 92, 94, 95, 96, 97, 98, 99, 101, 102, 103, 104, 105, 106, 107, 109, 110, 111, 112, 113, 114, 115, 116, 117, 118, 119, 120, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157, 157, 158, 159, 160, 161, 162, 163, 164, 165, 165, 166, 167, 168, 169, 170, 171, 171, 172, 173, 174, 175, 176, 176, 177, 178, 179, 180, 181, 181, 182, 183, 184, 185, 185, 186, 187, 188, 189, 189, 190, 191, 192, 193, 193, 194, 195, 196, 196, 197, 198, 199, 200, 200, 201, 202, 203, 203, 204, 205, 206, 206, 207, 208, 208, 209, 210, 211, 211, 212, 213, 214, 214, 215, 216, 216, 217, 218, 219, 219, 220, 221, 221, 222, 223, 223, 224, 225, 226, 226, 227, 228, 228, 229, 230, 230, 231, 232, 232, 233, 234, 234, 235, 236, 236, 237, 238, 238, 239, 240, 240, 241, 242, 242, 243, 244, 244, 245, 246, 246, 247, 247, 248, 249, 249, 250, 251, 251, 252, 253, 253, 254, 254, 255 },
    { 0, 4, 8, 12, 16, 19, 22, 25, 28, 31, 33, 36, 38, 41, 43, 45, 47, 50, 52, 54, 56, 58, 60, 61, 63, 65, 67, 69, 70, 72, 74, 75, 77, 78, 80, 82, 83, 85, 86, 87, 89, 90, 92, 93, 94, 96, 97, 98, 100, 101, 102, 104, 105, 106, 107, 108, 110, 111, 112, 113, 114, 115, 117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 130, 131, 132, 133, 134, 135, 136, 137, 138, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 151, 152, 153, 154, 155, 156, 157, 158, 158, 159, 160, 161, 162, 163, 163, 164, 165, 166, 167, 167, 168, 169, 170, 171, 171, 172, 173, 174, 175, 175, 176, 177, 178, 178, 179, 180, 181, 181, 182, 183, 184, 184, 185, 186, 186, 187, 188, 189, 189, 190, 191, 191, 192, 193, 194, 194, 195, 196, 196, 197, 198, 198, 199, 200, 200, 201, 202, 202, 203, 204, 204, 205, 206, 206, 207, 208, 208, 209, 209, 210, 211, 211, 212, 213, 213, 214, 215, 215, 216, 216, 217, 218, 218, 219, 219, 220, 221, 221, 222, 222, 223, 224, 224, 225, 225, 226, 227, 227, 228, 228, 229, 229, 230, 231, 231, 232, 232, 233, 233, 234, 235, 235, 236, 236, 237, 237, 238, 239, 239, 240, 240, 241, 241, 242, 242, 243, 243, 244, 245, 245, 246, 246, 247, 247, 248, 248, 249, 249, 250, 250, 251, 251, 252, 252, 253, 253, 254, 254, 255 },
    { 0, 13, 22, 28, 34, 38, 42, 46, 50, 53, 56, 59, 61, 64, 66, 69, 71, 73, 75, 77, 79, 81, 83, 85, 86, 88, 90, 92, 93, 95, 96, 98, 99, 101, 102, 104, 105, 106, 108, 109, 110, 112, 113, 114, 115, 117, 118, 119, 120, 121, 122, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 148, 149, 150, 151, 152, 153, 154, 155, 155, 156, 157, 158, 159, 159, 160, 161, 162, 163, 163, 164, 165, 166, 167, 167, 168, 169, 170, 170, 171, 172, 173, 173, 174, 175, 175, 176, 177, 178, 178, 179, 180, 180, 181, 182, 182, 183, 184, 185, 185, 186, 187, 187, 188, 189, 189, 190, 190, 191, 192, 192, 193, 194, 194, 195, 196, 196, 197, 197, 198, 199, 199, 200, 200, 201, 202, 202, 203, 203, 204, 205, 205, 206, 206, 207, 208, 208, 209, 209, 210, 210, 211, 212, 212, 213, 213, 214, 214, 215, 215, 216, 216, 217, 218, 218, 219, 219, 220, 220, 221, 221, 222, 222, 223, 223, 224, 224, 225, 226, 226, 227, 227, 228, 228, 229, 229, 230, 230, 231, 231, 232, 232, 233, 233, 234, 234, 235, 235, 236, 236, 237, 237, 238, 238, 238, 239, 239, 240, 240, 241, 241, 242, 242, 243, 243, 244, 244, 245, 245, 246, 246, 246, 247, 247, 248, 248, 249, 249, 250, 250, 251, 251, 251, 252, 252, 253, 253, 254, 254, 255, 255 },
};

unsigned luminance_class_of(Gfx::Color color)
{
    auto widened = [](u8 channel) {
        unsigned top = channel >> 5;
        return top << 5 | top << 2 | top >> 1;
    };
    return ((54 * widened(color.red()) + 183 * widened(color.green()) + 19 * widened(color.blue())) >> 8) >> 5;
}

void log_glyph_mask_totals_before_exit()
{
#if (defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)) || defined(AK_OS_MACOS) || defined(AK_OS_WINDOWS)
    if (checks_masks() && totals().changes != totals().changes_logged)
        log_totals();
#endif
}

void make_glyph_masks(Gfx::Font const& font, RustFFI::FfiGlyphRun const& run, Gfx::Color color, ReadonlySpan<RustFFI::FfiGlyphMaskRequest> requests, void* receiver, GlyphMaskReceiver receive)
{
    // Each glyph of a font with glyphs in color is drawn alone, and the mask keeps its pixels: by CoreText on macOS, by
    // FreeType and HarfBuzz on Linux, by HarfBuzz and FreeType on Windows, and by Skia elsewhere.
    if (font_has_color_glyphs(font)) {
#if defined(AK_OS_MACOS)
        if (make_glyph_masks_from_core_text(font, run, color, requests, true, receiver, receive))
            return;
#elif defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)
        if (make_color_glyph_masks_from_freetype(font, run, color, requests, receiver, receive))
            return;
#elif defined(AK_OS_WINDOWS)
        if (make_glyph_masks_from_direct_write(font, run, color, requests, true, receiver, receive))
            return;
#endif
        make_glyph_masks_with_skia(font, run, color, requests, receiver, receive, true);
        return;
    }
#if defined(AK_OS_LINUX) && defined(USE_FONTCONFIG)
    // NB: The font draws LCD text only where FreeType makes the masks, see describe_glyph_run_font().
    if (run.lcd) {
        make_lcd_glyph_masks_from_freetype(font, run, color, requests, receiver, receive);
        return;
    }
    if (make_glyph_masks_from_freetype(font, run, color, requests, receiver, receive))
        return;
#elif defined(AK_OS_MACOS)
    if (make_glyph_masks_from_core_text(font, run, color, requests, false, receiver, receive))
        return;
    if (make_glyph_masks_from_freetype(font, run, color, requests, receiver, receive))
        return;
#elif defined(AK_OS_WINDOWS)
    if (make_glyph_masks_from_direct_write(font, run, color, requests, false, receiver, receive))
        return;
#endif
    make_glyph_masks_with_skia(font, run, color, requests, receiver, receive);
}

}
