/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AnyOf.h>
#include <AK/HashTable.h>
#include <AK/MemoryStream.h>
#include <AK/NumericLimits.h>
#include <AK/Queue.h>
#include <AK/QuickSort.h>
#include <LibCore/Environment.h>
#include <LibCore/File.h>
#include <LibCore/Timer.h>
#include <LibHTTP/Cache/Utilities.h>
#include <LibIPC/Attachment.h>
#include <LibIPC/Decoder.h>
#include <LibURL/ExtensionScheme.h>
#include <LibWebCommon/Fetch/Infrastructure/URL.h>
#include <LibWebView/Application.h>
#include <LibWebView/BlobURLStore.h>
#include <LibWebView/BrowsingSession.h>
#include <LibWebView/CanonicalBrowsingContext.h>
#include <LibWebView/CanonicalBrowsingContextGroup.h>
#include <LibWebView/CanonicalDocument.h>
#include <LibWebView/CanonicalEnvironmentSettingsObject.h>
#include <LibWebView/CanonicalTraversable.h>
#include <LibWebView/CanonicalWindow.h>
#include <LibWebView/CookieJar.h>
#include <LibWebView/ExtensionContentScripts.h>
#include <LibWebView/FrameReport.h>
#include <LibWebView/FramesThatLoadAgain.h>
#include <LibWebView/IndexedDBRegistry.h>
#include <LibWebView/NotificationManager.h>
#include <LibWebView/PageKeeper.h>
#include <LibWebView/PageTranslation.h>
#include <LibWebView/PageWaker.h>
#include <LibWebView/ParkedPorts.h>
#include <LibWebView/ProcessManager.h>
#include <LibWebView/ServiceWorkerRegistry.h>
#include <LibWebView/StorageAreaRegistry.h>
#include <LibWebView/StorageJar.h>
#include <LibWebView/ViewImplementation.h>
#include <LibWebView/WebContentClient.h>
#include <LibWebView/WebContentPage.h>
#include <LibWebView/WebLockRegistry.h>
#include <LibWebView/WebWorkerClient.h>
#include <LibWebView/WorkerAgentManager.h>

namespace WebView {

// How long a page may take until it has nothing to do.
static constexpr auto time_to_come_to_rest = AK::Duration::from_seconds(2);
// A renderer that takes longer than this for a page hangs.
static constexpr auto time_to_save_page = AK::Duration::from_seconds(10);
static constexpr auto time_to_load_page = AK::Duration::from_seconds(10);
// A page can change what it shares with others when it hears that it is to be saved, but not each time.
static constexpr size_t maximum_rounds = 3;
static AK::Duration seconds_from_environment_or(StringView name, i64 seconds)
{
    if (auto for_testing = Core::Environment::get(name); for_testing.has_value())
        seconds = for_testing->to_number<i64>().value_or(0);
    return AK::Duration::from_seconds(seconds);
}
// NB: Each time writes the whole page, and a page that goes on is a little older in its file anyway.
static AK::Duration time_between_saves_while_hidden()
{
    return seconds_from_environment_or("LADYBIRD_SECONDS_BETWEEN_PAGE_SAVES_FOR_TESTING"sv, 5 * 60);
}
static constexpr auto longest_time_between_saves_while_hidden = AK::Duration::from_seconds(60 * 60);
static constexpr auto shortest_pause_before_next_try = AK::Duration::from_seconds(10);
// A page that does one thing often does more right after it.
static constexpr auto time_without_acts_before_saving_again = AK::Duration::from_seconds(3);
static constexpr auto time_after_return_to_blame_the_page = AK::Duration::from_seconds(60);

PageKeeper::PageKeeper(ViewImplementation& view)
    : m_view(view)
{
}

// NB: The view has let go of its traversable by then, and the browser may have ended.
PageKeeper::~PageKeeper() = default;

void PageKeeper::tab_will_close()
{
    stop_returning(PageIsBack::No);
    m_rests_for_testing = nullptr;
    forget_page("the tab is closed"sv);
    if (!m_saving.has_value())
        return;
    ++m_generation;
    // NB: The end of the callback can lead back here, if this was the last page that the browser waited for to quit.
    auto saving = m_saving.release_value();
    saving.timer->stop();
    store().remove_page(saving.page);
}

SavedPageStore& PageKeeper::store() const
{
    return *Application::the().saved_page_store();
}

// NB: The tab loses these entries when it is unloaded, and the history would no longer be the one of the saved page.
static bool has_frame_with_several_history_entries(CanonicalTraversable const& traversable)
{
    auto has_several = false;
    traversable.for_each_in_subtree([&](CanonicalNavigable const& navigable) {
        auto entries = traversable.session_history().get_session_history_entries(navigable);
        has_several = entries.has_value() && entries->size() > 1;
        return has_several ? IterationDecision::Break : IterationDecision::Continue;
    });
    return has_several;
}

static Web::HTML::EnvironmentId const& environment_id_of(CanonicalDocument const& document)
{
    return document.relevant_global_object().relevant_settings_object().id();
}

static Optional<Web::ServiceWorker::ServiceWorkerId> id_of_service_worker_of(CanonicalDocument const& document)
{
    return ServiceWorkerRegistry::active_service_worker_of_client(environment_id_of(document)).map([](auto const& service_worker) { return service_worker.id; });
}

Vector<ReasonNotToSave> PageKeeper::refusals() const
{
    using enum ReasonNotToSave::Passes;
    Vector<ReasonNotToSave> refusals;
    auto refuse_if = [&](bool applies, StringView name, ReasonNotToSave::Passes passes = No) {
        if (applies)
            refusals.append({ name, passes });
    };

    refuse_if(!Application::the().saved_page_store(), "StoreIsOff"sv);
    refuse_if(m_view.is_private() == IsPrivate::Yes, "PrivateSession"sv);
    refuse_if(m_view.has_devtools_client(), "DevToolsConnected"sv);
    refuse_if(m_view.is_loading(), "Loading"sv, Yes);
    refuse_if(m_view.crash_overlay_active(), "Crashed"sv);
    refuse_if(m_view.is_discarded() || !m_view.page().is_open(), "Unloaded"sv);
    refuse_if(m_could_not_be_woken, "CouldNotBeWoken"sv);
    if (!refusals.is_empty())
        return refusals;

    auto const& traversable = m_view.traversable();
    auto const& document = traversable.active_document();
    auto& page = m_view.page();
    auto& client = page.client();

    refuse_if(!Web::Fetch::Infrastructure::is_http_or_https_scheme(document.creation_url().scheme())
            || document.origin().is_opaque() || document.is_the_browsers_own() || document.web_ui_host().has_value() || document.extension_uuid().has_value(),
        "NotAWebPage"sv);
    refuse_if(!document.response_headers(), "NoResponse"sv);
    refuse_if(m_view.is_closing(), "Closing"sv);
    refuse_if(traversable.is_checking_if_unloading_is_canceled() || traversable.has_uncommitted_navigation(), "NavigationRuns"sv, Yes);
    refuse_if(traversable.has_open_dialog() || m_view.has_pending_permission_prompt(), "UserIsAsked"sv, Yes);
    refuse_if(m_view.discard_blockers_of_activity(MonotonicTime::now()) != DiscardBlockers::None, "UsesDevices"sv, Yes);
    refuse_if(m_view.page_translation().is_translated(), "Translated"sv);

    refuse_if(has_frame_with_several_history_entries(traversable), "FrameHasSeveralHistoryEntries"sv);

    auto group = traversable.active_browsing_context().group();
    refuse_if(group && group->browsing_context_set().size() > 1, "OtherTabCanReachIt"sv);

    refusals.extend(what_keeps_frames_from_loading_again(traversable));
    auto renderer_has_other_pages = false;
    client.for_each_page([&](WebContentPage& other_page) {
        renderer_has_other_pages |= &other_page != &page;
        return IterationDecision::Continue;
    });
    refuse_if(renderer_has_other_pages, "OtherPagesInRenderer"sv);

    auto has_extension_scripts = false;
    auto has_frame_with_service_worker_of_its_own = false;
    traversable.for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        auto const& frame_document = navigable.active_document();
        auto const& scripts = frame_document.extensions_with_content_scripts();
        has_extension_scripts |= (scripts.has_value() && !scripts->is_empty()) || ExtensionContentScripts::has_injected_into(frame_document.id());
        // NB: A frame that comes back gets the service worker of the document that it is in, as a new one does.
        if (auto const* container_document = navigable.container_document())
            has_frame_with_service_worker_of_its_own |= id_of_service_worker_of(frame_document) != id_of_service_worker_of(*container_document);
        return IterationDecision::Continue;
    });
    refuse_if(has_extension_scripts, "ExtensionWorld"sv);
    refuse_if(has_frame_with_service_worker_of_its_own, "FrameHasServiceWorkerOfItsOwn"sv);

    auto has_locks = WebLockRegistry::the().has_locks(page);
    page.for_each_dedicated_worker([&](WebWorkerClient const& worker) { has_locks |= WebLockRegistry::the().has_locks(worker); });
    refuse_if(has_locks, "LockHeld"sv);
    refuse_if(!NotificationManager::the().shown_notifications(page).is_empty(), "NotificationShown"sv);
    return refusals;
}

static PageKeeper::SavingOutcome outcome_of_refusals(ReadonlySpan<ReasonNotToSave> refusals)
{
    return all_of_them_pass(refusals) ? PageKeeper::SavingOutcome::IsRefusedForNow : PageKeeper::SavingOutcome::IsRefused;
}

// The renderer of the page can have frames of other origins in it, which have storage of their own.
static bool has_frame_with_other_storage(WebContentPage const& page, CanonicalTraversable const& traversable, String const& storage_key)
{
    auto has_any = false;
    traversable.for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        auto const& document = navigable.active_document();
        if (document.host() != &page)
            return IterationDecision::Continue;
        auto key = obtain_a_storage_key(document.relevant_global_object().relevant_settings_object());
        has_any = key.has_value() && key->to_string() != storage_key;
        return has_any ? IterationDecision::Break : IterationDecision::Continue;
    });
    return has_any;
}

void PageKeeper::save(Web::AfterSavingPage after_saving, Function<void(SavingOutcome, StringView why_not_saved)> on_done)
{
    if (after_saving == Web::AfterSavingPage::GoOn)
        return save_page_that_heard_of_all_input(after_saving, move(on_done));
    // NB: The process of the page ends once it is saved, with all that it has not handled.
    m_view.run_once_input_is_handled([this, after_saving, on_done = move(on_done)]() mutable {
        save_page_that_heard_of_all_input(after_saving, move(on_done));
    });
}

void PageKeeper::save_page_that_heard_of_all_input(Web::AfterSavingPage after_saving, Function<void(SavingOutcome, StringView why_not_saved)> on_done)
{
    if (m_rests_for_testing)
        return on_done(SavingOutcome::IsRefused, "the page is at rest for a test"sv);
    if (m_is_returning || m_is_left_to_next_run)
        return on_done(SavingOutcome::IsRefused, m_is_returning ? "it is on its way back"sv : "the browser quits"sv);
    if (m_saving.has_value()) {
        // NB: The copy of a page that goes on is not what the tab can come back to, so that takes another one.
        if (m_saving->after_saving == Web::AfterSavingPage::StayFrozen || after_saving == Web::AfterSavingPage::GoOn)
            return on_done(SavingOutcome::IsRefused, "it is being saved already"sv);
        m_saving->on_done = [this, after_saving, tell_first = move(m_saving->on_done), on_done = move(on_done)](SavingOutcome outcome, StringView why_not_saved) mutable {
            tell_first(outcome, why_not_saved);
            save(after_saving, move(on_done));
        };
        return;
    }
    if (auto refusals = this->refusals(); !refusals.is_empty()) {
        auto why_not_saved = names_of(refusals);
        if (Application::the().saved_page_store())
            dbgln("The page {} is not saved: {}", page_for_log(), why_not_saved);
        forget_older_page();
        auto outcome = outcome_of_refusals(refusals);
        return FrameReport::write_if_asked_for(m_view.traversable(), [on_done = move(on_done), outcome, why_not_saved] { on_done(outcome, why_not_saved); });
    }
    start_saving(after_saving, 1, move(on_done));
}

