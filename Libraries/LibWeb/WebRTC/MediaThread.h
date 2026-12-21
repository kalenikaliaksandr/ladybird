/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/NonnullRefPtr.h>
#include <LibIPC/ThreadSafeMessagePoster.h>

namespace WebRTCClient {

class Client;

}

// What the main thread asks of the media thread, which is in Rust/src/webrtc/media_thread.rs.
namespace Web::WebRTC::MediaThread {

// Connects the thread to the process of the client, for as long as the poster is attached to the client.
NonnullRefPtr<IPC::ThreadSafeMessagePoster> connect(WebRTCClient::Client&);
void disconnect(IPC::ThreadSafeMessagePoster&);

}
