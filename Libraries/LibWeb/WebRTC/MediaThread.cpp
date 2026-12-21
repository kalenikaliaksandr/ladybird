/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/EventLoop.h>
#include <LibWeb/HTML/DedicatedWorkerThreadLink.h>
#include <LibWeb/MediaCapture/EncodedVideoSource.h>
#include <LibWeb/MediaCapture/MediaStreamTrack.h>
#include <LibWeb/WebRTC/MediaThread.h>
#include <LibWeb/WebRTC/RTCPeerConnection.h>
#include <LibWeb/WebRTC/RTCRtpReceiver.h>
#include <LibWeb/WebRTC/RTCRtpScriptTransform.h>
#include <LibWeb/WebRTC/RTCRtpSender.h>
#include <LibWeb/WebRTC/WebRTCAgent.h>
#include <LibWebRTCClient/Client.h>

namespace Web::WebRTC {

extern "C" {
// Called by Rust/src/webrtc on the media thread.
void web_rtc_media_thread_transform_frame(void* worker, u64 transform_id, RustFFI::FfiTransformableFrame const*);
void web_rtc_media_thread_deliver_audio(void* output, ReadonlySpan<float> interleaved_samples, u8 channel_count, u32 sample_rate, i64 captured_at_nanoseconds);
void web_rtc_media_thread_did_receive_frame(RustFFI::FfiReceivedFrame const*);
void web_rtc_media_thread_did_deliver_frame(u64 pc_id, u64 receiver_id, u32 ssrc, u32 rtp_timestamp, i64 delivered_at_nanoseconds);
void web_rtc_media_thread_did_learn_picture_size(u64 video_source_id, i32 width, i32 height);
void web_rtc_media_thread_request_key_frame_on_main_thread(u64 video_source_id);
}

static Core::WeakEventLoopReference& main_thread_event_loop()
{
    // NB: The main thread calls this first, before the media thread has any work.
    static auto& event_loop = Core::EventLoop::current_weak().leak_ref();
    return event_loop;
}

void web_rtc_media_thread_transform_frame(void* worker, u64 transform_id, RustFFI::FfiTransformableFrame const* frame)
{
    auto payload = ByteBuffer::copy(frame->payload);
    if (payload.is_error())
        return;
    EncodedFrame encoded_frame {
        .payload = payload.release_value(),
        .ssrc = frame->ssrc,
        .payload_type = frame->payload_type,
        .rtp_timestamp = frame->rtp_timestamp,
        .sequence_number = frame->sequence_number,
        .sender_pipeline = frame->sender_pipeline,
        .video = {},
    };
    if (frame->is_video) {
        encoded_frame.video = EncodedFrame::Video {
            .codec = static_cast<Media::CodecID>(frame->video.codec),
            .is_key_frame = frame->video.is_key_frame,
            .frame_id = frame->video.frame_id,
            .receiver_id = frame->video.receiver_id,
        };
    }
    static_cast<HTML::DedicatedWorkerThreadLink*>(worker)->rtc_transform_encoded_frame(transform_id, move(encoded_frame));
}

void web_rtc_media_thread_deliver_audio(void* output, ReadonlySpan<float> interleaved_samples, u8 channel_count, u32 sample_rate, i64 captured_at_nanoseconds)
{
    auto captured_at = MonotonicTime {} + AK::Duration::from_nanoseconds(captured_at_nanoseconds);
    static_cast<MediaCapture::AudioFrameFanout*>(output)->deliver(interleaved_samples.data(), interleaved_samples.size() / channel_count, channel_count, sample_rate, captured_at);
}

void web_rtc_media_thread_did_receive_frame(RustFFI::FfiReceivedFrame const* frame)
{
    auto audio_level = frame->audio_level < 0 ? Optional<u8> {} : static_cast<u8>(frame->audio_level);
    main_thread_event_loop().deferred_invoke([pc_id = frame->pc_id, receiver_id = frame->receiver_id, ssrc = frame->ssrc, rtp_timestamp = frame->rtp_timestamp, csrcs = Vector<u32> { frame->csrcs }, audio_level, csrc_levels = Vector<u8> { frame->csrc_levels }] {
        if (auto connection = WebRTCAgent::the().find_peer_connection(pc_id))
            connection->on_frame_received(receiver_id, ssrc, rtp_timestamp, csrcs, audio_level, csrc_levels);
    });
}

void web_rtc_media_thread_did_deliver_frame(u64 pc_id, u64 receiver_id, u32 ssrc, u32 rtp_timestamp, i64 delivered_at_nanoseconds)
{
    main_thread_event_loop().deferred_invoke([pc_id, receiver_id, ssrc, rtp_timestamp, delivered_at_nanoseconds] {
        if (auto connection = WebRTCAgent::the().find_peer_connection(pc_id))
            connection->on_frame_delivered(receiver_id, ssrc, rtp_timestamp, MonotonicTime {} + AK::Duration::from_nanoseconds(delivered_at_nanoseconds));
    });
}

void web_rtc_media_thread_did_learn_picture_size(u64 video_source_id, i32 width, i32 height)
{
    main_thread_event_loop().deferred_invoke([video_source_id, width, height] {
        if (auto source = MediaCapture::EncodedVideoSource::find(video_source_id))
            source->set_picture_size({ width, height });
    });
}

void web_rtc_media_thread_request_key_frame_on_main_thread(u64 video_source_id)
{
    main_thread_event_loop().deferred_invoke([video_source_id] {
        if (auto source = MediaCapture::EncodedVideoSource::find(video_source_id))
            source->key_frame_was_requested_from_main_thread();
    });
}

template<typename SenderOrReceiver>
static RustFFI::FfiFrameTransform transform_of(SenderOrReceiver const& sender_or_receiver)
{
    auto script_transform = sender_or_receiver.script_transform();
    auto worker = script_transform ? script_transform->worker() : nullptr;
    return {
        .has_transform = sender_or_receiver.has_transform(),
        .script_worker = {
            worker.ptr(),
            [](void* worker) { static_cast<HTML::DedicatedWorkerThreadLink*>(worker)->ref(); },
            [](void* worker) { static_cast<HTML::DedicatedWorkerThreadLink*>(worker)->unref(); },
        },
        .script_transform_id = script_transform ? script_transform->transform_id() : 0,
    };
}

static RustFFI::FfiSender describe_sender(RTCRtpSender const& sender, u8 payload_type)
{
    return {
        .sender_id = sender.sender_id(),
        .ssrc = sender.ssrc(),
        .payload_type = payload_type,
        .transform = transform_of(sender),
    };
}

namespace MediaThread {

void add_video_source(u64 video_source_id)
{
    (void)main_thread_event_loop();
    RustFFI::web_rtc_media_thread_add_video_source(video_source_id);
}

NonnullRefPtr<IPC::ThreadSafeMessagePoster> connect(WebRTCClient::Client& client)
{
    (void)main_thread_event_loop();
    auto poster = IPC::ThreadSafeMessagePoster::create(client.transport());
    RustFFI::web_rtc_media_thread_connect(poster->to_ffi_with_one_reference());
    return poster;
}

void disconnect(IPC::ThreadSafeMessagePoster& poster)
{
    poster.detach_from_transport();
    RustFFI::web_rtc_media_thread_disconnect();
}

void start_audio_sender(RTCRtpSender const& sender, u8 payload_type, u64 encoder_id)
{
    RustFFI::web_rtc_media_thread_start_audio_sender(describe_sender(sender, payload_type), encoder_id);
}

void start_video_sender(RTCRtpSender const& sender, u8 payload_type, Media::CodecID codec)
{
    RustFFI::web_rtc_media_thread_start_video_sender(describe_sender(sender, payload_type), to_underlying(codec));
}

void set_sender_transform(RTCRtpSender const& sender)
{
    RustFFI::web_rtc_media_thread_set_sender_transform(sender.sender_id(), transform_of(sender));
}

void start_receiver(u64 pc_id, u64 receiver_id, RTCRtpReceiver const& receiver)
{
    RustFFI::FfiReceiver description { .pc_id = pc_id, .receiver_id = receiver_id, .transform = transform_of(receiver) };
    if (auto source = receiver.encoded_video_source()) {
        RustFFI::web_rtc_media_thread_start_video_receiver(description, source->id());
        return;
    }
    RustFFI::web_rtc_media_thread_start_audio_receiver(description,
        {
            &receiver.track()->media().audio_fanout(),
            [](void* output) { static_cast<MediaCapture::AudioFrameFanout*>(output)->ref(); },
            [](void* output) { static_cast<MediaCapture::AudioFrameFanout*>(output)->unref(); },
        });
}

void set_receiver_transform(u64 receiver_id, RTCRtpReceiver const& receiver)
{
    RustFFI::web_rtc_media_thread_set_receiver_transform(receiver_id, transform_of(receiver));
}

void take_transformed_frame(u64 transform_id, EncodedFrame const& frame)
{
    RustFFI::FfiTransformableFrame transformed_frame {
        .payload = frame.payload.bytes(),
        .ssrc = frame.ssrc,
        .payload_type = frame.payload_type,
        .rtp_timestamp = frame.rtp_timestamp,
        .sequence_number = frame.sequence_number,
        .sender_pipeline = frame.sender_pipeline,
        .is_video = frame.video.has_value(),
        .video = {},
    };
    if (frame.video.has_value()) {
        transformed_frame.video = {
            .codec = to_underlying(frame.video->codec),
            .is_key_frame = frame.video->is_key_frame,
            .frame_id = frame.video->frame_id,
            .receiver_id = frame.video->receiver_id,
        };
    }
    RustFFI::web_rtc_media_thread_take_transformed_frame(transform_id, &transformed_frame);
}

}

}