String PageKeeper::page_for_log() const
{
    return m_view.is_private() == IsPrivate::Yes ? "of a private window"_string : m_view.url().serialize();
}

// NB: The file of a page that went on shows an earlier moment. That is better than nothing if the browser is cut off, but not
//     once it is known that the page can't be saved as it is now, unless it has what the user typed.
void PageKeeper::forget_older_page()
{
    // NB: That there was no time to save it before the browser quits says nothing about the page.
    if (!m_is_left_to_next_run && !m_is_to_return && !(m_saved_page && m_saved_page->had_user_edits))
        forget_page("the page went on, and could not be saved since"sv);
}

// A site that forbids storing its pages gets them back in this run only. So does a tab that a sandboxed frame opened, as no
// later run knows its flags.
bool PageKeeper::page_may_be_stored() const
{
    auto const& traversable = m_view.traversable();
    if (traversable.active_browsing_context().popup_sandboxing_flag_set() != Web::HTML::SandboxingFlagSet {})
        return false;
    // NB: The frames that came from the file of a page have no headers. What was known when it was saved counts for them.
    auto came_from_file = traversable.active_document().is_of_saved_page();
    auto may_be_stored = !came_from_file || m_page_came_from_file_that_may_outlive_the_run;
    traversable.for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        auto const& document = navigable.active_document();
        if (auto const& headers = document.response_headers()) {
            if (HTTP::has_no_store_directive(*headers))
                may_be_stored = false;
        } else if (!came_from_file && Web::Fetch::Infrastructure::is_http_or_https_scheme(document.creation_url().scheme())) {
            may_be_stored = false;
        }
        return IterationDecision::Continue;
    });
    return may_be_stored;
}

bool PageKeeper::later_run_may_have_page() const
{
    auto const* store = Application::the().saved_page_store();
    return store && !store->is_temporary() && m_view.is_private() == IsPrivate::No && m_view.session_tab_id().has_value() && page_may_be_stored();
}

void PageKeeper::start_saving(Web::AfterSavingPage after_saving, size_t round, Function<void(SavingOutcome, StringView why_not_saved)> on_done)
{
    auto const& traversable = m_view.traversable();
    auto const& document = traversable.active_document();
    auto storage_key = obtain_a_storage_key(document.relevant_global_object().relevant_settings_object());
    auto fail = [&](StringView why) {
        dbgln("The page {} is not saved: {}", page_for_log(), why);
        forget_older_page();
        on_done(SavingOutcome::IsRefused, why);
    };
    if (!storage_key.has_value())
        return fail("it has no storage"sv);
    auto limits = store().limits();
    if (!limits.has_value())
        return fail("DiskIsNearlyFull"sv);
    auto new_page = store().create_page();
    if (new_page.is_error()) {
        warnln("Unable to make a file for a page: {}", new_page.error());
        return fail("it has no file"sv);
    }
    auto page = move(new_page.value().page);

    page->history_entry_id = traversable.session_history().current_entry().navigation_api_id;
    page->storage_key = storage_key->to_string();
    page->environment_id = environment_id_of(document);
    page->response_status = document.response_status();
    page->response_headers = SavedPage::headers_to_keep(*document.response_headers());
    page->was_visible = traversable.system_visibility_state() == Web::HTML::VisibilityState::Visible;
    page->had_system_focus = traversable.has_system_focus();
    page->had_user_edits = m_view.had_user_edits();
    page->script_may_close_tab = traversable.is_created_by_web_content();
    if (page->had_user_edits)
        page->events.keep_all();
    page->asks_before_it_closes = page->had_user_edits && m_view.needs_beforeunload_check();
    page->session_tab_id = m_view.session_tab_id();
    page->may_outlive_the_run = page_may_be_stored();
    page->went_on_beside_its_file = after_saving == Web::AfterSavingPage::GoOn;

    auto generation = ++m_generation;
    auto started = SavedPageReceiver::start(move(new_page.value().file), limits->size_of_a_file, store().waits_for_disk(), [weak_this = make_weak_ptr(), generation](ErrorOr<u64> size) {
        if (weak_this && generation == weak_this->m_generation)
            weak_this->did_receive_file(move(size));
    });
    if (started.is_error()) {
        warnln("Unable to receive the file of a page: {}", started.error());
        store().remove_page(page);
        return fail("it has no file"sv);
    }
    auto timer = Core::Timer::create_single_shot(time_to_save_page, [this] {
        finish_saving(SavingOutcome::IsRefusedForNow, "the renderer did not answer in time"sv);
    });
    timer->start();
    auto key = page->key;
    m_saving = Saving {
        .page = move(page),
        .after_saving = after_saving,
        .on_done = move(on_done),
        .round = round,
        .events_before_snapshot = {},
        .timer = move(timer),
        .receiver = move(started.value().receiver),
    };
    m_page_is_frozen = true;
    // NB: The user may wait for the end of this. A process in the background can take seconds for it on a busy machine.
    m_view.page().client().did_change_activity();
    m_view.page().async_save_page(move(started.value().end_for_renderer), key, SavedPageStore::build(), after_saving, time_to_come_to_rest,
        [weak_this = make_weak_ptr(), page = NonnullRefPtr { m_view.page() }, generation](IPC::ReplyOr<Web::PageSavingResult> reply) {
            if (!weak_this || generation != weak_this->m_generation) {
                // NB: The page waits for its ports, as it was told to go on before it handed them over.
                if (page->is_open() && !reply.is_error() && !reply.value().outside_ports.is_empty())
                    page->async_let_saved_page_go_on(move(reply.value().outside_ports));
                return;
            }
            if (reply.is_error())
                return weak_this->finish_saving(SavingOutcome::IsRefused, "the renderer is gone"sv);
            auto result = reply.release_value();
            if (!weak_this->park_ports_of_frozen_page(move(result.outside_ports)))
                return;
            weak_this->m_saving->result = move(result);
            if (!weak_this->m_saving->result->is_saved)
                return weak_this->keep_page_once_complete();
            ask_what_keeps_frames_from_loading_again(weak_this->m_view.traversable(), [weak_this, generation](String what_keeps_frames) {
                if (!weak_this || generation != weak_this->m_generation)
                    return;
                weak_this->m_saving->what_keeps_frames = move(what_keeps_frames);
                weak_this->keep_page_once_complete();
            });
        });
}

// NB: A frame in another process loads again.
static Vector<SavedPage::EntryOfFrame> entries_of_frames_in(WebContentPage const& page, CanonicalTraversable const& traversable)
{
    Vector<SavedPage::EntryOfFrame> entries;
    traversable.for_each_in_subtree([&](CanonicalNavigable const& frame) {
        auto const& entry = frame.active_session_history_entry();
        if (!entry || frame.active_document().host() != &page)
            return IterationDecision::Continue;
        auto const& document_state = *entry->document_state;
        entries.append({
            .id = entry->navigation_api_id,
            .creation_url_of_document = frame.active_document().creation_url(),
            .request_referrer = document_state.request_referrer,
            .request_referrer_policy = document_state.request_referrer_policy,
            .initiator_origin = document_state.initiator_origin,
            .about_base_url = document_state.about_base_url,
            .has_policy_container = document_state.history_policy_container.has<Web::HTML::SerializedPolicyContainer>(),
            .ever_populated = document_state.ever_populated,
        });
        return IterationDecision::Continue;
    });
    return entries;
}

// NB: The page stands still at this moment, and all that it did before has arrived.
void PageKeeper::did_take_snapshot(WebContentPage const& page, ReadonlySpan<Web::RestrictedFrame> restricted_frames, Web::EventsThatPageListensTo listens_to, u64 number_of_received_events)
{
    if (!m_saving.has_value() || &page != &m_view.page())
        return;
    m_saving->snapshot_is_taken = true;
    // NB: The page ran on since it was asked for its file. A copy of it goes on again, so the end is too late to ask.
    m_saving->refusals_at_snapshot = refusals();
    if (m_saving->after_saving == Web::AfterSavingPage::GoOn) {
        // NB: The copy has the shared workers of the page in it.
        WorkerAgentManager::the().for_each_client([&](WebWorkerClient& worker) {
            if (worker.host() != &page.client() || !WebLockRegistry::the().has_locks(worker))
                return IterationDecision::Continue;
            m_saving->refusals_at_snapshot.append({ "LockHeld"sv });
            return IterationDecision::Break;
        });
    }
    auto& saved_page = *m_saving->page;
    saved_page.url = m_view.url();
    saved_page.creation_url = m_view.traversable().active_document().creation_url();
    if (auto frames = with_restrictions(page, restricted_frames); frames.has_value())
        saved_page.restricted_frames = frames.release_value();
    else
        m_saving->is_outdated = true;
    // FIXME: The record of a page has neither the restrictions of its frames nor the state of their storage.
    if (!saved_page.restricted_frames.is_empty() || has_frame_with_other_storage(page, m_view.traversable(), saved_page.storage_key))
        saved_page.may_outlive_the_run = false;
    m_view.traversable().for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        saved_page.had_session_cookies |= m_view.session().cookie_jar->has_session_cookies_of_site(navigable.active_document().creation_url());
        return IterationDecision::Continue;
    });
    saved_page.scope_url_of_service_worker = m_view.session().service_worker_registry->scope_url_of_service_worker_of_client(environment_id_of(m_view.traversable().active_document()));
    saved_page.may_get_answer_of_service_worker = m_view.session().service_worker_registry->clients_may_get_answer(saved_page.storage_key);
    auto& client = page.client();
    for (auto const& area : StorageAreaRegistry::the().areas_of(client)) {
        if (listens_to.storage_events && area.location.storage_endpoint == StorageEndpointType::LocalStorage)
            saved_page.observed_local_storage.append(area.location.storage_key);
    }
    for (auto& entry : m_view.session().blob_url_store->entries_added_by(client.make_weak_ptr<WebContentClient>())) {
        if (!entry.revoked)
            saved_page.usable_blob_urls.append(move(entry.url));
    }
    saved_page.observes_cookies = listens_to.cookie_changes;
    // NB: The page gets to hear what others post on these.
    Vector<String> storage_keys;
    page.for_each_hosted_environment([&](CanonicalEnvironmentSettingsObject const& settings) {
        append_storage_key_shared_with_others(storage_keys, settings);
        return IterationDecision::Continue;
    });
    auto check_that_renderer_hosts = [&](String const& storage_key, Vector<String> const& hosted_storage_keys) {
        if (!hosted_storage_keys.contains_slow(storage_key))
            m_saving->what_the_renderer_got_wrong = "the renderer names a channel of a site that it does not host"sv;
    };
    for (auto& channel : listens_to.broadcast_channels) {
        check_that_renderer_hosts(channel.storage_key, storage_keys);
        saved_page.open_broadcast_channels.append({ move(channel.storage_key), move(channel.name) });
    }
    auto storage_keys_of_workers = WorkerAgentManager::the().storage_keys_that_workers_share_with_others(client);
    for (auto& channel : listens_to.broadcast_channels_of_workers) {
        check_that_renderer_hosts(channel.storage_key, storage_keys_of_workers);
        saved_page.open_broadcast_channels_of_workers.append({ move(channel.storage_key), move(channel.name) });
    }
    auto add_open_databases_of = [&](IndexedDBClientOwner const& owner) {
        if (auto databases = open_databases_of(owner); databases.is_error())
            m_saving->is_outdated = true;
        else
            saved_page.open_databases.extend(databases.release_value());
    };
    add_open_databases_of(client);
    // NB: That those of a shared worker that goes on without the page are among them does no harm.
    WorkerAgentManager::the().for_each_client([&](WebWorkerClient& worker) {
        if (worker.host() == &client)
            add_open_databases_of(worker);
        return IterationDecision::Continue;
    });
    if (!page.client().did_receive_events(number_of_received_events))
        m_saving->what_the_renderer_got_wrong = "the renderer says that it received what nobody sent"sv;
    // NB: The page did not hear yet of what was still on its way to the renderer. It never will if it stays in its file, so
    //     it has to be told with all that happens from now on.
    auto const& earlier = m_saving->events_before_snapshot;
    m_saving->has_to_start_over = !earlier.are_complete() || m_saving->number_of_last_event_that_cannot_be_told_again > number_of_received_events;
    for (size_t i = 0; i < earlier.events().size(); ++i) {
        auto const& event = earlier.events()[i];
        auto page_missed_it = m_saving->numbers_of_events_before_snapshot[i] > number_of_received_events && saved_page.hears_of(event->event);
        if (saved_page.has_worker_that_hears_of(event->event) || (page_missed_it && m_saving->after_saving == Web::AfterSavingPage::GoOn))
            m_saving->has_to_start_over = true;
        else if (page_missed_it)
            saved_page.events.add(event);
    }
    m_saving->has_to_start_over |= !saved_page.events.are_complete();
    // NB: None of these goes away again. The renderer still has to say what the end of this needs.
    if (!m_saving->refusals_at_snapshot.is_empty() || m_saving->is_outdated || m_saving->what_the_renderer_got_wrong.has_value() || m_saving->has_to_start_over)
        m_saving->receiver->stop_writing();
    saved_page.shared_data = SharedDataState::of(m_view.session(), saved_page.storage_key);
    auto session_storage = m_view.traversable().session_storage().get_all_items(Web::StorageAPI::StorageEndpointType::SessionStorage, saved_page.storage_key);
    saved_page.session_storage = session_storage.is_error() ? Vector<StorageItem> {} : session_storage.release_value();
}

