/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Noncopyable.h>
#include <LibMediaCodecs/AudioBlock.h>
#include <LibMediaCodecs/FFmpeg/FFmpegAudioConverter.h>
#include <LibWeb/MediaCapture/MediaStreamTrack.h>

namespace Web::WebAudio {

extern "C" {
// Defined in Bindings/Rust/src/web_audio/media_stream_audio_source_node.rs.
void web_rust_media_source_ring_push(void const* ring, ReadonlySpan<float> interleaved_samples);
void web_rust_media_source_ring_release(void const* ring);

// Called by Bindings/Rust/src/web_audio/media_stream_audio_source_node.rs.
MediaCapture::AudioFrameSink* web_audio_media_source_attach(MediaCapture::MediaStreamTrack*, void const* ring, u32 channel_count, float sample_rate);
void web_audio_media_source_detach(MediaCapture::MediaStreamTrack*, MediaCapture::AudioFrameSink*);
}

// A reference to the ring that the render node reads.
class AudioFrameRing {
    AK_MAKE_NONCOPYABLE(AudioFrameRing);
    AK_MAKE_NONMOVABLE(AudioFrameRing);
    AK_ALLOC_WITH_KMALLOC;

public:
    explicit AudioFrameRing(void const* ring)
        : m_ring(ring)
    {
    }
    ~AudioFrameRing() { web_rust_media_source_ring_release(m_ring); }

    void push_frames_if_enough_room(ReadonlySpan<float> interleaved_samples) { web_rust_media_source_ring_push(m_ring, interleaved_samples); }

private:
    void const* m_ring;
};

MediaCapture::AudioFrameSink* web_audio_media_source_attach(MediaCapture::MediaStreamTrack* track, void const* rust_ring, u32 output_channels, float sample_rate)
{
    auto ring = make<AudioFrameRing>(rust_ring);
    auto converter = Media::FFmpeg::FFmpegAudioConverter::try_create();
    if (converter.is_error())
        return nullptr;
    auto channel_map = output_channels == 1 ? Audio::ChannelMap::mono() : Audio::ChannelMap::stereo();
    if (converter.value()->set_output_sample_specification(Audio::SampleSpecification(static_cast<u32>(sample_rate), channel_map)).is_error())
        return nullptr;

    auto sink = adopt_ref(*new MediaCapture::AudioFrameSink);
    sink->on_frames = [ring = move(ring), converter = converter.release_value(), channel_map, output_channels, frames_received = u64 { 0 }, scratch = Vector<float>()](float const* samples, size_t frame_count, u8 channels, u32 sample_rate, MonotonicTime) mutable {
        // Own the conversion state and reference only the ring, never the GC-managed source node.
        if (frame_count == 0 || channels == 0 || sample_rate == 0)
            return;
        Media::AudioBlock input;
        auto timestamp = AK::Duration::from_microseconds(static_cast<i64>(frames_received) * 1'000'000 / sample_rate);
        frames_received += frame_count;
        input.initialize(Audio::SampleSpecification(sample_rate, channel_map), timestamp, frame_count);
        for (size_t channel = 0; channel < output_channels; ++channel) {
            auto output = input.channel_data(channel);
            for (size_t frame = 0; frame < frame_count; ++frame)
                output[frame] = samples[frame * channels + (channel < channels ? channel : 0)];
        }
        if (converter->push_block(input).is_error())
            return;
        while (true) {
            Media::AudioBlock converted;
            if (converter->retrieve_block(converted).is_error() || converted.is_empty())
                break;
            scratch.resize(converted.frame_count() * output_channels);
            for (size_t frame = 0; frame < converted.frame_count(); ++frame) {
                for (size_t channel = 0; channel < output_channels; ++channel)
                    scratch[frame * output_channels + channel] = converted.channel_data(channel)[frame];
            }
            ring->push_frames_if_enough_room(scratch);
        }
    };
    track->media().add_audio_sink(*sink);
    return &sink.leak_ref();
}

void web_audio_media_source_detach(MediaCapture::MediaStreamTrack* track, MediaCapture::AudioFrameSink* sink)
{
    track->media().remove_audio_sink(*sink);
    sink->unref();
}

}
