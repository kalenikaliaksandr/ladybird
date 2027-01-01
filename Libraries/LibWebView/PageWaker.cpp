/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AnyOf.h>
#include <LibCore/EventLoop.h>
#include <LibWebView/Application.h>
#include <LibWebView/PageKeeper.h>
#include <LibWebView/PageWaker.h>
#include <LibWebView/SavedPages.h>
#include <LibWebView/ViewImplementation.h>

namespace WebView {

// The page works on what it has heard of, such as by asking its server for more.
static constexpr auto time_awake = AK::Duration::from_seconds(10);

// A page that hears of so much that it has to wake again by then does better if it stays.
static constexpr auto time_between_wakings = AK::Duration::from_seconds(10 * 60);

// NB: The renderer has ten seconds to load the page, once the tab has its document.
static constexpr auto time_to_wake = AK::Duration::from_seconds(30);

PageWaker& PageWaker::the()
{
    static auto* waker = new PageWaker;
    return *waker;
}

// NB: This is called for each event from then on, and in the middle of telling all pages of it.
void PageWaker::wake(SavedPage& page)
{
    if (is_waking(page) || any_of(m_waiting, [&](auto const& other) { return other.ptr() == &page; }))
        return;
    m_waiting.append(page);
    Core::deferred_invoke([this] { wake_next(); });
}

void PageWaker::page_is_gone(SavedPage const& page)
{
    m_waiting.remove_first_matching([&](auto const& other) { return other.ptr() == &page; });
}

bool PageWaker::is_waking(SavedPage const& page) const
{
    if (!m_awake.has_value())
        return false;
    return page.keeper ? m_awake->view_id == page.keeper->view().view_id() : m_awake->session_tab_id == page.session_tab_id;
}

bool PageWaker::is_waking_tab_of_earlier_run(i64 session_tab_id) const
{
    return m_awake.has_value() && m_awake->session_tab_id == session_tab_id && !m_awake->view_id.has_value();
}

void PageWaker::tab_of_earlier_run_has_view(ViewImplementation& view)
{
    m_awake->view_id = view.view_id();
    view.will_wake_in_background();
}

void PageWaker::wake_next()
{
    while (!m_awake.has_value() && !m_waiting.is_empty()) {
        auto page = m_waiting.take_first();
        // NB: The tab may get its view before this returns.
        m_awake = page->keeper ? Tab { .view_id = page->keeper->view().view_id() } : Tab { .session_tab_id = page->session_tab_id };
        if (start_to_wake(page)) {
            run_after(time_to_wake, [this] { give_up(); });
            return;
        }
        m_awake.clear();
    }
}

bool PageWaker::start_to_wake(SavedPage const& page)
{
    if (page.keeper) {
        auto& view = page.keeper->view();
        if (!view.start_to_wake_in_background())
            return false;
        dbgln("Waking the page {} of the hidden tab {}", page.keeper->page_for_log(), view.view_id());
        return true;
    }

    auto* store = SavedPageStore::if_any();
    if (!store || store->is_left_to_next_run() || store->open_page(page).is_error())
        return false;
    dbgln("Waking the page {} of a tab of the last run", page.url);
    Application::the().load_tab_of_last_run_in_background(*page.session_tab_id);
    return true;
}

void PageWaker::page_is_back(ViewImplementation& view)
{
    if (!m_awake.has_value() || m_awake->view_id != view.view_id())
        return;
    auto now = MonotonicTime::now();
    m_times_of_last_waking.remove_all_matching([&](auto, auto const& time) { return now - time > time_between_wakings; });
    if (m_times_of_last_waking.set(view.view_id(), now) == HashSetResult::ReplacedExistingEntry) {
        dbgln("The page {} of the hidden tab {} stays awake: it had to be woken twice within {} min", view.page_keeper().page_for_log(), view.view_id(), time_between_wakings.to_seconds() / 60);
        view.stop_being_awake_in_background();
        return;
    }
    run_after(time_awake, [this] { unload_again(); });
}

void PageWaker::unload_again()
{
    auto view = ViewImplementation::find_view_by_id(*m_awake->view_id);
    if (!view.has_value())
        return finish();
    view->unload_again([this, view_id = view->view_id(), discards_put_off = view->discards_put_off()] {
        Core::deferred_invoke([this, view_id, discards_put_off] { did_try_to_unload_again(view_id, discards_put_off); });
    });
}

void PageWaker::did_try_to_unload_again(u64 view_id, size_t discards_put_off_before)
{
    if (!m_awake.has_value() || m_awake->view_id != view_id)
        return;
    auto view = ViewImplementation::find_view_by_id(view_id);
    if (!view.has_value())
        return finish();
    if (view->has_discarded_document()) {
        dbgln("The page {} of the hidden tab {} is unloaded again: it has heard of all", view->page_keeper().page_for_log(), view_id);
        return finish();
    }
    if (view->discards_put_off() > discards_put_off_before)
        return run_after(time_awake, [this] { unload_again(); });
    dbgln("The page {} of the hidden tab {} stays awake: it can't be unloaded again as it is now", view->page_keeper().page_for_log(), view_id);
    view->stop_being_awake_in_background();
}

void PageWaker::give_up()
{
    if (m_awake->view_id.has_value()) {
        if (auto view = ViewImplementation::find_view_by_id(*m_awake->view_id); view.has_value() && view->is_awake_in_background()) {
            dbgln("The page {} of the hidden tab {} took too long to wake, and stays awake", view->page_keeper().page_for_log(), view->view_id());
            return view->stop_being_awake_in_background();
        }
    }
    finish();
}

void PageWaker::tab_is_like_any_other(ViewImplementation const& view)
{
    if (m_awake.has_value() && m_awake->view_id == view.view_id())
        finish();
}

void PageWaker::finish()
{
    m_awake.clear();
    m_timer = nullptr;
    Core::deferred_invoke([this] { wake_next(); });
}

void PageWaker::run_after(AK::Duration duration, Function<void()> callback)
{
    m_timer = Core::Timer::create_single_shot(duration, move(callback));
    m_timer->start();
}

}
