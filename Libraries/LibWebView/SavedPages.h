/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteString.h>
#include <AK/Function.h>
#include <AK/HashMap.h>
#include <AK/Noncopyable.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/NonnullRefPtr.h>
#include <AK/Optional.h>
#include <AK/OwnPtr.h>
#include <AK/RefCounted.h>
#include <AK/RefPtr.h>
#include <AK/String.h>
#include <AK/Utf16String.h>
#include <AK/Vector.h>
#include <AK/kmalloc.h>
#include <LibCore/Forward.h>
#include <LibHTTP/Header.h>
#include <LibHTTP/HeaderList.h>
#include <LibIPC/Connection.h>
#include <LibIPC/File.h>
#include <LibURL/Origin.h>
#include <LibURL/URL.h>
#include <LibWebCommon/Fetch/Infrastructure/HTTP/RequestReferrer.h>
#include <LibWebCommon/HTML/SerializationRecords.h>
#include <LibWebCommon/HTML/SessionHistoryEntryDescriptor.h>
#include <LibWebCommon/HTML/WorkerTypes.h>
#include <LibWebCommon/Page/SavedPage.h>
#include <LibWebCommon/ReferrerPolicy/ReferrerPolicy.h>
#include <LibWebView/BlobURLStore.h>
#include <LibWebView/EventsWhileAway.h>
#include <LibWebView/Export.h>
#include <LibWebView/Forward.h>
#include <LibWebView/ParkedPorts.h>
#include <LibWebView/StorageJar.h>

namespace WebView {

namespace FFI {

struct Store;
struct UnwrittenRecord;

}

// The data that a page shares with others of its origin, as it was at one moment. A page that nobody told of a change could
// write its older copy over the newer one, so it does not come back in a later run if there was one.
struct SharedDataState {
    String indexed_db;
    String local_storage;

    static Optional<SharedDataState> of(BrowsingSession&, String const& storage_key);

    bool operator==(SharedDataState const&) const = default;
};

// A file of the store, and the key that it is sealed with.
struct SavedFile {
    ByteString name;
    Web::SavedPageKey key;
};

// What the Hub knows of a page that was saved to a file. The file is the work of a renderer, so everything that gives
// the page rights is here and not in there.
struct SavedPage final : public RefCounted<SavedPage> {
    // Whose data the page uses. A private one ends with its last window.
    WeakPtr<BrowsingSession> session;
    // Null while the tab has no view: the user has not come to it in this run, or the browser quits.
    WeakPtr<PageKeeper> keeper;

    // Its file is not kept yet, and is not if anything happens that the page can't be told of.
    bool is_being_saved() const;
    // The page is nowhere but in its file, or on its way back from there. A page that goes on in its tab is not.
    bool is_to_come_back() const;
    bool is_on_its_way_back() const;
    bool is_in_its_file_alone() const { return is_to_come_back() && !is_on_its_way_back(); }
    // The file is for a later run, in case this one is cut off.
    bool goes_on_in_its_tab() const;

    // Of its files in the store.
    ByteString name;
    Web::SavedPageKey key;
    // Whether a later run may have the key. A site that forbids storing its pages gets them back in this run only.
    bool may_outlive_the_run { false };
    // Whether a later run finds it.
    bool has_record { false };
    // Whether the page has something to hear that the record does not have, which a later run would only not tell it.
    bool record_lacks_something { false };
    // When what it lacks is to be in it, or was for the last time, and how long that waits for more.
    Optional<MonotonicTime> record_is_due_at;
    AK::Duration time_until_record_is_due;
    u64 file_size { 0 };
    UnixDateTime saved_at;

    // The tab in the UI's session, which has the same number in a later run.
    Optional<i64> session_tab_id;
    // The entry of the tab's session history that the page was at.
    struct HistoryEntry {
        // The navigation API ID, which no other entry has had or gets.
        Utf16String id;
        // The navigation API key, which an entry hands on to the one that takes its place.
        Utf16String key;
        // Those of all entries that its document had. They tell which document it was, as IDs of documents end with the run.
        Vector<Utf16String> keys_of_document;
        Web::HTML::StorageSerializationRecord classic_history_api_state;
        Web::HTML::StorageSerializationRecord navigation_api_state;
        Web::HTML::ScrollRestorationMode scroll_restoration_mode { Web::HTML::ScrollRestorationMode::Auto };
    };
    HistoryEntry history_entry;
    // The response that its document came with, from which the origin and the policies follow.
    u16 response_status { 200 };
    Vector<HTTP::Header> response_headers;
    // The environment of its window, by which its service worker knows it.
    Web::HTML::EnvironmentId environment_id;
    // That of the registration whose service worker controls it.
    Optional<URL::URL> scope_url_of_service_worker;
    // The answer to what the page sent its service worker may still come. A later run could not say whether it did.
    bool may_get_answer_of_service_worker { false };
    // Whether the page, or a frame in it, may show what belongs to a login that ends with the session.
    bool had_session_cookies { false };

