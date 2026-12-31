/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Error.h>
#include <AK/Function.h>
#include <AK/HashMap.h>
#include <AK/JsonValue.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/NonnullRefPtr.h>
#include <AK/Optional.h>
#include <AK/Utf16String.h>
#include <AK/Vector.h>
#include <AK/WeakPtr.h>
#include <AK/kmalloc.h>
#include <LibCore/Forward.h>
#include <LibIPC/ChannelEnd.h>
#include <LibIPC/Forward.h>
#include <LibIPC/Reply.h>
#include <LibURL/Origin.h>
#include <LibWebCommon/HTML/BroadcastChannelMessage.h>
#include <LibWebCommon/HTML/WorkerAgentTypes.h>
#include <LibWebCommon/HighResolutionTime/DOMHighResTimeStamp.h>
#include <LibWebCommon/Loader/NavigatorCompatibilityMode.h>
#include <LibWebCommon/Page/PageId.h>
#include <LibWebCommon/Permissions/Permissions.h>
#include <LibWebCommon/ServiceWorker/ServiceWorkerDescriptor.h>
#include <LibWebView/BlobURLStore.h>
#include <LibWebView/BrowsingSession.h>
#include <LibWebView/CanonicalEnvironmentSettingsObject.h>
#include <LibWebView/Export.h>
#include <LibWebView/Forward.h>
#include <LibWebView/IndexedDBRegistry.h>
#include <LibWebView/ParkedPorts.h>
#include <LibWebView/SavedPageReceiver.h>
#include <LibWebView/SavedPages.h>
#include <LibWebView/SharedWorkerScriptFetch.h>

class WebWorkerClientEndpoint;
class WebWorkerServerEndpoint;

namespace WebView {

class WEBVIEW_API WorkerAgentManager {
public:
    AK_ALLOC_WITH_KMALLOC;

    static WorkerAgentManager& the();

    struct SharedWorkerKey {
        // NB: No owner finds a worker of another browsing session, as step 11.3 allows.
        u64 session_id { 0 };
        Web::StorageAPI::StorageKey storage_key;
        URL::URL url;
        Utf16String name;

        // AD-HOC: A shared worker uses the network state partition of the top-level site it was created under, and of
        //         whether its creator had a cross-site ancestor, so owners in different partitions never share one.
        Optional<Utf16String> top_level_site;
        bool has_cross_site_ancestor { false };

        bool operator==(SharedWorkerKey const&) const = default;
    };

    struct ParkedOwner {
        u64 renderer_namespace;
        Web::PageId page_id;
        Web::HTML::WorkerAgentOwnerToken token;
    };

    struct ParkedSharedWorker {
        SharedWorkerKey key;
        Vector<ParkedOwner> owners;
        Web::HTML::WorkerType type;
        Web::HTML::RequestCredentials credentials;
        bool extended_lifetime;
    };

    struct ParkedWorker {
        Web::HTML::WorkerAgentId agent_id;
        Web::HTML::AgentType agent_type;
        Web::HTML::EnvironmentId environment_id;
        CanonicalWorkerEnvironmentSettingsObject::Records environment;
        Web::HTML::EnvironmentId outside_settings_id;
        Vector<URL::Origin> permission_origins;
        Optional<ParkedSharedWorker> shared_worker;
        Vector<ParkedIndexedDBClient> indexed_db_clients;
        Vector<ParkedBlobURL> blob_urls;
        Optional<u64> controller;
        Vector<u64> cache_objects;
    };

    ErrorOr<Vector<ParkedWorker>> workers_of(WebContentClient const&) const;
    struct ReturnedWorker {
        NonnullRefPtr<WebWorkerClient> client;
        Optional<Web::ServiceWorker::ServiceWorkerDescriptor> controller;
    };
    ErrorOr<ReturnedWorker> take_back_worker(WebContentClient& host, ParkedWorker, IPC::ChannelEnd<WebWorkerClientEndpoint>);

    // A shared worker that is to run on a thread of its owner's process comes with the transport that thread is to use.
    struct StartedWorkerAgent {
        Web::HTML::WorkerAgentId agent_id { 0 };
        Optional<IPC::ChannelEnd<WebWorkerServerEndpoint>> worker_end;
        bool is_hosted_in_owner_process { false };
        // What that thread goes on from instead of running the script, for a worker that was away.
        Optional<Web::SavedWorkerToLoad> saved_worker {};
    };
    StartedWorkerAgent start_worker_agent(WebContentClient&, Web::PageId page_id, CanonicalEnvironmentSettingsObject const& outside_settings, Web::HTML::WorkerAgentStartRequest, Optional<Web::HTML::WorkerAgentId> id_of_worker_to_replace = {});

