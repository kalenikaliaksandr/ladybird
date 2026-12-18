/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibIPC/Decoder.h>
#include <LibIPC/Encoder.h>
#include <LibMedia/Limits.h>

#include "VideoFrameMetadata.h"

namespace Media {

bool VideoFrameMetadata::is_valid() const
{
    if (duration.is_negative())
        return false;
    if (bit_depth != 8 && bit_depth != 10 && bit_depth != 12)
        return false;
    if (size.width() < 1 || size.height() < 1)
        return false;
    if (video_frame_exceeds_limits(size.width(), size.height()))
        return false;
    // No frame is made with an identity matrix on subsampled planes.
    if (color_metadata.cicp.matrix_coefficients() == MatrixCoefficients::Identity && subsampling != Subsampling::yuv444())
        return false;
    if (alpha_type.has_value() && alpha_type != Gfx::AlphaType::Premultiplied && alpha_type != Gfx::AlphaType::Unpremultiplied)
        return false;
    if (attached_alpha_bit_depth.has_value()) {
        if (!alpha_type.has_value())
            return false;
        if (attached_alpha_bit_depth != 8 && attached_alpha_bit_depth != 10 && attached_alpha_bit_depth != 12)
            return false;
    }
    return true;
}

}

namespace IPC {

template<>
ErrorOr<void> encode(Encoder& encoder, Media::VideoFrameMetadata const& metadata)
{
    TRY(encoder.encode(metadata.timestamp));
    TRY(encoder.encode(metadata.duration));
    TRY(encoder.encode(metadata.size));
    TRY(encoder.encode(metadata.bit_depth));
    TRY(encoder.encode(metadata.subsampling.x()));
    TRY(encoder.encode(metadata.subsampling.y()));
    TRY(encoder.encode(metadata.color_metadata));
    TRY(encoder.encode(metadata.alpha_type));
    TRY(encoder.encode(metadata.attached_alpha_bit_depth));
    return {};
}

template<>
ErrorOr<Media::VideoFrameMetadata> decode(Decoder& decoder)
{
    Media::VideoFrameMetadata metadata;
    metadata.timestamp = TRY(decoder.decode<AK::Duration>());
    metadata.duration = TRY(decoder.decode<AK::Duration>());
    metadata.size = TRY(decoder.decode<Gfx::IntSize>());
    metadata.bit_depth = TRY(decoder.decode<u8>());
    metadata.subsampling = Media::Subsampling {
        TRY(decoder.decode<bool>()),
        TRY(decoder.decode<bool>()),
    };
    metadata.color_metadata = TRY(decoder.decode<Media::ColorMetadata>());
    metadata.alpha_type = TRY(decoder.decode<Optional<Gfx::AlphaType>>());
    metadata.attached_alpha_bit_depth = TRY(decoder.decode<Optional<u8>>());
    if (!metadata.is_valid())
        return Error::from_string_literal("Video frame metadata describes a frame that could not have been decoded");
    return metadata;
}

}