    // What the document was at.
    URL::URL url;
    // What it was loaded from, which decides on its service worker. Script may have changed the other one since.
    URL::URL creation_url;
    // Whose shared data the page uses.
    String storage_key;
    // How that was when the page last ran as it is in the file.
    Optional<SharedDataState> shared_data;
    // Whether the page ran on in its tab since, and may have changed it.
    bool went_on_beside_its_file { false };
    // What the history entry of a frame has from the navigation to its document, and a reload of the frame goes by.
    struct EntryOfFrame {
        // The navigation API ID of the entry, which it has again from the file.
        Utf16String id;
        URL::URL creation_url_of_document;
        Web::Fetch::Infrastructure::RequestReferrerType request_referrer;
        Web::ReferrerPolicy::ReferrerPolicy request_referrer_policy;
        Optional<URL::Origin> initiator_origin;
        Optional<URL::URL> about_base_url;
        bool has_policy_container { false };
        bool ever_populated { false };
    };
    Vector<EntryOfFrame> entries_of_frames;

    // Something of a site that has a name.
    struct OfSite {
        String storage_key;
        Utf16String name;

        bool operator==(OfSite const&) const = default;
    };
    // The storage keys of the local storage areas whose changes the page listens to.
    Vector<String> observed_local_storage;
    bool observes_cookies { false };
    Vector<OfSite> open_broadcast_channels;
    Vector<OfSite> open_broadcast_channels_of_workers;
    // Those of its workers as well.
    Vector<OfSite> open_databases;
    // What the page still has to hear, as if it had been in this file alone since.
    EventsWhileAway events;
    // When the page last did something that others can see, if it went on and did so since.
    Optional<MonotonicTime> living_page_acted_at;

    bool hears_of(EventsWhileAway::Event const&) const;
    // NB: Nothing waits for a worker, so the page can't come back after such an event.
    bool has_worker_that_hears_of(EventsWhileAway::Event const&) const;

    struct NotForIt { };
    struct HasToHearOfIt {
        bool half_of_the_room_is_taken { false };
    };
    struct CannotBeToldOfIt {
        StringView why;
    };
    // Keeps the event for when the page is back, if it can.
    Variant<NotForIt, HasToHearOfIt, CannotBeToldOfIt> hear_of(NonnullRefPtr<EventsWhileAway::SharedEvent const> const&);

    bool has_open(String const& storage_key, Optional<Utf16String> const& database) const;

    // Those that nobody has revoked since.
    Vector<Utf16String> usable_blob_urls;

    // What the tab keeps for the page in this run.
    OwnPtr<BlobURLsOfSavedPage> blob_urls;
    Vector<StorageItem> session_storage;
    // The frames that the renderer named, with what the Hub had of them. A page that has any comes back in this run only.
    Vector<Web::RestrictedFrameToLoad> restricted_frames;

    bool was_visible { false };
    bool had_system_focus { false };
    // What the user typed is nowhere else, so the page is never given up for what others do.
    bool had_user_edits { false };
    // Whether web content created the tab. The page may close it then, however many history entries there are.
    bool script_may_close_tab { false };
    // Whether the user would have been asked before the tab closes with what they typed.
    bool asks_before_it_closes { false };
    // Whether a renderer ended or hung while it loaded the page.
    bool has_failed_to_load { false };

    // Whether something goes on that has sent to the page, or still can, so that no later run could go on with it.
    bool waits_for_somebody_to_go_away { false };
    // The names of the shared workers that are away with the page, which can't come back without them.
    Vector<ByteString> shared_workers;
    Vector<StoredPort> ports_for_later_run;
    // Those that lead out of the page, from its snapshot until it goes on or comes back.
    OwnPtr<ParkedPorts> ports;