    void register_dedicated_worker(WebContentPage&, CanonicalEnvironmentSettingsObject const& outside_settings, Web::HTML::WorkerAgentStartRequest, IPC::ChannelEnd<WebWorkerClientEndpoint> end);
    void register_dedicated_worker(WebWorkerClient&, CanonicalWorkerEnvironmentSettingsObject const& outside_settings, Web::HTML::WorkerAgentStartRequest, IPC::ChannelEnd<WebWorkerClientEndpoint> end);

    // A service worker runs on a thread of a WebContent process of its own, which has no pages.
    struct ServiceWorkerAgent {
        Web::HTML::WorkerAgentId id { 0 };
        NonnullRefPtr<WebWorkerClient> client;
        Web::HTML::EnvironmentId environment_id;
    };
    ErrorOr<ServiceWorkerAgent> start_service_worker_agent(BrowsingSession&, URL::Origin, URL::URL script_url, Optional<URL::Origin> top_level_origin, bool has_cross_site_ancestor);
    void close_service_worker_agent(Web::HTML::WorkerAgentId);
    void update_site_compatibility_data(JsonValue const&);
    // A worker's navigator reports what its owner's page reports, so a changed spoofing choice or language list
    // reaches every live worker too.
    void update_user_agent(String const&);
    void update_navigator_compatibility_mode(Web::NavigatorCompatibilityMode);
    void update_preferred_languages(Vector<String> const&);
    void notify_compositor_process_reconnected(u64 compositor_generation);

    // Whether nothing but the page keeps the worker, so that the worker ends with it.
    bool is_page_the_only_owner_of_shared_worker(WebContentClient const&, Web::PageId, Web::HTML::WorkerAgentId) const;

    // A page that is away and is going to come back keeps its shared workers. If one of them ends meanwhile, the page is
    // forgotten, as it would have heard of that.
    bool owns_shared_worker(WebContentPage const&) const;
    void keep_as_owner_while_away(WebContentPage const&, SavedPage const&);
    void forget_owner_that_is_away(SavedPage const&);
    u64 size_of_files_of_shared_workers() const;

    // Whether a shared worker that was asked to save itself, as all of its owners are away, goes on nevertheless. It stands
    // still until it knows.
    using AnswerToSavedWorker = IPC::Reply<bool, Vector<Web::OutsidePort>>;
    void shared_worker_was_saved(Web::HTML::WorkerAgentId, Web::WorkerSavingResult, AnswerToSavedWorker);

    // As PageKeeper::database_was_replaced(), for the workers that are away.
    void service_worker_claimed_clients(BrowsingSession const&, EventsWhileAway::ServiceWorkerClaimedClients const&);
    void database_was_replaced(u64 session_id, String const& storage_key, Optional<Utf16String> const& name);

    void take_shared_workers_of_earlier_runs(SavedPageStore&, BrowsingSession&);
    void forget_shared_workers_with_session_cookies();
    // Saves those that only pages own that are away. Lets go of the function once all are done, or when they are given up.
    void leave_shared_workers_to_next_run(AK::Duration time_left, Function<void()> on_done);

    void close_worker_agent(WebContentClient&, Web::HTML::WorkerAgentId, Web::HTML::WorkerAgentOwnerToken);

    void remove_web_content_owner(WebContentClient&);
    void remove_web_content_page_owner(WebContentClient&, Web::PageId);

    // The agent behind the source connection has delivered the message to its own channels. Every other agent gets it
    // over its own connection, wherever it runs.
    void post_broadcast_channel_message(Web::HTML::PostedBroadcastChannelMessage, CanonicalEnvironmentSettingsObject const& source_settings, IPC::ConnectionBase const& source_connection, IsPrivate);
    // Of the workers in the process of the client, and of those in them.
    Vector<String> storage_keys_that_workers_share_with_others(WebContentClient const&) const;
    // What a page missed while it was in a file, for those of its dedicated workers that would have heard of it.
    void send_missed_message_to_dedicated_workers_of(WebContentPage const&, Web::HTML::BroadcastChannelMessage const&);
    void for_each_request_server_site_bindings(Function<IterationDecision(RequestServerSiteBindings&)> const&);
    WebContentClient* host_of_request_server_client(int client_id) const;
    ErrorOr<void> simulate_request_server_connection_loss_for_testing(WebContentClient&, Web::PageId page_id);

