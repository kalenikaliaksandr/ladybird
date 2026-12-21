/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/NonnullRefPtr.h>
#include <AK/OwnPtr.h>
#include <AK/RefCounted.h>
#include <AK/Span.h>
#include <LibMediaCodecs/CodecID.h>
#include <LibWeb/MediaCapture/VideoPictureSource.h>

namespace MediaClient {

class RemoteVideoEncoder;

}

namespace Web::MediaCapture {

// Has a track's pictures encoded in the MediaServer, which gives the frames to the media thread.
class VideoTrackEncoder final : public RefCounted<VideoTrackEncoder> {
public:
    // Supported codecs, in preference order.
    static ReadonlySpan<Media::CodecID> supported_codecs();

    static NonnullRefPtr<VideoTrackEncoder> create(Media::CodecID, NonnullRefPtr<VideoPictureSource>);
    ~VideoTrackEncoder();

    // The media thread knows the encoder's frames by this, whichever MediaServer they come from.
    u64 id() const { return m_id; }

private:
    VideoTrackEncoder(Media::CodecID, NonnullRefPtr<VideoPictureSource>);

    u64 const m_id;
    Media::CodecID const m_codec;
    VideoPictureSource::Subscription m_subscription;
    OwnPtr<MediaClient::RemoteVideoEncoder> m_remote_encoder;
};

}
