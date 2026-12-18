/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <AK/Math.h>
#include <AK/ScopeGuard.h>
#include <LibGfx/Color.h>
#include <LibGfx/Rect.h>
#include <LibMediaCodecs/FFmpeg/FFmpegFunctions.h>
#include <LibMediaCodecs/FFmpeg/FFmpegVideoEncoder.h>
#include <LibMediaCodecs/I420Conversion.h>
#include <LibMediaCodecs/VideoFrame.h>
#include <LibTest/TestCase.h>

#ifdef AK_OS_MACOS
#    include <CoreVideo/CVPixelBuffer.h>
#    include <IOSurface/IOSurfaceRef.h>
#    include <LibCore/IOSurface.h>
#    include <LibMediaCodecs/VideoSurface.h>
#endif

namespace {

// Rows of pixels that are all one color, in the order blue, green, red, alpha.
ByteBuffer pixels_of(int width, int height, Array<u8, 4> pixel)
{
    auto pixels = MUST(ByteBuffer::create_uninitialized(static_cast<size_t>(width) * height * 4));
    for (size_t i = 0; i < pixels.size(); ++i)
        pixels[i] = pixel[i % 4];
    return pixels;
}

Media::VideoFrameToFill frame_to_fill(int width, int height, Media::CodingIndependentCodePoints const& cicp = Media::SRGB_AS_BT601_LIMITED_RANGE)
{
    // NB: The pool stays for as long as the frame does.
    auto pool = MUST(Media::VideoFramePool::create());
    return MUST(Media::acquire_video_frame_to_fill(*pool, Media::i420_frame_metadata({ width, height }, cicp)));
}

Media::VideoFrameToFill frame_of(int width, int height, Array<u8, 4> pixel)
{
    auto pixels = pixels_of(width, height, pixel);
    auto frame = frame_to_fill(width, height);
    MUST(Media::write_bgra_as_i420(pixels, static_cast<size_t>(width) * 4, frame.planes));
    return frame;
}

void expect_planes(Gfx::YUVData const& planes, u8 y, u8 u, u8 v)
{
    for (auto sample : planes.y_data())
        EXPECT_EQ(sample, y);
    for (auto sample : planes.u_data())
        EXPECT_EQ(sample, u);
    for (auto sample : planes.v_data())
        EXPECT_EQ(sample, v);
}

// A picture of blocks that are each a macroblock of one colour, which an encoder keeps close to their colours.
constexpr int BLOCK_SIZE = 16;
constexpr int BLOCK_COLUMN_COUNT = 4;
constexpr Gfx::IntSize BLOCKS_PICTURE_SIZE { BLOCK_COLUMN_COUNT * BLOCK_SIZE, 2 * BLOCK_SIZE };
constexpr Array<Gfx::Color, 8> BLOCK_COLORS {
    Gfx::Color { 255, 0, 0 },
    Gfx::Color { 0, 255, 0 },
    Gfx::Color { 0, 0, 255 },
    Gfx::Color { 255, 255, 255 },
    Gfx::Color { 0, 0, 0 },
    Gfx::Color { 128, 128, 128 },
    Gfx::Color { 255, 255, 0 },
    Gfx::Color { 200, 120, 40 },
};

Gfx::Color block_color_at(int x, int y)
{
    return BLOCK_COLORS[(y / BLOCK_SIZE) * BLOCK_COLUMN_COUNT + x / BLOCK_SIZE];
}

struct SampleEncoding {
    Media::MatrixCoefficients matrix;
    Media::VideoFullRangeFlag range;