// None if the renderer has another document in one of the frames than the Hub, or names a window or a frame twice.
Optional<Vector<Web::RestrictedFrameToLoad>> PageKeeper::with_restrictions(WebContentPage const& page, ReadonlySpan<Web::RestrictedFrame> frames) const
{
    HashTable<u32> window_numbers;
    HashTable<Web::HTML::CrossProcessId> navigables;
    Vector<Web::RestrictedFrameToLoad> frames_to_load;
    for (auto const& frame : frames) {
        if (window_numbers.set(frame.window_number) != HashSetResult::InsertedNewEntry || navigables.set(frame.navigable_id) != HashSetResult::InsertedNewEntry)
            return {};
        auto navigable = m_view.traversable().find(frame.navigable_id);
        if (!navigable.has_value() || !navigable->parent())
            return {};
        auto const& document = navigable->active_document();
        if (document.id() != frame.document_id || document.host() != &page)
            return {};
        frames_to_load.append({ .window_number = frame.window_number, .restrictions = document.restrictions() });
    }
    return frames_to_load;
}

void PageKeeper::did_receive_file(ErrorOr<u64> size)
{
    if (size.is_error())
        return finish_saving(SavingOutcome::IsRefused, size.error().is_errno() ? "DiskIsNearlyFull"sv : size.error().string_literal());
    m_saving->size_of_file = size.release_value();
    keep_page_once_complete();
}

// The page stood still since its snapshot, but its frames in other processes, the user and the browser did not.
Optional<PageKeeper::Obstacle> PageKeeper::what_happened_since_snapshot() const
{
    auto const& traversable = m_view.traversable();
    if (auto const& error = m_saving->what_the_renderer_got_wrong; error.has_value())
        return Obstacle { SavingOutcome::IsRefused, MUST(String::from_utf8(*error)) };
    if (m_saving->is_outdated || m_saving->has_frame_with_new_document)
        return Obstacle { SavingOutcome::IsRefusedForNow, "the page went on"_string };
    auto is_navigating = false;
    traversable.for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        is_navigating |= navigable.is_navigating();
        return is_navigating ? IterationDecision::Break : IterationDecision::Continue;
    });
    if (m_saving->after_saving == Web::AfterSavingPage::StayFrozen && is_navigating)
        return Obstacle { SavingOutcome::IsRefusedForNow, "a navigation began while it was saved"_string };
    if (auto reasons = what_keeps_frames_from_loading_again(traversable); !reasons.is_empty())
        return Obstacle { outcome_of_refusals(reasons), MUST(String::from_byte_string(names_of(reasons))) };
    if (has_frame_with_several_history_entries(traversable))
        return Obstacle { SavingOutcome::IsRefused, "FrameHasSeveralHistoryEntries"_string };
    return {};
}

// The page may be on another history entry than the one that it was saved for, or on its way to one.
bool PageKeeper::has_moved_in_history_since_snapshot() const
{
    auto const& traversable = m_view.traversable();
    return traversable.has_pending_history_steps() || traversable.session_history().current_entry().navigation_api_id != m_saving->page->history_entry_id;
}

void PageKeeper::keep_page_once_complete()
{
    auto& saving = *m_saving;
    // NB: The renderer only knows that nobody takes its file any more, and not why.
    if (!saving.result.has_value() || !saving.size_of_file.has_value() || (saving.result->is_saved && !saving.what_keeps_frames.has_value()))
        return;
    auto const& result = *saving.result;
    // NB: Whoever turns down a page that the renderer did save has to let it go on.
    if (!result.is_saved || saving.after_saving == Web::AfterSavingPage::GoOn)
        m_page_is_frozen = false;
    if (!result.is_saved) {
        auto report = result.report;
        return finish_saving(result.may_be_saved_later ? SavingOutcome::IsRefusedForNow : SavingOutcome::IsRefused, report);
    }
    // NB: No later run has the workers that go on without the page.
    if (saving.after_saving == Web::AfterSavingPage::StayFrozen)
        saving.page->waits_for_somebody_to_go_away = m_ports || WorkerAgentManager::the().owns_shared_worker(m_view.page());
    if (!saving.what_keeps_frames->is_empty())
        return finish_saving(SavingOutcome::IsRefused, *saving.what_keeps_frames);
    if (!saving.refusals_at_snapshot.is_empty()) {
        auto refusals = names_of(saving.refusals_at_snapshot);
        return finish_saving(outcome_of_refusals(saving.refusals_at_snapshot), refusals);
    }
    if (auto obstacle = what_happened_since_snapshot(); obstacle.has_value())
        return finish_saving(obstacle->outcome, obstacle->report);
    // Something may have happened without the page having heard of it yet.
    if (has_moved_in_history_since_snapshot() || saving.has_to_start_over || saving.has_lost_shared_worker) {
        if (saving.round == maximum_rounds)
            return finish_saving(SavingOutcome::IsRefusedForNow, "its history or what it hears of keeps changing"sv);
        // NB: The end of its process ends the save otherwise.
        if (saving.after_saving == Web::AfterSavingPage::StayFrozen && !tell_frozen_page_to_go_on())
            return;
        auto last_round = m_saving.release_value();
        store().remove_page(last_round.page);
        last_round.timer->stop();
        return start_saving(last_round.after_saving, last_round.round + 1, move(last_round.on_done));
    }
    auto limits = store().limits();
    if (!limits.has_value())
        return finish_saving(SavingOutcome::IsRefused, "DiskIsNearlyFull"sv);
    saving.page->file_size = *saving.size_of_file;
    saving.page->saved_at = UnixDateTime::now();
    NonnullRefPtr<SavedPage const> new_page = saving.page;
    if (!make_room_for_file(new_page->file_size, saving.after_saving, limits->size_of_all_files, { &new_page, 1 }))
        return finish_saving(SavingOutcome::IsRefused, "NoRoomForItsFile"sv);
    store().keep_page(saving.page, [weak_this = make_weak_ptr(), generation = m_generation](bool is_kept) {
        if (weak_this && generation == weak_this->m_generation)
            weak_this->did_keep_page(is_kept);
    });
}

void PageKeeper::did_keep_page(bool is_kept)
{
    auto& saving = *m_saving;
    if (auto obstacle = what_happened_since_snapshot(); obstacle.has_value())
        return finish_saving(obstacle->outcome, obstacle->report);
    if (saving.after_saving == Web::AfterSavingPage::StayFrozen && has_moved_in_history_since_snapshot())
        return finish_saving(SavingOutcome::IsRefusedForNow, "its history changed while it was saved"sv);
    if (saving.has_lost_shared_worker)
        return finish_saving(SavingOutcome::IsRefusedForNow, "it lost a shared worker while it was saved"sv);
    // NB: The newer one is there before the older one goes. The copy of a page that goes on is only of use to a later run.
    if (is_kept)
        Application::the().did_keep_page_of_session_tab();
    else if (saving.after_saving == Web::AfterSavingPage::GoOn && saving.page->may_get_answer_of_service_worker)
        return finish_saving(SavingOutcome::IsRefusedForNow, "a service worker may still answer it"sv);
    else if (saving.after_saving == Web::AfterSavingPage::GoOn)
        return finish_saving(SavingOutcome::IsRefused, "no later run can have it"sv);
    forget_page("a newer one takes its place"sv);
    m_saved_page = saving.page;
    // NB: The record was made before the page missed anything.
    if (!m_saved_page->events.is_empty())
        store().did_change_what_record_has(*m_saved_page);
    m_time_of_last_save = MonotonicTime::now();
    m_return_time.clear();
    m_is_to_return = saving.after_saving == Web::AfterSavingPage::StayFrozen;
    // NB: The service worker may have ended its work since the snapshot.
    if (m_is_to_return && m_saved_page->may_get_answer_of_service_worker)
        complete_record();
    dbgln("Saved the page {}, which stood still for {} ms", page_for_log(), saving.result->pause_in_milliseconds);
    finish_saving(SavingOutcome::IsSaved, {});
}

// NB: The copies of pages that go on in their tabs are first, from the oldest to the newest. A page that is nowhere but in its
//     file goes only for another such page, and never with what the user typed in it.
bool PageKeeper::make_room_for_file(u64 size_of_file, Web::AfterSavingPage after_saving, u64 size_of_all_files, ReadonlySpan<NonnullRefPtr<SavedPage const>> pages_that_need_it)
{
    struct File {
        NonnullRefPtr<SavedPage const> page;
        PageKeeper* keeper { nullptr };
        bool is_only_copy { true };
    };
    auto& store = *Application::the().saved_page_store();
    auto needs_it = [&](SavedPage const& page) {
        return any_of(pages_that_need_it, [&](auto const& other) { return other.ptr() == &page; });
    };
    Vector<File> files;
    auto size = size_of_file + WorkerAgentManager::the().size_of_files_of_shared_workers();
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto& keeper = view.page_keeper();
        auto is_replaced_by_it = keeper.m_saving.has_value() && needs_it(keeper.m_saving->page);
        // NB: Another one that is about to be kept has its size already.
        if (keeper.m_saving.has_value() && !is_replaced_by_it)
            size += keeper.m_saving->page->file_size;
        if (keeper.m_saved_page && !is_replaced_by_it) {
            size += keeper.m_saved_page->file_size;
            files.append({ *keeper.m_saved_page, &keeper, keeper.m_is_to_return });
        }
        return IterationDecision::Continue;
    });
    for (auto const& page : store.pages_of_earlier_runs()) {
        size += page.value->file_size;
        files.append({ page.value });
    }
    quick_sort(files, [](auto const& a, auto const& b) {
        return a.is_only_copy == b.is_only_copy ? a.page->saved_at < b.page->saved_at : b.is_only_copy;
    });

    Vector<File> files_to_remove;
    for (auto& file : files) {
        if (size <= size_of_all_files)
            break;
        auto stays = file.is_only_copy && (after_saving == Web::AfterSavingPage::GoOn || file.page->had_user_edits);
        if (stays || needs_it(file.page) || (file.keeper && file.keeper->m_is_returning))
            continue;
        size -= file.page->file_size;
        files_to_remove.append(file);
    }
    if (size > size_of_all_files)
        return false;
    for (auto& file : files_to_remove) {
        if (file.keeper)
            file.keeper->forget_page("a newer page needs its room"sv);
        else
            store.remove_page_of_tab(*file.page->session_tab_id);
    }
    return true;
}

