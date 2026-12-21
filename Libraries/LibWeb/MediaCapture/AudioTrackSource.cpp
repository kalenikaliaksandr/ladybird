/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Atomic.h>
#include <AK/ByteBuffer.h>
#include <LibCore/EventLoop.h>
#include <LibMediaCodecs/Limits.h>
#include <LibWeb/MediaCapture/AudioTrackSource.h>
#include <LibWeb/MediaCapture/TrackMedia.h>
#include <LibWeb/MediaClient/Client.h>
#include <LibWeb/MediaClient/RemoteLiveAudioSource.h>

namespace Web::MediaCapture {

struct AudioDeliveryState final : public AtomicRefCounted<AudioDeliveryState> {
    RefPtr<Core::WeakEventLoopReference> main_loop;
    Atomic<i64> pending_nanoseconds { 0 };
    // Only the producing thread advances the clock. Only the main thread looks up the source.
    AK::Duration next_start;
    WeakPtr<AudioTrackSource> source;
};

AudioTrackSource::AudioTrackSource(AudioFrameFanout& fanout, OpenMicrophone open_microphone)
    : m_fanout(fanout)
    , m_sink(adopt_ref(*new AudioFrameSink))
    , m_open_microphone(move(open_microphone))
{
    if (m_open_microphone)
        return;

    auto state = adopt_ref(*new AudioDeliveryState);
    state->main_loop = Core::EventLoop::current_weak();
    state->source = make_weak_ptr();
    m_sink->on_frames = [state](float const* samples, size_t frames, u8 channels, u32 rate, MonotonicTime captured_at) {
        if (Media::audio_sample_rate_is_outside_limits(rate) || channels == 0 || channels > 32)
            return;

        static constexpr auto maximum_wait = AK::Duration::from_milliseconds(100);
        auto start = state->next_start;
        auto duration = AK::Duration::from_time_units(static_cast<i64>(frames), 1, rate);
        state->next_start += duration;
        auto loop = state->main_loop->take();
        auto pending = AK::Duration::from_nanoseconds(state->pending_nanoseconds.load());
        if (!loop || (!pending.is_zero() && pending + duration > maximum_wait))
            return;
        auto pcm = ByteBuffer::copy(samples, frames * channels * sizeof(float));
        if (pcm.is_error())
            return;
        state->pending_nanoseconds.fetch_add(duration.to_nanoseconds());
        loop->deferred_invoke([state, pcm = pcm.release_value(), channels, rate, captured_at, start, duration, queued_at = MonotonicTime::now()] {
            state->pending_nanoseconds.fetch_sub(duration.to_nanoseconds());
            auto source = state->source.strong_ref();
            if (!source || MonotonicTime::now() - queued_at > maximum_wait)
                return;
            source->ensure_remote_source();
            if (source->m_remote_source)
                source->m_remote_source->add_samples(captured_at, start, rate, channels, pcm);
        });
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
    for (auto* subscription : m_subscriptions)
        subscription->m_on_subscribe(*m_remote_source);
    open_microphone();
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
