/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Error.h>
#include <AK/Function.h>
#include <AK/NonnullRefPtr.h>
#include <AK/RefCounted.h>
#include <AK/Time.h>
#include <AK/Weakable.h>
#include <LibIPC/TransportHandle.h>
#include <LibMediaCodecs/VideoFrame.h>
#include <LibScreenCapture/ScreenCaptureTypes.h>
#include <LibWeb/Export.h>
#include <LibWeb/MediaCapture/ScreenCaptureRustFFI.h>

namespace Web::MediaCapture {

// A stream of the frames of a display capture session that Hub granted this process, which the client in Rust holds on
// the connection of this thread to the process's ScreenCaptureServer (Libraries/LibScreenCapture/Rust). It says what
// happens on the event loop of the thread that opened it, until it has failed to open, has ended, or is closed.
class WEB_API ScreenCaptureStream final
    : public RefCounted<ScreenCaptureStream>
    , public Weakable<ScreenCaptureStream> {
public:
    using TransportFactory = Function<ErrorOr<IPC::TransportHandle>()>;

    // Installed by the process that reaches Hub, which hands out the connection to its ScreenCaptureServer once for
    // each server, and has none before the server is there.
    static void set_transport_factory(TransportFactory);
    // Has the transport factory of this thread hand Rust a transport, for the client to request one.
    static ErrorOr<void> hand_transport_to_rust(Function<void(LadybirdIPCTransportHandle)> const&);

    enum class OpenFailure : u8 {
        // The session ended before the stream could open, such as when Hub ended it or its source went away.
        SessionEnded,
        TooManyStreams,
        Failed,
        // No server could be reached, or it went away before it answered.
        ServerGone,
    };

    // Fails for a configuration that the server would not take.
    static ErrorOr<NonnullRefPtr<ScreenCaptureStream>> open(u64 session_id, ScreenCapture::StreamConfiguration const&);
    ~ScreenCaptureStream();

    // Fails for a configuration that the server would not take. The frames already on their way keep the configuration
    // they were made with.
    ErrorOr<void> reconfigure(ScreenCapture::StreamConfiguration const&);
    // Closing the last stream of a session ends the session.
    void close();

    Function<void(ScreenCapture::SurfaceKind)> on_opened;
    Function<void(OpenFailure)> on_open_failed;
    // The server writes over the pixels of the frame once the last copy of the frame is dropped, on whichever thread
    // that is.
    Function<void(Media::VideoFrame, MonotonicTime captured_at)> on_frame;
    // A muted source shows nothing for now, and the stream has no frames until it is unmuted.
    Function<void(bool muted)> on_muted_changed;
    Function<void()> on_ended;

private:
    ScreenCaptureStream() = default;

    ScreenCapture::RustFFI::CaptureStream const* m_stream { nullptr };
};

}