void PageKeeper::finish_saving(SavingOutcome outcome, StringView report)
{
    ++m_generation;
    // NB: The report can be part of what is let go of here.
    ByteString why_not_saved { report };
    auto saving = m_saving.release_value();
    saving.timer->stop();
    if (saving.after_saving == Web::AfterSavingPage::GoOn)
        m_page_is_frozen = false;
    if (outcome != SavingOutcome::IsSaved) {
        dbgln("The page {} is not saved: {}", page_for_log(), why_not_saved);
        store().remove_page(saving.page);
        forget_older_page();
    }
    if (outcome == SavingOutcome::IsSaved)
        return saving.on_done(outcome, {});
    FrameReport::write_if_asked_for(m_view.traversable(), [on_done = move(saving.on_done), outcome, why_not_saved = move(why_not_saved)] { on_done(outcome, why_not_saved); });
}

void PageKeeper::bring_parts_to_rest_for_testing(RestsForTesting::Options options, Function<void(String)> on_done)
{
    if (m_saving.has_value() || m_page_is_frozen || m_rests_for_testing)
        return on_done("The page is being saved already"_string);
    m_rests_for_testing = make<RestsForTesting>(m_view.traversable(), options, [this, on_done = move(on_done)](String report) {
        auto rests = move(m_rests_for_testing);
        on_done(move(report));
    });
    m_rests_for_testing->start();
}

void PageKeeper::let_page_go_on()
{
    if (m_rests_for_testing)
        m_rests_for_testing->finish();
    if (!exchange(m_page_is_frozen, false))
        return;
    if (m_view.page().is_open())
        tell_frozen_page_to_go_on();
    if (m_saving.has_value())
        finish_saving(SavingOutcome::IsRefusedForNow, "the page is to go on"sv);
    else if (m_is_to_return)
        forget_page("the page goes on"sv);
}

bool PageKeeper::park_ports_of_frozen_page(Vector<Web::OutsidePort> outside_ports)
{
    if (outside_ports.is_empty())
        return true;
    auto ports = ParkedPorts::create(move(outside_ports), [this] {
        too_much_waits_for_page();
    });
    if (ports.is_error()) {
        // NB: The page can't go on without its ports, and nothing else is left to do than to load it again. The end of its
        //     process ends the save.
        warnln("Unable to keep the ports of a page: {}", ports.error());
        fail_to_return("its ports are lost"sv);
        return false;
    }
    m_ports = ports.release_value();
    m_ports->set_on_half_full([this] {
        PageWaker::the().wake(m_view);
    });
    return true;
}

void PageKeeper::too_much_waits_for_page()
{
    if (!m_saved_page || !m_is_to_return || !m_saved_page->had_user_edits)
        forget_page("too much waits for it"sv);
}

bool PageKeeper::tell_frozen_page_to_go_on()
{
    Vector<Web::OutsidePort> outside_ports;
    if (auto parked_ports = move(m_ports)) {
        auto taken_ports = parked_ports->take();
        if (taken_ports.is_error()) {
            warnln("Unable to give the ports of a page back: {}", taken_ports.error());
            fail_to_return("its ports are lost"sv);
            return false;
        }
        outside_ports = taken_ports.release_value();
    }
    m_view.page().async_let_saved_page_go_on(move(outside_ports));
    return true;
}

void PageKeeper::page_goes_away()
{
    m_page_is_frozen = false;
    if (m_saved_page && m_is_to_return)
        WorkerAgentManager::the().keep_as_owner_while_away(m_view.page(), *m_saved_page);
    else
        m_ports = nullptr;
}

PageKeeper* PageKeeper::keeper_of(SavedPage const& page)
{
    PageKeeper* keeper = nullptr;
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        if (view.page_keeper().m_saved_page != &page)
            return IterationDecision::Continue;
        keeper = &view.page_keeper();
        return IterationDecision::Break;
    });
    return keeper;
}

bool PageKeeper::is_in_the_file_of_a_tab(SavedPage const& page)
{
    auto const* keeper = keeper_of(page);
    return keeper && !keeper->m_is_returning;
}

bool PageKeeper::page_is_in_its_file_alone(WebContentPage const& page)
{
    auto const* view = page.view_if_exists();
    if (!view || &view->page() != &page)
        return false;
    auto const& keeper = view->page_keeper();
    return keeper.m_saved_page && keeper.m_is_to_return && !keeper.m_is_returning;
}

void PageKeeper::forget_page_that_is_away(SavedPage const& page, StringView why)
{
    // NB: It finds its shared worker closed.
    if (page.had_user_edits)
        return;
    // NB: No later run may have it either, also if the browser quits already.
    if (auto* keeper = keeper_of(page)) {
        keeper->store().outdate_record(*keeper->m_saved_page);
        if (!keeper->m_is_returning)
            keeper->forget_page(why);
    } else if (auto* store = Application::the().saved_page_store()) {
        if (auto earlier_page = store->page_of_earlier_run(page))
            store->outdate_record(*earlier_page);
        store->remove_page_of_earlier_run(page);
    }
}

void PageKeeper::shared_workers_are_away(SavedPage const& page, Vector<ByteString> names_of_files)
{
    auto* keeper = keeper_of(page);
    if (keeper && (!keeper->m_is_to_return || keeper->m_is_returning))
        return;
    // NB: A tab that the user has not selected in this run has no view yet.
    auto saved_page = keeper ? keeper->m_saved_page : Application::the().saved_page_store()->page_of_earlier_run(page);
    if (!saved_page)
        return;
    auto const& ports = keeper ? keeper->m_ports : saved_page->ports_of_earlier_run;
    auto stored_ports = ports ? ports->to_store() : Vector<StoredPort> {};
    if (!stored_ports.has_value())
        return;
    saved_page->waits_for_somebody_to_go_away = false;
    saved_page->shared_workers = move(names_of_files);
    saved_page->ports_for_later_run = stored_ports.release_value();
    // NB: A tab without a view is one of the usual session.
    auto& session = keeper ? keeper->m_view.session() : Application::the().default_session();
    Application::the().saved_page_store()->complete_record(*saved_page, session, [] {
        Application::the().did_keep_page_of_session_tab();
    });
}

void PageKeeper::shared_worker_goes_on(SavedPage const& page)
{
    auto* keeper = keeper_of(page);
    // NB: A tab that the user has not selected in this run has no view yet.
    auto& store = *Application::the().saved_page_store();
    if (auto saved_page = keeper ? keeper->m_saved_page : store.page_of_earlier_run(page)) {
        saved_page->waits_for_somebody_to_go_away = true;
        store.did_change_what_record_has(*saved_page);
    }
}

void PageKeeper::forget_page(StringView why)
{
    if (m_saving.has_value())
        m_saving->is_outdated = true;
    // NB: A page that is still there can go on, and needs them for that.
    if (!m_page_is_frozen)
        m_ports = nullptr;
    m_is_to_return = false;
    // NB: The page is still on its way, and its process may still fail to load it. It is loaded again once it is there.
    if (m_is_returning)
        m_return_is_outdated = true;
    else
        let_go_of_what_waits(PageIsBack::No);
    auto page = move(m_saved_page);
    if (!page)
        return;
    dbgln("The saved page {} is gone: {}", page_for_log(), why);
    m_view.session().service_worker_registry->page_will_not_come_back(page->environment_id);
    WorkerAgentManager::the().forget_owner_that_is_away(*page);
    store().remove_page(*page);
}

// The path in LADYBIRD_LOAD_PAGE of a file that internals.savePage() wrote, with its key and the response of its document
// beside it. The first page that the browser loads is that one.
static Optional<ByteString> path_of_page_to_load_for_testing()
{
    auto path = Core::Environment::get("LADYBIRD_LOAD_PAGE"sv);
    if (!path.has_value() || path->is_empty())
        return {};
    return ByteString { *path };
}

static ErrorOr<PageKeeper::PageToReturnTo> open_page_for_testing(ByteString const& path, URL::URL const& url)
{
    auto read_file = [&](StringView extension) -> ErrorOr<ByteBuffer> {
        auto file = TRY(Core::File::open(ByteString::formatted("{}.{}", path, extension), Core::File::OpenMode::Read));
        return file->read_until_eof();
    };
    auto page = adopt_ref(*new SavedPage);
    page->creation_url = url;
    auto key = TRY(read_file("key"sv));
    if (key.size() != page->key.size())
        return Error::from_string_literal("The key of the page has another length");
    key.bytes().copy_to(page->key.span());

    auto response = TRY(read_file("response"sv));
    auto lines = StringView { response.bytes() }.split_view('\n');
    if (lines.is_empty())
        return Error::from_string_literal("The page has no response");
    page->response_status = lines.first().to_number<u16>().value_or(200);
    for (auto line : lines.span().slice(1)) {
        // NB: No header has no name.
        if (line.starts_with(':')) {
            page->scope_url_of_service_worker = url;
            continue;
        }
        auto colon = line.find(':');
        if (!colon.has_value())
            return Error::from_string_literal("The response of the page is damaged");
        page->response_headers.append({ line.substring_view(0, *colon), line.substring_view(*colon + 1) });
    }
    if (auto restricted_frames = read_file("frames"sv); !restricted_frames.is_error()) {
        FixedMemoryStream stream { restricted_frames.value().bytes() };
        Queue<IPC::Attachment> attachments;
        IPC::Decoder decoder { stream, attachments };
        page->restricted_frames = TRY(decoder.decode<Vector<Web::RestrictedFrameToLoad>>());
    }
    auto file = TRY(Core::File::open(path, Core::File::OpenMode::Read));
    auto page_key = page->key;
    auto restricted_frames = page->restricted_frames;
    return PageKeeper::PageToReturnTo {
        .page = move(page),
        .to_load = {
            .file = IPC::File::adopt_file(move(file)),
            .key = page_key,
            .url = url,
            .was_visible = true,
            .had_system_focus = true,
            .restricted_frames = move(restricted_frames),
            .outside_ports = {},
        },
    };
}

