/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/RefPtr.h>
#include <LibWeb/Bindings/RTCRtpScriptTransform.h>
#include <LibWeb/Bindings/RustInterface.h>
#include <LibWeb/Forward.h>
#include <LibWeb/HTML/DedicatedWorkerThreadLink.h>

namespace Web::WebRTC {

// https://w3c.github.io/webrtc-encoded-transform/#rtcrtpscripttransform
// RTCRtpScriptTransform is implemented in Bindings/Rust/src/web_rtc/rtc_rtp_script_transform.rs.
class RTCRtpScriptTransform final : public Bindings::RustInterfaceCell {
    WEB_RUST_INTERFACE(RTCRtpScriptTransform, rtc_rtp_script_transform)

public:
    // What the worker and the media thread, which exchange the frames, know the transform by.
    u64 transform_id() const;
    // The worker that the transform runs in, or null if it isn't running.
    RefPtr<HTML::DedicatedWorkerThreadLink> worker() const;
};

}