    Media::CodingIndependentCodePoints cicp() const
    {
        return { Media::ColorPrimaries::BT709, Media::TransferCharacteristics::IEC61966, matrix, range };
    }
};

constexpr SampleEncoding BT601_LIMITED_RANGE { Media::MatrixCoefficients::BT601, Media::VideoFullRangeFlag::Studio };
constexpr SampleEncoding BT601_FULL_RANGE { Media::MatrixCoefficients::BT601, Media::VideoFullRangeFlag::Full };
constexpr SampleEncoding BT709_LIMITED_RANGE { Media::MatrixCoefficients::BT709, Media::VideoFullRangeFlag::Studio };
constexpr SampleEncoding BT709_FULL_RANGE { Media::MatrixCoefficients::BT709, Media::VideoFullRangeFlag::Full };

struct Samples {
    u8 luma;
    u8 blue_chroma;
    u8 red_chroma;
};

// From the definitions of luma and chroma, rather than by converting another encoding as the encoder does.
Samples samples_of(Gfx::Color color, SampleEncoding encoding)
{
    bool is_bt709 = encoding.matrix == Media::MatrixCoefficients::BT709;
    double red_weight = is_bt709 ? 0.2126 : 0.299;
    double blue_weight = is_bt709 ? 0.0722 : 0.114;
    double red = color.red() / 255.0;
    double green = color.green() / 255.0;
    double blue = color.blue() / 255.0;
    double luma = red_weight * red + (1 - red_weight - blue_weight) * green + blue_weight * blue;
    double blue_chroma = (blue - luma) / (2 * (1 - blue_weight));
    double red_chroma = (red - luma) / (2 * (1 - red_weight));

    bool is_full_range = encoding.range == Media::VideoFullRangeFlag::Full;
    auto to_sample = [](double value) { return static_cast<u8>(clamp(round_to<int>(value), 0, 255)); };
    return {
        .luma = to_sample(is_full_range ? 255 * luma : 16 + 219 * luma),
        .blue_chroma = to_sample(128 + (is_full_range ? 255 : 224) * blue_chroma),
        .red_chroma = to_sample(128 + (is_full_range ? 255 : 224) * red_chroma),
    };
}

struct WritablePlane {
    u8* data;
    size_t bytes_per_row;
    size_t bytes_per_column;

