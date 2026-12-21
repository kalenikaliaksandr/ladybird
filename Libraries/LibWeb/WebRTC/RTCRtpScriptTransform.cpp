/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibWeb/HTML/StructuredSerialize.h>
#include <LibWeb/HTML/WorkerAgentParent.h>
#include <LibWeb/WebRTC/RTCRtpScriptTransform.h>

namespace Web::WebRTC {

extern "C" {
// Defined in Bindings/Rust/src/web_rtc/rtc_rtp_script_transform.rs.
u64 web_rust_rtc_rtp_script_transform_id(RTCRtpScriptTransform const*);
HTML::WorkerAgentParent* web_rust_rtc_rtp_script_transform_agent(RTCRtpScriptTransform const*);

// Called by Bindings/Rust/src/web_rtc/rtc_rtp_script_transform.rs.
void web_rtc_rtp_script_transform_init(HTML::WorkerAgentParent*, u64 transform_id, HTML::SerializedTransferRecord* serialized_options);
void web_rtc_rtp_script_transform_teardown(HTML::WorkerAgentParent*, u64 transform_id);
}

u64 RTCRtpScriptTransform::transform_id() const
{
    return web_rust_rtc_rtp_script_transform_id(this);
}

RefPtr<HTML::DedicatedWorkerThreadLink> RTCRtpScriptTransform::worker() const
{
    GC::Ptr agent = web_rust_rtc_rtp_script_transform_agent(this);
    return agent ? agent->dedicated_worker_thread_link() : nullptr;
}

void web_rtc_rtp_script_transform_init(HTML::WorkerAgentParent* agent, u64 transform_id, HTML::SerializedTransferRecord* serialized_options)
{
    agent->rtc_transform_init(transform_id, move(*adopt_own(*serialized_options)));
}

void web_rtc_rtp_script_transform_teardown(HTML::WorkerAgentParent* agent, u64 transform_id)
{
    agent->rtc_transform_teardown(transform_id);
}

}
