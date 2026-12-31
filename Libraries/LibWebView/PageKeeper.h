/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/Noncopyable.h>
#include <AK/Optional.h>
#include <AK/RefPtr.h>
#include <AK/Span.h>
#include <AK/StringView.h>
#include <AK/Time.h>
#include <AK/Vector.h>
#include <AK/Weakable.h>
#include <AK/kmalloc.h>
#include <LibCore/Forward.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebCommon/HTML/SessionHistoryEntryDescriptor.h>
#include <LibWebCommon/Page/SavedPage.h>
#include <LibWebView/Export.h>
#include <LibWebView/Forward.h>
#include <LibWebView/PartsAtRest.h>
#include <LibWebView/SavedPageReceiver.h>
#include <LibWebView/SavedPages.h>

namespace WebView {

// Has the page of a tab saved to a file, and has the tab come back to it: the navigation that loads the document of the
// history entry gets the file in place of a response from the network. Everything that goes wrong on the way ends in what
// happens without saved pages, which is that the page is loaded again.
class WEBVIEW_API PageKeeper : public Weakable<PageKeeper> {
    AK_MAKE_NONCOPYABLE(PageKeeper);
    AK_MAKE_NONMOVABLE(PageKeeper);

public:
    AK_ALLOC_WITH_KMALLOC;

    explicit PageKeeper(ViewImplementation&);
    ~PageKeeper();

    // Why the page can't be saved as the tab is now, by name. The renderer may have more reasons.
    Vector<StringView> refusals() const;
    bool is_saving() const { return m_saving.has_value(); }

    enum class SavingOutcome : u8 {
        IsSaved,
        // The page, or the tab, was in the middle of something. Another try a while later may save the page.
        IsRefusedForNow,
        IsRefused,
    };
    // A page that is to stay frozen does so until the tab lets go of it, or until let_page_go_on().
    // NB: A page that goes on keeps its file for a later run, in case this one is cut off. That lasts until the user does
    //     something in the page: from then on the older page could undo what they did.
    void save(Web::AfterSavingPage, Function<void(SavingOutcome, StringView why_not_saved)> on_done);
    void let_page_go_on();
    void did_take_snapshot(WebContentPage const&, ReadonlySpan<Web::RestrictedFrame>);
    // NB: The processes of the tab stay out of the background for as long as this is so.
    bool needs_processes_of_tab() const { return is_saving() || m_rests_for_testing; }

    // Ends early once the user comes back to the tab. There is no answer if the tab closes.
    void bring_parts_to_rest_for_testing(RestsForTesting::Options, Function<void(String report)> on_done);

    // The page to load in place of the entry's document, if the tab has one. The page is on its way back from then on.
    struct PageToReturnTo {
        NonnullRefPtr<SavedPage const> page;
        Web::SavedPageToLoad to_load;
    };
    Optional<PageToReturnTo> take_page_of(Web::HTML::PendingSessionHistoryEntryDescriptor const&);
    // What a frame of the page that is on its way back was allowed to do. Each frame gets that once.
    Optional<Web::HTML::DocumentRestrictions> take_restrictions_of_frame(u32 window_number);
    void did_change_active_document();
    // Nothing of the page has run until this returns, and nothing does if it returns false.
    bool did_load_saved_page(Web::HTML::CrossProcessId document_id, bool is_loaded, StringView report);
    void fail_to_return(StringView why);
    // Returns whether the tab has to load the page now, since the lost process was to bring it back.
    bool did_lose_process();

    // The living page is another one than in its file, by more than time.
    void page_went_on(StringView why);
    void did_change_document_of_frame();
    void will_tell_page_of_its_navigations();
    // A page that heard the message, or would have, is no longer the one in the file.
    static void broadcast_message_was_posted(String const& storage_key);
    // Saves the page of a tab that the user hasn't seen for a while, in case the browser is cut off.
    void save_if_hidden_for_a_while(MonotonicTime now);

