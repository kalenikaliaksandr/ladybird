/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/HashMap.h>
#include <AK/NeverDestroyed.h>
#include <LibGC/WeakInlines.h>
#include <LibWeb/MediaCapture/EncodedVideoSource.h>
#include <LibWeb/MediaCapture/MediaStreamTrack.h>
#include <LibWeb/MediaClient/RemoteLiveSource.h>
#include <LibWeb/WebRTC/MediaThread.h>
#include <LibWeb/WebRTC/RustFFI.h>

namespace Web::MediaCapture {

static HashMap<u64, EncodedVideoSource*>& sources_by_id()
{
    static NeverDestroyed<HashMap<u64, EncodedVideoSource*>> sources;
    return *sources;
}

// For a source or for a playback of one, which the media thread knows by it. None is zero.
static u64 allocate_id()
{
    static u64 s_last_id = 0;
    return ++s_last_id;
}

EncodedVideoSource::Playback::Playback(EncodedVideoSource const& source, MediaClient::RemoteLiveSource const& live_source, bool track_gives_frames)
    : m_source_id(source.id())
    , m_id(allocate_id())
{
    WebRTC::RustFFI::web_rtc_media_thread_play_video_source(m_source_id, m_id, &live_source.rust_live_source(), track_gives_frames);
}

EncodedVideoSource::Playback::~Playback()
{
    WebRTC::RustFFI::web_rtc_media_thread_stop_video_playback(m_source_id, m_id);
}

void EncodedVideoSource::Playback::set_track_gives_frames(bool track_gives_frames)
{
    WebRTC::RustFFI::web_rtc_media_thread_set_video_playback_gets_frames(m_source_id, m_id, track_gives_frames);
}

NonnullRefPtr<EncodedVideoSource> EncodedVideoSource::create(Function<void()> request_key_frame)
{
    return adopt_ref(*new EncodedVideoSource(move(request_key_frame)));
}

RefPtr<EncodedVideoSource> EncodedVideoSource::find(u64 id)
{
    return sources_by_id().get(id).value_or(nullptr);
}

EncodedVideoSource::EncodedVideoSource(Function<void()> request_key_frame)
    : m_id(allocate_id())
    , m_request_key_frame(move(request_key_frame))
{
    sources_by_id().set(m_id, this);
    WebRTC::MediaThread::add_video_source(m_id);
}

EncodedVideoSource::~EncodedVideoSource()
{
    WebRTC::RustFFI::web_rtc_media_thread_remove_video_source(m_id);
    sources_by_id().remove(m_id);
}

void EncodedVideoSource::add_track(MediaStreamTrack& track)
{
    m_tracks.append(track);
}

void EncodedVideoSource::remove_track(MediaStreamTrack& track)
{
    m_tracks.remove_all_matching([&](auto const& existing) { return !existing || existing.ptr().ptr() == &track; });
}

bool EncodedVideoSource::has_tracks() const
{
    return any_of(m_tracks, [](auto const& track) { return static_cast<bool>(track); });
}

void EncodedVideoSource::deliver(EncodedVideoFrame const& frame)
{
    WebRTC::RustFFI::web_rtc_media_thread_deliver_video_frame(m_id, to_underlying(frame.codec_id), frame.is_key_frame, frame.captured_at.nanoseconds(), frame.data);
}

void EncodedVideoSource::request_key_frame()
{
    WebRTC::RustFFI::web_rtc_media_thread_request_key_frame_from_video_source(m_id);
}

void EncodedVideoSource::key_frame_was_requested_from_main_thread()
{
    if (m_request_key_frame)
        m_request_key_frame();
}

void EncodedVideoSource::set_picture_size(Gfx::IntSize size)
{
    m_picture_size = size;
    // NB: A sender of a track that gives no video can send black frames once it knows a size for them.
    auto tracks = m_tracks;
    for (auto const& track : tracks) {
        if (track)
            track->media().notify_video_sinks_of_output_change();
    }
}

}