Optional<PageKeeper::PageToReturnTo> PageKeeper::take_page_of(Web::HTML::PendingSessionHistoryEntryDescriptor const& entry)
{
    static bool s_page_for_testing_is_taken = false;
    if (auto path = path_of_page_to_load_for_testing(); path.has_value() && !s_page_for_testing_is_taken && Web::Fetch::Infrastructure::is_http_or_https_scheme(entry.url.scheme())) {
        s_page_for_testing_is_taken = true;
        auto page = open_page_for_testing(*path, entry.url);
        if (!page.is_error()) {
            m_is_returning = true;
            m_return_is_outdated = false;
            m_restricted_frames_to_return = page.value().page->restricted_frames;
            return page.release_value();
        }
        warnln("Unable to load the page {}: {}", *path, page.error());
    }

    if (!m_saved_page || !m_is_to_return)
        return {};
    // NB: The tab may go on to another page while this one is on its way back. Until the other one is there, the process
    //     can still fail to load this one, and the tab has to go on to the other page without it.
    if (m_is_returning && entry.navigation_api_id != m_saved_page->history_entry_id)
        return {};
    auto page = [&] -> ErrorOr<PageToReturnTo> {
        // NB: A navigation that was stopped before the tab showed the page has left it in its file.
        if (shows_returning_page())
            return Error::from_string_literal("it was on its way back already");
        if (entry.navigation_api_id != m_saved_page->history_entry_id)
            return Error::from_string_literal("the tab goes on to another page");
        auto file = TRY(store().open_page(*m_saved_page));
        auto ports = m_ports ? TRY(m_ports->take()) : Vector<Web::OutsidePort> {};
        m_ports = nullptr;
        return PageToReturnTo {
            .page = *m_saved_page,
            .to_load = {
                .file = move(file),
                .key = m_saved_page->key,
                .url = entry.url,
                .was_visible = m_saved_page->was_visible,
                .had_system_focus = m_saved_page->had_system_focus,
                .goes_on_without_what_is_gone = m_saved_page->had_user_edits,
                .restricted_frames = m_saved_page->restricted_frames,
                .outside_ports = move(ports),
            },
        };
    }();
    if (page.is_error()) {
        forget_page(page.error().string_literal());
        return {};
    }
    m_is_returning = true;
    m_return_is_outdated = false;
    m_restricted_frames_to_return = m_saved_page->restricted_frames;
    store().did_start_to_return(*m_saved_page);
    // NB: The tab has what the page kept in it already, unless it is one of an earlier run.
    for (auto const& item : m_saved_page->session_storage)
        (void)m_view.traversable().session_storage().set_item(Web::StorageAPI::StorageEndpointType::SessionStorage, m_saved_page->storage_key, item.key, item.value);
    return page.release_value();
}

Optional<Web::HTML::DocumentRestrictions> PageKeeper::take_restrictions_of_frame(u32 window_number)
{
    if (!shows_returning_page())
        return {};
    auto index = m_restricted_frames_to_return.find_first_index_if([&](auto const& frame) { return frame.window_number == window_number; });
    if (!index.has_value())
        return {};
    return m_restricted_frames_to_return.take(*index).restrictions;
}

bool PageKeeper::shows_returning_page() const
{
    return m_is_returning && m_view.traversable().active_document().is_of_saved_page();
}

Optional<SavedPage::EntryOfFrame const&> PageKeeper::entry_of_returning_frame(Utf16String const& navigation_api_id) const
{
    if (!m_saved_page || !shows_returning_page())
        return {};
    return m_saved_page->entries_of_frames.first_matching([&](auto const& entry) { return entry.id == navigation_api_id; });
}

void PageKeeper::did_change_active_document()
{
    if (m_is_left_to_next_run)
        return;
    m_loads_page_once_process_is_gone = false;
    m_could_not_be_woken = false;
    if (m_rests_for_testing)
        m_rests_for_testing->finish();
    m_page_is_frozen = false;
    auto& client = m_view.page().client();
    if (shows_returning_page() && m_saved_page) {
        client.start_waiting_for_saved_page();
    } else {
        for (auto area : client.stop_waiting_for_saved_page())
            StorageAreaRegistry::the().tell_of_all_items(client, area);
    }
    if (m_saving.has_value())
        finish_saving(SavingOutcome::IsRefused, "the tab went on to another page"sv);
    if (!shows_returning_page()) {
        stop_returning(PageIsBack::No);
        return forget_page("the tab went on to another page"sv);
    }

    m_page_came_from_file_that_may_outlive_the_run = m_saved_page && m_saved_page->may_outlive_the_run;
    if (m_saved_page) {
        m_view.page().set_had_user_edits(m_saved_page->had_user_edits);
        // NB: Only the tab of an earlier run does not know this of itself.
        if (m_saved_page->script_may_close_tab)
            m_view.allow_scripts_to_close();
    }
    m_return_timer = Core::Timer::create_single_shot(time_to_load_page, [this] {
        fail_to_return("the renderer did not answer in time"sv);
    });
    m_return_timer->start();
}

bool PageKeeper::did_load_saved_page(Web::HTML::CrossProcessId document_id, bool is_loaded, StringView report)
{
    if (m_is_left_to_next_run || !shows_returning_page() || m_view.traversable().active_document().id() != document_id)
        return false;
    if (auto path = path_of_page_to_load_for_testing(); path.has_value() && !m_saved_page) {
        warnln("PAGE SNAPSHOT: {}", report);
        auto file = Core::File::open(ByteString::formatted("{}.load-result", *path), Core::File::OpenMode::Write);
        if (file.is_error() || file.value()->write_until_depleted(report.bytes()).is_error())
            warnln("Unable to say what became of the page {}", *path);
    }
    if (!is_loaded || m_return_is_outdated) {
        fail_to_return(is_loaded ? "something changed while it was on its way back"sv : report);
        return false;
    }
    dbgln("The page {} is back: {}", page_for_log(), report.trim_whitespace());
    stop_returning(PageIsBack::Yes);
    if (m_saved_page)
        tell_page_what_it_missed(document_id);
    if (m_view.is_awake_in_background())
        PageWaker::the().page_is_back(m_view);
    if (m_saved_page)
        m_view.session().service_worker_registry->page_is_back(m_saved_page->environment_id, m_view);
    if (!m_saved_page || !m_saved_page->events.is_empty() || !store().outlives_the_run(*m_saved_page)) {
        forget_page("the tab shows it"sv);
        return true;
    }
    store().did_return(*m_saved_page);
    m_saved_page->went_on_beside_its_file = true;
    m_is_to_return = false;
    m_return_time = MonotonicTime::now();
    return true;
}

void PageKeeper::stop_returning(PageIsBack page_is_back)
{
    m_is_returning = false;
    m_restricted_frames_to_return.clear();
    m_return_timer = nullptr;
    let_go_of_what_waits(page_is_back);
}

bool PageKeeper::page_is_awaited() const
{
    if (m_runs_what_waited)
        return false;
    // NB: The load of a page that is on its way back can be stopped until the tab has its document.
    return !m_waited_for_page.is_empty() || shows_returning_page()
        || ((m_is_returning || m_is_to_return) && m_view.is_restoring_discarded_document());
}

// Whether the event is one of a stream that goes on for as long as the user holds or moves something.
static bool is_one_of_a_stream(Web::InputEvent const& event)
{
    if (auto const* key_event = event.get_pointer<Web::KeyEvent>())
        return key_event->repeat;
    auto const* mouse_event = event.get_pointer<Web::MouseEvent>();
    if (!mouse_event || mouse_event->pointer_data.ptr())
        return false;
    if (mouse_event->type == Web::MouseEvent::Type::MouseWheel)
        return !Web::wheel_step_zooms_the_browser(mouse_event->modifiers, mouse_event->wheel_delta_precision);
    return mouse_event->type == Web::MouseEvent::Type::MouseMove;
}

static bool are_of_the_same_stream(Web::InputEvent const& a, Web::InputEvent const& b)
{
    auto const* key_event = a.get_pointer<Web::KeyEvent>();
    auto const* other_key_event = b.get_pointer<Web::KeyEvent>();
    if (key_event && other_key_event)
        return key_event->type == other_key_event->type && key_event->key == other_key_event->key && key_event->modifiers == other_key_event->modifiers;
    auto const* mouse_event = a.get_pointer<Web::MouseEvent>();
    auto const* other_mouse_event = b.get_pointer<Web::MouseEvent>();
    return mouse_event && other_mouse_event && mouse_event->type == other_mouse_event->type && mouse_event->buttons == other_mouse_event->buttons
        && mouse_event->modifiers == other_mouse_event->modifiers && mouse_event->wheel_delta_precision == other_mouse_event->wheel_delta_precision
        && mouse_event->scroll_gesture_phase == other_mouse_event->scroll_gesture_phase;
}

// NB: The page gets one event of each stream, and does not type on and on for what is long over. That of a wheel goes all
//     the way that the user scrolled.
void PageKeeper::keep_input_until_page_is_back(Web::InputEvent event)
{
    if (is_one_of_a_stream(event)) {
        for (size_t i = m_waits_for_page.size(); i > 0; --i) {
            auto const* earlier_event = m_waits_for_page[i - 1].get_pointer<Web::InputEvent>();
            if (!earlier_event || !is_one_of_a_stream(*earlier_event))
                break;
            if (!are_of_the_same_stream(*earlier_event, event))
                continue;
            if (auto* mouse_event = event.get_pointer<Web::MouseEvent>()) {
                auto const& earlier_mouse_event = earlier_event->get<Web::MouseEvent>();
                mouse_event->wheel_delta_x += earlier_mouse_event.wheel_delta_x;
                mouse_event->wheel_delta_y += earlier_mouse_event.wheel_delta_y;
                mouse_event->wheel_tick_120ths_x += earlier_mouse_event.wheel_tick_120ths_x;
                mouse_event->wheel_tick_120ths_y += earlier_mouse_event.wheel_tick_120ths_y;
            }
            m_waits_for_page.remove(i - 1);
            break;
        }
    }
    append_what_waits(move(event));
}

void PageKeeper::keep_input_until_page_is_back(Function<void()> hand_to_page)
{
    append_what_waits(InputBesideEvents { move(hand_to_page) });
}

void PageKeeper::append_what_waits(ThingThatWaits thing)
{
    m_waits_for_page.append(move(thing));
    if (!m_waited_for_page.is_empty())
        let_go_of_what_waits(m_waited_for_page.last().page_is_back);
}

bool PageKeeper::keeps_input_that_acts() const
{
    auto acts = [](ThingThatWaits const& thing) {
        auto const* event = thing.get_pointer<Web::InputEvent>();
        if (!event)
            return thing.has<InputBesideEvents>();
        auto const* mouse_event = event->get_pointer<Web::MouseEvent>();
        return !mouse_event || !first_is_one_of(mouse_event->type, Web::MouseEvent::Type::MouseMove, Web::MouseEvent::Type::MouseLeave);
    };
    if (m_runs_what_waited)
        return false;
    return m_waits_until_page_handled_input || any_of(m_waits_for_page, acts)
        || any_of(m_waited_for_page, [&](auto const& waited) { return acts(waited.thing); });
}

void PageKeeper::run_once_page_is_back(Function<void()> steps)
{
    if (m_runs_what_waited || (!m_is_returning && !keeps_input_that_acts()))
        return steps();
    append_what_waits(Function<void(PageIsBack)> { [steps = move(steps)](PageIsBack) mutable { steps(); } });
}

void PageKeeper::run_once_page_is_back_or_lost(Function<void(PageIsBack)> steps)
{
    if (!page_is_awaited())
        return steps(PageIsBack::No);
    append_what_waits(move(steps));
}

static bool next_run_has_page(SavedPage const& page)
{
    auto const& tabs_of_next_run = Application::the().tabs_of_next_run();
    // NB: Its login ends with this run otherwise, and the next one removes the page.
    if (page.had_session_cookies && !Application::settings().restore_previous_session())
        return false;
    return page.has_record && tabs_of_next_run.has_value() && Application::the().saved_page_store()->may_outlive_the_run(page) && tabs_of_next_run->contains_slow(*page.session_tab_id);
}

bool PageKeeper::has_to_ask_page_that_is_away() const
{
    // NB: The record of a page that is on its way back is not valid.
    return m_saved_page && m_is_to_return && !m_is_left_to_next_run && m_saved_page->asks_before_it_closes && (m_is_returning || !next_run_has_page(*m_saved_page));
}

bool PageKeeper::page_of_earlier_run_has_to_be_asked(i64 session_tab_id)
{
    auto const* store = store_if_any();
    auto page = store ? store->pages_of_earlier_runs().get(session_tab_id) : OptionalNone {};
    return page.has_value() && (*page)->asks_before_it_closes;
}

bool PageKeeper::has_steps_that_wait_for_page() const
{
    return any_of(m_waits_for_page, [](auto const& thing) { return thing.template has<Function<void(PageIsBack)>>(); });
}

