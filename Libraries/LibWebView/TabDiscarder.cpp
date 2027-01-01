/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/Environment.h>
#include <LibCore/Platform/MemoryPressure.h>
#include <LibCore/Timer.h>
#include <LibWebView/Application.h>
#include <LibWebView/PageKeeper.h>
#include <LibWebView/TabDiscarder.h>
#include <LibWebView/ViewImplementation.h>

namespace WebView {

static constexpr auto check_interval = AK::Duration::from_seconds(5);

// A tab that the user saw a short while ago is likely to be one they come back to soon.
static constexpr auto minimum_time_hidden_under_memory_pressure = AK::Duration::from_seconds(10 * 60);

// Nothing if the system has enough memory.
static Optional<AK::Duration> minimum_time_hidden_to_be_discarded_for_memory()
{
    if (auto for_testing = Core::Environment::get("LADYBIRD_SECONDS_HIDDEN_UNDER_MEMORY_PRESSURE_FOR_TESTING"sv); for_testing.has_value())
        return AK::Duration::from_seconds(for_testing->to_number<i64>().value_or(0));
    if (Core::Platform::system_memory_pressure() != Core::Platform::MemoryPressure::Critical)
        return {};
    return minimum_time_hidden_under_memory_pressure;
}

static TabDiscarder* s_the;

Optional<AK::Duration> TabDiscarder::minimum_time_hidden_after_inactivity()
{
    // NB: Without a discarder, as when the browser runs headless, no tab is discarded.
    if (!s_the)
        return {};
    auto minutes = Application::settings().tab_settings().discard_hidden_tabs_after_minutes;
    if (minutes == 0)
        return {};
    return AK::Duration::from_seconds(static_cast<i64>(minutes) * 60);
}

TabDiscarder::TabDiscarder()
    : m_timer(Core::Timer::create_repeating(min(check_interval, PageKeeper::time_hidden_before_saving()), [this] { check_tabs(); }))
{
    VERIFY(!s_the);
    s_the = this;
    m_timer->start();
}

TabDiscarder::~TabDiscarder()
{
    s_the = nullptr;
}

void TabDiscarder::did_hide_a_tab()
{
    if (s_the && !s_the->m_timer->is_active())
        s_the->m_timer->start();
}

void TabDiscarder::check_tabs()
{
    auto has_hidden_tab = false;
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        // NB: A tab that the UI was asked to discard isn't asked about again until the user has seen it.
        if (!view.supports_discarding() || !view.hidden_since().has_value() || view.discard_requested())
            return IterationDecision::Continue;
        has_hidden_tab = true;
        return IterationDecision::Break;
    });
    if (!has_hidden_tab) {
        m_timer->stop();
        return;
    }

    auto now = MonotonicTime::now();
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        view.page_keeper().save_if_hidden_for_a_while(now);
        return IterationDecision::Continue;
    });

    // NB: The memory of a discarded tab comes back as its processes exit, so one tab is discarded at a time, and the
    //     next check sees whether the system still needs more. The tab the user saw least recently goes first, but a
    //     tab whose processes all host other tabs too frees little, so one that lets a process exit goes before it.
    if (auto minimum_time_hidden = minimum_time_hidden_to_be_discarded_for_memory(); minimum_time_hidden.has_value()) {
        ViewImplementation* least_recently_seen = nullptr;
        ViewImplementation* least_recently_seen_ending_a_process = nullptr;
        auto seen_less_recently = [](ViewImplementation& view, ViewImplementation* other) {
            // NB: A tab whose page can't be saved right now would lose more than another one.
            if (other && view.discards_put_off() != other->discards_put_off())
                return view.discards_put_off() < other->discards_put_off();
            return !other || *view.hidden_since() < *other->hidden_since();
        };
        ViewImplementation::for_each_view([&](ViewImplementation& view) {
            if (!view.may_be_discarded(ViewImplementation::DiscardReason::MemoryPressure, *minimum_time_hidden, now))
                return IterationDecision::Continue;
            if (seen_less_recently(view, least_recently_seen))
                least_recently_seen = &view;
            if (seen_less_recently(view, least_recently_seen_ending_a_process) && view.discarding_ends_a_process())
                least_recently_seen_ending_a_process = &view;
            return IterationDecision::Continue;
        });
        if (auto* view = least_recently_seen_ending_a_process ? least_recently_seen_ending_a_process : least_recently_seen) {
            dbgln("Discarding tab {}, as the system is about to run out of memory", view->url());
            view->request_discard(ViewImplementation::DiscardReason::MemoryPressure);
        }
    }

    auto minimum_time_hidden = minimum_time_hidden_after_inactivity();
    if (!minimum_time_hidden.has_value())
        return;

    Vector<ViewImplementation&> inactive_views;
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        if (view.may_be_discarded(ViewImplementation::DiscardReason::Inactivity, *minimum_time_hidden, now))
            inactive_views.append(view);
        return IterationDecision::Continue;
    });
    for (auto& view : inactive_views) {
        dbgln("Discarding tab {}, as it was hidden for {} min", view.url(), minimum_time_hidden->to_seconds() / 60);
        view.request_discard(ViewImplementation::DiscardReason::Inactivity);
    }
}

}
