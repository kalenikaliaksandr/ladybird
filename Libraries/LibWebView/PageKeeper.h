/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Error.h>
#include <AK/Function.h>
#include <AK/IterationDecision.h>
#include <AK/Noncopyable.h>
#include <AK/Optional.h>
#include <AK/OwnPtr.h>
#include <AK/RefPtr.h>
#include <AK/Span.h>
#include <AK/StringView.h>
#include <AK/Time.h>
#include <AK/Variant.h>
#include <AK/Vector.h>
#include <AK/Weakable.h>
#include <AK/kmalloc.h>
#include <LibCore/Forward.h>
#include <LibHTTP/Cookie/Cookie.h>
#include <LibIPC/Connection.h>
#include <LibWebCommon/FileSystem/FileSystemRequest.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebCommon/HTML/SessionHistoryEntryDescriptor.h>
#include <LibWebCommon/Page/QueuedInputEvent.h>
#include <LibWebCommon/Page/SavedPage.h>
#include <LibWebCommon/ServiceWorker/CacheStorageTypes.h>
#include <LibWebView/Export.h>
#include <LibWebView/Forward.h>
#include <LibWebView/ParkedPorts.h>
#include <LibWebView/PartsAtRest.h>
#include <LibWebView/ReasonNotToSave.h>
#include <LibWebView/ReturningPage.h>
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

    // Why the page can't be saved as the tab is now. The renderer may have more reasons.
    Vector<ReasonNotToSave> refusals() const;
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
    void did_take_snapshot(WebContentPage const&, ReadonlySpan<Web::RestrictedFrame>, Web::EventsThatPageListensTo, u64 number_of_last_event);
    // NB: The processes of the tab stay out of the background for as long as this is so.
    bool needs_processes_of_tab() const;

    // Ends early once the user comes back to the tab. There is no answer if the tab closes.
    void bring_parts_to_rest_for_testing(RestsForTesting::Options, Function<void(String report)> on_done);

    // The page to load in place of the entry's document, if the tab has one. The page is on its way back from then on.
    RefPtr<ReturningPage> take_page_of(Web::HTML::PendingSessionHistoryEntryDescriptor const&);
    void will_give_page_to_renderer(ReturningPage const&, Web::HTML::CrossProcessId document_id, Web::SavedPageToLoad&);
    void navigation_let_go_of(ReturningPage const&);
    // The navigation to the document ended after the renderer got it.
    void document_will_not_be_shown(Web::HTML::CrossProcessId document_id);
    // What a frame of the page that is on its way back was allowed to do. Each frame gets that once.
    Optional<Web::HTML::DocumentRestrictions> take_restrictions_of_frame(u32 window_number);
    void did_change_active_document();
    // Nothing of the page has run until this returns, and nothing does if it returns false.
    bool did_load_saved_page(Web::HTML::CrossProcessId document_id, bool is_loaded, StringView report);
    enum class AnotherRendererMayLoadIt : bool {
        No,
        Yes,
    };
    void fail_to_return(StringView why, AnotherRendererMayLoadIt = AnotherRendererMayLoadIt::No);
    // Returns whether the tab has to load the page now, since the lost process was to bring it back.
    bool did_lose_process();

    // The page that is on its way back, if there is one.
    RefPtr<SavedPage const> returning_page() const { return is_returning() ? saved_page() : nullptr; }
    bool has_page_to_return_to() const { return saved_page() && !has_older_file(); }
    bool has_page_to_return_to(SavedPage const& page) const { return saved_page() == &page && !has_older_file(); }
    // Whether the page goes on beside a file, which shows an earlier moment.
    bool has_older_file() const { return m_state.has<BesideLivingPage>(); }

    // The document of the tab goes away, and the page with it unless it is to return.
    void page_goes_away();
    // Both the page and the one that is being saved.
    void let_go_of_pages(StringView why);
    // The store lets go of the page of the tab, or there is none that it knows.
    void saved_page_goes();
    // Something happened that the page which is being saved can't be told of.
    void saved_page_would_be_outdated();
    bool is_saving(SavedPage const& page) const { return m_saving.has_value() && m_saving->page == &page; }
    SavedPage const* page_being_saved() const { return m_saving.has_value() ? m_saving->page.ptr() : nullptr; }
    bool is_saving_copy() const { return m_saving.has_value() && m_saving->after_saving == Web::AfterSavingPage::GoOn; }

    // The page may stand still already, and never hear of it.
    void did_lose_shared_worker(StringView why);
    // Of a page with something that the user typed. It finds them closed.
    bool page_goes_on_without_its_shared_workers() const;

    // What a page, or a worker of it, did that others can see. What is in a file from before knows nothing of it.
    enum class Act : u8 {
        SentToServer,
        PostedBroadcastMessage,
        PostedMessageToServiceWorker,
        ChangedServiceWorkers,
        WroteToCaches,
        WroteToDatabase,
        WroteToPrivateFiles,
        SetCookie,
        ShowedNotification,
        StartedDownload,
    };
    static void did_act(WebContentPage&, Act);
    // NB: The workers of a page are in its file as well.
    static void did_act(WebWorkerClient const&, Act);
    void page_did(Act);
    // The living page is another one than in its file, by more than time.
    void page_went_on(StringView why);
    // The document is still the same one.
    void did_change_history_entry();
    void did_change_document_of_frame();
    void will_tell_page_of_its_navigations();
    static bool writes_to_caches(Web::ServiceWorker::CacheStorageRequest const&);
    static bool writes_to_private_files(Web::FileSystem::Request const&);
    // NB: That of a tab of the last run is another one until the page is on its way back.
    bool shows_document_of(SavedPage const&) const;
    // Null if the page has none any more.
    WebContentClient const* renderer_of_page() const;
    // Whether it is the renderer of the page, or a dedicated worker of the page.
    bool is_of_page(IPC::ConnectionBase const&) const;
    u64 number_of_last_event_sent() const;
    bool has_yet_to_take_snapshot_of(SavedPage const& page) const { return is_saving(page) && !m_saving->snapshot_is_taken; }
    void note_event_before_snapshot(NonnullRefPtr<EventsWhileAway::SharedEvent const> const&, u64 number);
    // The save starts over if the page did not hear of the event before its snapshot.
    void note_what_cannot_be_told_again(u64 number_of_event);
    void page_wrote_to_storage();
    // NB: These are called right after the pages that are awake were sent the event.
    // Those that the document of the tab may see.
    void cookies_were_changed(ReadonlySpan<HTTP::Cookie::Cookie>);
    // Saves the page of a tab that the user hasn't seen for a while, in case the browser is cut off.
    static AK::Duration time_hidden_before_saving();
    void save_if_hidden_for_a_while(MonotonicTime now);

    // The environment of a page that is in its file alone, or null if the tab has none. Service workers still find it among
    // their clients.
    CanonicalEnvironmentSettingsObject const* environment_of_sleeping_page() const;
    // Once nothing that the page asked of others is still to be answered.
    void complete_record();
    bool returning_page_has_lost_blob_url(Utf16String const& url) const;
    // Before the renderer of the saved page goes.
    void take_over_blob_urls();
    BlobURLsOfSavedPage* blob_urls_of_returning_page();

    // Whether the page can come back while its tab stays hidden, to hear of what waits for it.
    bool page_can_wake_in_background() const;
    ViewImplementation& view() const { return m_view; }
    ErrorOr<void> check_file_of_page_that_wakes();
    // The tab stays unloaded until the user comes back to it.
    void could_not_wake_page(StringView why);

    // NB: The log is not told what the pages of private windows are.
    String page_for_log() const;

    bool later_run_may_have_page() const;
    // The tab is one of the last run, whose page may be there.
    void find_page_of_earlier_run();
    // The browser quits. What the tab does from now on changes nothing about its page in the next run.
    void leave_to_next_run();
    bool is_left_to_next_run() const { return m_is_left_to_next_run; }
    // Leaves a page that is on its way back in its file, if the next run may have it.
    bool take_back_returning_page();
    enum class PageIsBack : bool {
        No,
        Yes,
    };
    // The user sees the page, or its picture, before it can hear of anything. What they do meanwhile waits here and goes
    // out in the order in which they did it.
    bool page_is_awaited() const;
    void keep_input_until_page_is_back(Web::InputEvent);
    // Input that is no event. It is dropped if the page does not come back.
    void keep_input_until_page_is_back(Function<void()> hand_to_page);
    // Whether the page has yet to hear of a click or a key, which nothing may overtake.
    bool keeps_input_that_acts() const;
    bool runs_what_waited() const { return m_runs_what_waited; }
    // At once, unless the page is on its way back. It may turn out not to come.
    void run_once_page_is_back(Function<void()>);
    // The same, but it hears whether the page came, which is not so either if nothing brings it back.
    void run_once_page_is_back_or_lost(Function<void(PageIsBack)>);
    void did_stop_awaiting_page();

    // Whether a page that is away, or on its way back, has something that the user typed and asks before that goes. Nobody
    // asks if the browser quits and the next run has the page.
    bool has_to_ask_page_that_is_away() const;
    // Also for a page that has nothing to ask, but would miss what the user did before they closed its tab.
    bool has_to_have_page_back_before_it_closes() const { return has_to_ask_page_that_is_away() || keeps_input_that_acts(); }
    static bool page_is_in_its_file_alone(WebContentPage const&);
    static bool page_of_earlier_run_has_to_be_asked(i64 session_tab_id);
    // Only the page can tell whether something of the user's is lost with it.
    void bring_back_page_that_has_to_be_asked(Function<void(PageIsBack)> on_done);
    enum class AnswerOfPageThatWasAway : u8 {
        // It is there, and has yet to be asked.
        AskItNow,
        // It did not come back, and the browser asked the user instead.
        Closes,
        Stays,
    };
    void ask_page_that_is_away_whether_to_close(Function<void(AnswerOfPageThatWasAway)> on_answer);

    // Whether somebody else than the user's input waits for the page.
    bool has_steps_that_wait_for_page() const;

    // Whether the tab shows the document of a page that is on its way back.
    bool shows_returning_page() const { return load_of_shown_page(); }
    // What the entry of a frame of that page had. None if no frame had the entry.
    Optional<SavedPage::EntryOfFrame const&> entry_of_returning_frame(Utf16String const& navigation_api_id) const;
    // NB: A page that a test loads from a file of its own comes without what the Hub knew of it.
    bool may_have_returning_frame(Utf16String const& navigation_api_id) const { return !saved_page() || entry_of_returning_frame(navigation_api_id).has_value(); }
    // NB: Nobody hears any more whether a page that is being saved was. What waits for it has to go on once it lets go of
    //     the callback.
    void tab_will_close();