void PageKeeper::bring_back_page_that_has_to_be_asked(Function<void(PageIsBack)> on_done)
{
    m_view.stop_being_awake_in_background();
    m_view.load_if_deferred();
    run_once_page_is_back_or_lost(move(on_done));
}

void PageKeeper::ask_page_that_is_away_whether_to_close(Function<void(AnswerOfPageThatWasAway)> on_answer)
{
    if (!has_to_ask_page_that_is_away())
        return run_once_page_is_back([on_answer = move(on_answer)]() mutable { on_answer(AnswerOfPageThatWasAway::AskItNow); });
    bring_back_page_that_has_to_be_asked([this, on_answer = move(on_answer)](PageIsBack page_is_back) mutable {
        if (page_is_back == PageIsBack::Yes)
            return on_answer(AnswerOfPageThatWasAway::AskItNow);
        if (!m_view.on_request_to_leave_lost_page)
            return on_answer(AnswerOfPageThatWasAway::Closes);
        // NB: The question would go away with the process of the page.
        m_view.run_once_loss_of_process_is_handled([this, on_answer = move(on_answer)]() mutable {
            auto const& document = m_view.traversable().active_document();
            auto source = document.origin().is_opaque() ? MUST(String::formatted("{}://", document.creation_url().scheme())) : document.origin().serialize();
            m_view.on_request_to_leave_lost_page(source, [on_answer = move(on_answer)](bool closes) mutable {
                on_answer(closes ? AnswerOfPageThatWasAway::Closes : AnswerOfPageThatWasAway::Stays);
            });
        });
    });
}

void PageKeeper::did_stop_awaiting_page()
{
    if (!shows_returning_page())
        let_go_of_what_waits(PageIsBack::No);
}

void PageKeeper::let_go_of_what_waits(PageIsBack page_is_back)
{
    auto is_scheduled = !m_waited_for_page.is_empty();
    for (auto& thing : exchange(m_waits_for_page, {}))
        m_waited_for_page.append({ move(thing), page_is_back });
    if (is_scheduled)
        return;
    // NB: The page has to hear of what it missed first.
    Core::deferred_invoke([weak_this = make_weak_ptr()] {
        if (weak_this)
            weak_this->run_what_waited(PageHadTimeForInput::No);
    });
}

void PageKeeper::run_what_waited(PageHadTimeForInput page_had_time_for_input)
{
    auto weak_this = make_weak_ptr();
    while (!m_waited_for_page.is_empty()) {
        // NB: An event goes through the compositor, and anything else would overtake it. The text to paste has to be read first.
        auto const& next_thing = m_waited_for_page.first().thing;
        auto would_overtake_input = next_thing.has<Web::InputEvent>() ? m_view.has_paste_under_way() : m_view.has_input_under_way();
        if (would_overtake_input && page_had_time_for_input == PageHadTimeForInput::No) {
            m_waits_until_page_handled_input = true;
            return m_view.run_once_input_is_handled([this] {
                m_waits_until_page_handled_input = false;
                run_what_waited(PageHadTimeForInput::Yes);
            });
        }
        if (!next_thing.has<Function<void(PageIsBack)>>())
            page_had_time_for_input = PageHadTimeForInput::No;
        auto waited = m_waited_for_page.take_first();
        m_runs_what_waited = true;
        waited.thing.visit(
            [&](Function<void(PageIsBack)>& steps) { steps(waited.page_is_back); },
            [&](Web::InputEvent& event) {
                if (waited.page_is_back == PageIsBack::Yes)
                    m_view.enqueue_input_event(move(event));
                else
                    m_view.drop_input_for_page_that_did_not_come_back({}, move(event));
            },
            [&](InputBesideEvents& input) {
                if (waited.page_is_back == PageIsBack::Yes)
                    input.hand_to_page();
            });
        // NB: The tab may be closed by then.
        if (!weak_this)
            return;
        m_runs_what_waited = false;
    }
    if (!page_is_awaited())
        m_view.run_webdriver_commands_waiting_for_a_document({});
}

void PageKeeper::fail_to_return(StringView why)
{
    // NB: The process of the tab is gone already then, and did_lose_process() has the page loaded again.
    if (!m_view.page().is_open())
        return;
    dbgln("The page {} is loaded again: {}", page_for_log(), why);
    stop_returning(PageIsBack::No);
    forget_page(why);
    // NB: Some objects of the page may have no state, so its process has to go. The page is loaded once it is gone.
    m_loads_page_once_process_is_gone = true;
    NonnullRefPtr client = m_view.page().client();
    (void)Application::process_manager().terminate_child(client->child_id(), Core::Process::TerminationMode::Forceful);
    // NB: The end of the process is noticed some time later, and a navigation that is handed to it until then is lost.
    client->shutdown();
}

bool PageKeeper::page_goes_on_without_its_shared_workers() const
{
    return m_view.had_user_edits();
}

void PageKeeper::did_lose_shared_worker(StringView why)
{
    if (!m_page_is_frozen || page_goes_on_without_its_shared_workers())
        return;
    if (m_saving.has_value())
        m_saving->has_lost_shared_worker = true;
    else
        forget_page(why);
}

void PageKeeper::page_went_on(StringView why)
{
    if (m_saving.has_value() && m_saving->snapshot_is_taken)
        m_saving->is_outdated = true;
    if (m_saved_page && !m_is_to_return)
        forget_copy_of_living_page(why);
}

void PageKeeper::page_acted(StringView why)
{
    if (!m_view.had_user_edits())
        return page_went_on(why);
    if (m_saving.has_value() && m_saving->snapshot_is_taken && m_saving->after_saving == Web::AfterSavingPage::StayFrozen)
        m_saving->is_outdated = true;
    copy_lacks_what_page_did();
}

void PageKeeper::copy_lacks_what_page_did()
{
    // NB: What the user typed is worth such a copy for as long as a newer one takes its place soon. The page of a visible tab
    //     gets none.
    auto gets_newer_copy = m_view.hidden_since().has_value();
    if (m_saving.has_value() && m_saving->snapshot_is_taken) {
        m_saving->page->living_page_acted_at = MonotonicTime::now();
        m_saving->is_outdated |= !gets_newer_copy && m_saving->after_saving == Web::AfterSavingPage::GoOn;
    }
    if (!m_saved_page || m_is_to_return)
        return;
    if (gets_newer_copy)
        m_saved_page->living_page_acted_at = MonotonicTime::now();
    else
        forget_copy_of_living_page("the page went on"sv);
}

// NB: A newer one that is being saved meanwhile is not the worse for it.
void PageKeeper::forget_copy_of_living_page(StringView why)
{
    dbgln("The saved page {} is gone: {}", page_for_log(), why);
    store().remove_page(*exchange(m_saved_page, nullptr));
}

void PageKeeper::did_change_document_of_frame()
{
    if (m_saving.has_value())
        m_saving->has_frame_with_new_document = true;
    page_went_on("a frame has another document"sv);
}

// NB: The page saves itself only once it has handled all that came before the answer. So the file has the documents that
//     its frames have now. It turns down a frame whose entry it does not find in the answer.
void PageKeeper::will_tell_page_of_its_navigations()
{
    if (!m_saving.has_value())
        return;
    m_saving->has_frame_with_new_document = false;
    m_saving->page->entries_of_frames = entries_of_frames_in(m_view.page(), m_view.traversable());
}

static void for_each_keeper_of_a_page_with(WebWorkerClient const& worker, Function<void(PageKeeper&)> const& callback)
{
    if (auto* host = worker.host()) {
        host->for_each_page([&](WebContentPage& page) {
            if (auto* view = page.view_if_exists())
                callback(view->page_keeper());
            return IterationDecision::Continue;
        });
    }
}

void PageKeeper::worker_went_on(WebWorkerClient const& worker, StringView why)
{
    for_each_keeper_of_a_page_with(worker, [&](PageKeeper& keeper) { keeper.page_went_on(why); });
}

void PageKeeper::worker_acted(WebWorkerClient const& worker, StringView why)
{
    for_each_keeper_of_a_page_with(worker, [&](PageKeeper& keeper) { keeper.page_acted(why); });
}

bool PageKeeper::writes_to_caches(Web::ServiceWorker::CacheStorageRequest const& request)
{
    return request.operation.visit(
        [](Web::ServiceWorker::CacheStorageNameRequest const& name_request) { return first_is_one_of(name_request.operation, Web::ServiceWorker::CacheStorageNameOperation::Open, Web::ServiceWorker::CacheStorageNameOperation::Delete); },
        [](Web::ServiceWorker::CacheBatchRequest const&) { return true; },
        [](auto const&) { return false; });
}

bool PageKeeper::writes_to_private_files(Web::FileSystem::Request const& request)
{
    auto only_reads = first_is_one_of(request.operation, Web::FileSystem::Operation::NextChild, Web::FileSystem::Operation::OpenForReading, Web::FileSystem::Operation::ReleaseEnvironment)
        || (request.operation == Web::FileSystem::Operation::GetChild && !request.flag);
    return !only_reads;
}

SavedPageStore* PageKeeper::store_if_any()
{
    return Application::is_initialized() ? Application::the().saved_page_store() : nullptr;
}

// NB: Everybody who writes to storage or sends a message asks this, and mostly there is none.
bool PageKeeper::any_page_is_in_a_file()
{
    auto const* store = store_if_any();
    if (!store)
        return false;
    bool is_any = !store->pages_of_earlier_runs().is_empty();
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        is_any |= view.page_keeper().m_saved_page || view.page_keeper().m_saving.has_value();
        return is_any ? IterationDecision::Break : IterationDecision::Continue;
    });
    return is_any;
}

void PageKeeper::storage_was_changed(StorageJar const& jar, EventsWhileAway::StorageChanged const& changed, StorageAreaListener const* writer)
{
    if (changed.change.storage_endpoint != StorageEndpointType::LocalStorage || !any_page_is_in_a_file())
        return;
    auto event = EventsWhileAway::share(changed);
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        if (view.session().storage_jar.ptr() != &jar)
            return IterationDecision::Continue;
        // NB: What the page wrote before its snapshot is in the file.
        auto is_from_the_page = view.page().is_open() && static_cast<StorageAreaListener const*>(&view.page().client()) == writer;
        view.page_keeper().note_event(event, is_from_the_page ? 0 : view.page_keeper().number_of_last_event_sent());
        if (is_from_the_page && view.had_user_edits())
            view.page_keeper().copy_lacks_what_page_did();
        return IterationDecision::Continue;
    });
    if (auto* store = store_if_any(); store && Application::the().default_session().storage_jar.ptr() == &jar)
        store->note_event_for_pages_of_earlier_runs(event);
}

void PageKeeper::broadcast_message_was_posted(Web::HTML::BroadcastChannelMessage const& message, IPC::ConnectionBase const& source)
{
    if (!any_page_is_in_a_file())
        return;
    auto event = EventsWhileAway::share(EventsWhileAway::BroadcastMessagePosted {
        .storage_key = message.storage_key,
        .channel_name = message.channel_name,
        .source_origin = message.source_origin,
        .serialized_message = MUST(ByteBuffer::copy(message.serialized_message.data.span())),
    });
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        if (view.is_private() == IsPrivate::Yes)
            return IterationDecision::Continue;
        auto& keeper = view.page_keeper();
        if (!keeper.m_saved_page && !keeper.m_saving.has_value())
            return IterationDecision::Continue;
        auto is_from_the_page = view.page().is_open() && (&view.page().client() == &source || view.page().has_dedicated_worker(source));
        // NB: What the page did before its snapshot is in the file.
        if (!is_from_the_page)
            keeper.note_event(event, keeper.number_of_last_event_sent());
        else
            keeper.page_acted("it sent a message"sv);
        return IterationDecision::Continue;
    });
    if (auto* store = store_if_any())
        store->note_event_for_pages_of_earlier_runs(event);
}

