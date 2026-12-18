/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Math.h>
#include <AK/ScopeGuard.h>
#include <LibMedia/FramePlaneLayout.h>
#include <LibMediaCodecs/FFmpeg/FFmpegFunctions.h>
#include <LibMediaCodecs/FFmpeg/FFmpegHelpers.h>

#ifdef AK_OS_MACOS
#    include <LibGfx/VideoSurfaceImage.h>
#endif

#include "FFmpegVideoEncoder.h"

namespace Media::FFmpeg {

// Every video codec is carried over RTP with this clock rate, so the encoder counts time in it too.
static constexpr AVRational TIME_BASE { 1, 90'000 };

DecoderErrorOr<NonnullOwnPtr<FFmpegVideoEncoder>> FFmpegVideoEncoder::try_create(CodecID codec_id, u32 width, u32 height, int bitrate)
{
    // The encoder fills in and reads the bundled FFmpeg's structs, so it only runs against that FFmpeg.
    auto const& functions = FFmpegFunctions::bundled();

    AVCodecContext* codec_context = nullptr;
    AVPacket* packet = nullptr;
    AVFrame* frame = nullptr;
    ArmedScopeGuard memory_guard {
        [&] {
            functions.avcodec_free_context(&codec_context);
            functions.av_packet_free(&packet);
            functions.av_frame_free(&frame);
        }
    };

    auto const* codec = functions.avcodec_find_encoder(functions.ffmpeg_codec_id(codec_id));
    if (!codec)
        return DecoderError::format(DecoderErrorCategory::NotImplemented, "Could not find FFmpeg encoder for codec {}", codec_id);

    codec_context = functions.avcodec_alloc_context3(codec);
    if (!codec_context)
        return DecoderError::format(DecoderErrorCategory::Memory, "Failed to allocate FFmpeg codec context for codec {}", codec_id);

    if (width == 0 || height == 0 || width > NumericLimits<i32>::max() || height > NumericLimits<i32>::max())
        return DecoderError::with_description(DecoderErrorCategory::Invalid, "Video has an unusable size"sv);
    codec_context->width = static_cast<int>(width);
    codec_context->height = static_cast<int>(height);
    codec_context->pix_fmt = AV_PIX_FMT_YUV420P;
    codec_context->time_base = TIME_BASE;
    codec_context->bit_rate = bitrate;
    // Generate keyframes on request: their larger size adds delay to a live stream.
    codec_context->gop_size = NumericLimits<int>::max();
    codec_context->thread_count = 1;

    // libvpx: give up quality for speed as far as needed to keep up, hold no pictures back to look ahead, and keep
    // the frames decodable when some of their packets are lost.
    if (codec_id == CodecID::VP8) {
        static constexpr i64 REALTIME_DEADLINE = 1;
        static constexpr i64 FASTEST_REALTIME_SPEED = 8;
        (void)functions.av_opt_set_int(codec_context->priv_data, "deadline", REALTIME_DEADLINE, 0);
        (void)functions.av_opt_set_int(codec_context->priv_data, "cpu-used", FASTEST_REALTIME_SPEED, 0);
        (void)functions.av_opt_set_int(codec_context->priv_data, "lag-in-frames", 0, 0);
        (void)functions.av_opt_set_int(codec_context->priv_data, "error-resilient", 1, 0);
    }

    if (functions.avcodec_open2(codec_context, codec, nullptr) < 0)
        return DecoderError::format(DecoderErrorCategory::Unknown, "Unknown error occurred when opening FFmpeg encoder {}", codec_id);

    packet = functions.av_packet_alloc();
    if (!packet)
        return DecoderError::with_description(DecoderErrorCategory::Memory, "Failed to allocate FFmpeg packet"sv);

    frame = functions.av_frame_alloc();
    if (!frame)
        return DecoderError::with_description(DecoderErrorCategory::Memory, "Failed to allocate FFmpeg frame"sv);

    auto encoder = DECODER_TRY_ALLOC(try_make<FFmpegVideoEncoder>(functions, codec_context, packet, frame));
    memory_guard.disarm();
    return encoder;
}

FFmpegVideoEncoder::FFmpegVideoEncoder(FFmpegFunctions const& functions, AVCodecContext* codec_context, AVPacket* packet, AVFrame* frame)
    : m_functions(functions)
    , m_codec_context(codec_context)
    , m_packet(packet)
    , m_frame(frame)
{
}

FFmpegVideoEncoder::~FFmpegVideoEncoder()
{
    m_functions.av_packet_free(&m_packet);
    m_functions.av_frame_free(&m_frame);
    m_functions.avcodec_free_context(&m_codec_context);
}

u32 FFmpegVideoEncoder::width() const
{
    return static_cast<u32>(m_codec_context->width);
}

u32 FFmpegVideoEncoder::height() const
{
    return static_cast<u32>(m_codec_context->height);
}

// A plane of 8-bit samples where the CPU reads them, each row bytes_per_row after the last and each column
// bytes_per_column after the last, which is 2 in a plane that interleaves its samples with those of another.
struct ReadablePlane {
    u8 const* data { nullptr };
    size_t bytes_per_row { 0 };
    size_t bytes_per_column { 1 };
};

#ifdef AK_OS_MACOS
// Keeps a surface locked for the CPU to read until it is dropped.
class SurfaceReadLock {
    AK_MAKE_NONCOPYABLE(SurfaceReadLock);

public:
    static Optional<SurfaceReadLock> try_lock(Core::IOSurfaceHandle const& surface)
    {
        if (!surface.lock_read_only())
            return {};
        return SurfaceReadLock { surface };
    }

    SurfaceReadLock(SurfaceReadLock&& other)
        : m_surface(exchange(other.m_surface, nullptr))
    {
    }
    SurfaceReadLock& operator=(SurfaceReadLock&&) = delete;

    ~SurfaceReadLock()
    {
        if (m_surface)
            m_surface->unlock_read_only();
    }

private:
    explicit SurfaceReadLock(Core::IOSurfaceHandle const& surface)
        : m_surface(&surface)
    {
    }

    Core::IOSurfaceHandle const* m_surface { nullptr };
};
#endif

// The planes of an 8-bit 4:2:0 picture, which stay readable for as long as this and the frame they are of are held.
struct ReadablePicture {
    ReadablePlane y;
    ReadablePlane u;
    ReadablePlane v;
#ifdef AK_OS_MACOS
    Optional<SurfaceReadLock> surface_read_lock {};
#endif
};

#ifdef AK_OS_MACOS
static DecoderErrorOr<ReadablePicture> readable_picture_of_surface(VideoSurface const& surface, Gfx::IntSize visible_size)
{
    auto const& io_surface = surface.io_surface();
    auto format = Gfx::video_surface_pixel_format(io_surface.pixel_format());
    if (!format.has_value() || format->bit_depth != 8 || format->subsampling != Subsampling::yuv420() || format->has_alpha || io_surface.plane_count() != format->plane_count())
        return DecoderError::format(DecoderErrorCategory::NotImplemented, "Can't encode frames held in {}", surface.describe_format());

    auto width = static_cast<size_t>(visible_size.width());
    auto height = static_cast<size_t>(visible_size.height());
    auto chroma_size = Subsampling::yuv420().subsampled_size(visible_size);
    auto chroma_width = static_cast<size_t>(chroma_size.width());
    auto chroma_height = static_cast<size_t>(chroma_size.height());
    if (io_surface.plane_width(0) < width || io_surface.plane_height(0) < height || io_surface.bytes_per_row_of_plane(0) < width
        || io_surface.plane_width(1) < chroma_width || io_surface.plane_height(1) < chroma_height || io_surface.bytes_per_row_of_plane(1) < chroma_width * 2)
        return DecoderError::with_description(DecoderErrorCategory::Invalid, "Picture does not fit in its surface"sv);

    auto lock = SurfaceReadLock::try_lock(io_surface);
    if (!lock.has_value())
        return DecoderError::with_description(DecoderErrorCategory::Unknown, "Could not lock a surface to read it"sv);
    auto const* luma = static_cast<u8 const*>(io_surface.data_of_plane(0));
    auto const* chroma = static_cast<u8 const*>(io_surface.data_of_plane(1));
    auto chroma_bytes_per_row = io_surface.bytes_per_row_of_plane(1);
    return ReadablePicture {
        .y = { luma, io_surface.bytes_per_row_of_plane(0), 1 },
        .u = { chroma, chroma_bytes_per_row, 2 },
        .v = { chroma + 1, chroma_bytes_per_row, 2 },
        .surface_read_lock = lock.release_value(),
    };
}
#endif

// Where the encoder finds the planes of every frame it is given. The layout of a surface's planes is the surface's own,
// so a frame whose metadata claims another is refused rather than read as though it were laid out as claimed.
static DecoderErrorOr<ReadablePicture> readable_picture_of(VideoFrame const& frame)
{
    auto const& metadata = frame.metadata();
    if (metadata.bit_depth != 8 || metadata.subsampling != Subsampling::yuv420() || metadata.alpha_type.has_value())
        return DecoderError::format(DecoderErrorCategory::NotImplemented, "Can't encode {}-bit {} frames{}", metadata.bit_depth, metadata.subsampling, metadata.alpha_type.has_value() ? " with alpha"sv : ""sv);

    return frame.storage().pixels().visit(
        [&](Core::AnonymousBuffer const& buffer) -> DecoderErrorOr<ReadablePicture> {
            // NB: The frame was checked to fit in its buffer as it was made.
            auto layout = DECODER_TRY(DecoderErrorCategory::Invalid, frame_plane_layout(metadata.size, metadata.bit_depth, metadata.subsampling));
            auto const* pixels = buffer.data<u8>();
            auto chroma_size = metadata.subsampling.subsampled_size(metadata.size);
            return ReadablePicture {
                .y = { pixels, static_cast<size_t>(metadata.size.width()), 1 },
                .u = { pixels + layout.u_offset, static_cast<size_t>(chroma_size.width()), 1 },
                .v = { pixels + layout.v_offset, static_cast<size_t>(chroma_size.width()), 1 },
            };
        },
        [&]([[maybe_unused]] NonnullRefPtr<VideoSurface> const& surface) -> DecoderErrorOr<ReadablePicture> {
#ifdef AK_OS_MACOS
            return readable_picture_of_surface(surface, metadata.size);
#else
            return DecoderError::with_description(DecoderErrorCategory::NotImplemented, "Can't encode frames in a surface"sv);
#endif
        });
}

// VP8 carries no description of colour, so its receivers take every picture to be luma and chroma by the matrix of
// ITU-R BT.601 in limited range, as the frames of cameras and canvases already are. Frames by the matrix of BT.709 or
// in full range are converted to that as they are copied in, which costs little next to encoding them. Their primaries
// and transfer are left as they are.

// The weights of red and blue in the luma of a matrix of luma and chroma.
struct LumaWeights {
    double red { 0 };
    double blue { 0 };

    bool operator==(LumaWeights const&) const = default;
};

static constexpr LumaWeights BT601_LUMA_WEIGHTS { 0.299, 0.114 };
static constexpr LumaWeights BT709_LUMA_WEIGHTS { 0.2126, 0.0722 };

static DecoderErrorOr<LumaWeights> luma_weights_of(MatrixCoefficients matrix_coefficients)
{
    switch (matrix_coefficients) {
    case MatrixCoefficients::BT470BG:
    case MatrixCoefficients::BT601:
        return BT601_LUMA_WEIGHTS;
    // NB: Frames are drawn as though their unspecified matrix were BT.709's, so they are encoded that way too.
    case MatrixCoefficients::BT709:
    case MatrixCoefficients::Unspecified:
        return BT709_LUMA_WEIGHTS;
    default:
        return DecoderError::format(DecoderErrorCategory::NotImplemented, "Can't encode frames with matrix coefficients {}", matrix_coefficients);
    }
}

static constexpr int SAMPLE_CONVERSION_FRACTION_BITS = 16;

static i32 to_sample_conversion_fixed_point(double value)
{
    return round_to<i32>(value * (1 << SAMPLE_CONVERSION_FRACTION_BITS));
}

// Makes 8-bit samples by some matrix and range into BT.601 limited-range samples of the same colour, in fixed point.
// Chroma is taken as its distance from 128. Each luma sample takes the chroma of the 2x2 block it is in.
struct SampleConversion {
    i32 luma_scale { 0 };
    i32 luma_offset { 0 };
    i32 luma_from_blue_chroma { 0 };
    i32 luma_from_red_chroma { 0 };
    i32 blue_chroma_from_blue_chroma { 0 };
    i32 blue_chroma_from_red_chroma { 0 };
    i32 red_chroma_from_blue_chroma { 0 };
    i32 red_chroma_from_red_chroma { 0 };
    i32 chroma_offset { 0 };
};

static SampleConversion sample_conversion_to_bt601_limited_range(LumaWeights source, VideoFullRangeFlag source_range)
{
    auto destination = BT601_LUMA_WEIGHTS;
    auto source_green = 1 - source.red - source.blue;
    auto destination_green = 1 - destination.red - destination.blue;

    // With luma in [0, 1] and chroma in [-0.5, 0.5], the destination's luma is the source's plus these shares of its
    // chroma, and the destination's chroma follows from the blue and red that the source's luma and chroma make.
    auto luma_from_blue = 2 * (1 - source.blue) * (destination.blue - destination_green * source.blue / source_green);
    auto luma_from_red = 2 * (1 - source.red) * (destination.red - destination_green * source.red / source_green);
    auto blue_from_blue = (2 * (1 - source.blue) - luma_from_blue) / (2 * (1 - destination.blue));
    auto blue_from_red = -luma_from_red / (2 * (1 - destination.blue));
    auto red_from_blue = -luma_from_blue / (2 * (1 - destination.red));
    auto red_from_red = (2 * (1 - source.red) - luma_from_red) / (2 * (1 - destination.red));

    static constexpr double LIMITED_RANGE_LUMA_BLACK = 16;
    static constexpr double LIMITED_RANGE_LUMA_SPAN = 219;
    static constexpr double LIMITED_RANGE_CHROMA_SPAN = 224;
    static constexpr double FULL_RANGE_SPAN = 255;
    bool is_full_range = source_range == VideoFullRangeFlag::Full;
    auto source_luma_black = is_full_range ? 0 : LIMITED_RANGE_LUMA_BLACK;
    auto source_luma_span = is_full_range ? FULL_RANGE_SPAN : LIMITED_RANGE_LUMA_SPAN;
    auto source_chroma_span = is_full_range ? FULL_RANGE_SPAN : LIMITED_RANGE_CHROMA_SPAN;

    auto luma_scale = LIMITED_RANGE_LUMA_SPAN / source_luma_span;
    auto chroma_scale = LIMITED_RANGE_CHROMA_SPAN / source_chroma_span;
    auto luma_from_chroma_scale = LIMITED_RANGE_LUMA_SPAN / source_chroma_span;
    return SampleConversion {
        .luma_scale = to_sample_conversion_fixed_point(luma_scale),
        .luma_offset = to_sample_conversion_fixed_point(LIMITED_RANGE_LUMA_BLACK - source_luma_black * luma_scale + 0.5),
        .luma_from_blue_chroma = to_sample_conversion_fixed_point(luma_from_blue * luma_from_chroma_scale),
        .luma_from_red_chroma = to_sample_conversion_fixed_point(luma_from_red * luma_from_chroma_scale),
        .blue_chroma_from_blue_chroma = to_sample_conversion_fixed_point(blue_from_blue * chroma_scale),
        .blue_chroma_from_red_chroma = to_sample_conversion_fixed_point(blue_from_red * chroma_scale),
        .red_chroma_from_blue_chroma = to_sample_conversion_fixed_point(red_from_blue * chroma_scale),
        .red_chroma_from_red_chroma = to_sample_conversion_fixed_point(red_from_red * chroma_scale),
        .chroma_offset = to_sample_conversion_fixed_point(128.5),
    };
}

static u8 sample_from_fixed_point(i32 value)
{
    return static_cast<u8>(clamp(value >> SAMPLE_CONVERSION_FRACTION_BITS, 0, 255));
}

static void copy_plane(u8* destination, int destination_bytes_per_row, ReadablePlane source, u32 width, u32 height)
{
    for (u32 row = 0; row < height; ++row) {
        auto* destination_row = destination + static_cast<size_t>(row) * destination_bytes_per_row;
        auto const* source_row = source.data + static_cast<size_t>(row) * source.bytes_per_row;
        if (source.bytes_per_column == 1) {
            __builtin_memcpy(destination_row, source_row, width);
            continue;
        }
        for (u32 column = 0; column < width; ++column)
            destination_row[column] = source_row[column * source.bytes_per_column];
    }
}

static void convert_picture(AVFrame& destination, ReadablePicture const& source, u32 width, u32 height, SampleConversion const& conversion)
{
    for (u32 row = 0; row < height; ++row) {
        auto* destination_row = destination.data[0] + static_cast<size_t>(row) * destination.linesize[0];
        auto const* luma_row = source.y.data + static_cast<size_t>(row) * source.y.bytes_per_row;
        auto const* blue_chroma_row = source.u.data + static_cast<size_t>(row / 2) * source.u.bytes_per_row;
        auto const* red_chroma_row = source.v.data + static_cast<size_t>(row / 2) * source.v.bytes_per_row;
        for (u32 column = 0; column < width; ++column) {
            i32 luma = luma_row[column * source.y.bytes_per_column];
            i32 blue_chroma = blue_chroma_row[(column / 2) * source.u.bytes_per_column] - 128;
            i32 red_chroma = red_chroma_row[(column / 2) * source.v.bytes_per_column] - 128;
            destination_row[column] = sample_from_fixed_point(conversion.luma_scale * luma + conversion.luma_offset
                + conversion.luma_from_blue_chroma * blue_chroma + conversion.luma_from_red_chroma * red_chroma);
        }
    }

    auto chroma_width = (width + 1) / 2;
    auto chroma_height = (height + 1) / 2;
    for (u32 row = 0; row < chroma_height; ++row) {
        auto* destination_blue_chroma_row = destination.data[1] + static_cast<size_t>(row) * destination.linesize[1];
        auto* destination_red_chroma_row = destination.data[2] + static_cast<size_t>(row) * destination.linesize[2];
        auto const* blue_chroma_row = source.u.data + static_cast<size_t>(row) * source.u.bytes_per_row;
        auto const* red_chroma_row = source.v.data + static_cast<size_t>(row) * source.v.bytes_per_row;
        for (u32 column = 0; column < chroma_width; ++column) {
            i32 blue_chroma = blue_chroma_row[column * source.u.bytes_per_column] - 128;
            i32 red_chroma = red_chroma_row[column * source.v.bytes_per_column] - 128;
            destination_blue_chroma_row[column] = sample_from_fixed_point(conversion.chroma_offset
                + conversion.blue_chroma_from_blue_chroma * blue_chroma + conversion.blue_chroma_from_red_chroma * red_chroma);
            destination_red_chroma_row[column] = sample_from_fixed_point(conversion.chroma_offset
                + conversion.red_chroma_from_blue_chroma * blue_chroma + conversion.red_chroma_from_red_chroma * red_chroma);
        }
    }
}

DecoderErrorOr<void> FFmpegVideoEncoder::load_picture(VideoFrame const& frame)
{
    auto size = frame.size();
    if (size.width() != m_codec_context->width || size.height() != m_codec_context->height)
        return DecoderError::with_description(DecoderErrorCategory::Invalid, "Picture is not the size the encoder was made for"sv);
    auto const& cicp = frame.metadata().color_metadata.cicp;
    auto luma_weights = TRY(luma_weights_of(cicp.matrix_coefficients()));
    auto is_bt601_limited_range = luma_weights == BT601_LUMA_WEIGHTS && cicp.video_full_range_flag() != VideoFullRangeFlag::Full;
    auto picture = TRY(readable_picture_of(frame));

    m_has_loaded_picture = false;
    m_functions.av_frame_unref(m_frame);
    m_frame->width = m_codec_context->width;
    m_frame->height = m_codec_context->height;
    m_frame->format = AV_PIX_FMT_YUV420P;
    if (m_functions.av_frame_get_buffer(m_frame, 0) < 0)
        return DecoderError::with_description(DecoderErrorCategory::Memory, "Failed to allocate encoder frame buffer"sv);

    if (is_bt601_limited_range) {
        auto chroma_size = Subsampling::yuv420().subsampled_size(size);
        copy_plane(m_frame->data[0], m_frame->linesize[0], picture.y, width(), height());
        copy_plane(m_frame->data[1], m_frame->linesize[1], picture.u, static_cast<u32>(chroma_size.width()), static_cast<u32>(chroma_size.height()));
        copy_plane(m_frame->data[2], m_frame->linesize[2], picture.v, static_cast<u32>(chroma_size.width()), static_cast<u32>(chroma_size.height()));
    } else {
        convert_picture(*m_frame, picture, width(), height(), sample_conversion_to_bt601_limited_range(luma_weights, cicp.video_full_range_flag()));
    }
    m_has_loaded_picture = true;
    return {};
}

DecoderErrorOr<Optional<FFmpegVideoEncoder::Frame>> FFmpegVideoEncoder::encode_loaded_picture(AK::Duration timestamp, bool as_keyframe)
{
    if (!m_has_loaded_picture)
        return DecoderError::with_description(DecoderErrorCategory::Invalid, "No picture is loaded to encode"sv);
    m_has_loaded_picture = false;

    m_frame->pts = m_functions.av_rescale_q(timestamp.to_microseconds(), AVRational { 1, 1'000'000 }, TIME_BASE);
    m_frame->pict_type = as_keyframe ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;

    if (auto result = m_functions.avcodec_send_frame(m_codec_context, m_frame); result < 0)
        return DecoderError::format(DecoderErrorCategory::Unknown, "FFmpeg encoder reported error code {:x}", result);

    m_functions.av_packet_unref(m_packet);
    auto result = m_functions.avcodec_receive_packet(m_codec_context, m_packet);
    if (result == AVERROR(EAGAIN))
        return OptionalNone {};
    if (result < 0)
        return DecoderError::format(DecoderErrorCategory::Unknown, "FFmpeg encoder encountered an unexpected error retrieving a frame with code {:x}", result);

    auto data = ByteBuffer::copy(m_packet->data, static_cast<size_t>(m_packet->size));
    if (data.is_error())
        return DecoderError::with_description(DecoderErrorCategory::Memory, "Failed to copy encoded frame bytes"sv);
    return Frame { .data = data.release_value(), .is_keyframe = (m_packet->flags & AV_PKT_FLAG_KEY) != 0 };
}

}
