/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AtomicRefCounted.h>
#include <LibCore/EventLoop.h>
#include <LibMediaCodecs/Limits.h>
#include <LibWeb/MediaCapture/AudioTrackSource.h>
#include <LibWeb/MediaCapture/TrackMedia.h>
#include <LibWeb/MediaClient/Client.h>
#include <LibWeb/MediaClient/RemoteLiveAudioSource.h>

namespace Web::MediaCapture {

struct AudioTrackRingWriter final : public AtomicRefCounted<AudioTrackRingWriter> {
    NonnullRefPtr<Core::WeakEventLoopReference> main_thread_event_loop;
    // Only the producing thread uses the ring, and only the main thread the source.
    Optional<Audio::SharedAudioFrameRing> ring;
    WeakPtr<AudioTrackSource> source;

    AudioTrackRingWriter(NonnullRefPtr<Core::WeakEventLoopReference> main_thread_event_loop, WeakPtr<AudioTrackSource> source)
        : main_thread_event_loop(move(main_thread_event_loop))
        , source(move(source))
    {
    }
};

AudioTrackSource::AudioTrackSource(AudioFrameFanout& fanout, OpenMicrophone open_microphone)
    : m_fanout(fanout)
    , m_sink(adopt_ref(*new AudioFrameSink))
    , m_open_microphone(move(open_microphone))
{
    if (m_open_microphone)
        return;

    auto writer = adopt_ref(*new AudioTrackRingWriter(Core::EventLoop::current_weak(), make_weak_ptr()));
    m_sink->on_frames = [writer](float const* samples, size_t frames, u8 channels, u32 rate, MonotonicTime captured_at) {
        if (Media::audio_sample_rate_is_outside_limits(rate) || channels == 0 || channels > 32)
            return;
        if (!writer->ring.has_value() || writer->ring->sample_rate() != rate || writer->ring->channel_count() != channels) {
            auto ring = Audio::SharedAudioFrameRing::create(rate, channels, max(rate / 4, 1024u));
            if (ring.is_error()) {
                dbgln("AudioTrackSource: Unable to create a ring for a track's audio: {}", ring.error());
                return;
            }
            writer->ring = ring.release_value();
            writer->main_thread_event_loop->deferred_invoke([writer, ring = *writer->ring] {
                if (auto source = writer->source.strong_ref())
                    source->set_ring(ring);
            });
        }
        writer->ring->try_push_captured({ samples, frames * channels }, captured_at);
    };
    m_fanout->add_sink(m_sink);
}

AudioTrackSource::~AudioTrackSource()
{
    m_fanout->remove_sink(m_sink);
}

AudioTrackSource::Subscription::Subscription(AudioTrackSource& source, Function<void(MediaClient::RemoteLiveAudioSource const&)> on_subscribe)
    : m_source(source)
    , m_on_subscribe(move(on_subscribe))
{
    source.m_subscriptions.append(this);
    source.ensure_remote_source(this);
}

AudioTrackSource::Subscription::~Subscription()
{
    m_source->m_subscriptions.remove_first_matching([this](auto* subscription) { return subscription == this; });
}

void AudioTrackSource::ensure_remote_source(Subscription* joining)
{
    if (m_remote_source) {
        if (joining)
            joining->m_on_subscribe(*m_remote_source);
        return;
    }
    auto client = MediaClient::Client::acquire();
    if (client.is_error())
        return;

    m_remote_source = MediaClient::RemoteLiveAudioSource::create(*client.value(), [weak_self = make_weak_ptr()] {
        if (auto self = weak_self.strong_ref()) {
            self->m_remote_source = nullptr;
            self->close_microphone();
            self->ensure_remote_source();
        }
    });
    m_remote_source->set_silenced(m_is_silenced);
    give_ring_to_media_server();
    for (auto* subscription : m_subscriptions)
        subscription->m_on_subscribe(*m_remote_source);
    open_microphone();
}

void AudioTrackSource::set_ring(Audio::SharedAudioFrameRing ring)
{
    m_ring = move(ring);
    if (m_remote_source)
        give_ring_to_media_server();
    else
        ensure_remote_source();
}

void AudioTrackSource::give_ring_to_media_server()
{
    if (!m_ring.has_value())
        return;
    if (auto result = m_remote_source->set_ring(*m_ring); result.is_error())
        dbgln("AudioTrackSource: Unable to give the media server a track's audio: {}", result.error());
}

void AudioTrackSource::set_silenced(bool silenced)
{
    m_is_silenced = silenced;
    if (m_remote_source)
        m_remote_source->set_silenced(silenced);
}

void AudioTrackSource::open_microphone()
{
    close_microphone();
    auto promise = m_open_microphone ? m_open_microphone() : nullptr;
    if (!promise)
        return;

    auto request_id = m_microphone_request_id;
    promise->when_resolved([weak_self = make_weak_ptr(), request_id](NonnullRefPtr<Audio::RecordStream>& stream) {
        auto self = weak_self.strong_ref();
        if (!self || self->m_microphone_request_id != request_id || !self->m_remote_source)
            return;
        if (auto result = self->m_remote_source->set_ring(*stream->ring_for_another_process()); result.is_error()) {
            dbgln("AudioTrackSource: Unable to give the media server a microphone: {}", result.error());
            return;
        }
        self->m_microphone = stream;
        stream->on_capture_lost = [weak_self, request_id] {
            if (auto self = weak_self.strong_ref(); self && self->m_microphone_request_id == request_id)
                self->open_microphone();
        };
    });
    promise->when_rejected([](Error& error) {
        dbgln("AudioTrackSource: Unable to open a microphone for the media server: {}", error);
    });
}

void AudioTrackSource::close_microphone()
{
    ++m_microphone_request_id;
    m_microphone = nullptr;
}

}
