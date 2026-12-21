/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/EventLoop.h>
#include <LibWeb/WebRTC/MediaThread.h>
#include <LibWeb/WebRTC/RTCPeerConnection.h>
#include <LibWeb/WebRTC/RustFFI.h>
#include <LibWeb/WebRTC/WebRTCAgent.h>
#include <LibWebRTCClient/Client.h>

namespace Web::WebRTC {

extern "C" {
// Called by Rust/src/webrtc/media_thread.rs on the media thread.
void web_rtc_media_thread_request_key_frame_on_main_thread(u64 pc_id, u64 sender_id);
}

static Core::WeakEventLoopReference& main_thread_event_loop()
{
    // NB: The main thread calls this first, before the media thread has any work.
    static auto& event_loop = Core::EventLoop::current_weak().leak_ref();
    return event_loop;
}

void web_rtc_media_thread_request_key_frame_on_main_thread(u64 pc_id, u64 sender_id)
{
    main_thread_event_loop().deferred_invoke([pc_id, sender_id] {
        if (auto connection = WebRTCAgent::the().find_peer_connection(pc_id))
            connection->on_key_frame_requested(sender_id);
    });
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

}

}
