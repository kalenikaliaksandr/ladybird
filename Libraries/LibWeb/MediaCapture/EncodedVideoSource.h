/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/Noncopyable.h>
#include <AK/NonnullRefPtr.h>
#include <AK/Optional.h>
#include <AK/RefCounted.h>
#include <AK/Span.h>
#include <AK/Time.h>
#include <AK/Vector.h>
#include <AK/Weakable.h>
#include <LibGC/Weak.h>
#include <LibGfx/Size.h>
#include <LibMediaCodecs/CodecID.h>
#include <LibWeb/Forward.h>
#include <LibWeb/MediaClient/Forward.h>

namespace Web::MediaCapture {

// One frame of a video track, as its source encoded it.
struct EncodedVideoFrame {
    Media::CodecID codec_id { Media::CodecID::Unknown };
    bool is_key_frame { false };
    MonotonicTime captured_at;
    ReadonlyBytes data;
};

// Something that video comes from already encoded, like a WebRTC receiver, and the tracks it is the source of. A track
// and its clones share a source. Its frames go through the media thread, from a receiver to the playbacks and senders of
// the tracks, and the main thread doesn't see them.
// https://w3c.github.io/mediacapture-main/#track-source
class EncodedVideoSource final
    : public RefCounted<EncodedVideoSource>
    , public Weakable<EncodedVideoSource> {
public:
    // Has a playback show the source's video for as long as this lives, from a key frame on.
    class Playback {
        AK_MAKE_NONCOPYABLE(Playback);
        AK_MAKE_NONMOVABLE(Playback);
        AK_ALLOC_WITH_KMALLOC;

    public:
        Playback(EncodedVideoSource const&, MediaClient::RemoteLiveSource const&, bool track_gives_frames);
        ~Playback();

        void set_track_gives_frames(bool);

    private:
        u64 const m_source_id;
        u64 const m_id;
    };

    // A source that no receiver feeds is given its frames by deliver(), and is asked for key frames by the function.
    static NonnullRefPtr<EncodedVideoSource> create(Function<void()> request_key_frame = nullptr);
    static RefPtr<EncodedVideoSource> find(u64 id);
    ~EncodedVideoSource();

    // The media thread knows the source by this.
    u64 id() const { return m_id; }

    void add_track(MediaStreamTrack&);
    void remove_track(MediaStreamTrack&);
    bool has_tracks() const;

    void deliver(EncodedVideoFrame const&);

    void request_key_frame();
    void key_frame_was_requested_from_main_thread();

    // Known from the source's first key frame on.
    Optional<Gfx::IntSize> picture_size() const { return m_picture_size; }
    void set_picture_size(Gfx::IntSize);

private:
    explicit EncodedVideoSource(Function<void()> request_key_frame);

    u64 const m_id;
    Vector<GC::Weak<MediaStreamTrack>> m_tracks;
    Function<void()> m_request_key_frame;
    Optional<Gfx::IntSize> m_picture_size;
};

}