    // Those of a private session that is over, whose workers only their extended lifetime keeps, are not to meet the next
    // one's documents.
    void remove_private_workers_without_owners();

    // A process goes on without pages for as long as it runs a shared worker, as the worker's owners can be anywhere.
    bool hosts_shared_worker(WebContentClient const&) const;
    bool hosts_service_worker(WebContentClient const&) const;
    // Whether the worker's process runs nothing but the worker, so that it can stand in for the worker.
    bool runs_alone_in_its_host(WebWorkerClient const&) const;

    size_t client_count() const { return m_agents.size(); }

    void set_extended_lifetime_shared_worker_timeout_for_testing(AK::Duration timeout) { m_extended_lifetime_shared_worker_timeout = timeout; }

    void update_permission_snapshot(PermissionManager const&);
    void for_each_client(Function<IterationDecision(WebWorkerClient&)> const&) const;
    void for_each_agent_environment(Function<void(WebWorkerClient&, CanonicalWorkerEnvironmentSettingsObject const&, BrowsingSession const*, Web::HTML::AgentType)> const&) const;

private:
    friend class WebWorkerClient;

    WorkerAgentManager() = default;

    struct Owner {
        WeakPtr<WebContentClient> client;
        Web::PageId page_id { 0 };
        Web::HTML::WorkerAgentOwnerToken token { 0 };
        // Whether its page came from a file, and knows the worker from before.
        bool is_page_that_came_back { false };
    };

    struct DedicatedWorkerOwner {
        IsPrivate is_private { IsPrivate::No };
        WebContentClient& process;
        WebLockClient& lock_owner;
        RequestServerSiteBindings const& request_server_site_bindings;
        bool may_read_local_files { false };
    };
    void register_dedicated_worker(DedicatedWorkerOwner const&, CanonicalEnvironmentSettingsObject const& outside_settings, Web::HTML::WorkerAgentStartRequest, IPC::ChannelEnd<WebWorkerClientEndpoint> end);

    static bool owner_process_may_host_shared_worker(Owner const&, CanonicalEnvironmentSettingsObject const& outside_settings);
    bool has_reached_worker_limit(IsPrivate, CanonicalEnvironmentSettingsObject const& outside_settings) const;
    bool has_reached_worker_limit(IsPrivate, Optional<URL::Origin> const& top_level_origin) const;
    ErrorOr<NonnullRefPtr<WebWorkerClient>> create_worker_client(IPC::ChannelEnd<WebWorkerClientEndpoint> const&, Web::HTML::WorkerAgentId, Web::HTML::AgentType, WebContentClient& host, Function<void(RequestServerSiteBindings&)> const& bind_sites);
    static NonnullOwnPtr<CanonicalWorkerEnvironmentSettingsObject> set_up_a_worker_environment_settings_object(Web::HTML::WorkerAgentStartRequest const&, CanonicalEnvironmentSettingsObject const& outside_settings);
    static void set_up_worker(WebWorkerClient&, Web::HTML::WorkerAgentStartRequest&, CanonicalEnvironmentSettingsObject const& outside_settings, bool owner_may_read_local_files);
    static void start_worker(WebWorkerClient&, Web::HTML::WorkerAgentStartRequest const&, Web::HTML::TransferDataEncoder outside_port, Web::HTML::SerializedEnvironmentSettingsObject const& outside_settings, bool has_process_to_itself, Web::HighResolutionTime::DOMHighResTimeStamp unsafe_worker_creation_time, Optional<Web::HTML::WorkerScriptResponse>);

    void notify_worker_script_load_failure(Owner const&);
    void notify_worker_content_security_policy_violation(Owner const&, u64 policy_index, String const& effective_directive, URL::URL const& resource);
    void notify_worker_close(Owner const&);
    void notify_worker_death(Owner const&);

