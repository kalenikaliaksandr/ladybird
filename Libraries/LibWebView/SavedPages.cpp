/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AnyOf.h>
#include <AK/Hex.h>
#include <AK/LexicalPath.h>
#include <AK/NeverDestroyed.h>
#include <AK/QuickSort.h>
#include <AK/Random.h>
#include <LibCore/BrowserVersion.h>
#include <LibCore/Directory.h>
#include <LibCore/Environment.h>
#include <LibCore/EventLoop.h>
#include <LibCore/File.h>
#include <LibCore/System.h>
#include <LibCore/Timer.h>
#include <LibFileSystem/FileSystem.h>
#include <LibHTTP/Cache/Utilities.h>
#include <LibIPC/Connection.h>
#include <LibThreading/ThreadPool.h>
#include <LibURL/Parser.h>
#include <LibURL/Site.h>
#include <LibWebView/Application.h>
#include <LibWebView/BrowsingSession.h>
#include <LibWebView/BuildInformation.h>
#include <LibWebView/CanonicalEnvironmentSettingsObject.h>
#include <LibWebView/IndexedDBRegistry.h>
#include <LibWebView/PageKeeper.h>
#include <LibWebView/PageWaker.h>
#include <LibWebView/SavedPages.h>
#include <LibWebView/ServiceWorkerRegistry.h>
#include <LibWebView/StringFFI.h>
#include <LibWebView/WebContentClient.h>
#include <LibWebView/WorkerAgentManager.h>

