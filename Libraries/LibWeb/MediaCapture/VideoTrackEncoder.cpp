/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <LibWeb/MediaCapture/VideoTrackEncoder.h>
#include <LibWeb/MediaClient/RemoteVideoEncoder.h>
#include <LibWeb/MediaClient/RustFFI.h>

namespace Web::MediaCapture {

// VP8 is one of the two codecs every WebRTC endpoint has to be able to receive, and the one of them that the bundled
// FFmpeg can encode.
// https://datatracker.ietf.org/doc/html/rfc7742#section-5
// FIXME: The other is H.264, which most calls settle on when they can. Its encoders are in the system's FFmpeg,
//        which the encoder doesn't use.
static constexpr Array SUPPORTED_CODECS { Media::CodecID::VP8 };

ReadonlySpan<Media::CodecID> VideoTrackEncoder::supported_codecs()
{
    return SUPPORTED_CODECS;
}

extern "C" {
// Called by Bindings/Rust/src/web_rtc/rtc_rtp_capabilities.rs.
void web_video_track_encoder_supported_codecs(ReadonlySpan<Media::CodecID>* codecs);
}

void web_video_track_encoder_supported_codecs(ReadonlySpan<Media::CodecID>* codecs)
{
    *codecs = VideoTrackEncoder::supported_codecs();
}

NonnullRefPtr<VideoTrackEncoder> VideoTrackEncoder::create(Media::CodecID codec, NonnullRefPtr<VideoPictureSource> source)
{
    return adopt_ref(*new VideoTrackEncoder(codec, move(source)));
}

VideoTrackEncoder::VideoTrackEncoder(Media::CodecID codec, NonnullRefPtr<VideoPictureSource> source)
    : m_id(MediaClient::RustFFI::media_client_allocate_encoder_id())
    , m_codec(codec)
{
    m_subscription.on_subscribe = [this](MediaClient::RemoteLivePictureSource const& remote_source) {
        m_remote_encoder = MediaClient::RemoteVideoEncoder::create(remote_source, m_id, m_codec);
    };
    m_subscription.subscribe(*source);
}

VideoTrackEncoder::~VideoTrackEncoder() = default;

}
