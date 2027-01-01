/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/HashMap.h>
#include <AK/NonnullRefPtr.h>
#include <AK/Optional.h>
#include <AK/Time.h>
#include <AK/Types.h>
#include <AK/Vector.h>
#include <AK/kmalloc.h>
#include <LibCore/Timer.h>
#include <LibWebView/Forward.h>

namespace WebView {

// Has the pages of unloaded tabs back for a moment, one at a time, while their tabs stay hidden. They hear of what others
// of their site did before that takes more room than there is, and are unloaded again. One that its service worker sends
// to another page stays.
class PageWaker {
public:
    AK_ALLOC_WITH_KMALLOC;

    static PageWaker& the();

    void wake(SavedPage&);
    void page_is_gone(SavedPage const&);
    // A tab that nobody has opened since the browser started has no view yet.
    bool is_waking_tab_of_earlier_run(i64 session_tab_id) const;
    void tab_of_earlier_run_has_view(ViewImplementation&);

    // The page has heard of all that waited for it.
    void page_is_back(ViewImplementation&);
    // The user came to the tab, or its page could not be woken or unloaded again.
    void tab_is_like_any_other(ViewImplementation const&);

private:
    struct Tab {
        // Null until the tab has a view.
        Optional<u64> view_id {};
        Optional<i64> session_tab_id {};
    };

    bool is_waking(SavedPage const&) const;
    void wake_next();
    static bool start_to_wake(SavedPage const&);
    void unload_again();
    void did_try_to_unload_again(u64 view_id, size_t discards_put_off_before);
    void give_up();
    void finish();
    void run_after(AK::Duration, Function<void()>);

    Vector<NonnullRefPtr<SavedPage>> m_waiting;
    Optional<Tab> m_awake;
    HashMap<u64, MonotonicTime> m_times_of_last_waking;
    RefPtr<Core::Timer> m_timer;
};

}