    bool later_run_may_have_page() const;
    // The tab is one of the last run, whose page may be there.
    void find_page_of_earlier_run();
    // The browser quits. What the tab does from now on changes nothing about its page in the next run.
    void leave_to_next_run();
    bool is_left_to_next_run() const { return m_is_left_to_next_run; }
    // Leaves a page that is on its way back in its file, if the next run may have it.
    bool take_back_returning_page();

    // Whether the tab shows the document of a page that is on its way back.
    bool shows_returning_page() const;
    // What the entry of a frame of that page had. None if no frame had the entry.
    Optional<SavedPage::EntryOfFrame const&> entry_of_returning_frame(Utf16String const& navigation_api_id) const;
    // NB: A page that a test loads from a file of its own comes without what the Hub knew of it.
    bool may_have_returning_frame(Utf16String const& navigation_api_id) const { return !m_saved_page || entry_of_returning_frame(navigation_api_id).has_value(); }
    void forget_page(StringView why);
    // NB: Nobody hears any more whether a page that is being saved was. What waits for it has to go on once it lets go of
    //     the callback.
    void tab_will_close();

private:
    struct Saving {
        NonnullRefPtr<SavedPage> page;
        Web::AfterSavingPage after_saving;
        Function<void(SavingOutcome, StringView why_not_saved)> on_done;
        SharedDataState shared_data_at_start;
        HashMap<String, SharedDataState> shared_data_of_frames_at_start;
        size_t round { 0 };
        bool snapshot_is_taken { false };
        Vector<StringView> refusals_at_snapshot {};
        bool is_outdated { false };
        bool has_frame_with_new_document { false };
        NonnullRefPtr<Core::Timer> timer;
        NonnullOwnPtr<SavedPageReceiver> receiver;
        // The file is whole once the renderer says so, and once all that it wrote is on the disk.
        Optional<Web::PageSavingResult> result {};
        Optional<u64> size_of_file {};
        Optional<String> what_keeps_frames {};
    };

    Optional<Vector<Web::RestrictedFrameToLoad>> with_restrictions(WebContentPage const&, ReadonlySpan<Web::RestrictedFrame>) const;
    void start_saving(Web::AfterSavingPage, size_t round, Function<void(SavingOutcome, StringView why_not_saved)> on_done);
    void did_receive_file(ErrorOr<u64> size);
    struct Obstacle {
        SavingOutcome outcome;
        String report;
    };
    Optional<Obstacle> what_happened_since_snapshot() const;
    bool has_moved_in_history_since_snapshot() const;
    void keep_page_once_complete();
    void did_keep_page(bool is_kept);
    void finish_saving(SavingOutcome, StringView report);
    void forget_older_page();
    String page_for_log() const;
    void stop_returning();
    bool page_may_be_stored() const;
    static bool make_room_for(SavedPage const&, Web::AfterSavingPage, u64 size_of_all_files);
    Optional<SharedDataState> shared_data_of(String const& storage_key) const;
    Optional<HashMap<String, SharedDataState>> shared_data_of_frames(String const& storage_key_of_page) const;
    bool has_same_shared_data_as_saved_page() const;
    SavedPageStore& store() const;

    ViewImplementation& m_view;
    Optional<Saving> m_saving;
    // Tells the answers about a save that was given up from those about the current one.
    u64 m_generation { 0 };
    bool m_page_is_frozen { false };
    RefPtr<SavedPage> m_saved_page;
    // Whether the page is there to come back, and not in case the browser is cut off.
    bool m_is_to_return { false };
    bool m_is_returning { false };
    // Whether something happened meanwhile that the page can't be told of, or its file is to be forgotten.
    bool m_return_is_outdated { false };
    bool m_page_came_from_file_that_may_outlive_the_run { false };
    bool m_is_left_to_next_run { false };
    Vector<Web::RestrictedFrameToLoad> m_restricted_frames_to_return;
    bool m_loads_page_once_process_is_gone { false };
    Optional<MonotonicTime> m_time_of_last_save;
    // How long the next try to save the hidden page waits, if the last one was only refused for then.
    Optional<AK::Duration> m_pause_before_next_try;
    RefPtr<Core::Timer> m_return_timer;
    OwnPtr<RestsForTesting> m_rests_for_testing;
    Optional<MonotonicTime> m_return_time;
};

}
