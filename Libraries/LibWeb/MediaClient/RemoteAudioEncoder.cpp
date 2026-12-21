/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibWeb/MediaClient/RemoteAudioEncoder.h>
#include <LibWeb/MediaClient/RemoteLiveAudioSource.h>

namespace MediaClient {

NonnullOwnPtr<RemoteAudioEncoder> RemoteAudioEncoder::create(RemoteLiveAudioSource const& source, u64 encoder_id, Media::CodecID codec, Function<void()> on_refused)
{
    auto const* encoder = RustFFI::media_client_audio_encoder_create(
        &source.rust_source(), encoder_id, to_underlying(codec), new Function<void()>(move(on_refused)),
        [](void* context) { (*static_cast<Function<void()>*>(context))(); },
        [](void* context) { delete static_cast<Function<void()>*>(context); });
    VERIFY(encoder);
    return adopt_own(*new RemoteAudioEncoder(encoder));
}

RemoteAudioEncoder::RemoteAudioEncoder(RustFFI::RemoteAudioEncoder const* encoder)
    : m_encoder(encoder)
{
}

RemoteAudioEncoder::~RemoteAudioEncoder()
{
    RustFFI::media_client_audio_encoder_destroy(m_encoder);
}

}
