/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibWeb/MediaClient/RemoteLivePictureSource.h>
#include <LibWeb/MediaClient/RemoteVideoEncoder.h>

namespace MediaClient {

NonnullOwnPtr<RemoteVideoEncoder> RemoteVideoEncoder::create(RemoteLivePictureSource const& source, u64 encoder_id, Media::CodecID codec)
{
    auto const* encoder = RustFFI::media_client_video_encoder_create(&source.rust_source(), encoder_id, to_underlying(codec));
    VERIFY(encoder);
    return adopt_own(*new RemoteVideoEncoder(encoder));
}

RemoteVideoEncoder::RemoteVideoEncoder(RustFFI::RemoteVideoEncoder const* encoder)
    : m_encoder(encoder)
{
}

RemoteVideoEncoder::~RemoteVideoEncoder()
{
    RustFFI::media_client_video_encoder_destroy(m_encoder);
}

}