private:
    struct Saving {
        NonnullRefPtr<SavedPage> page;
        Web::AfterSavingPage after_saving;
        Function<void(SavingOutcome, StringView why_not_saved)> on_done;
        size_t round { 0 };
        bool snapshot_is_taken { false };
        Vector<ReasonNotToSave> refusals_at_snapshot {};
        bool has_lost_shared_worker { false };
        // Each with its number among those that the renderer was sent.
        EventsWhileAway events_before_snapshot;
        Vector<u64> numbers_of_events_before_snapshot {};
        u64 number_of_last_event_that_cannot_be_told_again { 0 };
        bool has_to_start_over { false };
        Optional<StringView> what_the_renderer_got_wrong {};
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
    void save_page_that_heard_of_all_input(Web::AfterSavingPage, Function<void(SavingOutcome, StringView why_not_saved)> on_done);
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

    // Where the saved page of the tab is. One that is being saved comes to be it once it is saved.
    struct NoPage { };
    // The page goes on, and is in the file as it was before, in case the browser is cut off.
    struct BesideLivingPage {
        NonnullRefPtr<SavedPage> page;
        // If the page itself came back from that file.
        Optional<MonotonicTime> came_back_at {};
    };
    // The renderer is gone, or has the page standing still until it is.
    struct InItsFile {
        NonnullRefPtr<SavedPage> page;
    };
    // The page is still in its file, and stays there if the navigation ends.
    // NB: One that a test loads from a file of its own is not the tab's saved page.
    struct OnItsWay {
        RefPtr<SavedPage> page;
        ReturningPage const* navigation;
    };
    // The renderer has the file, but nothing of the page runs yet.
    struct Loads {
        RefPtr<SavedPage> page;
        Web::HTML::CrossProcessId document_id;
        Vector<Web::RestrictedFrameToLoad> restricted_frames;
        bool took_ports { false };
        // Once the tab shows the document.
        RefPtr<Core::Timer> timer {};
    };
    // Something happened meanwhile that the page can't be told of, or its file is to be forgotten. The navigation goes on, as
    // it is the document of the page that is loaded again.
    struct HasToBeLoadedAgain {
        Variant<OnItsWay, Loads> given_up_while;
    };
    using State = Variant<NoPage, BesideLivingPage, InItsFile, OnItsWay, Loads, HasToBeLoadedAgain>;
    static bool may_follow(State const&, State const& next);
    void go_to(State);
    SavedPage* saved_page() const;
    bool is_returning() const { return m_state.has<OnItsWay>() || m_state.has<Loads>() || m_state.has<HasToBeLoadedAgain>(); }
    bool is_on_its_way_with(ReturningPage const&) const;
    Loads* load_of_renderer();
    Loads* load_of_shown_page();
    Loads const* load_of_shown_page() const { return const_cast<PageKeeper&>(*this).load_of_shown_page(); }
    void stop_returning(PageIsBack);
    void leave_in_file();
    void let_go_of_page_unless_another_renderer_gets_it(StringView why);
    struct InputBesideEvents {
        Function<void()> hand_to_page;
    };
    using ThingThatWaits = Variant<Function<void(PageIsBack)>, Web::InputEvent, InputBesideEvents>;
    void append_what_waits(ThingThatWaits);
    void let_go_of_what_waits(PageIsBack);
    enum class PageHadTimeForInput : bool {
        No,
        Yes,
    };
    void run_what_waited(PageHadTimeForInput);
    void let_go_of_older_page();
    void let_go_of_saved_page(StringView why, SavedPageStore::NextRun = SavedPageStore::NextRun::MayHaveIt);
    void copy_lacks_what_page_did();
    bool page_may_be_stored() const;
    // These return false if the page had to go since its ports are lost.
    bool park_ports_of_frozen_page(Vector<Web::OutsidePort>);
    bool tell_frozen_page_to_go_on(OwnPtr<ParkedPorts>);
    OwnPtr<ParkedPorts> take_ports_of_frozen_page();
    void keep_ports_if_page_is_frozen(SavedPage&);
    void tell_page_what_it_missed(SavedPage const&, Web::HTML::CrossProcessId document_id);
    SavedPageStore& store() const;

    ViewImplementation& m_view;
    Optional<Saving> m_saving;
    // Tells the answers about a save that was given up from those about the current one.
    u64 m_generation { 0 };
    State m_state { NoPage {} };
    // The page in the renderer stands still, whether its file is being written, there, or gone.
    struct FrozenPage {
        // If its file is gone. The page needs them to go on.
        OwnPtr<ParkedPorts> ports_without_file {};
    };
    Optional<FrozenPage> m_frozen_page;
    bool m_page_came_from_file_that_may_outlive_the_run { false };
    bool m_is_left_to_next_run { false };
    bool m_loads_page_once_process_is_gone { false };
    bool m_could_not_be_woken { false };
    Vector<ThingThatWaits> m_waits_for_page;
    struct ThingThatWaited {
        ThingThatWaits thing;
        PageIsBack page_is_back;
    };
    Vector<ThingThatWaited> m_waited_for_page;
    bool m_runs_what_waited { false };
    bool m_waits_until_page_handled_input { false };
    Optional<MonotonicTime> m_time_of_last_save;
    // How long the next try to save the hidden page waits, if the last one was only refused for then.
    Optional<AK::Duration> m_pause_before_next_try;
    OwnPtr<RestsForTesting> m_rests_for_testing;
};

}
