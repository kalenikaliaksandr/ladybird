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

// These two are what the main thread asks of the thread first, one or the other.
// Adds a MediaCapture::EncodedVideoSource, which playbacks and senders can take the frames of from then on.
void add_video_source(u64 video_source_id);
// Has the thread send and receive its frames through the client, for as long as the poster is attached to it.
NonnullRefPtr<IPC::ThreadSafeMessagePoster> connect(WebRTCClient::Client&);
void disconnect(IPC::ThreadSafeMessagePoster&);

void start_audio_sender(RTCRtpSender const&, u8 payload_type, u64 encoder_id);
void start_video_sender(RTCRtpSender const&, u8 payload_type, Media::CodecID);
void set_sender_transform(RTCRtpSender const&);

void start_receiver(u64 pc_id, u64 receiver_id, RTCRtpReceiver const&);
void set_receiver_transform(u64 receiver_id, RTCRtpReceiver const&);

// Takes a frame that a script transform wrote. Called on the thread of its worker.
WEB_API void take_transformed_frame(u64 transform_id, EncodedFrame const&);

}
