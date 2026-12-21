/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/NonnullRefPtr.h>
#include <LibIPC/ThreadSafeMessagePoster.h>
#include <LibWeb/Export.h>
#include <LibWeb/Forward.h>
#include <LibWeb/WebRTC/EncodedFrame.h>
#include <LibWeb/WebRTC/RustFFI.h>

namespace WebRTCClient {

class Client;

}

// What the main thread and the threads of workers ask of the media thread, which is in Rust/src/webrtc.
namespace Web::WebRTC::MediaThread {

// Has the thread send its frames through the client, for as long as the poster is attached to it.
NonnullRefPtr<IPC::ThreadSafeMessagePoster> connect(WebRTCClient::Client&);
void disconnect(IPC::ThreadSafeMessagePoster&);

void start_audio_sender(RTCRtpSender const&, u8 payload_type, u64 encoder_id);
void start_video_sender(RTCRtpSender const&, u8 payload_type, Media::CodecID);
void set_sender_transform(RTCRtpSender const&);

// Sends a frame that the script transform of a sender wrote. Called on the thread of its worker.
WEB_API void send_transformed_frame(u64 transform_id, EncodedFrame const&);

}