    struct WorkerAgent;
    void run_a_shared_worker(BrowsingSession&, WorkerAgent&, Web::HTML::WorkerAgentStartRequest, Web::HTML::SerializedEnvironmentSettingsObject outside_settings, bool has_process_to_itself);
    void process_shared_worker_script_response(Web::HTML::WorkerAgentId, NonnullRefPtr<Web::Fetch::Infrastructure::Response const>, Optional<Web::HTML::WorkerScriptBody> body_bytes);
    void run_a_shared_worker_from_a_main_script_response(WorkerAgent&, Web::HTML::WorkerScriptResponse);
    // None if the worker that was loaded from its file is not to go on. Nothing of it has run yet.
    Optional<Vector<Web::OutsidePort>> take_ports_of_loaded_worker(Web::HTML::WorkerAgentId);
    void worker_did_finish_loading_script(Web::HTML::WorkerAgentId);
    void worker_did_fail_loading_script(Web::HTML::WorkerAgentId);
    void worker_did_report_outside_settings_content_security_policy_violation(Web::HTML::WorkerAgentId, u64 policy_index, String effective_directive, URL::URL resource);
    void worker_did_close(Web::HTML::WorkerAgentId);
    void shared_worker_did_close(Web::HTML::WorkerAgentId);
    void worker_did_die(Web::HTML::WorkerAgentId);
    void worker_thread_did_exit(WebWorkerClient&);

    enum class AgentRemovalCause {
        OwnerSetEmptied,
        ExtendedLifetimeEnded,
        AgentTerminated,
    };
    void remove_agent(Web::HTML::WorkerAgentId, AgentRemovalCause);
    void remove_owner(Web::HTML::WorkerAgentId, Owner const& identity);

    struct SharedWorkerConnection {
        Web::HTML::TransferDataEncoder outside_port;
        Web::HTML::SerializedEnvironmentSettingsObject outside_settings;
    };

    struct PendingStart {
        Web::HTML::WorkerAgentStartRequest start_request;
        Web::HTML::SerializedEnvironmentSettingsObject outside_settings;
        bool has_process_to_itself { false };
        Web::HighResolutionTime::DOMHighResTimeStamp unsafe_worker_creation_time { 0 };
        Vector<SharedWorkerConnection> waiting_connections {};
    };

    struct WorkerBeingSaved {
        SavedFile file;
        NonnullOwnPtr<SavedPageReceiver> receiver;
        // Whether something happened to the worker that its file may not have.
        bool is_outdated { false };
        Vector<SavedPage::OfSite> channels_with_messages {};
        // The file is whole once the worker says so, and once all that it wrote is on the disk.
        Optional<Web::WorkerSavingResult> result {};
        Optional<ErrorOr<u64>> size_of_file {};
        Optional<AnswerToSavedWorker> answer {};
    };

    // A shared worker that is in a file, as all of its owners are away.
    struct WorkerThatIsAway : public RefCounted<WorkerThatIsAway> {
        WorkerThatIsAway(SharedWorkerKey key, SavedSharedWorker saved)
            : key(move(key))
            , saved(move(saved))
        {
        }

        SharedWorkerKey key;
        SavedSharedWorker saved {};
        Vector<NonnullRefPtr<SavedPage const>> owners;
        OwnPtr<ParkedPorts> ports {};
        // Whether a later run has the worker as well.
        bool may_outlive_the_run { false };
        // Whether that run finds it as it is now.
        bool has_record { false };
        // Whether something happened while it was loaded that a worker in a file can't be told of.
        bool missed_something { false };
        // Whether a process that loaded it ended before it could go on. The next one has nothing else in it, and there is no
        // third one.
        bool has_ended_a_process { false };
    };

    // A page that asked for a worker that is not loaded yet.
    struct OwnerThatWaits {
        Owner owner;
        Web::HTML::WorkerAgentStartRequest request;
        Web::HTML::SerializedEnvironmentSettingsObject outside_settings;
        BlobURLHandle script_blob_url;
    };

    struct WorkerAgent {
        Web::HTML::WorkerAgentId id { 0 };
        NonnullRefPtr<WebWorkerClient> client;
        Web::HTML::WorkerType worker_type { Web::HTML::WorkerType::Classic };
        Web::HTML::RequestCredentials credentials { Web::HTML::RequestCredentials::SameOrigin };
        bool extended_lifetime { false };
        RefPtr<Core::Timer> extended_lifetime_timer;
        bool closing { false };
        SharedWorkerKey shared_worker_key;
        Vector<Owner> owners;
        Vector<NonnullRefPtr<SavedPage const>> owners_that_are_away {};
        RefPtr<SharedWorkerScriptFetch> script_fetch;
        Optional<PendingStart> pending_start;
        // The owner that started the worker, whose outside settings are the client of the worker's script fetch, until
        // that fetch completes or the owner goes away.
        Optional<Owner> outside_settings_owner;
        // Whether the worker was away since it was started, so that its owner set lacks those owners that still are.
        bool was_away { false };
        bool is_loading_its_state { false };
        // What is loaded, for as long as the worker could still be put back. Or what is saved, while the worker stands still.
        RefPtr<WorkerThatIsAway> worker_in_file {};
        Optional<AnswerToSavedWorker> answer_once_all_are_at_rest {};
        bool is_too_late_for_next_run { false };
        Vector<OwnerThatWaits> owners_that_wait {};
        Vector<EventsWhileAway::ServiceWorkerClaimedClients> claims_while_away {};
        RefPtr<Core::Timer> timer_to_save {};
        AK::Duration time_until_next_try_to_save {};
        Optional<WorkerBeingSaved> being_saved {};
    };