namespace WebView {

using Web::Fetch::Infrastructure::RequestReferrer;

// What happens at once goes into one record. While more keeps coming, each waits twice as long as the one before, since it
// has all that came before in it again.
static constexpr auto shortest_time_until_record_is_due = AK::Duration::from_seconds(1);
static constexpr auto longest_time_until_record_is_due = AK::Duration::from_seconds(60);

Vector<HTTP::Header> SavedPage::headers_to_keep(HTTP::HeaderList const& headers)
{
    // NB: A header that is not here is kept, such as the policies.
    static constexpr Array headers_that_are_done {
        "clear-site-data"sv,
        "connection"sv,
        "content-disposition"sv,
        "content-encoding"sv,
        "content-length"sv,
        "keep-alive"sv,
        "link"sv,
        "location"sv,
        "refresh"sv,
        "set-cookie"sv,
        "strict-transport-security"sv,
        "transfer-encoding"sv,
        "www-authenticate"sv,
    };
    Vector<HTTP::Header> kept;
    for (auto const& header : headers) {
        if (!any_of(headers_that_are_done, [&](auto name) { return header.name.equals_ignoring_ascii_case(name); }))
            kept.append(header);
    }
    return kept;
}

bool SavedPage::hears_of(EventsWhileAway::Event const& event) const
{
    return event.visit(
        [&](EventsWhileAway::StorageChanged const& changed) {
            return changed.change.storage_endpoint == StorageEndpointType::LocalStorage && observed_local_storage.contains_slow(changed.change.storage_key);
        },
        [&](EventsWhileAway::CookiesChanged const&) { return observes_cookies; },
        [&](EventsWhileAway::BroadcastMessagePosted const& message) {
            return contains_thing_of_site(open_broadcast_channels, message.storage_key.to_string(), Utf16String::from_utf16(message.channel_name.view()));
        },
        [&](EventsWhileAway::ServiceWorkerMessagePosted const& message) { return message.client_id == environment_id; },
        // NB: A frame of another origin can have the service worker of that.
        [&](EventsWhileAway::ServiceWorkerClaimedClients const& claim) { return claim.top_level_site == URL::Site::serialize_for_partitioning(url.origin()); });
}

bool SavedPage::has_worker_that_hears_of(EventsWhileAway::Event const& event) const
{
    auto const* message = event.get_pointer<EventsWhileAway::BroadcastMessagePosted>();
    return message && contains_thing_of_site(open_broadcast_channels_of_workers, message->storage_key.to_string(), Utf16String::from_utf16(message->channel_name.view()));
}

bool SavedPage::is_being_saved() const
{
    return keeper && keeper->is_saving(*this);
}

bool SavedPage::is_to_come_back() const
{
    return !keeper || keeper->has_page_to_return_to(*this);
}

bool SavedPage::is_on_its_way_back() const
{
    return keeper && keeper->returning_page() == this;
}

bool SavedPage::goes_on_in_its_tab() const
{
    return is_being_saved() ? keeper->is_saving_copy() : !is_to_come_back();
}

Variant<SavedPage::NotForIt, SavedPage::HasToHearOfIt, SavedPage::CannotBeToldOfIt> SavedPage::hear_of(NonnullRefPtr<EventsWhileAway::SharedEvent const> const& event)
{
    auto worker_hears_of_it = has_worker_that_hears_of(event->event);
    if (!worker_hears_of_it && !hears_of(event->event))
        return NotForIt {};
    // NB: A page that is nowhere else is worth more than what a worker of it misses, if it has what the user typed.
    if (worker_hears_of_it && !(is_to_come_back() && had_user_edits))
        return CannotBeToldOfIt { "a worker of it would have heard of something"sv };
    if (goes_on_in_its_tab() && !had_user_edits)
        return CannotBeToldOfIt { "it heard of something since"sv };
    events.add(event);
    if (!events.are_complete())
        return CannotBeToldOfIt { "too much happened while it was away"sv };
    return HasToHearOfIt { .half_of_the_room_is_taken = is_to_come_back() && events.take_half_of_the_room() };
}

bool SavedPage::has_open(String const& storage_key, Optional<Utf16String> const& database) const
{
    return contains_thing_of_site(open_databases, storage_key, database);
}

bool contains_thing_of_site(ReadonlySpan<SavedPage::OfSite> things, String const& storage_key, Optional<Utf16String> const& name)
{
    return any_of(things, [&](auto const& thing) { return thing.storage_key == storage_key && (!name.has_value() || thing.name == *name); });
}

ErrorOr<Vector<SavedPage::OfSite>> open_databases_of(IndexedDBClientOwner const& owner)
{
    Vector<SavedPage::OfSite> databases;
    for (auto const& client : TRY(IndexedDBRegistry::the().clients_of(owner))) {
        for (auto const& connection : client.connections)
            databases.append({ client.storage_key, Utf16String::from_utf16({ reinterpret_cast<char16_t const*>(connection.name.data()), connection.name.size() }) });
    }
    return databases;
}

void append_storage_key_shared_with_others(Vector<String>& storage_keys, CanonicalEnvironmentSettingsObject const& environment)
{
    if (auto storage_key = obtain_a_storage_key_for_non_storage_purposes(environment); !storage_key.origin.is_opaque())
        storage_keys.append(storage_key.to_string());
}

Optional<SharedDataState> SharedDataState::of(BrowsingSession& session, String const& storage_key)
{
    auto local_storage = session.storage_jar->digest_of_items(StorageEndpointType::LocalStorage, storage_key);
    if (local_storage.is_error())
        return {};
    return SharedDataState {
        .indexed_db = IndexedDBRegistry::the().state_of_writes(session, storage_key),
        .local_storage = local_storage.release_value(),
    };
}

Web::SavedPageBuild const& SavedPageStore::build()
{
    static NeverDestroyed<Web::SavedPageBuild> build { [] {
        auto commit = Core::Environment::get("LADYBIRD_COMMIT_FOR_TESTING"sv).value_or(LADYBIRD_COMMIT);
        return Web::SavedPageBuild {
            .release = MUST(String::from_utf8(BROWSER_VERSION ""sv)),
            .commit = MUST(String::from_utf8(commit)),
        };
    }() };
    return *build;
}

// Those of an entry in the form in which the record has them. The referrer is as the referrer attribute of a request has it.
struct TextsOfEntry {
    Utf16String creation_url_of_document;
    Utf16String request_referrer;
    Utf16String request_referrer_policy;
    Optional<Utf16String> initiator_origin;
    Optional<Utf16String> about_base_url;
};

static TextsOfEntry texts_of(SavedPage::EntryOfFrame const& entry)
{
    auto text = [](auto const& value) { return Utf16String::from_utf8(value.serialize()); };
    return {
        .creation_url_of_document = text(entry.creation_url_of_document),
        .request_referrer = entry.request_referrer.visit(
            [&](URL::URL const& url) { return text(url); },
            [](RequestReferrer referrer) { return referrer == RequestReferrer::Client ? "about:client"_utf16 : ""_utf16; }),
        .request_referrer_policy = Utf16String::from_utf8(Web::ReferrerPolicy::to_string(entry.request_referrer_policy)),
        .initiator_origin = entry.initiator_origin.map(text),
        .about_base_url = entry.about_base_url.map(text),
    };
}

static ErrorOr<SavedPage::EntryOfFrame> entry_of_frame(FFI::FfiEntryOfFrame const& lent)
{
    auto url_of = [](Utf16String const& text) -> ErrorOr<URL::URL> {
        auto url = URL::Parser::basic_parse(text.utf16_view());
        if (!url.has_value())
            return Error::from_string_literal("The history entry of a frame has a URL that is none");
        return url.release_value();
    };
    auto referrer_policy = Web::ReferrerPolicy::from_string(*lent.request_referrer_policy);
    if (!referrer_policy.has_value())
        return Error::from_string_literal("The history entry of a frame has an unknown referrer policy");
    SavedPage::EntryOfFrame entry {
        .id = *lent.id,
        .creation_url_of_document = TRY(url_of(*lent.creation_url_of_document)),
        .request_referrer = RequestReferrer::NoReferrer,
        .request_referrer_policy = *referrer_policy,
        .initiator_origin = {},
        .about_base_url = {},
        .has_policy_container = lent.has_policy_container,
        .ever_populated = lent.ever_populated,
    };
    if (*lent.request_referrer == "about:client"sv)
        entry.request_referrer = RequestReferrer::Client;
    else if (!lent.request_referrer->is_empty())
        entry.request_referrer = TRY(url_of(*lent.request_referrer));
    if (lent.initiator_origin)
        entry.initiator_origin = *lent.initiator_origin == "null"sv ? URL::Origin::create_opaque() : TRY(url_of(*lent.initiator_origin)).origin();
    if (lent.about_base_url)
        entry.about_base_url = TRY(url_of(*lent.about_base_url));
    return entry;
}

static Vector<SavedPage::OfSite> things_of_sites(ReadonlySpan<FFI::FfiOfSite> lent)
{
    Vector<SavedPage::OfSite> things;
    for (auto const& thing : lent)
        things.append({ MUST(String::from_utf8(string_view(thing.storage_key))), *thing.name });
    return things;
}

static ErrorOr<EventsWhileAway::Event> missed_event(FFI::FfiMissedEvent const& lent)
{
    if (lent.message.length > 0)
        return EventsWhileAway::decode({ lent.message.data, lent.message.length });
    auto text = [](Utf16String const* text) { return text ? Optional<Utf16String> { *text } : OptionalNone {}; };
    auto type = !lent.key ? StorageChange::Type::Cleared : (lent.new_value ? StorageChange::Type::Set : StorageChange::Type::Removed);
    return EventsWhileAway::StorageChanged {
        .change = {
            .type = type,
            .storage_endpoint = StorageEndpointType::LocalStorage,
            .storage_key = TRY(String::from_utf8(string_view(lent.storage_key))),
            .key = text(lent.key),
            .old_value = text(lent.old_value),
            .new_value = text(lent.new_value),
        },
        .url = TRY(String::from_utf8(string_view(lent.url))),
    };
}

static Utf16String const* lend_text(Optional<Utf16String> const& text)
{
    return text.has_value() ? &*text : nullptr;
}

// `messages` keeps what is not in the events themselves. A page with what the user typed rather misses one event than all.
static ErrorOr<Vector<FFI::FfiMissedEvent>> lend_missed_events(SavedPage const& page, Vector<ByteBuffer>& messages)
{
    auto const& events = page.events;
    // NB: A small buffer has its bytes in itself, so none may move once it is lent.
    messages.ensure_capacity(events.events().size());
    Vector<FFI::FfiMissedEvent> lent;
    for (auto const& shared_event : events.events()) {
        FFI::FfiMissedEvent lent_event {};
        auto result = shared_event->event.visit(
            [&](EventsWhileAway::StorageChanged const& changed) -> ErrorOr<void> {
                lent_event.storage_key = ffi_bytes(changed.change.storage_key);
                lent_event.url = ffi_bytes(changed.url);
                lent_event.key = lend_text(changed.change.key);
                lent_event.old_value = lend_text(changed.change.old_value);
                lent_event.new_value = lend_text(changed.change.new_value);
                return {};
            },
            [&](auto const& other) -> ErrorOr<void> {
                messages.unchecked_append(TRY(EventsWhileAway::encode(other)));
                lent_event.message = { messages.last().data(), messages.last().size() };
                return {};
            });
        if (result.is_error()) {
            if (!page.had_user_edits)
                return result.release_error();
            warnln("The next run can't tell a saved page of something: {}", result.error());
            continue;
        }
        lent.append(lent_event);
    }
    return lent;
}

static Vector<FFI::FfiOfSite> lend_things_of_sites(ReadonlySpan<SavedPage::OfSite> things)
{
    Vector<FFI::FfiOfSite> lent;
    for (auto const& thing : things)
        lent.append({ ffi_bytes(thing.storage_key), &thing.name });
    return lent;
}

static Vector<HTTP::Header> headers_from_ffi(FFI::FfiResponseHeader const* headers, size_t count)
{
    Vector<HTTP::Header> result;
    for (auto const& header : ReadonlySpan<FFI::FfiResponseHeader> { headers, count })
        result.append({ string_view(header.name), string_view(header.value) });
    return result;
}

static Vector<FFI::FfiResponseHeader> headers_to_ffi(Vector<HTTP::Header> const& headers)
{
    Vector<FFI::FfiResponseHeader> result;
    for (auto const& header : headers)
        result.append({ ffi_bytes(header.name), ffi_bytes(header.value) });
    return result;
}

static NonnullOwnPtr<ParkedPorts> ports_from_ffi(FFI::FfiStoredPort const* ports, size_t count)
{
    Vector<StoredPort> stored_ports;
    for (auto const& port : ReadonlySpan<FFI::FfiStoredPort> { ports, count }) {
        StoredPort stored_port { .number = port.number, .link = port.link, .messages = {} };
        for (auto message : ReadonlySpan<FFI::FfiBytes> { port.messages, port.message_count })
            stored_port.messages.append(MUST(ByteBuffer::copy(message.data, message.length)));
        stored_ports.append(move(stored_port));
    }
    return ParkedPorts::create(stored_ports);
}

// Lends the bytes of the ports that it is made from.
class FFIPorts {
public:
    explicit FFIPorts(ReadonlySpan<StoredPort> ports)
    {
        for (auto const& port : ports) {
            Vector<FFI::FfiBytes> messages;
            for (auto const& message : port.messages)
                messages.append({ message.data(), message.size() });
            m_ports.append({ .number = port.number, .link = port.link, .messages = messages.data(), .message_count = messages.size() });
            m_messages.append(move(messages));
        }
        for (size_t i = 0; i < m_ports.size(); ++i)
            m_ports[i].messages = m_messages[i].data();
    }

