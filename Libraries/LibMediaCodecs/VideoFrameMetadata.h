/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Optional.h>
#include <AK/Time.h>
#include <LibGfx/Color.h>
#include <LibGfx/Size.h>
#include <LibIPC/Forward.h>
#include <LibMedia/Subsampling.h>
#include <LibMediaCodecs/Color/ColorMetadata.h>
#include <LibMediaCodecs/Export.h>

namespace Media {

struct MEDIACODECS_API VideoFrameMetadata {
    bool is_valid() const;

    AK::Duration timestamp;
    AK::Duration duration;
    Gfx::IntSize size;
    u8 bit_depth { 0 };
    Subsampling subsampling;
    ColorMetadata color_metadata;
    Optional<Gfx::AlphaType> alpha_type;
    // Set for a frame whose alpha is the luma of a second picture of this depth, sent alongside the frame's pixels.
    Optional<u8> attached_alpha_bit_depth;
};

}

namespace IPC {

template<>
MEDIACODECS_API ErrorOr<void> encode(Encoder&, Media::VideoFrameMetadata const&);

template<>
MEDIACODECS_API ErrorOr<Media::VideoFrameMetadata> decode(Decoder&);

}