    // Saves the worker in a while if none but pages that are away own it.
    void save_in_a_while(WorkerAgent&);
    bool may_go_away(WorkerAgent const&) const;
    static bool has_what_no_file_has(WorkerAgent const&);
    void save_shared_worker(WorkerAgent&);
    void answer_saved_worker_once_complete(Web::HTML::WorkerAgentId);
    void note_broadcast_message_for_workers_that_are_away(Web::HTML::BroadcastChannelMessage const&, IPC::ConnectionBase const& source);
    RefPtr<WorkerThatIsAway> find_worker_that_is_away(SharedWorkerKey const&);
    void forget_worker_that_is_away(WorkerThatIsAway const&, StringView why);
    ErrorOr<Web::SavedWorkerToLoad> bring_back(WorkerThatIsAway&);
    void keep_for_later_runs(WorkerThatIsAway&);
    void remove_file_of(WorkerThatIsAway const&);
    Optional<Vector<ByteString>> files_of_all_shared_workers_of(SavedPage const&) const;
    void have_workers_at_rest_go_away();
    bool is_still_to_come_to_rest(WorkerAgent const&) const;

    static bool has_no_owner(WorkerAgent const&);
    static PageKeeper* page_keeper_of(Owner const&);
    void page_that_came_back_lost_its_worker(Owner const&);
    static void forget_pages_that_are_away(WorkerAgent const&, StringView why);
    static void wait_until_state_is_loaded(WorkerAgent&, Owner, Web::HTML::WorkerAgentStartRequest, Web::HTML::SerializedEnvironmentSettingsObject outside_settings);
    // Returns false if the worker is not to be loaded once more.
    bool put_back_worker_whose_process_ended(WorkerAgent&);
    void state_of_worker_was_not_loaded(WorkerAgent&);
    void start_worker_again_for_owners_that_wait(Web::HTML::WorkerAgentId);
    static bool is_same_owner(Owner const&, Owner const& identity);
    static void forget_removed_outside_settings_owner(WorkerAgent&);

    bool waits_with_its_page(WebWorkerClient const&) const;
    void for_each_client_with_inside_settings(Function<IterationDecision(WebWorkerClient&, CanonicalWorkerEnvironmentSettingsObject const&)> const&);

    // A worker counts toward the workers of its top-level site until its thread closes its connection as it ends, also
    // once its agent is gone.
    Vector<NonnullRefPtr<WebWorkerClient>> m_clients;

    Web::HTML::WorkerAgentId m_next_agent_id { 0 };
    HashMap<Web::HTML::WorkerAgentId, WorkerAgent> m_agents;
    HashMap<SharedWorkerKey, Web::HTML::WorkerAgentId> m_shared_workers;
    Vector<NonnullRefPtr<WorkerThatIsAway>> m_shared_workers_that_are_away;
    Function<void()> m_on_left_to_next_run;
    RefPtr<Core::Timer> m_timer_to_leave_without_the_rest;

    // https://html.spec.whatwg.org/multipage/workers.html#extended-lifetime-shared-worker-timeout
    AK::Duration m_extended_lifetime_shared_worker_timeout { AK::Duration::from_seconds(30) };
};

}

namespace AK {

template<>
struct Traits<WebView::WorkerAgentManager::SharedWorkerKey> : public DefaultTraits<WebView::WorkerAgentManager::SharedWorkerKey> {
    static unsigned hash(WebView::WorkerAgentManager::SharedWorkerKey const& key)
    {
        auto hash = pair_int_hash(pair_int_hash(pair_int_hash(Traits<Web::StorageAPI::StorageKey>::hash(key.storage_key), Traits<URL::URL>::hash(key.url)), key.name.hash()), u64_hash(key.session_id));
        if (key.top_level_site.has_value())
            hash = pair_int_hash(hash, key.top_level_site->hash());
        return pair_int_hash(hash, static_cast<unsigned>(key.has_cross_site_ancestor));
    }
};

}