    // Leaves out the headers that did their work when the page was loaded, or that say how the response came.
    static Vector<HTTP::Header> headers_to_keep(HTTP::HeaderList const&);
};

// Without a name, whether any is of the storage key.
bool contains_thing_of_site(ReadonlySpan<SavedPage::OfSite>, String const& storage_key, Optional<Utf16String> const& name);
ErrorOr<Vector<SavedPage::OfSite>> open_databases_of(IndexedDBClientOwner const&);
// Nothing for an environment of an opaque origin: nobody else is of it, and its text is that of all other opaque origins.
void append_storage_key_shared_with_others(Vector<String>&, CanonicalEnvironmentSettingsObject const&);

// What the Hub knows of a shared worker that was saved to a file, as all the pages that own it are away.
struct SavedSharedWorker {
    SavedFile file;
    u64 file_size { 0 };
    Web::SavedWorkerEnvironment environment;
    // Its own, and those of its dedicated workers.
    Vector<SavedPage::OfSite> open_broadcast_channels;
    Vector<SavedPage::OfSite> open_databases;
    // The same as for a page.
    bool had_session_cookies { false };

    // What the SharedWorker constructor finds it by.
    String storage_key;
    URL::URL url;
    Utf16String name;
    Optional<Utf16String> top_level_site;
    bool has_cross_site_ancestor { false };
    // What a constructor has to agree with.
    Web::HTML::WorkerType type {};
    Web::HTML::RequestCredentials credentials {};
    bool extended_lifetime { false };
    bool is_secure_context { false };
};

// The files of saved pages, and what an earlier run of the browser left of them.
class WEBVIEW_API SavedPageStore {
    AK_MAKE_NONCOPYABLE(SavedPageStore);
    AK_MAKE_NONMOVABLE(SavedPageStore);

public:
    AK_ALLOC_WITH_KMALLOC;

    // For the browser that has the profile for itself. The secret of the profile, which seals what a later run needs, is
    // in a file that only the user can read.
    // FIXME: Have the system keep the secret where it has a keyring.
    static ErrorOr<NonnullOwnPtr<SavedPageStore>> open(ByteString directory, ByteString const& path_of_secret, BrowsingSession&);
    // For a browser that may share its profile. The directory goes with the store.
    static ErrorOr<NonnullOwnPtr<SavedPageStore>> create_temporary(ByteString directory);
    ~SavedPageStore();

    static Web::SavedPageBuild const& build();
    bool is_temporary() const { return !m_store; }

    struct NewFile {
        SavedFile saved;
        NonnullOwnPtr<Core::File> file;
    };
    ErrorOr<NewFile> create_file();
    ErrorOr<IPC::File> open_file(ByteString const& name) const;
    void remove_file(ByteString const& name);

    // Makes a page with a new file and a new key, which is about to be saved.
    struct NewPage {
        NonnullRefPtr<SavedPage> page;
        NonnullOwnPtr<Core::File> file;
    };
    ErrorOr<NewPage> create_page(PageKeeper&, BrowsingSession&);
    ErrorOr<IPC::File> open_page(SavedPage const&) const;
    // For one that was never kept, so that nobody knows of it.
    void remove_page(SavedPage&);

    enum class NextRun : bool {
        // If the browser quits already, and the page is only of no use to its tab any more.
        MayHaveIt,
        // The page is no longer right.
        MayNotHaveIt,
    };
    // The one way to give a page up. A tab can have another one, which stays: while a page that goes on is saved, its older
    // file is there as well. A save that is under way ends by itself, and says so to whoever waits for it.
    void let_go_of(SavedPage const&, StringView why, NextRun);
    void let_go_of_all_pages(StringView why);
    // The files of pages have data of their sites in many forms, and resources that came from the cache.
    // NB: An extension can do this by itself at any time, so what the user typed stays, as it does in a page that goes on.
    void extension_cleared_site_data(BrowsingSession const&, Function<bool(URL::URL const&)> const& is_of_cleared_site);
    void extension_cleared_session_storage(BrowsingSession const&, Function<bool(String const& storage_key)> const& is_cleared);
    void extension_cleared_cache();
    // Null as well if the browser has no saved pages.
    static SavedPageStore* if_any();
    bool has_any_page() const { return !m_pages.is_empty(); }
    // NB: Pages may come and go while somebody goes through these.
    Vector<NonnullRefPtr<SavedPage>> pages_where(Function<bool(SavedPage const&)> const&) const;
    void let_go_of_pages_without_user_edits(StringView why, Function<bool(SavedPage const&)> const& is_wanted);
    // Those in their files alone that no environment stands for, as the user has not come back to their tabs in this run. A
    // service worker finds the others among its clients.
    Vector<NonnullRefPtr<SavedPage>> sleeping_pages_without_environment(BrowsingSession const&) const;
    // Has the page of the environment come back, and returns false if none can. The service workers hear how that ends.
    bool wake_page(BrowsingSession const&, Web::HTML::EnvironmentId const&);
    // Of a tab that the user has not come to in this run, or that was left to the next one.
    Vector<NonnullRefPtr<SavedPage>> pages_of_tabs_without_view() const;
    RefPtr<SavedPage> page_of_tab_without_view(i64 session_tab_id) const;

