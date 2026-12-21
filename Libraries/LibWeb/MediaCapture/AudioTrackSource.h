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
#include <AK/OwnPtr.h>
#include <AK/RefCounted.h>
#include <AK/RefPtr.h>
#include <AK/Vector.h>
#include <AK/WeakPtr.h>
#include <LibAudio/RecordStream.h>
#include <LibAudio/SharedAudioFrameRing.h>

namespace MediaClient {

class RemoteLiveAudioSource;

}

namespace Web::MediaCapture {

class AudioFrameFanout;
struct AudioFrameSink;

// The audio of a track for the MediaServer, however many playbacks and senders use it there. The samples go through
// shared memory, where a busy main thread can't hold them up: those of a microphone from the AudioServer, and those of
// any other track from the thread that produces them.
class AudioTrackSource final
    : public RefCounted<AudioTrackSource>
    , public Weakable<AudioTrackSource> {
public:
    class Subscription {
        AK_MAKE_NONCOPYABLE(Subscription);
        AK_MAKE_NONMOVABLE(Subscription);
        AK_ALLOC_WITH_KMALLOC;

    public:
        Subscription(AudioTrackSource&, Function<void(MediaClient::RemoteLiveAudioSource const&)>);
        ~Subscription();

    private:
        friend class AudioTrackSource;
        NonnullRefPtr<AudioTrackSource> m_source;
        Function<void(MediaClient::RemoteLiveAudioSource const&)> m_on_subscribe;
    };

    // Opens a stream of the track's microphone for the MediaServer to read, or returns null once the track has ended.
    using OpenMicrophone = Function<RefPtr<Audio::RecordStream::CreatePromise>()>;

    AudioTrackSource(AudioFrameFanout&, OpenMicrophone);
    ~AudioTrackSource();

    void set_silenced(bool);
    void close_microphone();

private:
    void ensure_remote_source(Subscription* joining = nullptr);
    void open_microphone();
    void set_ring(Audio::SharedAudioFrameRing);
    void give_ring_to_media_server();

    NonnullRefPtr<AudioFrameFanout> m_fanout;
    Vector<Subscription*> m_subscriptions;
    NonnullRefPtr<AudioFrameSink> m_sink;
    OwnPtr<MediaClient::RemoteLiveAudioSource> m_remote_source;
    Optional<Audio::SharedAudioFrameRing> m_ring;
    OpenMicrophone m_open_microphone;
    RefPtr<Audio::RecordStream> m_microphone;
    u64 m_microphone_request_id { 0 };
    bool m_is_silenced { false };
};

}
