/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteBuffer.h>
#include <AK/Function.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/OwnPtr.h>
#include <AK/RefPtr.h>
#include <AK/Time.h>
#include <LibCore/Forward.h>
#include <LibGfx/GpuDeviceIdentity.h>
#include <LibPlatformFeatures/SystemFacts.h>
#include <LibWebView/Export.h>

namespace WebView {

// Runs the SystemProbe helper once and reads the facts it reports. A probe that crashes or reports something unreadable
// yields facts that say so, rather than an error. A probe that is late keeps running, and its report is still read.
class WEBVIEW_API SystemProbeClient {
    AK_MAKE_NONCOPYABLE(SystemProbeClient);
    AK_MAKE_NONMOVABLE(SystemProbeClient);

public:
    AK_ALLOC_WITH_KMALLOC;

    // How long the report is worth waiting for.
    static constexpr AK::Duration timeout = AK::Duration::from_seconds(4);
    static constexpr size_t maximum_report_size = 64 * KiB;

    // Calls on_late if the probe has not reported within the timeout, and on_finish when it reports or fails, however
    // late that is. Destroying the client before the probe reports stops the probe without calling on_finish.
    static NonnullOwnPtr<SystemProbeClient> launch(Optional<Gfx::GpuDeviceIdentity> const& presentation_device, Function<void(PlatformFeatures::SystemFacts const&)> on_finish, Function<void()> on_late);

    ~SystemProbeClient();

    bool has_finished() const { return m_facts.has_value(); }
    bool is_late() const { return m_is_late; }
    // Whether the report can still come within the timeout.
    bool is_awaited() const { return !has_finished() && !is_late(); }
    AK::Duration time_since_launch() const { return MonotonicTime::now() - m_launch_time; }

private:
    SystemProbeClient() = default;

    void read_available_output();
    void timeout_passed();
    void finish_with_report();
    void finish(PlatformFeatures::SystemFacts);
    void terminate_probe();
    void stop_reading();
    void fail(StringView reason);

    pid_t m_pid { -1 };
    OwnPtr<Core::File> m_output;
    RefPtr<Core::Notifier> m_notifier;
    RefPtr<Core::Timer> m_timeout_timer;
    ByteBuffer m_report;
    // How much of the report had been read when the timeout last passed.
    Optional<size_t> m_report_size_at_timeout;
    MonotonicTime m_launch_time { MonotonicTime::now() };
    bool m_is_late { false };
    Optional<PlatformFeatures::SystemFacts> m_facts;
    // Called once, from launch() or from the event loop.
    Function<void(PlatformFeatures::SystemFacts const&)> m_on_finish;
    // Called at most once, from the event loop.
    Function<void()> m_on_late;
};

}