    u8& at(int x, int y) const { return data[static_cast<size_t>(y) * bytes_per_row + static_cast<size_t>(x) * bytes_per_column]; }
};

void write_blocks_picture(WritablePlane luma, WritablePlane blue_chroma, WritablePlane red_chroma, SampleEncoding encoding)
{
    for (int y = 0; y < BLOCKS_PICTURE_SIZE.height(); ++y) {
        for (int x = 0; x < BLOCKS_PICTURE_SIZE.width(); ++x)
            luma.at(x, y) = samples_of(block_color_at(x, y), encoding).luma;
    }
    for (int y = 0; y < BLOCKS_PICTURE_SIZE.height() / 2; ++y) {
        for (int x = 0; x < BLOCKS_PICTURE_SIZE.width() / 2; ++x) {
            auto samples = samples_of(block_color_at(x * 2, y * 2), encoding);
            blue_chroma.at(x, y) = samples.blue_chroma;
            red_chroma.at(x, y) = samples.red_chroma;
        }
    }
}

Media::VideoFrameToFill blocks_picture_in_shared_memory(SampleEncoding encoding)
{
    auto frame = frame_to_fill(BLOCKS_PICTURE_SIZE.width(), BLOCKS_PICTURE_SIZE.height(), encoding.cicp());
    auto luma_width = static_cast<size_t>(BLOCKS_PICTURE_SIZE.width());
    write_blocks_picture({ frame.planes.y_data().data(), luma_width, 1 }, { frame.planes.u_data().data(), luma_width / 2, 1 }, { frame.planes.v_data().data(), luma_width / 2, 1 }, encoding);
    return frame;
}

ByteBuffer encode_as_keyframe(Media::VideoFrame const& frame)
{
    auto size = frame.size();
    auto encoder = MUST(Media::FFmpeg::FFmpegVideoEncoder::try_create(Media::CodecID::VP8, size.width(), size.height(), 2'000'000));
    MUST(encoder->load_picture(frame));
    auto encoded = MUST(encoder->encode_loaded_picture(AK::Duration::zero(), true));
    VERIFY(encoded.has_value() && encoded->is_keyframe);
    return move(encoded->data);
}

// Planes of 8-bit samples without padding.
struct DecodedPicture {
    Gfx::IntSize size;
    ByteBuffer luma;
    ByteBuffer blue_chroma;
    ByteBuffer red_chroma;
};

DecodedPicture decode_vp8_keyframe(ReadonlyBytes data)
{
    auto const& functions = Media::FFmpeg::FFmpegFunctions::bundled();
    auto const* codec = functions.avcodec_find_decoder(functions.ffmpeg_codec_id(Media::CodecID::VP8));
    VERIFY(codec);
    auto* context = functions.avcodec_alloc_context3(codec);
    auto* packet = functions.av_packet_alloc();
    auto* frame = functions.av_frame_alloc();
    ScopeGuard free_decoder = [&] {
        functions.av_frame_free(&frame);
        functions.av_packet_free(&packet);
        functions.avcodec_free_context(&context);
    };
    VERIFY(context && packet && frame);
    VERIFY(functions.avcodec_open2(context, codec, nullptr) == 0);
    VERIFY(functions.av_new_packet(packet, static_cast<int>(data.size())) == 0);
    data.copy_to({ packet->data, data.size() });
    VERIFY(functions.avcodec_send_packet(context, packet) == 0);
    VERIFY(functions.avcodec_receive_frame(context, frame) == 0);
    VERIFY(frame->format == AV_PIX_FMT_YUV420P);

    auto copy_plane = [&](int plane, int width, int height) {
        auto samples = MUST(ByteBuffer::create_uninitialized(static_cast<size_t>(width) * height));
        for (int row = 0; row < height; ++row)
            ReadonlyBytes { frame->data[plane] + static_cast<size_t>(row) * frame->linesize[plane], static_cast<size_t>(width) }.copy_to(samples.bytes().slice(static_cast<size_t>(row) * width));
        return samples;
    };
    auto chroma_width = (frame->width + 1) / 2;
    auto chroma_height = (frame->height + 1) / 2;
    return {
        .size = { frame->width, frame->height },
        .luma = copy_plane(0, frame->width, frame->height),
        .blue_chroma = copy_plane(1, chroma_width, chroma_height),
        .red_chroma = copy_plane(2, chroma_width, chroma_height),
    };
}

// How far VP8 moves the samples of a block of one colour at the bitrate these tests encode at.
constexpr double CODEC_TOLERANCE = 3;

void expect_samples_in_rect_near(ByteBuffer const& plane, int plane_width, Gfx::IntRect rect, u8 expected_sample)
{
    auto furthest_sample = expected_sample;
    for (int y = rect.top(); y < rect.bottom(); ++y) {
        for (int x = rect.left(); x < rect.right(); ++x) {
            auto sample = plane[static_cast<size_t>(y) * plane_width + x];
            if (abs(sample - expected_sample) > abs(furthest_sample - expected_sample))
                furthest_sample = sample;
        }
    }
    EXPECT_APPROXIMATE_WITH_ERROR(static_cast<double>(furthest_sample), static_cast<double>(expected_sample), CODEC_TOLERANCE);
}

// Every receiver of VP8 takes its pictures to be by the matrix of BT.601 in limited range, so that is what the blocks
// have to come out as, whatever they went in as.
void expect_decodes_to_blocks_picture(ByteBuffer const& encoded)
{
    auto decoded = decode_vp8_keyframe(encoded);
    EXPECT_EQ(decoded.size, BLOCKS_PICTURE_SIZE);
    if (decoded.size != BLOCKS_PICTURE_SIZE)
        return;
    for (int y = 0; y < BLOCKS_PICTURE_SIZE.height(); y += BLOCK_SIZE) {
        for (int x = 0; x < BLOCKS_PICTURE_SIZE.width(); x += BLOCK_SIZE) {
            auto expected = samples_of(block_color_at(x, y), BT601_LIMITED_RANGE);
            expect_samples_in_rect_near(decoded.luma, BLOCKS_PICTURE_SIZE.width(), { x, y, BLOCK_SIZE, BLOCK_SIZE }, expected.luma);
            Gfx::IntRect chroma_rect { x / 2, y / 2, BLOCK_SIZE / 2, BLOCK_SIZE / 2 };
            expect_samples_in_rect_near(decoded.blue_chroma, BLOCKS_PICTURE_SIZE.width() / 2, chroma_rect, expected.blue_chroma);
            expect_samples_in_rect_near(decoded.red_chroma, BLOCKS_PICTURE_SIZE.width() / 2, chroma_rect, expected.red_chroma);
        }
    }
}

#ifdef AK_OS_MACOS

void set_number(CFMutableDictionaryRef dictionary, CFStringRef key, i64 value)
{
    auto* number = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt64Type, &value);
    CFDictionarySetValue(dictionary, key, number);
    CFRelease(number);
}