    // What all files may take together, and one of them.
    struct Limits {
        u64 size_of_all_files { 0 };
        u64 size_of_a_file { 0 };
    };
    // Nothing if the disk is nearly full.
    Optional<Limits> limits() const;
    // Has the files of other pages go if there is no room for a new one otherwise. Returns false, and has none go, if that
    // is not enough.
    bool make_room_for_file(u64 size_of_file, Web::AfterSavingPage, u64 size_of_all_files, ReadonlySpan<NonnullRefPtr<SavedPage const>> pages_that_need_it);

    // Has a later run find the page, and tells whether it can. A page that is removed meanwhile goes in the end.
    void keep_page(NonnullRefPtr<SavedPage>, Function<void(bool is_kept)> on_done);
    bool outlives_the_run(SavedPage const&) const;
    // Whether it does once nothing goes on any more that has something to do with it.
    bool may_outlive_the_run(SavedPage const&) const;
    // The browser quits, and nobody is to wait for the disk for that. The system writes the files soon after. One that a power
    // failure cuts off is refused, as it is sealed.
    void stop_waiting_for_disk() { m_waits_for_disk = false; }
    bool waits_for_disk() const { return m_waits_for_disk; }
    // The tabs that close from now on have their pages in the next run, which knows what these have heard of so far.
    void leave_to_next_run();
    bool is_left_to_next_run() const { return m_is_left_to_the_next_run; }
    void run_once_no_record_is_being_written(Function<void()>);
    // Writes those again that are outdated since, once nothing can happen any more that a page would have to hear of.
    void write_records_for_next_run();
    // This run knows something of the page that its record does not have, so that no later run may bring it back.
    void outdate_record(SavedPage&);
    // The same, but a later run rather has a page with what the user typed as it was than not at all. Its record is written
    // again soon.
    void did_change_what_record_has(SavedPage&);
    // If the browser ends while a page is on its way back, the page may be why. A later run tries it again only if the user typed
    // something in it, and only once.
    void did_start_to_return(SavedPage const&);
    void did_return(SavedPage const&);

    // Lets go of what earlier runs left of any other tab, and of the pages whose shared data is another one by now.
    void keep_only_pages_of_tabs(ReadonlySpan<i64> session_tab_ids);
    void tab_without_view_did_close(i64 session_tab_id);
    // The cookies of the last session are gone, and so are the logins that they stood for.
    void remove_pages_with_session_cookies();
    // What others of its site do waits for a page that is in a file alone. A living page hears of it by itself, and is no
    // longer the one in its file then. The number is the event's among those that the renderer of the page was sent.
    void tell(SavedPage&, NonnullRefPtr<EventsWhileAway::SharedEvent const> const&, u64 number);
    // NB: These are called right after the pages that are awake were sent the event.
    void storage_was_changed(StorageJar const&, EventsWhileAway::StorageChanged const&, StorageAreaListener const* writer);
    // For the pages whose tabs do not have the URLs that say which cookies are theirs. PageKeeper::cookies_were_changed() has the
    // others hear of it.
    void cookies_were_changed_for_pages_of_earlier_runs(Function<Vector<HTTP::Cookie::Cookie>(URL::URL const&)> const& cookies_for);
    void broadcast_message_was_posted(Web::HTML::BroadcastChannelMessage const&, IPC::ConnectionBase const& source);
    // To a page that hears of it by itself, or to one that is away or on its way back.
    // NB: This one is called right before.
    void service_worker_message_was_posted(Web::HTML::EnvironmentId const& client_id, Web::ServiceWorker::ServiceWorkerDescriptor const& source, URL::Origin const&, Web::HTML::SerializedTransferRecord const&);
    void service_worker_message_waits_for_page(Web::HTML::EnvironmentId const& client_id, Web::ServiceWorker::ServiceWorkerDescriptor const& source, URL::Origin const&, Web::HTML::SerializedTransferRecord);
    void service_worker_has_no_more_to_answer();
    void service_worker_ended_at_work();
    void service_worker_claimed_clients(BrowsingSession const&, Function<EventsWhileAway::ServiceWorkerClaimedClients(SavedPage const&)> const& claim_for);
    void blob_url_was_revoked(BlobURLStore const&, Utf16String const& url, BlobURLEntryOwner const& revoked_by);
    // A page that has the database open would have been asked to let go of it before it was upgraded or deleted. Without a
    // name, it is about every database of the storage key.
    void database_was_replaced(u64 session_id, String const& storage_key, Optional<Utf16String> const& name);

