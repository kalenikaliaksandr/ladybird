/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <LibWeb/Bindings/RTCRtpScriptTransform.h>
#include <LibWeb/Bindings/RustInterface.h>
#include <LibWeb/Forward.h>
#include <LibWeb/HTML/DedicatedWorkerThreadLink.h>
#include <LibWeb/WebRTC/EncodedFrame.h>

namespace Web::WebRTC {

// https://w3c.github.io/webrtc-encoded-transform/#rtcrtpscripttransform
// RTCRtpScriptTransform is implemented in Bindings/Rust/src/web_rtc/rtc_rtp_script_transform.rs.
class RTCRtpScriptTransform final : public Bindings::RustInterfaceCell {
    WEB_RUST_INTERFACE(RTCRtpScriptTransform, rtc_rtp_script_transform)

public:
    // Send a frame to the worker. Frames written to the transformer's writable
    // return to the parent through on_frame_written.
    void enqueue_encoded_frame(EncodedFrame);

    void set_on_frame_written(Function<void(EncodedFrame)>);
    u64 transform_id() const;
    // The worker that the transform runs in, or null if it isn't running.
    RefPtr<HTML::DedicatedWorkerThreadLink> worker() const;
    bool has_frame_written_callback() const;
};

}