// A surface of luma in its first plane and chroma interleaved in its second. Each row of luma is followed by the given
// number of bytes of padding, and each row of chroma by twice as many, so that taking one plane's rows for the other's
// reads the wrong samples. Every byte is garbage until written.
Core::IOSurfaceHandle create_biplanar_surface(u32 pixel_format, Gfx::IntSize size, Media::Subsampling subsampling, size_t bytes_per_sample, size_t row_padding)
{
    struct PlaneLayout {
        Gfx::IntSize size;
        size_t bytes_per_element;
        size_t bytes_per_row;
        size_t offset;
    };
    auto chroma_size = subsampling.subsampled_size(size);
    PlaneLayout luma { size, bytes_per_sample, size.width() * bytes_per_sample + row_padding, 0 };
    PlaneLayout chroma { chroma_size, bytes_per_sample * 2, chroma_size.width() * bytes_per_sample * 2 + row_padding * 2, 0 };
    chroma.offset = luma.bytes_per_row * size.height();
    auto alloc_size = chroma.offset + chroma.bytes_per_row * chroma_size.height();

    auto* plane_infos = CFArrayCreateMutable(kCFAllocatorDefault, 2, &kCFTypeArrayCallBacks);
    for (auto const& plane : { luma, chroma }) {
        auto* plane_info = CFDictionaryCreateMutable(kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        set_number(plane_info, kIOSurfacePlaneWidth, plane.size.width());
        set_number(plane_info, kIOSurfacePlaneHeight, plane.size.height());
        set_number(plane_info, kIOSurfacePlaneBytesPerElement, static_cast<i64>(plane.bytes_per_element));
        set_number(plane_info, kIOSurfacePlaneBytesPerRow, static_cast<i64>(plane.bytes_per_row));
        set_number(plane_info, kIOSurfacePlaneOffset, static_cast<i64>(plane.offset));
        set_number(plane_info, kIOSurfacePlaneSize, static_cast<i64>(plane.bytes_per_row * plane.size.height()));
        CFArrayAppendValue(plane_infos, plane_info);
        CFRelease(plane_info);
    }
    auto* properties = CFDictionaryCreateMutable(kCFAllocatorDefault, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    set_number(properties, kIOSurfaceWidth, size.width());
    set_number(properties, kIOSurfaceHeight, size.height());
    set_number(properties, kIOSurfacePixelFormat, pixel_format);
    set_number(properties, kIOSurfaceAllocSize, static_cast<i64>(alloc_size));
    CFDictionarySetValue(properties, kIOSurfacePlaneInfo, plane_infos);
    auto* io_surface = IOSurfaceCreate(properties);
    CFRelease(properties);
    CFRelease(plane_infos);
    VERIFY(io_surface);
    auto surface = Core::IOSurfaceHandle::from_ref(io_surface);
    CFRelease(io_surface);

    IOSurfaceLock(io_surface, 0, nullptr);
    Bytes { static_cast<u8*>(IOSurfaceGetBaseAddress(io_surface)), IOSurfaceGetAllocSize(io_surface) }.fill(0xa5);
    IOSurfaceUnlock(io_surface, 0, nullptr);
    return surface;
}

Core::IOSurfaceHandle create_nv12_surface(u32 pixel_format, Gfx::IntSize size, size_t row_padding)
{
    return create_biplanar_surface(pixel_format, size, Media::Subsampling::yuv420(), 1, row_padding);
}

// Writes into the surface's top left corner, leaving the rest of it as it was.
void write_blocks_picture_into(Core::IOSurfaceHandle const& surface, SampleEncoding encoding)
{
    auto* io_surface = static_cast<IOSurfaceRef>(surface.core_foundation_pointer());
    IOSurfaceLock(io_surface, 0, nullptr);
    auto* luma = static_cast<u8*>(IOSurfaceGetBaseAddressOfPlane(io_surface, 0));
    auto* chroma = static_cast<u8*>(IOSurfaceGetBaseAddressOfPlane(io_surface, 1));
    auto chroma_bytes_per_row = IOSurfaceGetBytesPerRowOfPlane(io_surface, 1);
    write_blocks_picture({ luma, IOSurfaceGetBytesPerRowOfPlane(io_surface, 0), 1 }, { chroma, chroma_bytes_per_row, 2 }, { chroma + 1, chroma_bytes_per_row, 2 }, encoding);
    IOSurfaceUnlock(io_surface, 0, nullptr);
}

void fill_surface_with_garbage(Core::IOSurfaceHandle const& surface)
{
    auto* io_surface = static_cast<IOSurfaceRef>(surface.core_foundation_pointer());
    IOSurfaceLock(io_surface, 0, nullptr);
    Bytes { static_cast<u8*>(IOSurfaceGetBaseAddress(io_surface)), IOSurfaceGetAllocSize(io_surface) }.fill(0x5a);
    IOSurfaceUnlock(io_surface, 0, nullptr);
}

Media::VideoFrame frame_in_surface(Core::IOSurfaceHandle surface, Gfx::IntSize visible_size, Media::CodingIndependentCodePoints const& cicp)
{
    auto video_surface = MUST(Media::VideoSurface::create(move(surface)));
    auto storage = adopt_ref(*new Media::VideoFrameStorage(Media::VideoFramePixels { move(video_surface) }, 0, {}));
    return MUST(Media::VideoFrame::create(Media::i420_frame_metadata(visible_size, cicp), move(storage)));
}

#endif

}

TEST_CASE(colors_become_limited_range_bt601)
{
    // White, black and red, as ITU-R BT.601 has them in limited range.
    auto white = frame_of(4, 4, { 255, 255, 255, 255 });
    expect_planes(white.planes, 235, 128, 128);
    auto black = frame_of(4, 4, { 0, 0, 0, 255 });
    expect_planes(black.planes, 16, 128, 128);
    auto red = frame_of(4, 4, { 0, 0, 255, 255 });
    expect_planes(red.planes, 82, 90, 240);

    auto red_first_pixels = pixels_of(4, 4, { 255, 0, 0, 255 });
    auto red_first = frame_to_fill(4, 4);
    MUST(Media::write_rgba_as_i420(red_first_pixels, 16, red_first.planes));
    expect_planes(red_first.planes, 82, 90, 240);
}

TEST_CASE(pictures_of_odd_size_round_their_chroma_up)
{
    auto picture = frame_of(5, 3, { 0, 0, 255, 255 });
    EXPECT_EQ(picture.planes.y_data().size(), 15u);
    EXPECT_EQ(picture.planes.u_data().size(), 6u);
    EXPECT_EQ(picture.planes.v_data().size(), 6u);
    expect_planes(picture.planes, 82, 90, 240);
}

TEST_CASE(pictures_need_all_their_pixels)
{
    auto pixels = pixels_of(4, 4, { 0, 0, 0, 255 });
    auto picture = frame_to_fill(4, 4);
    EXPECT(Media::write_bgra_as_i420(pixels.bytes().slice(0, 60), 16, picture.planes).is_error());
    EXPECT(Media::write_bgra_as_i420(pixels, 12, picture.planes).is_error());

    auto pool = MUST(Media::VideoFramePool::create());
    EXPECT(Media::acquire_video_frame_to_fill(*pool, Media::i420_frame_metadata({ 0, 4 }, Media::SRGB_AS_BT601_LIMITED_RANGE)).is_error());
}

TEST_CASE(vp8_frames_follow_from_a_keyframe_and_keyframes_come_when_asked_for)
{
    auto encoder = MUST(Media::FFmpeg::FFmpegVideoEncoder::try_create(Media::CodecID::VP8, 64, 36, 200'000));
    auto picture = frame_of(64, 36, { 0, 0, 255, 255 });

    // https://datatracker.ietf.org/doc/html/rfc6386#section-9.1
    // The lowest bit of a frame's first byte is clear in a keyframe.
    auto is_keyframe_by_its_bytes = [](ReadonlyBytes data) { return (data[0] & 1) == 0; };

    Vector<bool> keyframes;
    for (int index = 0; index < 6; ++index) {
        MUST(encoder->load_picture(picture.frame));
        auto frame = MUST(encoder->encode_loaded_picture(AK::Duration::from_milliseconds(index * 33), index == 3));
        VERIFY(frame.has_value());
        EXPECT(!frame->data.is_empty());
        EXPECT_EQ(frame->is_keyframe, is_keyframe_by_its_bytes(frame->data));
        keyframes.append(frame->is_keyframe);
    }
    EXPECT_EQ(keyframes, (Vector<bool> { true, false, false, true, false, false }));

    auto larger_picture = frame_to_fill(128, 72);
    EXPECT(encoder->load_picture(larger_picture.frame).is_error());
}

TEST_CASE(vp8_keeps_the_colors_of_bt601_limited_range_pictures)
{
    auto picture = blocks_picture_in_shared_memory(BT601_LIMITED_RANGE);
    expect_decodes_to_blocks_picture(encode_as_keyframe(picture.frame));
}

TEST_CASE(pictures_by_bt709_or_in_full_range_are_encoded_as_bt601_limited_range)
{
    for (auto encoding : { BT601_FULL_RANGE, BT709_LIMITED_RANGE, BT709_FULL_RANGE }) {
        auto picture = blocks_picture_in_shared_memory(encoding);
        expect_decodes_to_blocks_picture(encode_as_keyframe(picture.frame));
    }
}

TEST_CASE(pictures_by_other_matrices_are_not_encoded)
{
    Media::CodingIndependentCodePoints bt2020 { Media::ColorPrimaries::BT2020, Media::TransferCharacteristics::BT709, Media::MatrixCoefficients::BT2020NonConstantLuminance, Media::VideoFullRangeFlag::Studio };
    auto picture = frame_to_fill(64, 36, bt2020);
    auto encoder = MUST(Media::FFmpeg::FFmpegVideoEncoder::try_create(Media::CodecID::VP8, 64, 36, 200'000));
    auto loaded = encoder->load_picture(picture.frame);
    EXPECT(loaded.is_error() && loaded.error().category() == Media::DecoderErrorCategory::NotImplemented);
}

#ifdef AK_OS_MACOS

TEST_CASE(nv12_surfaces_are_read_row_by_row_within_their_visible_size)
{
    // A surface that is all picture, and one with padded rows and more surface to the right and below the picture.
    struct SurfaceShape {
        Gfx::IntSize size;
        size_t row_padding;
    };
    for (auto shape : { SurfaceShape { BLOCKS_PICTURE_SIZE, 0 }, SurfaceShape { { BLOCKS_PICTURE_SIZE.width() + 18, BLOCKS_PICTURE_SIZE.height() + 12 }, 40 } }) {
        auto surface = create_nv12_surface(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, shape.size, shape.row_padding);
        EXPECT(surface.bytes_per_row_of_plane(0) == static_cast<size_t>(shape.size.width()) + shape.row_padding);
        write_blocks_picture_into(surface, BT601_LIMITED_RANGE);
        expect_decodes_to_blocks_picture(encode_as_keyframe(frame_in_surface(move(surface), BLOCKS_PICTURE_SIZE, BT601_LIMITED_RANGE.cicp())));
    }
}

TEST_CASE(surfaces_are_not_read_once_their_picture_is_loaded)
{
    auto surface = create_nv12_surface(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, BLOCKS_PICTURE_SIZE, 0);
    write_blocks_picture_into(surface, BT601_LIMITED_RANGE);
    auto frame = frame_in_surface(move(surface), BLOCKS_PICTURE_SIZE, BT601_LIMITED_RANGE.cicp());

    auto encoder = MUST(Media::FFmpeg::FFmpegVideoEncoder::try_create(Media::CodecID::VP8, BLOCKS_PICTURE_SIZE.width(), BLOCKS_PICTURE_SIZE.height(), 2'000'000));
    MUST(encoder->load_picture(frame));
    fill_surface_with_garbage(frame.storage().surface()->io_surface());
    auto encoded = MUST(encoder->encode_loaded_picture(AK::Duration::zero(), true));
    VERIFY(encoded.has_value());
    expect_decodes_to_blocks_picture(encoded->data);
}

TEST_CASE(full_range_and_bt709_surfaces_are_encoded_as_bt601_limited_range)
{
    struct SurfaceEncoding {
        u32 pixel_format;
        SampleEncoding encoding;
    };
    for (auto [pixel_format, encoding] : {
             SurfaceEncoding { kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, BT601_FULL_RANGE },
             SurfaceEncoding { kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, BT709_LIMITED_RANGE },
             SurfaceEncoding { kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, BT709_FULL_RANGE },
         }) {
        auto surface = create_nv12_surface(pixel_format, { BLOCKS_PICTURE_SIZE.width() + 2, BLOCKS_PICTURE_SIZE.height() + 2 }, 24);
        write_blocks_picture_into(surface, encoding);
        expect_decodes_to_blocks_picture(encode_as_keyframe(frame_in_surface(move(surface), BLOCKS_PICTURE_SIZE, encoding.cicp())));
    }
}

TEST_CASE(surfaces_laid_out_other_than_8_bit_4_2_0_biplanar_are_not_read)
{
    Gfx::IntSize size { 64, 36 };
    auto expect_not_implemented = [&](Core::IOSurfaceHandle surface) {
        auto encoder = MUST(Media::FFmpeg::FFmpegVideoEncoder::try_create(Media::CodecID::VP8, size.width(), size.height(), 200'000));
        // NB: The metadata claims the layout that the encoder reads, which the surface's own layout overrules.
        auto loaded = encoder->load_picture(frame_in_surface(move(surface), size, Media::SRGB_AS_BT601_LIMITED_RANGE));
        EXPECT(loaded.is_error() && loaded.error().category() == Media::DecoderErrorCategory::NotImplemented);
    };
    expect_not_implemented(create_biplanar_surface(kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange, size, Media::Subsampling::yuv420(), 2, 0));
    expect_not_implemented(create_biplanar_surface(kCVPixelFormatType_422YpCbCr8BiPlanarVideoRange, size, Media::Subsampling::yuv422(), 1, 0));
    expect_not_implemented(MUST(Core::IOSurfaceHandle::try_create(size.width(), size.height())));
}

TEST_CASE(pictures_larger_than_their_surface_are_not_read)
{
    // NB: The padding leaves room in each row for the wider picture, which is still not the surface's.
    for (Gfx::IntSize picture_size : { Gfx::IntSize { 66, 36 }, Gfx::IntSize { 64, 38 } }) {
        auto surface = create_nv12_surface(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, { 64, 36 }, 64);
        auto encoder = MUST(Media::FFmpeg::FFmpegVideoEncoder::try_create(Media::CodecID::VP8, picture_size.width(), picture_size.height(), 200'000));
        auto loaded = encoder->load_picture(frame_in_surface(move(surface), picture_size, Media::SRGB_AS_BT601_LIMITED_RANGE));
        EXPECT(loaded.is_error() && loaded.error().category() == Media::DecoderErrorCategory::Invalid);
    }
}

#endif