    FFI::FfiStoredPort const* data() const { return m_ports.data(); }
    size_t size() const { return m_ports.size(); }

private:
    Vector<FFI::FfiStoredPort> m_ports;
    Vector<Vector<FFI::FfiBytes>> m_messages;
};

static Vector<FFI::FfiBytes> all_ffi_bytes(ReadonlySpan<ByteString> strings)
{
    Vector<FFI::FfiBytes> bytes;
    for (auto const& string : strings)
        bytes.append(ffi_bytes(string));
    return bytes;
}

static StringView name_of(Web::HTML::RequestCredentials credentials)
{
    switch (credentials) {
    case Web::HTML::RequestCredentials::Omit:
        return "omit"sv;
    case Web::HTML::RequestCredentials::SameOrigin:
        return "same-origin"sv;
    case Web::HTML::RequestCredentials::Include:
        return "include"sv;
    }
    VERIFY_NOT_REACHED();
}

static Optional<Web::HTML::RequestCredentials> credentials_from(StringView name)
{
    for (auto credentials : { Web::HTML::RequestCredentials::Omit, Web::HTML::RequestCredentials::SameOrigin, Web::HTML::RequestCredentials::Include }) {
        if (name_of(credentials) == name)
            return credentials;
    }
    return {};
}

struct LeftByEarlierRuns {
    BrowsingSession& session;
    Vector<NonnullRefPtr<SavedPage>> pages {};
    Vector<SavedPageStore::SharedWorkerOfEarlierRun> shared_workers {};
};

static void take_page_of_earlier_run(void* context, FFI::FfiBytes name, u64 saved_at, FFI::FfiPageRecord const* record)
{
    auto page = adopt_ref(*new SavedPage);
    if (record->page_key.length != page->key.size())
        return;
    page->name = string_view(name);
    ReadonlyBytes { record->page_key.data, record->page_key.length }.copy_to(page->key.span());
    page->may_outlive_the_run = true;
    page->has_record = true;
    page->file_size = record->page_file_size;
    page->saved_at = UnixDateTime::from_seconds_since_epoch(static_cast<i64>(saved_at));
    page->session_tab_id = record->tab;
    auto state_from_ffi = [](FFI::FfiBytes state) {
        return Web::HTML::StorageSerializationRecord { MUST(ByteBuffer::copy(string_view(state).bytes())) };
    };
    auto const& history_entry = record->history_entry;
    page->history_entry = {
        .id = *history_entry.id,
        .key = *history_entry.key,
        .keys_of_document = {},
        .classic_history_api_state = state_from_ffi(history_entry.classic_history_api_state),
        .navigation_api_state = state_from_ffi(history_entry.navigation_api_state),
        .scroll_restoration_mode = history_entry.scroll_restoration_is_manual ? Web::HTML::ScrollRestorationMode::Manual : Web::HTML::ScrollRestorationMode::Auto,
    };
    for (auto key : ReadonlySpan<FFI::FfiBytes> { history_entry.keys_of_document, history_entry.key_of_document_count })
        page->history_entry.keys_of_document.append(Utf16String::from_utf8(string_view(key)));
    page->response_status = record->response_status;
    page->response_headers = headers_from_ffi(record->response_headers, record->response_header_count);
    page->environment_id = Web::HTML::EnvironmentId::from_string(MUST(String::from_utf8(string_view(record->environment_id))));
    if (record->scope_of_service_worker) {
        page->scope_url_of_service_worker = URL::Parser::basic_parse(*record->scope_of_service_worker);
        if (!page->scope_url_of_service_worker.has_value())
            return;
    }
    page->had_session_cookies = record->had_session_cookies;
    auto url = URL::Parser::basic_parse(string_view(record->url));
    if (!url.has_value())
        return;
    page->url = url.release_value();
    auto creation_url = URL::Parser::basic_parse(string_view(record->creation_url));
    if (!creation_url.has_value() || !creation_url->origin().is_same_origin(page->url.origin()))
        return;
    page->creation_url = creation_url.release_value();
    page->storage_key = MUST(String::from_utf8(string_view(record->storage_key)));
    page->shared_data = SharedDataState {
        .indexed_db = MUST(String::from_utf8(string_view(record->indexed_db))),
        .local_storage = MUST(String::from_utf8(string_view(record->local_storage))),
    };
    for (auto const& item : ReadonlySpan<FFI::FfiSessionStorageItem> { record->session_storage, record->session_storage_count })
        page->session_storage.append({ *item.key, *item.value });
    for (auto const& lent : ReadonlySpan<FFI::FfiEntryOfFrame> { record->entries_of_frames, record->entry_of_frame_count }) {
        auto entry = entry_of_frame(lent);
        if (entry.is_error()) {
            dbgln("A saved page of an earlier run is not used: {}", entry.error());
            return;
        }
        page->entries_of_frames.append(entry.release_value());
    }
    for (auto storage_key : ReadonlySpan<FFI::FfiBytes> { record->observed_local_storage, record->observed_local_storage_count })
        page->observed_local_storage.append(MUST(String::from_utf8(string_view(storage_key))));
    for (auto url : ReadonlySpan<FFI::FfiBytes> { record->usable_blob_urls, record->usable_blob_url_count })
        page->usable_blob_urls.append(Utf16String::from_utf8(string_view(url)));
    page->observes_cookies = record->observes_cookies;
    page->open_broadcast_channels = things_of_sites({ record->open_broadcast_channels, record->open_broadcast_channel_count });
    page->open_broadcast_channels_of_workers = things_of_sites({ record->open_broadcast_channels_of_workers, record->open_broadcast_channel_of_workers_count });
    page->open_databases = things_of_sites({ record->open_databases, record->open_database_count });
    if (record->had_user_edits)
        page->events.keep_all();
    for (auto const& lent : ReadonlySpan<FFI::FfiMissedEvent> { record->missed_events, record->missed_event_count }) {
        auto event = missed_event(lent);
        if (event.is_error()) {
            dbgln("A saved page of an earlier run is not used: {}", event.error());
            return;
        }
        page->events.add(EventsWhileAway::share(event.release_value()));
    }
    page->was_visible = record->was_visible;
    page->had_system_focus = record->had_system_focus;
    page->had_user_edits = record->had_user_edits;
    page->script_may_close_tab = record->script_may_close_tab;
    page->asks_before_it_closes = record->asks_before_it_closes;
    for (auto shared_worker : ReadonlySpan<FFI::FfiBytes> { record->shared_workers, record->shared_worker_count })
        page->shared_workers.append(string_view(shared_worker));
    page->ports = ports_from_ffi(record->ports, record->port_count);
    auto& left = *static_cast<LeftByEarlierRuns*>(context);
    page->session = left.session;
    left.pages.append(move(page));
}

static void take_shared_worker_of_earlier_run(void* context, FFI::FfiBytes name, FFI::FfiWorkerRecord const* record)
{
    auto& left = *static_cast<LeftByEarlierRuns*>(context);
    auto url = URL::Parser::basic_parse(string_view(record->url));
    auto response_url = URL::Parser::basic_parse(string_view(record->response_url));
    auto credentials = credentials_from(string_view(record->credentials));
    SavedFile file { .name = string_view(name), .key = {} };
    // NB: Its pages find out that it is not there.
    if (!url.has_value() || !response_url.has_value() || !credentials.has_value() || record->key.length != file.key.size())
        return;
    ReadonlyBytes { record->key.data, record->key.length }.copy_to(file.key.span());

    Vector<NonnullRefPtr<SavedPage const>> owners;
    for (auto owner : ReadonlySpan<FFI::FfiBytes> { record->owners, record->owner_count }) {
        for (auto const& page : left.pages) {
            if (page->name == string_view(owner))
                owners.append(page);
        }
    }
    left.shared_workers.append({
        .worker = {
            .file = move(file),
            .file_size = record->file_size,
            .environment = {
                .url = response_url.release_value(),
                .response_status = record->response_status,
                .response_headers = headers_from_ffi(record->response_headers, record->response_header_count),
                .time_origin = record->time_origin,
            },
            .open_broadcast_channels = things_of_sites({ record->open_broadcast_channels, record->open_broadcast_channel_count }),
            .open_databases = things_of_sites({ record->open_databases, record->open_database_count }),
            .had_session_cookies = record->had_session_cookies,
            .storage_key = MUST(String::from_utf8(string_view(record->storage_key))),
            .url = url.release_value(),
            .name = *record->name,
            .top_level_site = record->top_level_site ? Optional<Utf16String> { *record->top_level_site } : Optional<Utf16String> {},
            .has_cross_site_ancestor = record->has_cross_site_ancestor,
            .type = record->is_module ? Web::HTML::WorkerType::Module : Web::HTML::WorkerType::Classic,
            .credentials = *credentials,
            .extended_lifetime = record->extended_lifetime,
            .is_secure_context = record->is_secure_context,
        },
        .owners = move(owners),
        .ports = ports_from_ffi(record->ports, record->port_count),
    });
}

ErrorOr<NonnullOwnPtr<SavedPageStore>> SavedPageStore::open(ByteString directory, ByteString const& path_of_secret, BrowsingSession& session)
{
    LeftByEarlierRuns left { .session = session };
    auto const& build = SavedPageStore::build();
    auto* store = FFI::saved_pages_open(ffi_bytes(directory), ffi_bytes(path_of_secret), ffi_bytes(build.release), ffi_bytes(build.commit), build.committed_at, &left, take_page_of_earlier_run, take_shared_worker_of_earlier_run);
    if (!store)
        return Error::from_string_literal("The store cannot be opened");
    auto pages_store = adopt_own(*new SavedPageStore(move(directory), store));
    for (auto& page : left.pages)
        pages_store->have_ports_tell_of_their_page(page);
    pages_store->m_pages = move(left.pages);
    pages_store->m_shared_workers_of_earlier_runs = move(left.shared_workers);
    pages_store->invalidate_outdated_records();
    return pages_store;
}

void SavedPageStore::have_ports_tell_of_their_page(SavedPage& page)
{
    if (!page.ports)
        return;
    // NB: The page has them, so neither of these runs without it.
    page.ports->set_on_too_much([this, &page] {
        if (page.is_being_saved() || !page.had_user_edits)
            let_go_of(page, "too much waits for it"sv, NextRun::MayNotHaveIt);
    });
    page.ports->set_on_half_full([&page] { PageWaker::the().wake(page); });
}

ErrorOr<NonnullOwnPtr<SavedPageStore>> SavedPageStore::create_temporary(ByteString directory)
{
    TRY(Core::Directory::create(directory, Core::Directory::CreateDirectories::Yes, 0700));
    return adopt_own(*new SavedPageStore(move(directory), nullptr));
}

SavedPageStore::SavedPageStore(ByteString directory, FFI::Store* store)
    : m_directory(move(directory))
    , m_store(store)
{
}

SavedPageStore::~SavedPageStore()
{
    if (m_store)
        FFI::saved_pages_close(m_store);
    else if (auto result = FileSystem::remove(m_directory, FileSystem::RecursionMode::Allowed); result.is_error())
        warnln("Unable to remove the saved pages in {}: {}", m_directory, result.error());
}

ByteString SavedPageStore::path_of(ByteString const& name) const
{
    return LexicalPath::join(m_directory, ByteString::formatted("{}.page", name)).string();
}

ErrorOr<SavedPageStore::NewFile> SavedPageStore::create_file()
{
    SavedFile saved {
        .name = encode_hex(get_random<Array<u8, 16>>().span()),
        .key = get_random<Web::SavedPageKey>(),
    };
    auto file = TRY(Core::File::open(path_of(saved.name), Core::File::OpenMode::ReadWrite | Core::File::OpenMode::MustBeNew, 0600));
    return NewFile { move(saved), move(file) };
}

ErrorOr<IPC::File> SavedPageStore::open_file(ByteString const& name) const
{
    return IPC::File::adopt_file(TRY(Core::File::open(path_of(name), Core::File::OpenMode::Read)));
}

SavedPageStore::RecordBeingWritten* SavedPageStore::record_being_written(ByteString const& name)
{
    for (auto& [number, record] : m_records_being_written) {
        if (record.name == name)
            return &record;
    }
    return nullptr;
}

void SavedPageStore::remove_file(ByteString const& name)
{
    if (auto* record = record_being_written(name)) {
        record->once_written = RecordBeingWritten::OnceWritten::FileGoes;
        return;
    }
    if (m_store) {
        FFI::saved_pages_remove(m_store, ffi_bytes(name));
        return invalidate_outdated_records();
    }
    if (auto result = FileSystem::remove(path_of(name), FileSystem::RecursionMode::Disallowed); result.is_error() && result.error().code() != ENOENT)
        warnln("Unable to remove a saved page: {}", result.error());
}

ErrorOr<SavedPageStore::NewPage> SavedPageStore::create_page(PageKeeper& keeper, BrowsingSession& session)
{
    auto new_file = TRY(create_file());
    auto page = adopt_ref(*new SavedPage);
    page->name = move(new_file.saved.name);
    page->key = new_file.saved.key;
    page->session = session;
    page->keeper = keeper;
    m_pages.append(page);
    return NewPage { move(page), move(new_file.file) };
}

ErrorOr<IPC::File> SavedPageStore::open_page(SavedPage const& page) const
{
    return open_file(page.name);
}

void SavedPageStore::remove_page(SavedPage& page)
{
    NonnullRefPtr protector { page };
    page.ports = nullptr;
    PageWaker::the().page_is_gone(page);
    m_pages.remove_first_matching([&](auto const& other) { return other.ptr() == &page; });
    if (m_is_left_to_the_next_run && page.has_record && !record_being_written(page.name))
        return;
    remove_file(page.name);
}

void SavedPageStore::let_go_of(SavedPage const& page_to_let_go_of, StringView why, NextRun next_run)
{
    auto page = find_page(page_to_let_go_of);
    if (!page)
        return;
    if (page->is_being_saved())
        return page->keeper->saved_page_would_be_outdated();
    // NB: Whoever hears of it below can lead back here.
    m_pages.remove_first_matching([&](auto const& other) { return other == page; });
    if (page->keeper)
        page->keeper->saved_page_goes();
    dbgln("The saved page {} is gone: {}", page->keeper ? page->keeper->page_for_log() : page->url.serialize(), why);
    if (next_run == NextRun::MayNotHaveIt)
        outdate_record(*page);
    if (auto session = page->session.strong_ref())
        session->service_worker_registry->page_will_not_come_back(page->environment_id);
    WorkerAgentManager::the().forget_owner_that_is_away(*page, next_run);
    remove_page(*page);
}

void SavedPageStore::let_go_of_all_pages(StringView why)
{
    auto pages = m_pages;
    for (auto const& page : pages)
        let_go_of(page, why, NextRun::MayNotHaveIt);
}

void SavedPageStore::extension_cleared_site_data(BrowsingSession const& session, Function<bool(URL::URL const&)> const& is_of_cleared_site)
{
    let_go_of_pages_without_user_edits("an extension cleared the data of its site"sv, [&](SavedPage const& page) {
        return page.session.ptr() == &session
            && (is_of_cleared_site(page.url) || any_of(page.entries_of_frames, [&](auto const& entry) { return is_of_cleared_site(entry.creation_url_of_document); }));
    });
}

void SavedPageStore::extension_cleared_session_storage(BrowsingSession const& session, Function<bool(String const& storage_key)> const& is_cleared)
{
    for_each_page([&](SavedPage& page) {
        if (page.session.ptr() != &session || page.session_storage.is_empty() || !is_cleared(page.storage_key))
            return;
        page.session_storage.clear();
        did_change_what_record_has(page);
    });
}

void SavedPageStore::extension_cleared_cache()
{
    let_go_of_pages_without_user_edits("an extension cleared the cache"sv, [](SavedPage const&) { return true; });
}

void SavedPageStore::let_go_of_pages_without_user_edits(StringView why, Function<bool(SavedPage const&)> const& is_wanted)
{
    for (auto const& page : pages_where([&](SavedPage const& page) { return !page.had_user_edits && is_wanted(page); }))
        let_go_of(page, why, NextRun::MayNotHaveIt);
}

RefPtr<SavedPage> SavedPageStore::find_page(SavedPage const& page) const
{
    auto found = m_pages.first_matching([&](auto const& other) { return other.ptr() == &page; });
    return found.has_value() ? RefPtr<SavedPage> { *found } : nullptr;
}

Vector<NonnullRefPtr<SavedPage>> SavedPageStore::pages_where(Function<bool(SavedPage const&)> const& is_wanted) const
{
    Vector<NonnullRefPtr<SavedPage>> pages;
    for (auto const& page : m_pages) {
        if (is_wanted(page))
            pages.append(page);
    }
    return pages;
}

Vector<NonnullRefPtr<SavedPage>> SavedPageStore::pages_of_tabs_without_view() const
{
    return pages_where([](auto const& page) { return !page.keeper; });
}

RefPtr<SavedPage> SavedPageStore::page_of_tab_without_view(i64 session_tab_id) const
{
    auto found = m_pages.first_matching([&](auto const& page) { return !page->keeper && page->session_tab_id == session_tab_id; });
    return found.has_value() ? RefPtr<SavedPage> { *found } : nullptr;
}

Optional<SavedPageStore::Limits> SavedPageStore::limits() const
{
    // NB: Both are sizes of files, whose contents are compressed.
    static constexpr u64 maximum_size_of_all_files = 4 * GiB;
    static constexpr u64 maximum_size_of_a_file = 256 * MiB;
    static constexpr u64 space_to_leave_free = 1 * GiB;

    if (auto for_testing = Core::Environment::get("LADYBIRD_SAVED_PAGES_SIZE_FOR_TESTING"sv); for_testing.has_value()) {
        if (auto size = for_testing->to_number<u64>(); size.has_value())
            return Limits { .size_of_all_files = *size, .size_of_a_file = *size };
    }

    auto disk_space = FileSystem::compute_disk_space(LexicalPath { m_directory });
    if (disk_space.is_error() || disk_space.value().free_bytes < space_to_leave_free)
        return {};
    auto size_of_all_files = static_cast<u64>(HTTP::compute_maximum_disk_cache_size(disk_space.value().free_bytes, maximum_size_of_all_files));
    return Limits { .size_of_all_files = size_of_all_files, .size_of_a_file = min(size_of_all_files / 8, maximum_size_of_a_file) };
}

// NB: The copies of pages that go on in their tabs are first, from the oldest to the newest. A page that is nowhere but in its
//     file goes only for another such page, and never with what the user typed in it.
bool SavedPageStore::make_room_for_file(u64 size_of_file, Web::AfterSavingPage after_saving, u64 size_of_all_files, ReadonlySpan<NonnullRefPtr<SavedPage const>> pages_that_need_it)
{
    auto needs_it = [&](SavedPage const* page) {
        return any_of(pages_that_need_it, [&](auto const& other) { return other.ptr() == page; });
    };
    auto size = size_of_file + WorkerAgentManager::the().size_of_files_of_shared_workers();
    auto files = pages_where([&](SavedPage const& page) {
        auto const* page_that_replaces_it = page.keeper ? page.keeper->page_being_saved() : nullptr;
        if (page_that_replaces_it && needs_it(page_that_replaces_it))
            return false;
        // NB: Another one that is about to be kept has its size already.
        size += page.file_size;
        return !page.is_being_saved();
    });
    quick_sort(files, [](auto const& a, auto const& b) {
        return a->is_to_come_back() == b->is_to_come_back() ? a->saved_at < b->saved_at : b->is_to_come_back();
    });

    Vector<NonnullRefPtr<SavedPage>> files_to_remove;
    for (auto const& page : files) {
        if (size <= size_of_all_files)
            break;
        auto stays = page->is_to_come_back() && (after_saving == Web::AfterSavingPage::GoOn || page->had_user_edits);
        if (stays || needs_it(page) || page->is_on_its_way_back())
            continue;
        size -= page->file_size;
        files_to_remove.append(page);
    }
    if (size > size_of_all_files)
        return false;
    for (auto const& page : files_to_remove)
        let_go_of(page, "a newer page needs its room"sv, NextRun::MayNotHaveIt);
    return true;
}

bool SavedPageStore::outlives_the_run(SavedPage const& page) const
{
    return may_outlive_the_run(page) && !page.waits_for_somebody_to_go_away;
}

bool SavedPageStore::may_outlive_the_run(SavedPage const& page) const
{
    return m_store && page.may_outlive_the_run && page.session_tab_id.has_value();
}

void SavedPageStore::keep_page(NonnullRefPtr<SavedPage> page, Function<void(bool is_kept)> on_done)
{
    if (auto* record = record_being_written(page->name)) {
        if (!page->had_user_edits)
            outdate_record(page);
        if (auto replaced = exchange(record->on_done_again, move(on_done)))
            replaced(false);
        return;
    }
    // NB: The older record of a page with what the user typed stays until the newer one takes its place.
    page->has_record = page->has_record && page->had_user_edits;
    if (!outlives_the_run(page) || !page->shared_data.has_value() || !page->events.are_complete() || (page->may_get_answer_of_service_worker && !page->had_user_edits))
        return on_done(false);
    page->record_lacks_something = false;
    auto headers = headers_to_ffi(page->response_headers);
    auto shared_workers = all_ffi_bytes(page->shared_workers);
    FFIPorts ports { page->ports_for_later_run };
    Vector<FFI::FfiSessionStorageItem> session_storage;
    for (auto const& item : page->session_storage)
        session_storage.append({ &item.key, &item.value });
    Vector<TextsOfEntry> texts_of_entries;
    for (auto const& entry : page->entries_of_frames)
        texts_of_entries.append(texts_of(entry));
    Vector<FFI::FfiEntryOfFrame> entries_of_frames;
    for (size_t i = 0; i < texts_of_entries.size(); ++i) {
        auto const& entry = page->entries_of_frames[i];
        auto const& texts = texts_of_entries[i];
        entries_of_frames.append({
            .id = &entry.id,
            .creation_url_of_document = &texts.creation_url_of_document,
            .request_referrer = &texts.request_referrer,
            .request_referrer_policy = &texts.request_referrer_policy,
            .initiator_origin = lend_text(texts.initiator_origin),
            .about_base_url = lend_text(texts.about_base_url),
            .has_policy_container = entry.has_policy_container,
            .ever_populated = entry.ever_populated,
        });
    }
    Vector<FFI::FfiBytes> observed_local_storage;
    for (auto const& storage_key : page->observed_local_storage)
        observed_local_storage.append(ffi_bytes(storage_key));
    auto to_byte_strings = [](Vector<Utf16String> const& texts) {
        Vector<ByteString> strings;
        for (auto const& text : texts)
            strings.append(text.to_utf8().to_byte_string());
        return strings;
    };
    auto blob_urls = to_byte_strings(page->usable_blob_urls);
    auto lent_blob_urls = all_ffi_bytes(blob_urls);
    auto const& history_entry = page->history_entry;
    auto keys_of_document = to_byte_strings(history_entry.keys_of_document);
    auto lent_keys_of_document = all_ffi_bytes(keys_of_document);
    auto channels = lend_things_of_sites(page->open_broadcast_channels);
    auto channels_of_workers = lend_things_of_sites(page->open_broadcast_channels_of_workers);
    auto databases = lend_things_of_sites(page->open_databases);
    auto url = page->url.serialize();
    auto creation_url = page->creation_url.serialize();
    auto scope_of_service_worker = page->scope_url_of_service_worker.map([](auto const& scope_url) { return Utf16String::from_utf8(scope_url.serialize()); });
    Vector<ByteBuffer> messages;
    auto missed_events = lend_missed_events(page, messages);
    if (missed_events.is_error()) {
        warnln("Unable to keep a saved page beyond this run: {}", missed_events.error());
        return on_done(false);
    }
    FFI::FfiPageRecord record {
        .tab = *page->session_tab_id,
        .history_entry = {
            .id = &history_entry.id,
            .key = &history_entry.key,
            .keys_of_document = lent_keys_of_document.data(),
            .key_of_document_count = lent_keys_of_document.size(),
            .classic_history_api_state = ffi_bytes(StringView { history_entry.classic_history_api_state.data.bytes() }),
            .navigation_api_state = ffi_bytes(StringView { history_entry.navigation_api_state.data.bytes() }),
            .scroll_restoration_is_manual = history_entry.scroll_restoration_mode == Web::HTML::ScrollRestorationMode::Manual,
        },
        .page_file_size = page->file_size,
        .page_key = { page->key.data(), page->key.size() },
        .response_status = page->response_status,
        .response_headers = headers.data(),
        .response_header_count = headers.size(),
        .environment_id = ffi_bytes(page->environment_id.to_string()),
        .scope_of_service_worker = lend_text(scope_of_service_worker),
        .had_session_cookies = page->had_session_cookies,
        .url = ffi_bytes(url),
        .creation_url = ffi_bytes(creation_url),
        .storage_key = ffi_bytes(page->storage_key),
        .indexed_db = ffi_bytes(page->shared_data->indexed_db),
        .local_storage = ffi_bytes(page->shared_data->local_storage),
        .session_storage = session_storage.data(),
        .session_storage_count = session_storage.size(),
        .entries_of_frames = entries_of_frames.data(),
        .entry_of_frame_count = entries_of_frames.size(),
        .observed_local_storage = observed_local_storage.data(),
        .observed_local_storage_count = observed_local_storage.size(),
        .usable_blob_urls = lent_blob_urls.data(),
        .usable_blob_url_count = lent_blob_urls.size(),
        .observes_cookies = page->observes_cookies,
        .open_broadcast_channels = channels.data(),
        .open_broadcast_channel_count = channels.size(),
        .open_broadcast_channels_of_workers = channels_of_workers.data(),
        .open_broadcast_channel_of_workers_count = channels_of_workers.size(),
        .open_databases = databases.data(),
        .open_database_count = databases.size(),
        .missed_events = missed_events.value().data(),
        .missed_event_count = missed_events.value().size(),
        .was_visible = page->was_visible,
        .had_system_focus = page->had_system_focus,
        .had_user_edits = page->had_user_edits,
        .script_may_close_tab = page->script_may_close_tab,
        .asks_before_it_closes = page->asks_before_it_closes,
        .ports = ports.data(),
        .port_count = ports.size(),
        .shared_workers = shared_workers.data(),
        .shared_worker_count = shared_workers.size(),
    };
    auto* unwritten_record = FFI::saved_pages_record_of(m_store, ffi_bytes(page->name), &record);
    if (!unwritten_record)
        return on_done(false);

    auto name = page->name;
    write_record({ .page = move(page), .name = move(name), .on_done = move(on_done) }, unwritten_record);
}

void SavedPageStore::write_record(RecordBeingWritten record, FFI::UnwrittenRecord* unwritten_record)
{
    auto number = ++m_number_of_last_record;
    m_records_being_written.set(number, move(record));
    if (m_event_loop_has_ended)
        return did_write_record(number, FFI::saved_pages_write_record(unwritten_record, m_waits_for_disk));
    // NB: It takes the disk some milliseconds to have the record for sure. The other thread only gets the number, as nothing
    //     of a page is counted atomically.
    Threading::ThreadPool::the().submit([unwritten_record, number, waits_for_disk = m_waits_for_disk, event_loop = Core::EventLoop::current_weak()] {
        auto is_written = FFI::saved_pages_write_record(unwritten_record, waits_for_disk);
        event_loop->deferred_invoke([number, is_written] {
            if (auto* store = Application::the().saved_page_store())
                store->did_write_record(number, is_written);
        });
    });
}

void SavedPageStore::did_write_record(u64 number, bool is_written)
{
    auto record = m_records_being_written.take(number).release_value();
    if (is_written)
        FFI::saved_pages_did_write_record(m_store, ffi_bytes(record.name));
    auto file_goes = record.once_written == RecordBeingWritten::OnceWritten::FileGoes;
    if (record.page) {
        auto& page = *record.page;
        page.has_record = page.has_record || is_written;
        // NB: The disk may have room again in a while.
        if (!is_written)
            did_change_what_record_has(page);
        if (record.once_written == RecordBeingWritten::OnceWritten::RecordIsOutdated)
            outdate_record(page);
        if (file_goes)
            page.has_record = false;
    }
    if (file_goes)
        remove_file(record.name);
    if (record.on_done)
        record.on_done(record.page->has_record);
    if (record.on_done_again && file_goes)
        record.on_done_again(false);
    else if (record.on_done_again)
        keep_page(*record.page, move(record.on_done_again));
    if (m_records_being_written.is_empty() && m_on_last_record_written)
        exchange(m_on_last_record_written, {})();
}

void SavedPageStore::run_once_no_record_is_being_written(Function<void()> steps)
{
    if (m_records_being_written.is_empty())
        return steps();
    m_on_last_record_written = move(steps);
}

void SavedPageStore::leave_to_next_run()
{
    for (auto const& page : pages_of_tabs_without_view())
        complete_record(page);
    m_is_left_to_the_next_run = true;
}

void SavedPageStore::write_records_for_next_run()
{
    m_event_loop_has_ended = true;
    for (auto const& page : pages_of_tabs_without_view()) {
        // NB: The page finds its shared workers closed, if these can't go on in the next run.
        if (page->had_user_edits && exchange(page->waits_for_somebody_to_go_away, false)) {
            if (auto const& ports = page->ports)
                page->ports_for_later_run = ports->to_store_without_what_no_later_run_has();
            page->shared_workers.clear();
            page->record_lacks_something = true;
        }
        complete_record(page);
        if (!page->has_record)
            remove_page(page);
    }
}

void SavedPageStore::outdate_record(SavedPage& page)
{
    if (auto* record = record_being_written(page.name)) {
        if (record->once_written == RecordBeingWritten::OnceWritten::RecordIsValid)
            record->once_written = RecordBeingWritten::OnceWritten::RecordIsOutdated;
    } else if (exchange(page.has_record, false) && m_store) {
        FFI::saved_pages_outdate(m_store, ffi_bytes(page.name));
        invalidate_outdated_records();
    }
}

void SavedPageStore::did_change_what_record_has(SavedPage& page)
{
    if (!page.had_user_edits || !m_store)
        return outdate_record(page);
    if (exchange(page.record_lacks_something, true))
        return;
    auto now = MonotonicTime::now();
    auto twice_as_long = page.time_until_record_is_due + page.time_until_record_is_due;
    auto more_keeps_coming = page.record_is_due_at.has_value() && now - *page.record_is_due_at < twice_as_long;
    page.time_until_record_is_due = more_keeps_coming ? min(twice_as_long, longest_time_until_record_is_due) : shortest_time_until_record_is_due;
    page.record_is_due_at = now + page.time_until_record_is_due;
    m_pages_whose_records_lack_something.append(page);
    wait_for_next_record_that_is_due();
}

void SavedPageStore::wait_for_next_record_that_is_due()
{
    Optional<MonotonicTime> next;
    for (auto const& page : m_pages_whose_records_lack_something)
        next = min(next.value_or(*page->record_is_due_at), *page->record_is_due_at);
    if (!next.has_value())
        return;
    if (!m_timer_to_write_records)
        m_timer_to_write_records = Core::Timer::create_single_shot({}, [this] { write_records_that_are_due(); });
    m_timer_to_write_records->restart(max(*next - MonotonicTime::now(), AK::Duration::zero()));
}

void SavedPageStore::write_records_that_are_due()
{
    auto now = MonotonicTime::now();
    Vector<NonnullRefPtr<SavedPage>> pages;
    m_pages_whose_records_lack_something.remove_all_matching([&](auto const& page) {
        if (*page->record_is_due_at > now)
            return false;
        // NB: The page can be left in its file once more.
        if (page->is_being_saved() || page->is_on_its_way_back()) {
            page->record_is_due_at = now + page->time_until_record_is_due;
            return false;
        }
        pages.append(page);
        return true;
    });
    wait_for_next_record_that_is_due();
    for (auto& page : pages) {
        // NB: Others may have had it written meanwhile.
        if (page->record_lacks_something && outlives_the_run(page) && find_page(page))
            complete_record(page);
    }
}

void SavedPageStore::invalidate_outdated_records()
{
    // NB: The thread does not say when it is done, as the process may be about to end by then.
    if (auto* records = FFI::saved_pages_outdated_records_for_thread(m_store))
        Threading::ThreadPool::the().submit([records] { FFI::saved_pages_invalidate_and_remove(records); });
}

bool SavedPageStore::keep_shared_worker(SavedSharedWorker const& worker, ReadonlySpan<ByteString> names_of_pages, ReadonlySpan<StoredPort> stored_ports)
{
    if (!m_store || record_being_written(worker.file.name))
        return false;
    auto channels = lend_things_of_sites(worker.open_broadcast_channels);
    auto databases = lend_things_of_sites(worker.open_databases);
    auto owners = all_ffi_bytes(names_of_pages);
    auto headers = headers_to_ffi(worker.environment.response_headers);
    auto url = worker.url.serialize();
    auto response_url = worker.environment.url.serialize();
    FFIPorts ports { stored_ports };
    FFI::FfiWorkerRecord record {
        .owners = owners.data(),
        .owner_count = owners.size(),
        .file_size = worker.file_size,
        .key = { worker.file.key.data(), worker.file.key.size() },
        .open_broadcast_channels = channels.data(),
        .open_broadcast_channel_count = channels.size(),
        .open_databases = databases.data(),
        .open_database_count = databases.size(),
        .storage_key = ffi_bytes(worker.storage_key),
        .url = ffi_bytes(url),
        .name = &worker.name,
        .top_level_site = lend_text(worker.top_level_site),
        .has_cross_site_ancestor = worker.has_cross_site_ancestor,
        .is_module = worker.type == Web::HTML::WorkerType::Module,
        .credentials = ffi_bytes(name_of(worker.credentials)),
        .extended_lifetime = worker.extended_lifetime,
        .is_secure_context = worker.is_secure_context,
        .had_session_cookies = worker.had_session_cookies,
        .response_url = ffi_bytes(response_url),
        .response_status = worker.environment.response_status,
        .response_headers = headers.data(),
        .response_header_count = headers.size(),
        .time_origin = worker.environment.time_origin,
        .ports = ports.data(),
        .port_count = ports.size(),
    };
    auto* unwritten_record = FFI::saved_pages_record_of_shared_worker(m_store, ffi_bytes(worker.file.name), &record);
    if (!unwritten_record)
        return false;
    write_record({ .page = {}, .name = worker.file.name }, unwritten_record);
    return true;
}

void SavedPageStore::did_start_to_return(SavedPage const& page)
{
    if (m_store)
        (void)FFI::saved_pages_did_start_to_return(m_store, ffi_bytes(page.name));
}

void SavedPageStore::did_return(SavedPage const& page)
{
    if (m_store)
        (void)FFI::saved_pages_did_return(m_store, ffi_bytes(page.name));
}

void SavedPageStore::keep_only_pages_of_tabs(ReadonlySpan<i64> session_tab_ids)
{
    for (auto const& page : pages_of_tabs_without_view()) {
        if (!session_tab_ids.contains_slow(*page->session_tab_id))
            let_go_of(page, "its tab is not there any more"sv, NextRun::MayNotHaveIt);
        else if (!page->had_user_edits && SharedDataState::of(*page->session, page->storage_key) != page->shared_data)
            let_go_of(page, "its storage was changed after the last run"sv, NextRun::MayNotHaveIt);
    }
}

void SavedPageStore::remove_pages_with_session_cookies()
{
    WorkerAgentManager::the().forget_shared_workers_with_session_cookies();
    for (auto const& page : pages_of_tabs_without_view()) {
        if (page->had_session_cookies)
            let_go_of(page, "its session cookies are gone"sv, NextRun::MayNotHaveIt);
    }
}

SavedPageStore* SavedPageStore::if_any()
{
    return Application::is_initialized() ? Application::the().saved_page_store() : nullptr;
}

void SavedPageStore::for_each_page(Function<void(SavedPage&)> const& steps)
{
    auto pages = m_pages;
    for (auto const& page : pages) {
        if (find_page(page))
            steps(page);
    }
}

void SavedPageStore::tell(SavedPage& page, NonnullRefPtr<EventsWhileAway::SharedEvent const> const& event, u64 number)
{
    if (page.keeper && page.keeper->has_yet_to_take_snapshot_of(page))
        return page.keeper->note_event_before_snapshot(event, number);
    auto told = page.hear_of(event);
    if (auto const* cannot_be_told_of_it = told.get_pointer<SavedPage::CannotBeToldOfIt>())
        return let_go_of(page, cannot_be_told_of_it->why, NextRun::MayNotHaveIt);
    // NB: Once a page is saved, its record is written again if the page missed anything meanwhile.
    auto const* has_to_hear_of_it = told.get_pointer<SavedPage::HasToHearOfIt>();
    if (!has_to_hear_of_it || page.is_being_saved())
        return;
    did_change_what_record_has(page);
    if (has_to_hear_of_it->half_of_the_room_is_taken)
        PageWaker::the().wake(page);
}

void SavedPageStore::storage_was_changed(StorageJar const& jar, EventsWhileAway::StorageChanged const& changed, StorageAreaListener const* writer)
{
    // NB: Everybody writes to storage, and mostly no page is in a file.
    if (changed.change.storage_endpoint != StorageEndpointType::LocalStorage || m_pages.is_empty())
        return;
    auto event = EventsWhileAway::share(changed);
    for_each_page([&](SavedPage& page) {
        if (!page.session || page.session->storage_jar.ptr() != &jar)
            return;
        auto is_from_the_page = writer && page.keeper && static_cast<StorageAreaListener const*>(page.keeper->renderer_of_page()) == writer;
        // NB: What the page wrote before its snapshot is in the file.
        tell(page, event, page.keeper && !is_from_the_page ? page.keeper->number_of_last_event_sent() : 0);
        if (is_from_the_page)
            page.keeper->page_wrote_to_storage();
    });
}

void SavedPageStore::cookies_were_changed_for_pages_of_earlier_runs(Function<Vector<HTTP::Cookie::Cookie>(URL::URL const&)> const& cookies_for)
{
    for_each_page([&](SavedPage& page) {
        if (!page.session || page.session->is_private() == IsPrivate::Yes || !page.observes_cookies)
            return;
        if (page.keeper && page.keeper->shows_document_of(page))
            return;
        if (auto cookies = cookies_for(page.url); !cookies.is_empty())
            tell(page, EventsWhileAway::share(EventsWhileAway::CookiesChanged { move(cookies) }), 0);
    });
}

void SavedPageStore::broadcast_message_was_posted(Web::HTML::BroadcastChannelMessage const& message, IPC::ConnectionBase const& source)
{
    if (m_pages.is_empty())
        return;
    auto event = EventsWhileAway::share(EventsWhileAway::BroadcastMessagePosted {
        .storage_key = message.storage_key,
        .channel_name = message.channel_name,
        .source_origin = message.source_origin,
        .serialized_message = MUST(ByteBuffer::copy(message.serialized_message.data.span())),
    });
    for_each_page([&](SavedPage& page) {
        if (!page.session || page.session->is_private() == IsPrivate::Yes)
            return;
        // NB: What the page did before its snapshot is in the file.
        if (page.keeper && page.keeper->is_of_page(source))
            page.keeper->page_did(PageKeeper::Act::PostedBroadcastMessage);
        else
            tell(page, event, page.keeper ? page.keeper->number_of_last_event_sent() : 0);
    });
}

void SavedPageStore::service_worker_message_was_posted(Web::HTML::EnvironmentId const& client_id, Web::ServiceWorker::ServiceWorkerDescriptor const& source, URL::Origin const& origin, Web::HTML::SerializedTransferRecord const& message)
{
    RefPtr<EventsWhileAway::SharedEvent const> event;
    for_each_page([&](SavedPage& page) {
        if (!page.keeper || page.environment_id != client_id)
            return;
        auto number = page.keeper->number_of_last_event_sent() + 1;
        if (!EventsWhileAway::hands_something_over(message)) {
            if (!event)
                event = EventsWhileAway::share(EventsWhileAway::ServiceWorkerMessagePosted { client_id, source, origin, MUST(ByteBuffer::copy(message.serialized.data.span())), nullptr });
            return tell(page, *event, number);
        }
        // NB: The process of the page gets what the message hands over, so the page can only go on there.
        if (page.keeper->has_yet_to_take_snapshot_of(page))
            page.keeper->note_what_cannot_be_told_again(number);
        else
            let_go_of(page, "a service worker handed something over to it"sv, NextRun::MayNotHaveIt);
    });
}

void SavedPageStore::service_worker_message_waits_for_page(Web::HTML::EnvironmentId const& client_id, Web::ServiceWorker::ServiceWorkerDescriptor const& source, URL::Origin const& origin, Web::HTML::SerializedTransferRecord message)
{
    auto serialized_message = MUST(ByteBuffer::copy(message.serialized.data.span()));
    auto event = EventsWhileAway::share(EventsWhileAway::ServiceWorkerMessagePosted { client_id, source, origin, move(serialized_message), EventsWhileAway::HandedOver::take_from(message) });
    // NB: No process gets it, so no page has heard of it.
    for_each_page([&](SavedPage& page) { tell(page, event, NumericLimits<u64>::max()); });
}

void SavedPageStore::service_worker_has_no_more_to_answer()
{
    // NB: What is in the file of a page that went on may be done already.
    for_each_page([](SavedPage& page) {
        if (page.keeper && page.is_in_its_file_alone() && page.may_get_answer_of_service_worker)
            page.keeper->complete_record();
    });
}

void SavedPageStore::service_worker_ended_at_work()
{
    if (!m_is_left_to_the_next_run)
        return service_worker_has_no_more_to_answer();
    // NB: It ended because the browser quits. The page would wait for the answer in the next run, which matters less than what
    //     the user typed.
    for_each_page([](SavedPage& page) {
        if (page.may_get_answer_of_service_worker && !page.had_user_edits)
            page.may_outlive_the_run = false;
    });
}

void SavedPageStore::service_worker_claimed_clients(BrowsingSession const& session, Function<EventsWhileAway::ServiceWorkerClaimedClients(SavedPage const&)> const& claim_for)
{
    for_each_page([&](SavedPage& page) {
        if (page.session.ptr() != &session)
            return;
        auto claim = claim_for(page);
        if (claim.takes_page)
            page.scope_url_of_service_worker = claim.scope_url;
        // NB: The page may have heard of it before its snapshot, or not.
        if (page.keeper && page.keeper->has_yet_to_take_snapshot_of(page))
            page.keeper->note_what_cannot_be_told_again(NumericLimits<u64>::max());
        else
            tell(page, EventsWhileAway::share(move(claim)), 0);
    });
}

void SavedPageStore::blob_url_was_revoked(BlobURLStore const& blob_url_store, Utf16String const& url, BlobURLEntryOwner const& revoked_by)
{
    auto const* renderer = revoked_by.get_pointer<WeakPtr<WebContentClient>>();
    for_each_page([&](SavedPage& page) {
        if (!page.session || page.session->blob_url_store.ptr() != &blob_url_store)
            return;
        // NB: The copy of a page that goes on is of the time before the page did this.
        if (page.goes_on_in_its_tab() && renderer && *renderer && page.keeper->renderer_of_page() == renderer->ptr())
            return;
        if (!page.usable_blob_urls.remove_first_matching([&](auto const& other) { return other == url; }))
            return;
        did_change_what_record_has(page);
        if (page.goes_on_in_its_tab() && !page.is_being_saved() && !page.had_user_edits)
            let_go_of(page, "a blob URL of it was revoked since"sv, NextRun::MayHaveIt);
    });
}

void SavedPageStore::database_was_replaced(u64 session_id, String const& storage_key, Optional<Utf16String> const& name)
{
    for_each_page([&](SavedPage& page) {
        if (!page.session || page.session->id() != session_id || !page.has_open(storage_key, name))
            return;
        // NB: If what the user typed is in the page, it goes on with the other database, or finds the connection closed if that has
        //     another version or other object stores.
        if (page.had_user_edits && !page.is_being_saved())
            return;
        // NB: Nobody knows yet what a page has open that is to take its snapshot.
        if (page.keeper && page.keeper->page_being_saved())
            page.keeper->saved_page_would_be_outdated();
        let_go_of(page, "a database that it has open is another one now"sv, NextRun::MayNotHaveIt);
    });
    WorkerAgentManager::the().database_was_replaced(session_id, storage_key, name);
}

Vector<NonnullRefPtr<SavedPage>> SavedPageStore::sleeping_pages_without_environment(BrowsingSession const& session) const
{
    return pages_where([&](SavedPage const& page) {
        // NB: The document of a tab of the last run, which the user has not come back to yet, is another one.
        return page.session.ptr() == &session && page.is_to_come_back()
            && (!page.keeper || (!page.keeper->shows_returning_page() && !page.keeper->environment_of_sleeping_page()));
    });
}

bool SavedPageStore::wake_page(BrowsingSession const& session, Web::HTML::EnvironmentId const& id)
{
    auto found = m_pages.first_matching([&](auto const& page) { return page->session.ptr() == &session && page->environment_id == id && page->is_to_come_back(); });
    if (!found.has_value())
        return false;
    auto const& page = *found;
    if (page->is_on_its_way_back())
        return true;
    if (page->keeper ? !page->keeper->page_can_wake_in_background() : m_is_left_to_the_next_run)
        return false;
    PageWaker::the().wake(page);
    return true;
}

void SavedPageStore::complete_record(SavedPage& page, Function<void()> on_kept)
{
    // NB: Others may go on for a while, and each of their steps would have it written again.
    if (m_is_left_to_the_next_run && !m_event_loop_has_ended)
        return;
    auto session = page.session.strong_ref();
    if (!session)
        return;
    // NB: A page that asked nothing before it was saved waits for nothing, whoever its service worker works for by now.
    if (page.may_get_answer_of_service_worker) {
        page.may_get_answer_of_service_worker = session->service_worker_registry->clients_may_get_answer(page.storage_key);
        if (page.may_get_answer_of_service_worker && !page.had_user_edits)
            return outdate_record(page);
    }
    // NB: What others wrote while the page was nowhere else is news to it, but not what it wrote itself.
    auto shared_data = page.went_on_beside_its_file ? page.shared_data : SharedDataState::of(*session, page.storage_key);
    if (page.has_record && !page.record_lacks_something && page.events.is_empty() && shared_data == page.shared_data)
        return;
    page.shared_data = move(shared_data);
    keep_page(page, [on_kept = move(on_kept)](bool is_kept) {
        if (is_kept && on_kept)
            on_kept();
    });
}

void SavedPageStore::tab_without_view_did_close(i64 session_tab_id)
{
    if (auto page = page_of_tab_without_view(session_tab_id))
        let_go_of(*page, "the tab is closed"sv, NextRun::MayNotHaveIt);
}

void SavedPageStore::shared_workers_are_away(SavedPage const& page_that_is_away, Vector<ByteString> names_of_files)
{
    auto page = find_page(page_that_is_away);
    if (!page || !page->is_in_its_file_alone())
        return;
    auto stored_ports = page->ports ? page->ports->to_store() : Vector<StoredPort> {};
    if (!stored_ports.has_value())
        return;
    page->waits_for_somebody_to_go_away = false;
    page->shared_workers = move(names_of_files);
    page->ports_for_later_run = stored_ports.release_value();
    complete_record(*page, [] {
        Application::the().did_keep_page_of_session_tab();
    });
}

void SavedPageStore::shared_worker_goes_on(SavedPage const& page_that_is_away)
{
    if (auto page = find_page(page_that_is_away)) {
        page->waits_for_somebody_to_go_away = true;
        did_change_what_record_has(*page);
    }
}

void SavedPageStore::shared_worker_is_gone(SavedPage const& page_that_is_away, StringView why)
{
    auto page = find_page(page_that_is_away);
    // NB: One with something that the user typed finds it closed.
    if (page && !page->had_user_edits)
        let_go_of(*page, why, NextRun::MayNotHaveIt);
}

}