void PageKeeper::service_worker_message_was_posted(Web::HTML::EnvironmentId const& client_id, Web::ServiceWorker::ServiceWorkerDescriptor const& source, URL::Origin const& origin, Web::HTML::SerializedTransferRecord const& message)
{
    if (!any_page_is_in_a_file())
        return;
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto& keeper = view.page_keeper();
        auto is_for = [&](RefPtr<SavedPage const> page) { return page && page->environment_id == client_id; };
        if (!is_for(keeper.m_saved_page) && !(keeper.m_saving.has_value() && is_for(keeper.m_saving->page)))
            return IterationDecision::Continue;
        auto number = keeper.number_of_last_event_sent() + 1;
        // NB: The process of the page gets what the message hands over, so the page can only go on there.
        if (EventsWhileAway::hands_something_over(message)) {
            if (keeper.m_saving.has_value() && keeper.m_saving->snapshot_is_taken)
                keeper.m_saving->is_outdated = true;
            else if (keeper.m_saving.has_value())
                keeper.m_saving->number_of_last_event_that_cannot_be_told_again = number;
            if (keeper.m_saved_page && keeper.m_is_to_return)
                keeper.forget_page("a service worker handed something over to it"sv);
            else if (keeper.m_saved_page)
                keeper.forget_copy_of_living_page("a service worker handed something over to it"sv);
        } else {
            keeper.note_event(EventsWhileAway::share(EventsWhileAway::ServiceWorkerMessagePosted { client_id, source, origin, MUST(ByteBuffer::copy(message.serialized.data.span())), nullptr }), number);
        }
        return IterationDecision::Break;
    });
}

void PageKeeper::service_worker_message_waits_for_page(Web::HTML::EnvironmentId const& client_id, Web::ServiceWorker::ServiceWorkerDescriptor const& source, URL::Origin const& origin, Web::HTML::SerializedTransferRecord message)
{
    auto serialized_message = MUST(ByteBuffer::copy(message.serialized.data.span()));
    auto event = EventsWhileAway::share(EventsWhileAway::ServiceWorkerMessagePosted { client_id, source, origin, move(serialized_message), EventsWhileAway::HandedOver::take_from(message) });
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        // NB: No process gets it, so no page has heard of it.
        view.page_keeper().note_event(event, NumericLimits<u64>::max());
        return IterationDecision::Continue;
    });
    if (auto* store = store_if_any())
        store->note_event_for_pages_of_earlier_runs(event);
}

void PageKeeper::service_worker_has_no_more_to_answer()
{
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto& keeper = view.page_keeper();
        // NB: What is in the file of a page that went on may be done already.
        auto is_away = keeper.m_is_to_return && !keeper.m_is_returning;
        if (is_away && keeper.m_saved_page && keeper.m_saved_page->may_get_answer_of_service_worker)
            keeper.complete_record();
        return IterationDecision::Continue;
    });
}

void PageKeeper::service_worker_ended_at_work()
{
    if (auto const* store = store_if_any(); !store || !store->is_left_to_next_run())
        return service_worker_has_no_more_to_answer();
    // NB: It ended because the browser quits. The page would wait for the answer in the next run, which matters less than what
    //     the user typed.
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto& keeper = view.page_keeper();
        auto forget_in_next_run = [](SavedPage& page) {
            if (page.may_get_answer_of_service_worker && !page.had_user_edits)
                page.may_outlive_the_run = false;
        };
        if (keeper.m_saved_page)
            forget_in_next_run(*keeper.m_saved_page);
        if (keeper.m_saving.has_value())
            forget_in_next_run(keeper.m_saving->page);
        return IterationDecision::Continue;
    });
}

void PageKeeper::service_worker_claimed_clients(BrowsingSession const& session, Function<EventsWhileAway::ServiceWorkerClaimedClients(SavedPage const&)> const& claim_for)
{
    if (!any_page_is_in_a_file())
        return;
    auto note_claim_for = [&](SavedPage& page) -> NonnullRefPtr<EventsWhileAway::SharedEvent const> {
        auto claim = claim_for(page);
        if (claim.takes_page)
            page.scope_url_of_service_worker = claim.scope_url;
        return EventsWhileAway::share(move(claim));
    };
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto& keeper = view.page_keeper();
        if (&view.session() != &session)
            return IterationDecision::Continue;
        if (keeper.m_saving.has_value() && !keeper.m_saving->snapshot_is_taken)
            keeper.m_saving->number_of_last_event_that_cannot_be_told_again = NumericLimits<u64>::max();
        if (keeper.m_saving.has_value())
            keeper.note_event(note_claim_for(keeper.m_saving->page), 0);
        else if (keeper.m_saved_page)
            keeper.note_event(note_claim_for(*keeper.m_saved_page), 0);
        return IterationDecision::Continue;
    });
    if (auto* store = store_if_any(); store && &Application::the().default_session() == &session)
        store->note_claim_for_pages_of_earlier_runs(move(note_claim_for));
}

void PageKeeper::blob_url_was_revoked(BlobURLStore const& blob_url_store, Utf16String const& url, BlobURLEntryOwner const& revoked_by)
{
    if (!any_page_is_in_a_file())
        return;
    auto had_url = [&](RefPtr<SavedPage> const& page) { return page && page->usable_blob_urls.remove_first_matching([&](auto const& other) { return other == url; }); };
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto& keeper = view.page_keeper();
        if (view.session().blob_url_store.ptr() != &blob_url_store)
            return IterationDecision::Continue;
        // NB: The copy of a page that goes on is of the time before the page did this.
        auto page_goes_on = keeper.m_saving.has_value() ? keeper.m_saving->after_saving == Web::AfterSavingPage::GoOn : !keeper.m_is_to_return;
        auto const* renderer = revoked_by.get_pointer<WeakPtr<WebContentClient>>();
        if (page_goes_on && renderer && view.page().is_open() && renderer->ptr() == &view.page().client())
            return IterationDecision::Continue;
        if (keeper.m_saving.has_value() && keeper.m_saving->snapshot_is_taken && had_url(keeper.m_saving->page))
            keeper.store().did_change_what_record_has(keeper.m_saving->page);
        if (!had_url(keeper.m_saved_page))
            return IterationDecision::Continue;
        keeper.store().did_change_what_record_has(*keeper.m_saved_page);
        if (!keeper.m_is_to_return && !keeper.m_saved_page->had_user_edits)
            keeper.forget_copy_of_living_page("a blob URL of it was revoked since"sv);
        return IterationDecision::Continue;
    });
    auto* store = store_if_any();
    if (!store || Application::the().default_session().blob_url_store.ptr() != &blob_url_store)
        return;
    for (auto const& page : store->pages_of_earlier_runs()) {
        if (had_url(page.value))
            store->did_change_what_record_has(*page.value);
    }
}

bool PageKeeper::returning_page_has_lost_blob_url(Utf16String const& url) const
{
    return m_is_returning && m_saved_page && !m_saved_page->usable_blob_urls.contains_slow(url);
}

void PageKeeper::take_over_blob_urls()
{
    if (m_saved_page && m_is_to_return)
        m_saved_page->blob_urls = make<BlobURLsOfSavedPage>(*m_view.session().blob_url_store, m_view.page().client().make_weak_ptr<WebContentClient>());
}

BlobURLsOfSavedPage* PageKeeper::blob_urls_of_returning_page()
{
    return m_is_returning && m_saved_page ? m_saved_page->blob_urls.ptr() : nullptr;
}

CanonicalEnvironmentSettingsObject const* PageKeeper::environment_of_sleeping_page() const
{
    auto const& document = m_view.traversable().active_document();
    if (!m_saved_page || !m_is_to_return || document.host())
        return nullptr;
    // NB: The document of a tab of the last run, which the user has not come back to yet, is another one.
    auto const& settings = document.relevant_global_object().relevant_settings_object();
    return settings.id() == m_saved_page->environment_id ? &settings : nullptr;
}

void PageKeeper::for_each_sleeping_page_of_earlier_run(BrowsingSession const& session, Function<IterationDecision(SavedPage const&)> const& callback)
{
    auto decision = IterationDecision::Continue;
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto const& keeper = view.page_keeper();
        if (&view.session() == &session && keeper.m_saved_page && keeper.m_is_to_return && !keeper.shows_returning_page() && !keeper.environment_of_sleeping_page())
            decision = callback(*keeper.m_saved_page);
        return decision;
    });
    auto const* store = store_if_any();
    if (decision == IterationDecision::Break || !store || &Application::the().default_session() != &session)
        return;
    for (auto const& page : store->pages_of_earlier_runs()) {
        if (callback(*page.value) == IterationDecision::Break)
            return;
    }
}

void PageKeeper::cookies_were_changed(ReadonlySpan<HTTP::Cookie::Cookie> cookies)
{
    if (m_saved_page || m_saving.has_value())
        note_event(EventsWhileAway::share(EventsWhileAway::CookiesChanged { Vector<HTTP::Cookie::Cookie> { cookies } }), number_of_last_event_sent());
}

void PageKeeper::note_cookies_for_pages_of_earlier_runs(Function<Vector<HTTP::Cookie::Cookie>(URL::URL const&)> const& cookies_for)
{
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto& keeper = view.page_keeper();
        if (view.is_private() == IsPrivate::Yes || !keeper.has_page_to_return_to())
            return IterationDecision::Continue;
        if (view.traversable().active_document().relevant_global_object().relevant_settings_object().id() == keeper.m_saved_page->environment_id)
            return IterationDecision::Continue;
        if (auto cookies = cookies_for(keeper.m_saved_page->url); !cookies.is_empty())
            keeper.cookies_were_changed(cookies);
        return IterationDecision::Continue;
    });
    if (auto* store = store_if_any())
        store->note_cookies_for_pages_of_earlier_runs(cookies_for);
}

void PageKeeper::database_was_replaced(u64 session_id, String const& storage_key, Optional<Utf16String> const& name)
{
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto& keeper = view.page_keeper();
        if (view.session().id() != session_id)
            return IterationDecision::Continue;
        if (keeper.m_saving.has_value() && keeper.m_saving->page->has_open(storage_key, name))
            keeper.m_saving->is_outdated = true;
        // NB: If what the user typed is in the page, it goes on with the other database, or finds the connection closed if that has
        //     another version or other object stores.
        if (keeper.m_saved_page && keeper.m_saved_page->has_open(storage_key, name) && !keeper.m_saved_page->had_user_edits)
            keeper.forget_page("a database that it has open is another one now"sv);
        return IterationDecision::Continue;
    });
    if (auto* store = store_if_any(); store && Application::the().default_session().id() == session_id)
        store->remove_pages_of_earlier_runs_that_have_open(storage_key, name);
    WorkerAgentManager::the().database_was_replaced(session_id, storage_key, name);
}

u64 PageKeeper::number_of_last_event_sent() const
{
    return m_view.page().is_open() ? m_view.page().client().number_of_sent_events() : 0;
}

void PageKeeper::note_event(NonnullRefPtr<EventsWhileAway::SharedEvent const> const& event, u64 number)
{
    if (m_saving.has_value()) {
        if (!m_saving->snapshot_is_taken) {
            m_saving->events_before_snapshot.add(event);
            m_saving->numbers_of_events_before_snapshot.append(number);
        } else if (m_saving->page->hears_of(event->event)) {
            m_saving->page->events.add(event);
            // NB: The copy of a page that went on hears of it as if the page had been unloaded at that moment.
            m_saving->is_outdated |= !m_saving->page->events.are_complete()
                || (m_saving->after_saving == Web::AfterSavingPage::GoOn && !m_saving->page->had_user_edits);
        }
        if (m_saving->snapshot_is_taken && m_saving->page->has_worker_that_hears_of(event->event))
            m_saving->is_outdated = true;
    }
    if (!m_saved_page)
        return;
    auto worker_hears_of_it = m_saved_page->has_worker_that_hears_of(event->event);
    if (worker_hears_of_it && !(m_is_to_return && m_saved_page->had_user_edits)) {
        store().outdate_record(*m_saved_page);
        return forget_page("a worker of it would have heard of something"sv);
    }
    if (!worker_hears_of_it && !m_saved_page->hears_of(event->event))
        return;
    if (!m_is_to_return && !m_saved_page->had_user_edits)
        return forget_copy_of_living_page("it heard of something since"sv);
    store().did_change_what_record_has(*m_saved_page);
    m_saved_page->events.add(event);
    if (!m_saved_page->events.are_complete())
        return forget_page("too much happened while it was away"sv);
    if (m_is_to_return && m_saved_page->events.take_half_of_the_room())
        PageWaker::the().wake(m_view);
}

