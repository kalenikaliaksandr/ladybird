/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/EventLoop.h>
#include <LibWeb/HTML/DedicatedWorkerThreadLink.h>
#include <LibWeb/WebRTC/MediaThread.h>
#include <LibWeb/WebRTC/RTCPeerConnection.h>
#include <LibWeb/WebRTC/RTCRtpScriptTransform.h>
#include <LibWeb/WebRTC/RTCRtpSender.h>
#include <LibWeb/WebRTC/WebRTCAgent.h>
#include <LibWebRTCClient/Client.h>

namespace Web::WebRTC {

extern "C" {
// Called by Rust/src/webrtc on the media thread.
void web_rtc_media_thread_transform_frame(void* worker, u64 transform_id, RustFFI::FfiTransformableFrame const*);
void web_rtc_media_thread_request_key_frame_on_main_thread(u64 pc_id, u64 sender_id);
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
        };
    }
    static_cast<HTML::DedicatedWorkerThreadLink*>(worker)->rtc_transform_encoded_frame(transform_id, move(encoded_frame));
}

void web_rtc_media_thread_request_key_frame_on_main_thread(u64 pc_id, u64 sender_id)
{
    main_thread_event_loop().deferred_invoke([pc_id, sender_id] {
        if (auto connection = WebRTCAgent::the().find_peer_connection(pc_id))
            connection->on_key_frame_requested(sender_id);
    });
}

static RustFFI::FfiFrameTransform transform_of(RTCRtpSender const& sender)
{
    auto script_transform = sender.script_transform();
    auto worker = script_transform ? script_transform->worker() : nullptr;
    return {
        .has_transform = sender.has_transform(),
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

void send_transformed_frame(u64 transform_id, EncodedFrame const& frame)
{
    RustFFI::web_rtc_media_thread_send_transformed_frame(transform_id, frame.sender_pipeline, frame.rtp_timestamp, frame.payload.bytes());
}

}

}