    // Writes the record again if the page has something to hear, or if its shared data changed.
    void complete_record(SavedPage&, Function<void()> on_kept = {});
    void have_ports_tell_of_their_page(SavedPage&);

    // Has a later run find the worker, if it finds one of its pages. Returns false if it finds none, or an older record.
    bool keep_shared_worker(SavedSharedWorker const&, ReadonlySpan<ByteString> names_of_pages, ReadonlySpan<StoredPort>);

    struct SharedWorkerOfEarlierRun {
        SavedSharedWorker worker;
        Vector<NonnullRefPtr<SavedPage const>> owners;
        NonnullOwnPtr<ParkedPorts> ports;
    };
    Vector<SharedWorkerOfEarlierRun> take_shared_workers_of_earlier_runs() { return move(m_shared_workers_of_earlier_runs); }

    // All shared workers of a page that is away are now away as well, in these files, so that a later run can have all of
    // them. Or one of them goes on again, or is gone.
    void shared_workers_are_away(SavedPage const&, Vector<ByteString> names_of_files);
    void shared_worker_goes_on(SavedPage const&);
    void shared_worker_is_gone(SavedPage const&, StringView why);

private:
    // Until that is done, a power failure can bring a record back that is outdated or gone.
    void invalidate_outdated_records();
    // NB: Each step can have the store let go of any page.
    void for_each_page(Function<void(SavedPage&)> const&);
    // Null if it was given up.
    RefPtr<SavedPage> find_page(SavedPage const&) const;
    SavedPageStore(ByteString directory, FFI::Store*);
    ByteString path_of(ByteString const& name) const;
    struct RecordBeingWritten;
    void write_record(RecordBeingWritten, FFI::UnwrittenRecord*);
    void did_write_record(u64 number, bool is_written);
    void write_records_that_are_due();
    void wait_for_next_record_that_is_due();

    ByteString m_directory;
    // Null for a temporary store, from which nothing outlives the run.
    FFI::Store* m_store { nullptr };
    // Every page with a file, from the start of its save until it is given up.
    Vector<NonnullRefPtr<SavedPage>> m_pages;
    struct RecordBeingWritten {
        // Null for that of a shared worker.
        RefPtr<SavedPage> page;
        ByteString name;
        Function<void(bool is_kept)> on_done {};
        // There if the page is to be kept again, as it is another one by now.
        Function<void(bool is_kept)> on_done_again {};
        enum class OnceWritten : u8 {
            RecordIsValid,
            RecordIsOutdated,
            FileGoes,
        };
        OnceWritten once_written { OnceWritten::RecordIsValid };
    };
    // NB: Two threads would write to one file if there were two of one name.
    RecordBeingWritten* record_being_written(ByteString const& name);
    HashMap<u64, RecordBeingWritten> m_records_being_written;
    u64 m_number_of_last_record { 0 };
    Function<void()> m_on_last_record_written;
    Vector<NonnullRefPtr<SavedPage>> m_pages_whose_records_lack_something;
    RefPtr<Core::Timer> m_timer_to_write_records;
    bool m_waits_for_disk { true };
    bool m_event_loop_has_ended { false };
    Vector<SharedWorkerOfEarlierRun> m_shared_workers_of_earlier_runs;
    bool m_is_left_to_the_next_run { false };
};

}