// NB: The process sent the page off to be shown and waits for the answer to that, which comes after all this. From now on
//     it hears of everything by itself.
void PageKeeper::tell_page_what_it_missed(Web::HTML::CrossProcessId document_id)
{
    auto& page = m_view.page();
    auto& client = page.client();
    auto changed_storage_areas = client.stop_waiting_for_saved_page();
    for (auto const& shared_event : m_saved_page->events.events()) {
        shared_event->event.visit(
            [&](EventsWhileAway::StorageChanged const& changed) {
                if (auto area = StorageAreaRegistry::the().tell_of_earlier_change(client, *m_view.session().storage_jar, changed.change, changed.url); area.has_value())
                    changed_storage_areas.set(*area);
            },
            [&](EventsWhileAway::CookiesChanged const& changed) {
                client.will_send_event();
                page.async_cookies_changed(document_id, changed.cookies);
            },
            [&](EventsWhileAway::BroadcastMessagePosted const& posted) {
                IPC::MessageDataType serialized_message;
                serialized_message.append(posted.serialized_message.data(), posted.serialized_message.size());
                Web::HTML::BroadcastChannelMessage message {
                    .storage_key = posted.storage_key,
                    .channel_name = posted.channel_name,
                    .source_origin = posted.source_origin,
                    .serialized_message = Web::HTML::IPCSerializationRecord { move(serialized_message) },
                    .shared_store_lifeline = {},
                };
                client.will_send_event();
                client.async_broadcast_channel_message(message);
                if (m_saved_page->has_worker_that_hears_of(shared_event->event))
                    WorkerAgentManager::the().send_missed_message_to_dedicated_workers_of(page, message);
            },
            [&](EventsWhileAway::ServiceWorkerMessagePosted const& posted) {
                IPC::MessageDataType serialized_message;
                serialized_message.append(posted.serialized_message.data(), posted.serialized_message.size());
                Web::HTML::SerializedTransferRecord message { .serialized = Web::HTML::IPCSerializationRecord { move(serialized_message) }, .transfer_data_holders = {}, .shared_buffers = {}, .shared_blob_bytes = {}, .shared_store_lifeline = {} };
                if (posted.handed_over)
                    posted.handed_over->give_to(message);
                client.will_send_event();
                client.async_service_worker_message_to_client(environment_id_of(m_view.traversable().active_document()), posted.source, posted.origin, move(message));
            },
            [&](EventsWhileAway::ServiceWorkerClaimedClients const& claim) {
                m_view.session().service_worker_registry->page_hears_of_claim(client, environment_id_of(m_view.traversable().active_document()), claim);
            });
    }
    // NB: A page that has no listener for them was told of no change, and reads its own copy of what is stored. For one that has,
    //     that copy is now as after the last change that it was told of, and a kill can lose those of the last moments.
    for (auto area : changed_storage_areas)
        StorageAreaRegistry::the().tell_of_all_items(client, area);
}

// The user looks at other tabs for a moment all the time.
AK::Duration PageKeeper::time_hidden_before_saving()
{
    return seconds_from_environment_or("LADYBIRD_SECONDS_HIDDEN_BEFORE_PAGE_IS_SAVED_FOR_TESTING"sv, 10);
}

void PageKeeper::save_if_hidden_for_a_while(MonotonicTime now)
{
    if (m_saving.has_value() || m_is_returning || m_view.is_discarded() || m_view.is_awake_in_background() || m_view.is_loading() || m_view.discard_requested())
        return;
    auto hidden_since = m_view.hidden_since();
    if (!hidden_since.has_value() || now - *hidden_since < time_hidden_before_saving())
        return;
    auto was_tried_since_hidden = m_time_of_last_save.has_value() && *m_time_of_last_save > *hidden_since;
    auto acted_at = m_saved_page ? m_saved_page->living_page_acted_at : Optional<MonotonicTime> {};
    // NB: The copy of a page without anything typed goes as soon as anything happens.
    if (was_tried_since_hidden && m_saved_page && !m_saved_page->had_user_edits)
        return;
    if (!was_tried_since_hidden)
        m_pause_before_next_try.clear();
    auto waits_for_its_turn = was_tried_since_hidden || (m_saved_page && m_time_of_last_save.has_value());
    auto pause = m_pause_before_next_try.value_or(time_between_saves_while_hidden());
    // NB: A copy that always goes soon after is not worth much writing, but what the user typed is.
    if (waits_for_its_turn && !m_pause_before_next_try.has_value() && (m_saved_page || !m_view.had_user_edits())) {
        // NB: The page would do once more what it did since, and write older data over newer. Without that, only its clocks lag.
        auto longest_pause = acted_at.has_value() ? time_between_saves_while_hidden() : longest_time_between_saves_while_hidden;
        auto shortest_pause = acted_at.has_value() ? min(shortest_pause_before_next_try, longest_pause) : time_between_saves_while_hidden();
        pause = clamp(*m_time_of_last_save - *hidden_since, shortest_pause, longest_pause);
        if (acted_at.has_value() && now - *acted_at < time_without_acts_before_saving_again)
            pause = min(pause + pause, longest_pause);
    }
    if (waits_for_its_turn && now - *m_time_of_last_save < pause)
        return;
    if (!later_run_may_have_page())
        return;
    m_time_of_last_save = now;
    save(Web::AfterSavingPage::GoOn, [this](SavingOutcome outcome, StringView) {
        m_time_of_last_save = MonotonicTime::now();
        if (outcome == SavingOutcome::IsSaved)
            return m_pause_before_next_try.clear();
        if (outcome == SavingOutcome::IsRefused) {
            m_pause_before_next_try = time_between_saves_while_hidden();
            return;
        }
        auto pause = m_pause_before_next_try.has_value() ? *m_pause_before_next_try + *m_pause_before_next_try : shortest_pause_before_next_try;
        m_pause_before_next_try = min(pause, m_view.had_user_edits() ? time_between_saves_while_hidden() : longest_time_between_saves_while_hidden);
    });
}

void PageKeeper::find_page_of_earlier_run()
{
    auto* store = Application::the().saved_page_store();
    if (!store || m_view.is_private() == IsPrivate::Yes || !m_view.session_tab_id().has_value())
        return;
    auto page = store->take_page_of_tab(*m_view.session_tab_id());
    if (!page)
        return;
    m_saved_page = move(page);
    m_is_to_return = true;
    if (PageWaker::the().is_waking_tab_of_earlier_run(*m_view.session_tab_id()))
        PageWaker::the().tab_of_earlier_run_has_view(m_view);
    m_ports = move(m_saved_page->ports_of_earlier_run);
    if (!m_ports)
        return;
    if (m_ports->have_too_much())
        too_much_waits_for_page();
    if (!m_ports)
        return;
    m_ports->set_on_too_much([this] {
        too_much_waits_for_page();
    });
    m_ports->set_on_half_full([this] {
        PageWaker::the().wake(m_view);
    });
}

bool PageKeeper::needs_processes_of_tab() const
{
    auto page_is_to_be_saved = m_view.discard_requested() && ViewImplementation::page_after_unloading() == ViewImplementation::PageAfterUnloading::IsSaved;
    return is_saving() || m_rests_for_testing || page_is_to_be_saved || m_view.is_awake_in_background();
}

bool PageKeeper::page_can_wake_in_background() const
{
    return m_saved_page && m_is_to_return && !m_is_returning && !m_is_left_to_next_run && !store().is_left_to_next_run();
}

bool PageKeeper::wake_page(BrowsingSession const& session, Web::HTML::EnvironmentId const& id)
{
    auto is_waking = false;
    ViewImplementation::for_each_view([&](ViewImplementation& view) {
        auto const& keeper = view.page_keeper();
        if (&view.session() != &session || !keeper.m_saved_page || !keeper.m_is_to_return || keeper.m_saved_page->environment_id != id)
            return IterationDecision::Continue;
        is_waking = keeper.m_is_returning || keeper.page_can_wake_in_background();
        if (is_waking && !keeper.m_is_returning)
            PageWaker::the().wake(view);
        return IterationDecision::Break;
    });
    auto const* store = store_if_any();
    if (is_waking || !store || store->is_left_to_next_run() || &Application::the().default_session() != &session)
        return is_waking;
    for (auto const& [session_tab_id, page] : store->pages_of_earlier_runs()) {
        if (page->environment_id != id)
            continue;
        PageWaker::the().wake_tab_of_earlier_run(session_tab_id);
        return true;
    }
    return false;
}

ErrorOr<void> PageKeeper::check_file_of_page_that_wakes()
{
    (void)TRY(store().open_page(*m_saved_page));
    return {};
}

// NB: The tab does not load the page anew either, which could do again what the user saw it do once. That waits for the user.
void PageKeeper::could_not_wake_page(StringView why)
{
    m_could_not_be_woken = true;
    if (m_saved_page && m_saved_page->had_user_edits)
        dbgln("The page {} stays in its file: {}", page_for_log(), why);
    else if (m_saved_page)
        forget_page(why);
    dbgln("The page {} is not saved: CouldNotBeWoken", page_for_log());
}

void PageKeeper::leave_to_next_run()
{
    (void)take_back_returning_page();
    m_is_left_to_next_run = true;
    if (m_saving.has_value())
        finish_saving(SavingOutcome::IsRefused, "the browser quits"sv);
    if (m_saved_page && store().may_outlive_the_run(*m_saved_page))
        store().take_over_page_of_tab(m_saved_page.release_nonnull(), move(m_ports));
}

void PageKeeper::complete_record()
{
    if (!m_saved_page)
        return;
    store().complete_record(*m_saved_page, m_view.session(), [] {
        Application::the().did_keep_page_of_session_tab();
    });
}

// NB: Nothing of the page has run yet, so what is in its file is still right.
bool PageKeeper::take_back_returning_page()
{
    if (!m_is_returning || m_return_is_outdated || !m_saved_page || !store().outlives_the_run(*m_saved_page))
        return false;
    if (keeps_input_that_acts())
        dbgln("The next run has the page {} without what the user did while it was on its way back", page_for_log());
    stop_returning(PageIsBack::No);
    m_is_left_to_next_run = true;
    if (m_saved_page->has_record)
        store().did_return(*m_saved_page);
    return true;
}

bool PageKeeper::did_lose_process()
{
    if (m_saving.has_value())
        finish_saving(SavingOutcome::IsRefused, "the renderer is gone"sv);
    if (m_rests_for_testing)
        m_rests_for_testing->finish();
    if (exchange(m_page_is_frozen, false) && !m_is_to_return)
        m_ports = nullptr;
    // NB: The page may be what the process ended of. Any other one stays, since a system that shuts down ends the
    //     renderers first.
    if (m_is_returning) {
        stop_returning(PageIsBack::No);
        forget_page("its renderer is gone"sv);
        return true;
    }
    if (m_return_time.has_value() && MonotonicTime::now() - *m_return_time < time_after_return_to_blame_the_page)
        forget_page("its renderer is gone"sv);
    return exchange(m_loads_page_once_process_is_gone, false);
}

}
