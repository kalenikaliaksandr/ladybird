/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AllOf.h>
#include <AK/AnyOf.h>
#include <AK/ScopeGuard.h>
#include <LibCore/EventLoop.h>
#include <LibCore/Timer.h>
#include <LibFetch/Fetch/Infrastructure/HTTP/Requests.h>
#include <LibFetch/Fetch/Infrastructure/HTTP/Responses.h>
#include <LibFetch/HTML/Scripting/RemoteEnvironmentSettings.h>
#include <LibFetch/HTML/WorkerScriptRequests.h>
#include <LibHTTP/Cache/Utilities.h>
#include <LibIPC/File.h>
#include <LibURL/ExtensionScheme.h>
#include <LibURL/Parser.h>
#include <LibWebCommon/Fetch/Infrastructure/HTTP/Statuses.h>
#include <LibWebCommon/Fetch/Infrastructure/URL.h>
#include <LibWebCommon/HighResolutionTime/Clocks.h>
#include <LibWebCommon/SecureContexts/AbstractOperations.h>
#include <LibWebView/Application.h>
#include <LibWebView/BlobURLStore.h>
#include <LibWebView/BrowsingSession.h>
#include <LibWebView/CanonicalEnvironmentSettingsObject.h>
#include <LibWebView/CanonicalNavigable.h>
#include <LibWebView/CookieJar.h>
#include <LibWebView/HelperProcess.h>
#include <LibWebView/IndexedDBRegistry.h>
#include <LibWebView/PageKeeper.h>
#include <LibWebView/PermissionManager.h>
#include <LibWebView/RequestServerManager.h>
#include <LibWebView/SavedPages.h>
#include <LibWebView/ServiceWorkerRegistry.h>
#include <LibWebView/Utilities.h>
#include <LibWebView/ViewImplementation.h>
#include <LibWebView/WebContentClient.h>
#include <LibWebView/WebContentPage.h>
#include <LibWebView/WebLockRegistry.h>
#include <LibWebView/WebWorkerClient.h>
#include <LibWebView/WorkerAgentManager.h>

namespace WebView {

WorkerAgentManager& WorkerAgentManager::the()
{
    static auto& manager = *new WorkerAgentManager;
    return manager;
}

ErrorOr<Vector<WorkerAgentManager::ParkedWorker>> WorkerAgentManager::workers_of(WebContentClient const& host) const
{
    Vector<ParkedWorker> workers;
    auto& session = host.session();
    for (auto const& client : m_clients) {
        if (client->host() != &host)
            continue;
        auto* settings = client->inside_settings();
        if (!settings || !settings->execution_ready_flag() || !settings->outside_settings_id().has_value())
            return Error::from_string_literal("WorkerNotReady");
        Optional<ParkedSharedWorker> shared;
        if (client->agent_type() == Web::HTML::AgentType::SharedWorker) {
            auto agent = m_agents.get(client->agent_id());
            if (!agent.has_value() || agent->client != client || agent->closing || agent->pending_start.has_value() || agent->script_fetch || agent->owners.is_empty())
                return Error::from_string_literal("SharedWorkerNotReady");
            Vector<ParkedOwner> owners;
            for (auto const& owner : agent->owners) {
                if (!owner.client || !owner.client->cross_process_id_namespace().has_value())
                    return Error::from_string_literal("WorkerOwnerGone");
                owners.append({ *owner.client->cross_process_id_namespace(), owner.page_id, owner.token });
            }
            shared = ParkedSharedWorker { agent->shared_worker_key, move(owners), agent->worker_type, agent->credentials, agent->extended_lifetime };
        } else if (client->agent_type() != Web::HTML::AgentType::DedicatedWorker) {
            return Error::from_string_literal("UnsupportedWorkerAgent");
        }

        auto url = settings->creation_url();
        if (!url.has_value())
            return Error::from_string_literal("WorkerCreationURLMissing");
        auto state = session.service_worker_registry->client_state(settings->id());
        workers.append(ParkedWorker {
            .agent_id = client->agent_id(),
            .agent_type = client->agent_type(),
            .environment_id = settings->id(),
            .environment = {
                .origin = settings->origin(),
                .creation_url = url.release_value(),
                .top_level_origin = settings->top_level_origin(),
                .has_cross_site_ancestor = settings->has_cross_site_ancestor(),
                .is_secure_context = settings->is_secure_context(),
                .is_part_of_the_browser = settings->is_part_of_the_browser(),
                .prohibits_mixed_security_contexts = settings->prohibits_mixed_security_contexts(),
                .site_for_cookies = settings->site_for_cookies(),
            },
            .outside_settings_id = *settings->outside_settings_id(),
            .permission_origins = client->permission_origins(),
            .shared_worker = move(shared),
            .indexed_db_clients = TRY(IndexedDBRegistry::the().clients_of(*client)),
            .blob_urls = session.blob_url_store->entries_added_by(WeakPtr<WebWorkerClient> { *client }),
            .controller = state.controller,
            .cache_objects = move(state.cache_objects),
        });
    }
    return workers;
}

ErrorOr<WorkerAgentManager::ReturnedWorker> WorkerAgentManager::take_back_worker(WebContentClient& host, ParkedWorker saved, IPC::ChannelEnd<WebWorkerClientEndpoint> end)
{
    auto& session = host.session();
    auto const& environment = saved.environment;
    if (saved.environment_id.is_empty() || saved.outside_settings_id.is_empty() || saved.environment_id == saved.outside_settings_id || CanonicalEnvironmentSettingsObject::id_is_in_use(saved.environment_id))
        return Error::from_string_literal("InvalidWorkerEnvironment");
    if (has_reached_worker_limit(host.is_private(), environment.top_level_origin))
        return Error::from_string_literal("WorkerLimit");
    for (auto const& origin : saved.permission_origins) {
        if (origin.is_opaque() || !environment.top_level_origin.has_value() || !origin.is_same_origin(*environment.top_level_origin))
            return Error::from_string_literal("WorkerPermissionOriginMismatch");
    }

    Vector<Owner> owners;
    auto* creator = &host;
    if (saved.agent_type == Web::HTML::AgentType::SharedWorker && saved.shared_worker.has_value()) {
        auto& shared = *saved.shared_worker;
        shared.key.session_id = session.id();
        if (!saved.agent_id || saved.agent_id == NumericLimits<u64>::max() || m_shared_workers.contains(shared.key) || m_agents.contains(saved.agent_id)
            || any_of(m_clients, [&](auto const& client) { return client->agent_id() == saved.agent_id; }))
            return Error::from_string_literal("InvalidSharedWorkerId");
        for (auto const& owner : shared.owners) {
            WebContentClient* renderer = nullptr;
            WebContentClient::for_each_client([&](WebContentClient& candidate) {
                if (candidate.cross_process_id_namespace() == owner.renderer_namespace && &candidate.session() == &session && candidate.page(owner.page_id)) {
                    renderer = &candidate;
                    return IterationDecision::Break;
                }
                return IterationDecision::Continue;
            });
            if (!renderer)
                return Error::from_string_literal("WorkerOwnerGone");
            Owner identity { *renderer, owner.page_id, owner.token };
            if (any_of(owners, [&](auto const& other) { return is_same_owner(other, identity); }))
                return Error::from_string_literal("DuplicateWorkerOwner");
            owners.append(move(identity));
        }
        if (owners.is_empty())
            return Error::from_string_literal("WorkerOwnerGone");
        creator = owners.first().client.ptr();
    } else if (saved.agent_type != Web::HTML::AgentType::DedicatedWorker || saved.agent_id || saved.shared_worker.has_value()) {
        return Error::from_string_literal("InvalidWorkerAgent");
    }

    auto outside = creator->hosted_environment(saved.outside_settings_id);
    auto const* sites = &creator->request_server_site_bindings();
    if (!outside.has_value() && !saved.shared_worker.has_value()) {
        for (auto& client : m_clients) {
            if (client->host() == &host && client->inside_settings() && client->inside_settings()->id() == saved.outside_settings_id) {
                outside = *client->inside_settings();
                sites = &client->request_server_site_bindings();
                break;
            }
        }
    }
    if (!outside.has_value() || outside->top_level_origin() != environment.top_level_origin || outside->is_secure_context() != environment.is_secure_context
        || outside->is_part_of_the_browser() != environment.is_part_of_the_browser || (!environment.origin.is_opaque() && !environment.origin.is_same_origin(outside->origin())))
        return Error::from_string_literal("WorkerOutsideSettingsMismatch");
    if (saved.shared_worker.has_value()) {
        auto const& key = saved.shared_worker->key;
        if (key.storage_key != obtain_a_storage_key_for_non_storage_purposes(*outside) || key.top_level_site != network_isolation_top_level_site(*outside)
            || key.has_cross_site_ancestor != outside->has_cross_site_ancestor())
            return Error::from_string_literal("SharedWorkerPartitionMismatch");
    }

    auto settings = make<CanonicalWorkerEnvironmentSettingsObject>(move(saved.environment), move(saved.environment_id));
    settings->set_outside_settings_id(move(saved.outside_settings_id));
    settings->set_execution_ready_flag(true);
    auto may_read_local_files = settings->origin().is_file_origin() && creator->may_read_local_files();
    auto client = TRY(end.connect<WebWorkerClient>(session, saved.agent_id, saved.agent_type));
    client->set_host(host);
    client->set_inside_settings(move(settings), may_read_local_files);
    client->set_permission_origins({}, move(saved.permission_origins));
    client->request_server_site_bindings().bind_sites_of(*sites);

    auto& inside = *client->inside_settings();
    for (auto const& database : saved.indexed_db_clients) {
        auto key = obtain_a_storage_key(inside);
        if (!key.has_value() || key->to_string() != database.storage_key)
            return Error::from_string_literal("WorkerStorageKeyMismatch");
        TRY(IndexedDBRegistry::the().connect_again(session, database, *client));
    }
    for (auto& blob : saved.blob_urls) {
        if (!blob.entry.origin.is_same_origin(inside.origin()) || (blob.added_by_local_file_content == AddedByLocalFileContent::Yes && !may_read_local_files))
            return Error::from_string_literal("WorkerBlobOriginMismatch");
        TRY(session.blob_url_store->put_back(move(blob), WeakPtr<WebWorkerClient> { *client }));
    }
    auto controller = TRY(session.service_worker_registry->take_back_client(inside, saved.controller, saved.cache_objects));
    if (saved.shared_worker.has_value()) {
        auto& shared = *saved.shared_worker;
        m_next_agent_id = max(m_next_agent_id, saved.agent_id);
        m_shared_workers.set(shared.key, saved.agent_id);
        WorkerAgent agent {
            .id = saved.agent_id,
            .client = client,
            .worker_type = shared.type,
            .credentials = shared.credentials,
            .extended_lifetime = shared.extended_lifetime,
            .extended_lifetime_timer = {},
            .shared_worker_key = move(shared.key),
            .owners = move(owners),
            .script_fetch = {},
            .pending_start = {},
            .outside_settings_owner = {},
        };
        m_agents.set(saved.agent_id, move(agent));
    }
    m_clients.append(client);
    host.did_change_activity();
    return ReturnedWorker { move(client), move(controller) };
}

// https://html.spec.whatwg.org/multipage/workers.html#dom-sharedworker
// NB: The owner names outside settings, an environment its page hosts, and the request carries the settings that the
//     Hub built from its records of them.
WorkerAgentManager::StartedWorkerAgent WorkerAgentManager::start_worker_agent(WebContentClient& owner_client, Web::PageId page_id, CanonicalEnvironmentSettingsObject const& outside_settings, Web::HTML::WorkerAgentStartRequest request, Optional<Web::HTML::WorkerAgentId> id_of_worker_to_replace)
{
    auto owner = Owner {
        .client = owner_client,
        .page_id = page_id,
        .token = request.owner_token,
    };
    auto is_private = owner_client.is_private();

    // NB: The process of a dedicated worker's owner starts it, and only registers it here.
    if (request.agent_type != Web::HTML::AgentType::SharedWorker)
        return {};

    // 8. Let callerIsSecureContext be true if outsideSettings is a secure context; otherwise, false.
    auto caller_is_secure_context = outside_settings.is_secure_context();

    // 9. Let outsideStorageKey be the result of running obtain a storage key for non-storage purposes given
    //    outsideSettings.
    auto outside_storage_key = obtain_a_storage_key_for_non_storage_purposes(outside_settings);

    // 11. Enqueue the following steps to the shared worker manager:

    // 11.1. Let workerGlobalScope be null.
    WorkerAgent* worker_global_scope = nullptr;

    // 11.2. For each scope in the list of all SharedWorkerGlobalScope objects:
    //       1. If all of the following are true:
    //          - scope's constructor storage key equals outsideStorageKey;
    //          - scope's closing flag is false;
    //          - scope's constructor URL equals urlRecord; and
    //          - scope's name equals options["name"],
    //          then:
    //          1. Set workerGlobalScope to scope.
    //          2. Break.
    SharedWorkerKey key {
        .session_id = owner_client.session().id(),
        .storage_key = move(outside_storage_key),
        .url = request.url,
        .name = Utf16String::from_utf8(request.name),
        .top_level_site = network_isolation_top_level_site(outside_settings),
        .has_cross_site_ancestor = outside_settings.has_cross_site_ancestor(),
    };
    auto is_known_owner_among = [&](Vector<NonnullRefPtr<SavedPage const>> const& owners_that_are_away) {
        // NB: A page can be back for some time when its worker has to start again.
        if (id_of_worker_to_replace.has_value())
            return true;
        auto* page = owner_client.page(page_id);
        auto view = page ? page->traversable().view() : Optional<ViewImplementation&> {};
        auto returning_page = view.has_value() ? view->page_keeper().returning_page() : RefPtr<SavedPage const> {};
        return any_of(owners_that_are_away, [&](auto const& away) { return away.ptr() == returning_page.ptr(); });
    };
    if (auto agent_id = m_shared_workers.get(key); agent_id.has_value()) {
        if (auto agent = m_agents.find(*agent_id); agent != m_agents.end() && !agent->value.closing)
            worker_global_scope = &agent->value;
        else
            m_shared_workers.remove(key);
    }

    // 11.3. If workerGlobalScope is not null, but the user agent has been configured to disallow communication between
    //       the worker represented by the workerGlobalScope and the scripts whose settings object is outsideSettings,
    //       then set workerGlobalScope to null.
    // NB: The key holds what keeps a worker and an owner apart, so step 11.2 does not find such a worker.

    // 11.4. If workerGlobalScope is not null, and any of the following are true:
    //       - workerGlobalScope's type is not equal to options["type"];
    //       - workerGlobalScope's credentials is not equal to options["credentials"]; or
    //       - workerGlobalScope's extended lifetime is not equal to options["extendedLifetime"],
    //       then:
    if (worker_global_scope
        && (worker_global_scope->worker_type != request.type
            || worker_global_scope->credentials != request.credentials
            || worker_global_scope->extended_lifetime != request.extended_lifetime)) {
        // 1. Queue a global task on the DOM manipulation task source given worker's relevant global object to fire an
        //    event named error at worker.
        // NB: The owner queues the task when it gets no agent back.

        // 2. Abort these steps.
        return {};
    }

    // 11.5. If workerGlobalScope is not null:
    if (worker_global_scope) {
        // 1. Let insideSettings be workerGlobalScope's relevant settings object.
        auto const& inside_settings = *worker_global_scope->client->inside_settings();

        // 2. Let workerIsSecureContext be true if insideSettings is a secure context; otherwise, false.
        auto worker_is_secure_context = inside_settings.is_secure_context();

        // 3. If workerIsSecureContext is not callerIsSecureContext:
        if (worker_is_secure_context != caller_is_secure_context) {
            // 1. Queue a global task on the DOM manipulation task source given worker's relevant global object to fire
            //    an event named error at worker.
            // NB: The owner queues the task when it gets no agent back.

            // 2. Abort these steps.
            return {};
        }

        // NB: The port of a SharedWorker of a saved page is entangled already, and its worker has had the connect event. What
        //     the page brings the state of may not run already, as the page would find it further than it left it.
        // NB: The page is connected already, and the worker still has it in its owner set.
        if (request.of_saved_page == Web::HTML::SharedWorkerOfSavedPage::WentOnWithoutPage) {
            if (!is_known_owner_among(worker_global_scope->owners_that_are_away))
                return {};
            auto serialized_outside_settings = outside_settings.serialize(request.outside_settings);
            if (worker_global_scope->was_away)
                worker_global_scope->client->async_add_owner_of_saved_shared_worker(serialized_outside_settings);
            worker_global_scope->owners.append(owner);
            worker_global_scope->owners.last().is_page_that_came_back = true;
            if (worker_global_scope->is_loading_its_state)
                wait_until_state_is_loaded(*worker_global_scope, owner, move(request), move(serialized_outside_settings));
            if (worker_global_scope->being_saved.has_value())
                answer_saved_worker_once_complete(worker_global_scope->id);
            return { worker_global_scope->id, {}, worker_global_scope->client->host() == &owner_client };
        }
        if (request.of_saved_page != Web::HTML::SharedWorkerOfSavedPage::No) {
            if (request.of_saved_page == Web::HTML::SharedWorkerOfSavedPage::BringsState || worker_global_scope->client->host() != &owner_client)
                return {};
            worker_global_scope->client->async_add_owner_of_saved_shared_worker(outside_settings.serialize(request.outside_settings));
            worker_global_scope->owners.append(owner);
            worker_global_scope->owners.last().is_page_that_came_back = true;
            return { worker_global_scope->id, {}, true };
        }

        // 4. Associate worker with workerGlobalScope.
        // 5. Let insidePort be a new MessagePort in insideSettings's realm.
        // 6. Entangle outsidePort and insidePort.
        // 7. Queue a global task on the DOM manipulation task source given workerGlobalScope to fire an event named
        //    connect at workerGlobalScope, using MessageEvent, with the data attribute initialized to the empty string,
        //    the ports attribute initialized to a new frozen array containing only insidePort, and the source attribute
        //    initialized to insidePort.
        // NB: The worker's process does this, and appends to its own owner set.
        auto serialized_outside_settings = outside_settings.serialize(request.outside_settings);
        if (worker_global_scope->is_loading_its_state)
            wait_until_state_is_loaded(*worker_global_scope, owner, move(request), move(serialized_outside_settings));
        else if (auto& pending_start = worker_global_scope->pending_start; pending_start.has_value())
            pending_start->waiting_connections.append({ .outside_port = move(request.outside_port), .outside_settings = move(serialized_outside_settings) });
        else
            worker_global_scope->client->async_connect_shared_worker(move(request.outside_port), move(serialized_outside_settings));

        // 8. Append the relevant owner to add given outsideSettings to workerGlobalScope's owner set.
        worker_global_scope->owners.append(owner);
        if (worker_global_scope->being_saved.has_value()) {
            worker_global_scope->being_saved->is_outdated = true;
            answer_saved_worker_once_complete(worker_global_scope->id);
        }
        worker_global_scope->extended_lifetime_timer = nullptr;

        return { worker_global_scope->id, {}, worker_global_scope->client->host() == &owner_client };
    }

    // NB: A worker that is away is one of the SharedWorkerGlobalScope objects as well, for which steps 11.4 and 11.5 are the
    //     same.
    auto worker_that_is_away = find_worker_that_is_away(key);
    if (worker_that_is_away
        && (worker_that_is_away->saved.type != request.type
            || worker_that_is_away->saved.credentials != request.credentials
            || worker_that_is_away->saved.extended_lifetime != request.extended_lifetime
            || worker_that_is_away->saved.is_secure_context != caller_is_secure_context))
        return {};

    if (m_next_agent_id == NumericLimits<u64>::max() || has_reached_worker_limit(is_private, outside_settings))
        return {};

    auto may_start = [&] {
        switch (request.of_saved_page) {
        case Web::HTML::SharedWorkerOfSavedPage::No:
            return true;
        case Web::HTML::SharedWorkerOfSavedPage::BringsState:
            // NB: The state is in the process of the page.
            return !worker_that_is_away && owner_process_may_host_shared_worker(owner, outside_settings);
        case Web::HTML::SharedWorkerOfSavedPage::JoinsOtherOfPage:
            return false;
        case Web::HTML::SharedWorkerOfSavedPage::WentOnWithoutPage:
            return worker_that_is_away && is_known_owner_among(worker_that_is_away->owners);
        }
        VERIFY_NOT_REACHED();
    }();
    if (!may_start)
        return {};

    Optional<Web::SavedWorkerToLoad> saved_worker;
    if (worker_that_is_away) {
        auto worker_or_error = bring_back(*worker_that_is_away);
        if (worker_or_error.is_error()) {
            forget_worker_that_is_away(*worker_that_is_away, worker_or_error.error().string_literal());
            if (request.of_saved_page != Web::HTML::SharedWorkerOfSavedPage::No)
                return {};
            worker_that_is_away = nullptr;
        } else {
            saved_worker = worker_or_error.release_value();
        }
    }
    auto goes_on_from_saved_state = request.of_saved_page == Web::HTML::SharedWorkerOfSavedPage::BringsState || saved_worker.has_value();

    // 11.6. Otherwise, in parallel, run a worker given worker, urlRecord, outsideSettings, outsidePort, and options.
    // AD-HOC: A shared worker's thread is in the process of the owner that starts it, if that process may host it, and
    //         otherwise in a process of its own.
    auto agent_id = id_of_worker_to_replace.has_value() ? *id_of_worker_to_replace : ++m_next_agent_id;
    auto const owner_process_may_host_it = owner_process_may_host_shared_worker(owner, outside_settings);
    RefPtr<WebContentClient> host;
    if (owner_process_may_host_it && !(worker_that_is_away && worker_that_is_away->has_ended_a_process))
        host = owner_client;
    bool const host_has_only_this_worker = !host;
    Optional<IPC::ChannelEnd<WebWorkerServerEndpoint>> worker_end;
    auto client_or_error = [&]() -> ErrorOr<NonnullRefPtr<WebWorkerClient>> {
        auto channel = TRY((IPC::create_channel<WebWorkerClientEndpoint, WebWorkerServerEndpoint>()));
        if (host_has_only_this_worker) {
            host = TRY(Application::the().launch_web_content_process_without_page(owner_client.session()));
            host->async_start_worker_thread(move(channel.second), request.agent_type, agent_id, exchange(saved_worker, {}));
        } else {
            worker_end = move(channel.second);
        }
        return create_worker_client(channel.first, agent_id, request.agent_type, *host, [&](RequestServerSiteBindings& bindings) {
            bindings.bind_sites_of(owner_client.request_server_site_bindings());
        });
    }();
    // A worker the system cannot give a thread fails to load, as one whose script cannot be fetched does.
    if (client_or_error.is_error()) {
        dbgln("Unable to start a worker: {}", client_or_error.error());
        if (host_has_only_this_worker && host)
            host->close_server_if_unused();
        if (worker_that_is_away)
            forget_worker_that_is_away(*worker_that_is_away, "its process does not start"sv);
        return {};
    }
    auto client = client_or_error.release_value();

    Vector<Owner> owners;
    owners.append(owner);

    WorkerAgent agent {
        .id = agent_id,
        .client = client,
        .worker_type = request.type,
        .credentials = request.credentials,
        .extended_lifetime = request.extended_lifetime,
        .extended_lifetime_timer = {},
        .shared_worker_key = move(key),
        .owners = move(owners),
        .script_fetch = {},
        .pending_start = {},
        .outside_settings_owner = owner,
    };
    agent.is_loading_its_state = goes_on_from_saved_state;
    agent.owners.last().is_page_that_came_back = request.of_saved_page != Web::HTML::SharedWorkerOfSavedPage::No;
    if (worker_that_is_away) {
        agent.was_away = true;
        agent.worker_in_file = worker_that_is_away;
        for (auto const& page : worker_that_is_away->owners) {
            for (auto const& event : page->events.events()) {
                if (auto const* claim = event->event.get_pointer<EventsWhileAway::ServiceWorkerClaimedClients>())
                    agent.claims_while_away.append(*claim);
            }
        }
        agent.owners_that_are_away = move(worker_that_is_away->owners);
        m_shared_workers_that_are_away.remove_first_matching([&](auto const& other) { return other.ptr() == worker_that_is_away.ptr(); });
    }
    m_shared_workers.set(agent.shared_worker_key, agent_id);
    m_agents.set(agent_id, move(agent));

    set_up_worker(*client, request, outside_settings, owner_client.may_read_local_files());
    auto serialized_outside_settings = outside_settings.serialize(request.outside_settings);
    if (goes_on_from_saved_state) {
        client->set_goes_on_from_saved_state();
        // NB: Its cross-origin isolation is the same in a process that it only has to itself since it ended another one.
        start_worker(*client, request, Web::HTML::TransferDataEncoder {}, serialized_outside_settings, !owner_process_may_host_it, Web::HighResolutionTime::unsafe_shared_current_time(), {});
        // NB: For a page that did not know the worker, this is step 11.5.
        if (request.of_saved_page != Web::HTML::SharedWorkerOfSavedPage::BringsState)
            wait_until_state_is_loaded(m_agents.find(agent_id)->value, owner, move(request), move(serialized_outside_settings));
    } else {
        run_a_shared_worker(owner_client.session(), m_agents.find(agent_id)->value, move(request), move(serialized_outside_settings), host_has_only_this_worker);
    }

    // NB: The task manager lists a process with the site of its pages. One that has none left only runs on for its shared
    //     workers, so it goes by the site of their origin.
    if (auto process = Application::process_manager().find_child(client->child_id()); process.has_value()) {
        if (auto const& worker_origin = client->inside_settings()->origin(); !worker_origin.is_opaque() && !worker_origin.is_file_origin())
            process->set_site_url(URL::Parser::basic_parse(worker_origin.serialize()));
    }

    return { agent_id, move(worker_end), !host_has_only_this_worker, move(saved_worker) };
}

// NB: The owner names outside settings, an environment it hosts.
void WorkerAgentManager::register_dedicated_worker(WebContentPage& page, CanonicalEnvironmentSettingsObject const& outside_settings, Web::HTML::WorkerAgentStartRequest request, IPC::ChannelEnd<WebWorkerClientEndpoint> end)
{
    auto& owner_client = page.client();
    DedicatedWorkerOwner owner {
        .is_private = owner_client.is_private(),
        .process = owner_client,
        .lock_owner = page,
        .request_server_site_bindings = owner_client.request_server_site_bindings(),
        .may_read_local_files = owner_client.may_read_local_files(),
    };
    register_dedicated_worker(owner, outside_settings, move(request), move(end));
}

void WorkerAgentManager::register_dedicated_worker(WebWorkerClient& owner_client, CanonicalWorkerEnvironmentSettingsObject const& outside_settings, Web::HTML::WorkerAgentStartRequest request, IPC::ChannelEnd<WebWorkerClientEndpoint> end)
{
    auto host = owner_client.host();
    if (!host)
        return;
    DedicatedWorkerOwner owner {
        .is_private = owner_client.is_private(),
        .process = *host,
        .lock_owner = owner_client,
        .request_server_site_bindings = owner_client.request_server_site_bindings(),
        .may_read_local_files = owner_client.may_read_local_files(),
    };
    register_dedicated_worker(owner, outside_settings, move(request), move(end));
}

// NB: A worker that is not taken up here loses its connection before it starts, and its owner fires an error at it.
void WorkerAgentManager::register_dedicated_worker(DedicatedWorkerOwner const& owner, CanonicalEnvironmentSettingsObject const& outside_settings, Web::HTML::WorkerAgentStartRequest request, IPC::ChannelEnd<WebWorkerClientEndpoint> end)
{
    if (request.agent_type != Web::HTML::AgentType::DedicatedWorker)
        return;

    if (has_reached_worker_limit(owner.is_private, outside_settings))
        return;

    auto client_or_error = [&]() -> ErrorOr<NonnullRefPtr<WebWorkerClient>> {
        return create_worker_client(end, 0, Web::HTML::AgentType::DedicatedWorker, owner.process, [&](RequestServerSiteBindings& bindings) {
            bindings.bind_sites_of(owner.request_server_site_bindings);
        });
    }();
    if (client_or_error.is_error()) {
        dbgln("Unable to start a dedicated worker: {}", client_or_error.error());
        return;
    }

    auto client = client_or_error.release_value();
    owner.lock_owner.add_dedicated_worker(outside_settings.id(), request.owner_token, *client);
    set_up_worker(*client, request, outside_settings, owner.may_read_local_files);
    auto serialized_outside_settings = outside_settings.serialize(request.outside_settings);
    auto outside_port = move(request.outside_port);
    start_worker(*client, request, move(outside_port), serialized_outside_settings, false, Web::HighResolutionTime::unsafe_shared_current_time(), {});
}

// NB: A top-level site may run only so many workers at once, wherever its documents and workers start them. An opaque
//     top-level origin is a site of its own. A worker counts until its thread is gone, and one whose creator's browsing
//     context has been discarded, leaving it no top-level origin, does not start.
bool WorkerAgentManager::has_reached_worker_limit(IsPrivate is_private, CanonicalEnvironmentSettingsObject const& outside_settings) const
{
    return has_reached_worker_limit(is_private, outside_settings.top_level_origin());
}

bool WorkerAgentManager::has_reached_worker_limit(IsPrivate is_private, Optional<URL::Origin> const& top_level_origin) const
{
    if (!top_level_origin.has_value())
        return true;
    size_t worker_count_of_top_level_site = 0;
    for (auto const& client : m_clients) {
        auto const& worker_top_level_origin = client->top_level_origin();
        if (client->is_private() == is_private && worker_top_level_origin.has_value() && worker_top_level_origin->is_same_site(*top_level_origin))
            ++worker_count_of_top_level_site;
    }
    return worker_count_of_top_level_site >= Web::HTML::maximum_worker_count;
}

ErrorOr<NonnullRefPtr<WebWorkerClient>> WorkerAgentManager::create_worker_client(IPC::ChannelEnd<WebWorkerClientEndpoint> const& end, Web::HTML::WorkerAgentId agent_id, Web::HTML::AgentType agent_type, WebContentClient& host, Function<void(RequestServerSiteBindings&)> const& bind_sites)
{
    // A worker belongs to the browsing session of the process its thread runs in.
    auto& session = host.session();
    auto client = TRY(end.connect<WebWorkerClient>(session, agent_id, agent_type));
    client->set_host(host);

    // A worker makes its requests for the sites its owner makes them for, and a service worker for the partition of
    // its registration.
    bind_sites(client->request_server_site_bindings());

    // The worker's requests go through the RequestServers of the sites it is bound to.
    TRY(client->request_server_site_bindings().connect(session));
    client->async_set_site_compatibility_data(Application::the().site_compatibility_data());
    client->async_set_permission_snapshot(session.permission_manager->snapshot_for({}));
    // The User-Agent string, the navigator compatibility mode, and the preferred languages live in this process.
    // Pages get them through their view; a worker gets the same values here, so its navigator never contradicts
    // the page's.
    client->async_set_user_agent(Application::the().user_agent_string());
    client->async_set_navigator_compatibility_mode(Application::the().navigator_compatibility_mode());
    client->async_set_preferred_languages(Application::settings().languages());

    m_clients.append(client);
    host.did_change_activity();
    return client;
}

// https://datatracker.ietf.org/doc/html/draft-ietf-httpbis-rfc6265bis-22#dedicated-and-shared-requests
static URL::Origin worker_site_for_cookies(URL::Origin const& worker_origin, ReadonlySpan<URL::Origin> document_sites_for_cookies)
{
    // 1. Let site be worker's origin.
    auto const& site = worker_origin;

    // 2. For each document in worker's Documents:
    for (auto const& document_site : document_sites_for_cookies) {
        // 1. Let document-site be document's "site for cookies" (as defined in Section 5.2.1).
        // 2. If document-site is not same-site with site, return an origin set to an opaque origin.
        if (!document_site.is_same_site(site)) {
            return URL::Origin::create_opaque();
        }
    }

    // 3. Return site.
    return site;
}

// https://w3c.github.io/webappsec-mixed-content/#categorize-settings-object
static Web::MixedContent::ProhibitsMixedSecurityContexts does_worker_prohibit_mixed_security_contexts(URL::Origin const& worker_origin, Web::MixedContent::ProhibitsMixedSecurityContexts outside_settings_prohibits_mixed_security_contexts)
{
    // 1. If settings' origin is a potentially trustworthy origin, then return "Prohibits Mixed Security Contexts".
    // INTEROP: As in other browsers, the origin of a WebExtension does not prohibit them by itself, and a worker of an
    //          extension is restricted as its owner is.
    if (!worker_origin.is_opaque() && URL::is_extension_scheme(worker_origin.scheme().value_or({})))
        return outside_settings_prohibits_mixed_security_contexts;
    if (Web::SecureContexts::is_origin_potentially_trustworthy(worker_origin) == Web::SecureContexts::Trustworthiness::PotentiallyTrustworthy)
        return Web::MixedContent::ProhibitsMixedSecurityContexts::ProhibitsMixedSecurityContexts;

    // 2. If settings' global object is a window, then:
    // NB: A worker's is not.

    // 3. Return "Does Not Restrict Mixed Security Contexts".
    return Web::MixedContent::ProhibitsMixedSecurityContexts::DoesNotRestrictMixedSecurityContexts;
}

// https://html.spec.whatwg.org/multipage/workers.html#script-settings-for-workers:concept-settings-object-has-cross-site-ancestor
static bool worker_has_cross_site_ancestor(bool outside_settings_has_cross_site_ancestor, URL::URL const& worker_url)
{
    // 1. If outside settings's has cross-site ancestor is true, then return true.
    if (outside_settings_has_cross_site_ancestor) {
        return true;
    }

    // 2. If worker global scope's url's scheme is "data", then return true.
    if (worker_url.scheme() == "data"sv) {
        return true;
    }

    // 3. Return false.
    return false;
}

// https://html.spec.whatwg.org/multipage/workers.html#set-up-a-worker-environment-settings-object
// NB: The worker's process sets up its own settings object with the origin and id of this one, and holds the realm.
NonnullOwnPtr<CanonicalWorkerEnvironmentSettingsObject> WorkerAgentManager::set_up_a_worker_environment_settings_object(Web::HTML::WorkerAgentStartRequest const& request, CanonicalEnvironmentSettingsObject const& outside_settings)
{
    // 1. Let realm be the value of execution context's Realm component.
    // 2. Let worker global scope be realm's global object.

    // 3. Let origin be a unique opaque origin if worker global scope's url's scheme is "data"; otherwise outside
    //    settings's origin.
    auto origin = request.url.scheme() == "data"sv ? URL::Origin::create_opaque() : outside_settings.origin();

    // NB: The "site for cookies" of a worker that owns this one already stands for the Documents of that worker. Every
    //     later owner of a shared worker would give the same result, as its SharedWorkerKey decides it.
    // AD-HOC: A shared worker without owners keeps this result, for which the steps would return the worker's origin.
    auto owner_site_for_cookies = outside_settings.site_for_cookies();
    auto site_for_cookies = worker_site_for_cookies(origin, { &owner_site_for_cookies, 1 });
    auto prohibits_mixed_security_contexts = does_worker_prohibit_mixed_security_contexts(origin, outside_settings.prohibits_mixed_security_contexts());

    // 4. Let settings object be a new environment settings object whose algorithms are defined as follows:
    // NB: A worker is a secure context if the first of its owners is, which is the owner that starts it.
    CanonicalWorkerEnvironmentSettingsObject::Records records {
        .origin = move(origin),
        .creation_url = {},
        .top_level_origin = {},
        .has_cross_site_ancestor = worker_has_cross_site_ancestor(outside_settings.has_cross_site_ancestor(), request.url),
        .is_secure_context = outside_settings.is_secure_context(),
        .is_part_of_the_browser = outside_settings.is_part_of_the_browser(),
        .prohibits_mixed_security_contexts = prohibits_mixed_security_contexts,
        .site_for_cookies = move(site_for_cookies),
    };

    // 5. Set settings object's id to a new unique opaque string, creation URL to worker global scope's url, top-level
    //    creation URL to null, target browsing context to null, and active service worker to null.
    auto id = Web::HTML::EnvironmentId::generate();
    records.creation_url = request.url;

    // 6. If worker global scope is a DedicatedWorkerGlobalScope object, then set settings object's top-level origin to
    //    outside settings's top-level origin.
    // 7. Otherwise, set settings object's top-level origin to an implementation-defined value.
    // NB: As storage partitioning in other browsers does, a shared worker takes the top-level origin of the outside
    //     settings it is created for, too.
    records.top_level_origin = outside_settings.top_level_origin();

    // 8. Set realm's [[HostDefined]] field to settings object.

    // 9. Return settings object.
    return make<CanonicalWorkerEnvironmentSettingsObject>(move(records), move(id));
}

void WorkerAgentManager::set_up_worker(WebWorkerClient& client, Web::HTML::WorkerAgentStartRequest& request, CanonicalEnvironmentSettingsObject const& outside_settings, bool owner_may_read_local_files)
{
    auto session = client.session();
    // NB: Only a worker of the entry's own origin can fetch the script, so no other keeps the entry or learns its token.
    Function<bool(URL::Origin const&)> const owner_may_have_entries_of = [&](URL::Origin const& entry_origin) {
        return Web::FileAPI::check_for_same_partition_blob_url_usage(entry_origin, outside_settings.origin());
    };
    auto script_entry = rebind_blob_url_entry_named_by_process(session ? session->blob_url_store.ptr() : nullptr, request.url, owner_may_have_entries_of);
    if (script_entry.has_value() && !owner_may_have_entries_of(script_entry->origin))
        request.url.set_blob_url_entry({});

    auto inside_settings = set_up_a_worker_environment_settings_object(request, outside_settings);
    inside_settings->set_outside_settings_id(outside_settings.id());
    inside_settings->set_execution_ready_flag(false);
    auto environment_id = inside_settings->id();
    auto inside_origin = inside_settings->origin();

    // NB: A worker reads local files as its owner does. A worker of a file origin that local file content starts is
    //     local file content too.
    auto may_read_local_files = inside_origin.is_file_origin() && owner_may_read_local_files;
    client.set_inside_settings(move(inside_settings), may_read_local_files);

    // NB: The worker's URL was parsed with its blob URL entry, so revoking the URL must not stop the worker from
    //     fetching its script.
    if (auto session = client.session())
        client.keep_script_blob_url_until_script_loads(BlobURLHandle::for_url(session->blob_url_store.ptr(), request.url));

    // https://w3c.github.io/ServiceWorker/#control-and-use-worker-client
    // When the fetch is routed through HTTP fetch, the worker client's active service worker is set to the result of
    // the service worker registration matching. Otherwise, if the worker client's origin is an opaque origin, or the
    // request's URL is a blob URL and the worker client's origin is not the same as the origin of the last item in the
    // worker client's global object's owner set, the worker client's active service worker is set to null. Otherwise,
    // it is set to the active service worker of the environment settings object of the last item in the worker client's
    // global object's owner set.
    // NB: The owner that starts the worker is the last item of its owner set.
    if (!Web::Fetch::Infrastructure::is_http_or_https_scheme(request.url.scheme()) && !inside_origin.is_opaque()
        && (request.url.scheme() != "blob"sv || inside_origin.is_same_origin(outside_settings.origin())))
        (void)ServiceWorkerRegistry::client_inherits_active_service_worker(environment_id, outside_settings.id());
}

void WorkerAgentManager::start_worker(WebWorkerClient& client, Web::HTML::WorkerAgentStartRequest const& request, Web::HTML::TransferDataEncoder outside_port, Web::HTML::SerializedEnvironmentSettingsObject const& outside_settings, bool has_process_to_itself, Web::HighResolutionTime::DOMHighResTimeStamp unsafe_worker_creation_time, Optional<Web::HTML::WorkerScriptResponse> script_response)
{
    auto const& inside_settings = *client.inside_settings();
    auto active_service_worker = ServiceWorkerRegistry::active_service_worker_of_client(inside_settings.id());
    client.async_start_worker(request.url, request.type, request.credentials, request.name, move(outside_port), outside_settings, request.agent_type, inside_settings.origin(), inside_settings.id(), has_process_to_itself, unsafe_worker_creation_time, move(active_service_worker), move(script_response));
}

static NonnullRefPtr<Web::Fetch::Infrastructure::ReservedClientContextSnapshot const> snapshot_reserved_client(CanonicalWorkerEnvironmentSettingsObject const& settings)
{
    using Context = Web::Fetch::Infrastructure::ReservedClientContext;

    return make_ref_counted<Web::Fetch::Infrastructure::ReservedClientContextSnapshot>(Context {
        .id = settings.id(),
        .environment = {
            .creation_url = *settings.creation_url(),
            .top_level_creation_url = settings.top_level_creation_url(),
            .top_level_origin = settings.top_level_origin(),
        },
        .is_secure_context = settings.is_secure_context() ? Context::IsSecureContext::Yes : Context::IsSecureContext::No,
        .kind = Web::Fetch::Infrastructure::SettingsObjectContext {
            .origin = settings.origin(),
            .has_cross_site_ancestor = settings.has_cross_site_ancestor() ? Web::Fetch::Infrastructure::HasCrossSiteAncestor::Yes : Web::Fetch::Infrastructure::HasCrossSiteAncestor::No,
        },
    });
}

// https://whatpr.org/html/12837/workers.html#run-a-worker
void WorkerAgentManager::run_a_shared_worker(BrowsingSession& session, WorkerAgent& agent, Web::HTML::WorkerAgentStartRequest start_request, Web::HTML::SerializedEnvironmentSettingsObject outside_settings, bool has_process_to_itself)
{
    using Request = Web::Fetch::Infrastructure::Request;

    // 1. Let is shared be true if worker is a SharedWorker object, and false otherwise.
    // NB: Only shared workers fetch their main script in the Hub.

    // 2. Let unsafeWorkerCreationTime be the unsafe shared current time.
    auto unsafe_worker_creation_time = Web::HighResolutionTime::unsafe_shared_current_time();

    // 3. Let topLevelOrigin be outside settings's top-level origin if is shared is false; otherwise an
    //    implementation-defined value.
    // 4. Let reservedEnvironment be a new environment with the following fields:
    // NB: The Hub's record of inside settings stands for reservedEnvironment.
    auto const& reserved_environment = *agent.client->inside_settings();

    // 5. Let destination be "sharedworker" if is shared is true, and "worker" otherwise.
    auto destination = Request::Destination::SharedWorker;

    // 6. Let request be null.
    // 7. If options["type"] is "classic", then set request to the result of creating a classic worker script request
    //    given url, outside settings, and destination.
    // 8. Otherwise:
    //    1. Let moduleFetchOptions be a script fetch options whose cryptographic nonce is the empty string, integrity
    //       metadata is the empty string, parser metadata is "not-parser-inserted", credentials mode is
    //       options["credentials"], referrer policy is the empty string, and fetch priority is "auto".
    //    2. Set request to the result of creating a module script request given url, outside settings, destination,
    //       moduleFetchOptions, "client", "javascript-or-wasm", and true.
    auto fetch_client = Web::HTML::RemoteEnvironmentSettings::create(outside_settings);
    auto request = start_request.type == Web::HTML::WorkerType::Classic
        ? Web::HTML::create_a_classic_worker_script_request(start_request.url, move(fetch_client), destination)
        : Web::HTML::create_a_module_worker_script_request(start_request.url, move(fetch_client), destination, static_cast<Request::CredentialsMode>(start_request.credentials));

    // 9. Set request's reserved client to reservedEnvironment.
    request->set_reserved_client_snapshot(snapshot_reserved_client(reserved_environment));

    // 10. Fetch request with processResponseConsumeBody set to the following steps given response response and null,
    //     failure, or a byte sequence bodyBytes:
    agent.script_fetch = SharedWorkerScriptFetch::start(session, agent.client, move(request),
        {
            .report_violation = [this, agent_id = agent.id](u64 policy_index, String effective_directive, URL::URL resource) { worker_did_report_outside_settings_content_security_policy_violation(agent_id, policy_index, move(effective_directive), move(resource)); },
            .process_response_consume_body = [this, agent_id = agent.id](auto response, auto body_bytes) { process_shared_worker_script_response(agent_id, move(response), move(body_bytes)); },
        });
    agent.pending_start = PendingStart {
        .start_request = move(start_request),
        .outside_settings = move(outside_settings),
        .has_process_to_itself = has_process_to_itself,
        .unsafe_worker_creation_time = unsafe_worker_creation_time,
    };
}

// https://whatpr.org/html/12837/workers.html#run-a-worker
void WorkerAgentManager::process_shared_worker_script_response(Web::HTML::WorkerAgentId agent_id, NonnullRefPtr<Web::Fetch::Infrastructure::Response const> response, Optional<Web::HTML::WorkerScriptBody> body_bytes)
{
    auto maybe_agent = m_agents.find(agent_id);
    if (maybe_agent == m_agents.end() || maybe_agent->value.closing)
        return;

    // 1. If bodyBytes is null or failure, or response's status is not an ok status, then:
    auto const& unsafe_response = *response->unsafe_response();
    if (!body_bytes.has_value() || !Web::Fetch::Infrastructure::is_ok_status(unsafe_response.status())) {
        // 1. Queue a global task on the DOM manipulation task source given worker's relevant global object to fire an
        //    event named error at worker.

        // 2. Run the environment discarding steps for reservedEnvironment.
        // 3. Abort these steps.
        worker_did_fail_loading_script(agent_id);
        return;
    }

    // 2. Run a worker from a main script response given worker, url, outside settings, outside port, options,
    //    reservedEnvironment, response, bodyBytes, and unsafeWorkerCreationTime.
    // NB: The header list of the filtered response has no Set-Cookie header.
    run_a_shared_worker_from_a_main_script_response(maybe_agent->value,
        {
            .url = unsafe_response.url().value_or({}),
            .status = unsafe_response.status(),
            .header_list = response->header_list()->headers(),
            .body = body_bytes.release_value(),
        });
}

// https://whatpr.org/html/12837/workers.html#run-a-worker-from-a-main-script-response
void WorkerAgentManager::run_a_shared_worker_from_a_main_script_response(WorkerAgent& agent, Web::HTML::WorkerScriptResponse response)
{
    agent.client->inside_settings()->set_creation_url(response.url);

    auto pending_start = agent.pending_start.release_value();
    start_worker(agent.client, pending_start.start_request, move(pending_start.start_request.outside_port), pending_start.outside_settings, pending_start.has_process_to_itself, pending_start.unsafe_worker_creation_time, move(response));
    for (auto& connection : pending_start.waiting_connections)
        agent.client->async_connect_shared_worker(move(connection.outside_port), move(connection.outside_settings));
}

// Sites decide what runs together in a process, as for the documents of CanonicalNavigable::process_to_host(). The worker's
// origin is that of the document starting it, so the process of that document already holds the worker's site.
bool WorkerAgentManager::owner_process_may_host_shared_worker(Owner const& owner, CanonicalEnvironmentSettingsObject const& outside_settings)
{
    if (!owner.client || owner.client->has_requested_close())
        return false;
    auto* page = owner.client->page(owner.page_id);
    if (!page)
        return false;

    // NB: Nothing in a cross-origin isolated process may have been loaded without the consent of its origin. A shared
    //     worker is in an agent cluster of its own, and needs no such consent unless its response says so.
    return !page->hosted_environment_is_cross_origin_isolated(outside_settings.id()).value_or(true);
}

bool WorkerAgentManager::hosts_shared_worker(WebContentClient const& process) const
{
    return any_of(m_agents, [&](auto const& entry) {
        return entry.value.client->host() == &process;
    });
}

bool WorkerAgentManager::hosts_service_worker(WebContentClient const& process) const
{
    // A service worker that is closing has no inside settings any more. Its thread may be stuck for a while, but it
    // does not keep the process.
    return any_of(m_clients, [&](auto const& client) {
        return client->agent_type() == Web::HTML::AgentType::ServiceWorker && client->inside_settings() && client->host() == &process;
    });
}

bool WorkerAgentManager::runs_alone_in_its_host(WebWorkerClient const& client) const
{
    auto* host = client.host();
    if (!host || hosts_shared_worker(*host))
        return false;
    auto shares_host = any_of(m_clients, [&](auto const& other) {
        return other.ptr() != &client && other->host() == host;
    });
    if (shares_host)
        return false;
    bool has_page = false;
    host->for_each_page([&](WebContentPage&) {
        has_page = true;
        return IterationDecision::Break;
    });
    return !has_page;
}

ErrorOr<WorkerAgentManager::ServiceWorkerAgent> WorkerAgentManager::start_service_worker_agent(BrowsingSession& session, URL::Origin origin, URL::URL script_url, Optional<URL::Origin> top_level_origin, bool has_cross_site_ancestor)
{
    if (m_next_agent_id == NumericLimits<u64>::max())
        return Error::from_string_literal("WorkerAgentIdsExhausted");
    if (has_reached_worker_limit(session.is_private(), top_level_origin))
        return Error::from_string_literal("The top-level site runs too many workers");

    auto agent_id = ++m_next_agent_id;
    auto channel = TRY((IPC::create_channel<WebWorkerClientEndpoint, WebWorkerServerEndpoint>()));
    auto host = TRY(Application::the().launch_web_content_process_without_page(session));
    host->async_start_worker_thread(move(channel.second), Web::HTML::AgentType::ServiceWorker, agent_id, {});

    auto client_or_error = create_worker_client(channel.first, agent_id, Web::HTML::AgentType::ServiceWorker, *host, [&](RequestServerSiteBindings& bindings) {
        bindings.bind_sites_of_service_worker(origin, *top_level_origin, has_cross_site_ancestor);
    });
    if (client_or_error.is_error()) {
        host->close_server_if_unused();
        return client_or_error.release_error();
    }
    auto client = client_or_error.release_value();

    // NB: A service worker is a secure context, as its registration requires. It has no Documents, so its "site for
    //     cookies" is that of a top-level document of its origin, unless it has a cross-site ancestor.
    auto site_for_cookies = has_cross_site_ancestor ? URL::Origin::create_opaque() : origin;
    auto inside_settings = make<CanonicalWorkerEnvironmentSettingsObject>(
        CanonicalWorkerEnvironmentSettingsObject::Records {
            .origin = origin,
            .creation_url = move(script_url),
            .top_level_origin = top_level_origin,
            .has_cross_site_ancestor = has_cross_site_ancestor,
            .is_secure_context = true,
            .is_part_of_the_browser = false,
            .prohibits_mixed_security_contexts = Web::MixedContent::ProhibitsMixedSecurityContexts::ProhibitsMixedSecurityContexts,
            .site_for_cookies = move(site_for_cookies),
        },
        Web::HTML::EnvironmentId::generate());
    auto environment_id = inside_settings->id();
    client->set_inside_settings(move(inside_settings), false);

    // The task manager lists a process with the site of its pages, and this one has none.
    if (auto process = Application::process_manager().find_child(client->child_id()); process.has_value()) {
        if (!origin.is_opaque())
            process->set_site_url(URL::Parser::basic_parse(origin.serialize()));
    }

    return ServiceWorkerAgent {
        .id = agent_id,
        .client = move(client),
        .environment_id = move(environment_id),
    };
}

void WorkerAgentManager::close_service_worker_agent(Web::HTML::WorkerAgentId agent_id)
{
    auto client_index = m_clients.find_first_index_if([&](auto const& client) {
        return client->agent_id() == agent_id && client->agent_type() == Web::HTML::AgentType::ServiceWorker;
    });
    if (!client_index.has_value())
        return;
    auto client = m_clients[*client_index];
    if (!client->inside_settings())
        return;

    // A thread leaves as soon as it gets out of the builtin or the request it may be in, and nothing waits for it.
    client->forget_inside_settings_of_closing_worker();
    if (client->is_open())
        client->async_close_worker();
    if (auto host = client->host()) {
        Core::deferred_invoke([host = host->make_weak_ptr<WebContentClient>()] {
            if (auto process = host.strong_ref())
                process->close_server_if_unused();
        });
    }
}

void WorkerAgentManager::for_each_client_with_inside_settings(Function<IterationDecision(WebWorkerClient&, CanonicalWorkerEnvironmentSettingsObject const&)> const& callback)
{
    auto clients = m_clients;
    for (auto& client : clients) {
        auto const* inside_settings = client->inside_settings();
        if (inside_settings && callback(*client, *inside_settings) == IterationDecision::Break)
            return;
    }
}

void WorkerAgentManager::for_each_client(Function<IterationDecision(WebWorkerClient&)> const& callback) const
{
    auto clients = m_clients;
    for (auto& client : clients) {
        if (callback(*client) == IterationDecision::Break)
            return;
    }
}

void WorkerAgentManager::for_each_agent_environment(Function<void(WebWorkerClient&, CanonicalWorkerEnvironmentSettingsObject const&, BrowsingSession const*, Web::HTML::AgentType)> const& callback) const
{
    auto clients = m_clients;
    for (auto& client : clients) {
        if (auto const* inside_settings = client->inside_settings())
            callback(*client, *inside_settings, client->session().ptr(), client->agent_type());
    }
}

void WorkerAgentManager::update_permission_snapshot(PermissionManager const& manager)
{
    for_each_client_with_inside_settings([&](WebWorkerClient& client, auto const&) {
        auto session = client.session();
        if (session && session->permission_manager.ptr() == &manager)
            client.async_set_permission_snapshot(manager.snapshot_for(client.permission_origins()));
        return IterationDecision::Continue;
    });
}

void WorkerAgentManager::update_site_compatibility_data(JsonValue const& data)
{
    for_each_client_with_inside_settings([&](WebWorkerClient& client, auto const&) {
        client.async_set_site_compatibility_data(data);
        return IterationDecision::Continue;
    });
}

void WorkerAgentManager::update_user_agent(String const& user_agent)
{
    for_each_client_with_inside_settings([&](WebWorkerClient& client, auto const&) {
        client.async_set_user_agent(user_agent);
        return IterationDecision::Continue;
    });
}

void WorkerAgentManager::update_navigator_compatibility_mode(Web::NavigatorCompatibilityMode mode)
{
    for_each_client_with_inside_settings([&](WebWorkerClient& client, auto const&) {
        client.async_set_navigator_compatibility_mode(mode);
        return IterationDecision::Continue;
    });
}

void WorkerAgentManager::update_preferred_languages(Vector<String> const& preferred_languages)
{
    for_each_client_with_inside_settings([&](WebWorkerClient& client, auto const&) {
        client.async_set_preferred_languages(preferred_languages);
        return IterationDecision::Continue;
    });
}

void WorkerAgentManager::notify_compositor_process_reconnected(u64 compositor_generation)
{
    for_each_client_with_inside_settings([compositor_generation](WebWorkerClient& client, auto const&) {
        client.async_compositor_process_reconnected(compositor_generation);
        return IterationDecision::Continue;
    });
}

bool WorkerAgentManager::is_page_the_only_owner_of_shared_worker(WebContentClient const& client, Web::PageId page_id, Web::HTML::WorkerAgentId agent_id) const
{
    auto agent = m_agents.find(agent_id);
    if (agent == m_agents.end() || agent->value.closing || agent->value.extended_lifetime || !agent->value.owners_that_are_away.is_empty())
        return false;
    return all_of(agent->value.owners, [&](Owner const& owner) { return owner.client.ptr() == &client && owner.page_id == page_id; });
}

void WorkerAgentManager::remove_file_of(WorkerThatIsAway const& worker)
{
    auto* store = Application::the().saved_page_store();
    if (store && !(worker.may_outlive_the_run && store->is_left_to_next_run()))
        store->remove_file(worker.saved.file.name);
}

bool WorkerAgentManager::owns_shared_worker(WebContentPage const& page) const
{
    return any_of(m_agents, [&](auto const& entry) {
        return any_of(entry.value.owners, [&](Owner const& owner) { return owner.client.ptr() == &page.client() && owner.page_id == page.id(); });
    });
}

void WorkerAgentManager::keep_as_owner_while_away(WebContentPage const& page, SavedPage const& saved_page)
{
    for (auto& entry : m_agents) {
        auto& agent = entry.value;
        if (any_of(agent.owners, [&](Owner const& owner) { return owner.client.ptr() == &page.client() && owner.page_id == page.id(); }))
            agent.owners_that_are_away.append(saved_page);
    }
}

void WorkerAgentManager::forget_owner_that_is_away(SavedPage const& saved_page)
{
    Vector<Web::HTML::WorkerAgentId> agents_to_close;
    for (auto& entry : m_agents) {
        auto& agent = entry.value;
        if (agent.owners_that_are_away.remove_all_matching([&](auto const& away) { return away.ptr() == &saved_page; }) && has_no_owner(agent))
            agents_to_close.append(agent.id);
    }
    for (auto agent_id : agents_to_close)
        remove_agent(agent_id, AgentRemovalCause::OwnerSetEmptied);

    m_shared_workers_that_are_away.remove_all_matching([&](auto& worker) {
        if (!worker->owners.remove_all_matching([&](auto const& away) { return away.ptr() == &saved_page; }) || !worker->owners.is_empty())
            return false;
        remove_file_of(*worker);
        return true;
    });
}

u64 WorkerAgentManager::size_of_files_of_shared_workers() const
{
    u64 size = 0;
    for (auto const& worker : m_shared_workers_that_are_away)
        size += worker->saved.file_size;
    for (auto const& entry : m_agents) {
        if (auto const& worker = entry.value.worker_in_file)
            size += worker->saved.file_size;
    }
    return size;
}

// NB: Pages that come back soon find a worker that still runs.
static constexpr auto time_without_awake_owners_before_saving = AK::Duration::from_seconds(1);
// A worker that always has something to do is not asked all the time.
static constexpr auto longest_time_between_tries_to_save = AK::Duration::from_seconds(60);
static constexpr auto time_between_tries_to_save_while_quitting = AK::Duration::from_milliseconds(50);

bool WorkerAgentManager::may_go_away(WorkerAgent const& agent) const
{
    // NB: A page that the next run does not have closes when the browser quits, which nothing can stop any more.
    return (agent.owners.is_empty() || m_on_left_to_next_run) && !agent.owners_that_are_away.is_empty() && !agent.is_too_late_for_next_run;
}

void WorkerAgentManager::save_in_a_while(WorkerAgent& agent)
{
    if (!may_go_away(agent)) {
        agent.timer_to_save = nullptr;
        agent.time_until_next_try_to_save = {};
        return;
    }
    if (agent.closing || agent.being_saved.has_value() || agent.answer_once_all_are_at_rest.has_value() || agent.timer_to_save)
        return;
    if (m_on_left_to_next_run)
        agent.time_until_next_try_to_save = time_between_tries_to_save_while_quitting;
    else if (agent.time_until_next_try_to_save.is_zero())
        agent.time_until_next_try_to_save = time_without_awake_owners_before_saving;
    else
        agent.time_until_next_try_to_save = min(agent.time_until_next_try_to_save + agent.time_until_next_try_to_save, longest_time_between_tries_to_save);
    agent.timer_to_save = Core::Timer::create_single_shot(agent.time_until_next_try_to_save, [this, agent_id = agent.id] {
        // NB: The timer outlives its own handler.
        auto entry = m_agents.find(agent_id);
        if (entry == m_agents.end())
            return;
        Core::deferred_invoke([timer = move(entry->value.timer_to_save)] { });
        save_shared_worker(entry->value);
    });
    agent.timer_to_save->start();
}

bool WorkerAgentManager::has_what_no_file_has(WorkerAgent const& agent)
{
    auto session = agent.client->session();
    if (session && session->blob_url_store && !session->blob_url_store->entries_added_by(agent.client->make_weak_ptr<WebWorkerClient>()).is_empty())
        return true;
    auto has_locks = WebLockRegistry::the().has_locks(*agent.client);
    agent.client->for_each_dedicated_worker([&](WebWorkerClient const& worker) { has_locks |= WebLockRegistry::the().has_locks(worker); });
    return has_locks;
}

void WorkerAgentManager::save_shared_worker(WorkerAgent& agent)
{
    auto* store = Application::the().saved_page_store();
    auto const* inside_settings = agent.client->inside_settings();
    if (!store || !agent.client->session() || agent.closing || !may_go_away(agent))
        return;
    if (!inside_settings || agent.pending_start.has_value() || agent.is_loading_its_state)
        return save_in_a_while(agent);
    auto limits = store->limits();
    if (has_what_no_file_has(agent) || !limits.has_value()) {
        save_in_a_while(agent);
        // NB: Others can have waited for it.
        return have_workers_at_rest_go_away();
    }
    auto file = store->create_file();
    if (file.is_error()) {
        warnln("Unable to make a file for a shared worker: {}", file.error());
        return save_in_a_while(agent);
    }
    auto saved_file = move(file.value().saved);
    auto started = SavedPageReceiver::start(move(file.value().file), limits->size_of_a_file, store->waits_for_disk(), [this, agent_id = agent.id](ErrorOr<u64> size) {
        // NB: The receiver goes with the save that it is for.
        m_agents.find(agent_id)->value.being_saved->size_of_file = move(size);
        answer_saved_worker_once_complete(agent_id);
    });
    if (started.is_error()) {
        warnln("Unable to receive the file of a shared worker: {}", started.error());
        store->remove_file(saved_file.name);
        return save_in_a_while(agent);
    }
    auto key = saved_file.key;
    agent.being_saved = WorkerBeingSaved { .file = move(saved_file), .receiver = move(started.value().receiver) };
    agent.client->async_save_shared_worker(move(started.value().end_for_renderer), key, SavedPageStore::build());
}

void WorkerAgentManager::shared_worker_was_saved(Web::HTML::WorkerAgentId agent_id, Web::WorkerSavingResult result, AnswerToSavedWorker answer)
{
    auto entry = m_agents.find(agent_id);
    if (entry == m_agents.end() || !entry->value.being_saved.has_value())
        return answer(false, {});
    entry->value.being_saved->result = move(result);
    entry->value.being_saved->answer = move(answer);
    answer_saved_worker_once_complete(agent_id);
}

void WorkerAgentManager::answer_saved_worker_once_complete(Web::HTML::WorkerAgentId agent_id)
{
    auto* agent = &m_agents.find(agent_id)->value;
    // NB: An owner that comes back does not have to wait for the disk.
    auto is_complete = agent->being_saved->result.has_value() && (agent->being_saved->size_of_file.has_value() || !agent->being_saved->result->is_saved || !may_go_away(*agent));
    if (!is_complete)
        return;
    auto being_saved = agent->being_saved.release_value();
    auto result = being_saved.result.release_value();
    auto* store = Application::the().saved_page_store();
    auto session = agent->client->session();

    auto have_it_go_on = [&](StringView why, Vector<Web::OutsidePort> const& ports) {
        dbgln("The shared worker {} is not saved: {}", agent->shared_worker_key.url, why.trim_whitespace());
        if (store)
            store->remove_file(being_saved.file.name);
        save_in_a_while(*agent);
        (*being_saved.answer)(true, ports);
    };
    // NB: The worker can't go on without its ports.
    auto give_it_up = [&](Error const& error) {
        warnln("Unable to keep the ports of the shared worker {}: {}", agent->shared_worker_key.url, error);
        store->remove_file(being_saved.file.name);
        (*being_saved.answer)(false, {});
        forget_pages_that_are_away(*agent, "the ports of its shared worker are lost"sv);
    };

    if (!result.is_saved || !result.environment.has_value())
        return have_it_go_on(result.report, result.outside_ports);
    if (!store || !session || being_saved.is_outdated || agent->closing || !may_go_away(*agent))
        return have_it_go_on("something happened meanwhile"sv, result.outside_ports);
    // NB: The worker ran on since it was asked for its file.
    if (has_what_no_file_has(*agent))
        return have_it_go_on("it has a lock or a blob URL"sv, result.outside_ports);
    Vector<String> storage_keys;
    auto add_storage_key_of = [&](WebWorkerClient const& worker) {
        if (auto const* settings = worker.inside_settings())
            append_storage_key_shared_with_others(storage_keys, *settings);
    };
    add_storage_key_of(agent->client);
    agent->client->for_each_dedicated_worker([&](WebWorkerClient const& worker) { add_storage_key_of(worker); });
    if (any_of(result.broadcast_channels, [&](auto const& channel) { return !storage_keys.contains_slow(channel.storage_key); }))
        return have_it_go_on("it names a channel of a site that it is not of"sv, result.outside_ports);
    auto missed_a_message = any_of(result.broadcast_channels, [&](auto const& channel) { return contains_thing_of_site(being_saved.channels_with_messages, channel.storage_key, channel.name); });
    if (missed_a_message)
        return have_it_go_on("somebody sent it a message meanwhile"sv, result.outside_ports);
    if (being_saved.size_of_file->is_error())
        return have_it_go_on(being_saved.size_of_file->error().is_errno() ? "DiskIsNearlyFull"sv : being_saved.size_of_file->error().string_literal(), result.outside_ports);

    Vector<SavedPage::OfSite> open_databases;
    auto databases_are_known = true;
    auto add_open_databases_of = [&](WebWorkerClient const& worker) {
        if (auto databases = open_databases_of(worker); databases.is_error())
            databases_are_known = false;
        else
            open_databases.extend(databases.release_value());
    };
    add_open_databases_of(agent->client);
    agent->client->for_each_dedicated_worker([&](auto const& worker) { add_open_databases_of(worker); });
    if (!databases_are_known)
        return have_it_go_on("its databases are not known"sv, result.outside_ports);

    auto pages = agent->owners_that_are_away;
    auto file_size = being_saved.size_of_file->value();
    auto limits = store->limits();
    auto has_room = limits.has_value() && PageKeeper::make_room_for_file(file_size, Web::AfterSavingPage::StayFrozen, limits->size_of_all_files, pages);
    // NB: The workers of pages that went for it went as well, after which the agent is at another place.
    agent = &m_agents.find(agent_id)->value;
    if (!has_room)
        return have_it_go_on("NoRoomForItsFile"sv, result.outside_ports);

    auto key = agent->shared_worker_key;
    auto storage_key = key.storage_key.to_string();
    auto url_of_origin = URL::Parser::basic_parse(storage_key);
    // NB: A later run makes the key from its text.
    auto may_outlive_the_run = url_of_origin.has_value() && Web::StorageAPI::StorageKey { url_of_origin->origin() } == key.storage_key;
    for (auto const& header : result.environment->response_headers) {
        if (header.name.equals_ignoring_ascii_case("Cache-Control"sv) && HTTP::contains_cache_control_directive(header.value, "no-store"sv))
            may_outlive_the_run = false;
    }
    auto had_session_cookies = url_of_origin.has_value() && session->cookie_jar->has_session_cookies_of_site(*url_of_origin);
    SavedSharedWorker saved {
        .file = being_saved.file,
        .file_size = file_size,
        .environment = result.environment.release_value(),
        .open_broadcast_channels = {},
        .open_databases = move(open_databases),
        .had_session_cookies = had_session_cookies,
        .storage_key = move(storage_key),
        .url = key.url,
        .name = key.name,
        .top_level_site = key.top_level_site,
        .has_cross_site_ancestor = key.has_cross_site_ancestor,
        .type = agent->worker_type,
        .credentials = agent->credentials,
        .extended_lifetime = agent->extended_lifetime,
        .is_secure_context = agent->client->inside_settings()->is_secure_context(),
    };
    for (auto& channel : result.broadcast_channels)
        saved.open_broadcast_channels.append({ move(channel.storage_key), move(channel.name) });
    auto worker = adopt_ref(*new WorkerThatIsAway(key, move(saved)));
    worker->may_outlive_the_run = may_outlive_the_run;
    auto ports_or_error = ParkedPorts::create(move(result.outside_ports), [this, worker = worker.ptr()] {
        forget_worker_that_is_away(*worker, "too much waits for it"sv);
    });
    if (ports_or_error.is_error())
        return give_it_up(ports_or_error.error());
    worker->ports = ports_or_error.release_value();
    agent->worker_in_file = move(worker);
    agent->answer_once_all_are_at_rest = being_saved.answer.release_value();
    have_workers_at_rest_go_away();
}

// NB: When the browser quits, one worker can have a channel to another one that the next run gets as well, and two can have
//     one to each other. So all of them stand still before the first one goes away.
void WorkerAgentManager::have_workers_at_rest_go_away()
{
    auto have_it_go_on = [&](WorkerAgent& agent, StringView why) {
        auto worker = agent.worker_in_file.release_nonnull();
        auto answer = agent.answer_once_all_are_at_rest.release_value();
        remove_file_of(*worker);
        auto ports = worker->ports->take();
        if (ports.is_error()) {
            // NB: The worker can't go on without its ports.
            warnln("Unable to give the ports of the shared worker {} back: {}", worker->key.url, ports.error());
            answer(false, {});
            return forget_pages_that_are_away(agent, "the ports of its shared worker are lost"sv);
        }
        dbgln("The shared worker {} is not saved: {}", worker->key.url, why);
        save_in_a_while(agent);
        answer(true, ports.value());
    };
    // NB: The end of a worker that has to go on can be that of others, after which each agent is at another place.
    auto for_each_agent_at_rest = [&](auto steps) {
        Vector<Web::HTML::WorkerAgentId> agent_ids;
        for (auto const& entry : m_agents) {
            if (entry.value.answer_once_all_are_at_rest.has_value())
                agent_ids.append(entry.key);
        }
        for (auto agent_id : agent_ids) {
            if (auto entry = m_agents.find(agent_id); entry != m_agents.end())
                steps(entry->value);
        }
    };

    for_each_agent_at_rest([&](WorkerAgent& agent) {
        if (agent.closing || agent.worker_in_file->missed_something)
            have_it_go_on(agent, "something happened meanwhile"sv);
        else if (agent.worker_in_file->ports->have_too_much())
            have_it_go_on(agent, "too much waits for it"sv);
    });
    if (m_on_left_to_next_run && any_of(m_agents, [&](auto const& entry) { return is_still_to_come_to_rest(entry.value); }))
        return;

    if (m_on_left_to_next_run) {
        for_each_agent_at_rest([&](WorkerAgent& agent) { agent.worker_in_file->ports->close_channels_to_awake_ends(); });
    }
    for_each_agent_at_rest([&](WorkerAgent& agent) {
        if (!agent.worker_in_file->ports->have_all_other_ends())
            have_it_go_on(agent, "a port of it leads to somebody who is not away"sv);
    });
    Vector<NonnullRefPtr<WorkerThatIsAway>> workers;
    for_each_agent_at_rest([&](WorkerAgent& agent) {
        auto worker = agent.worker_in_file.release_nonnull();
        auto answer = agent.answer_once_all_are_at_rest.release_value();
        if (auto result = worker->ports->let_go_of_transports(); result.is_error()) {
            warnln("Unable to keep the ports of the shared worker {}: {}", worker->key.url, result.error());
            remove_file_of(*worker);
            answer(false, {});
            return forget_pages_that_are_away(agent, "the ports of its shared worker are lost"sv);
        }
        worker->owners = move(agent.owners_that_are_away);
        m_shared_workers_that_are_away.append(worker);
        workers.append(worker);
        remove_agent(agent.id, AgentRemovalCause::AgentTerminated);
        answer(false, {});
    });
    for (auto const& worker : workers) {
        keep_for_later_runs(*worker);
        dbgln("Saved the shared worker {}", worker->key.url);
    }

    if (!m_on_left_to_next_run)
        return;
    // NB: The process of an owner can still have had an end of a port when the worker was put back.
    for (auto const& worker : m_shared_workers_that_are_away) {
        if (!worker->has_record)
            keep_for_later_runs(*worker);
    }
    m_timer_to_leave_without_the_rest = nullptr;
    m_on_left_to_next_run = nullptr;
}

bool WorkerAgentManager::is_still_to_come_to_rest(WorkerAgent const& agent) const
{
    return !agent.closing && may_go_away(agent) && !agent.answer_once_all_are_at_rest.has_value() && !has_what_no_file_has(agent);
}

// NB: The browser process can end before all of these are on the disk. A page whose worker has no record is not used then,
//     and neither is a worker without a page.
void WorkerAgentManager::keep_for_later_runs(WorkerThatIsAway& worker)
{
    worker.has_record = false;
    auto ports = worker.ports->to_store();
    if (!worker.may_outlive_the_run || !ports.has_value())
        return;
    auto& store = *Application::the().saved_page_store();
    Vector<ByteString> names_of_pages;
    for (auto const& page : worker.owners) {
        if (auto names_of_files = files_of_all_shared_workers_of(page); names_of_files.has_value())
            PageKeeper::shared_workers_are_away(page, names_of_files.release_value());
        if (store.may_outlive_the_run(page))
            names_of_pages.append(page->name);
    }
    if (!names_of_pages.is_empty())
        worker.has_record = store.keep_shared_worker(worker.saved, names_of_pages, *ports);
}

// Empty if no later run has all of them.
Optional<Vector<ByteString>> WorkerAgentManager::files_of_all_shared_workers_of(SavedPage const& page) const
{
    auto is_page = [&](auto const& away) { return away.ptr() == &page; };
    if (any_of(m_agents, [&](auto const& entry) { return any_of(entry.value.owners_that_are_away, is_page); }))
        return {};
    Vector<ByteString> names;
    for (auto const& worker : m_shared_workers_that_are_away) {
        if (!any_of(worker->owners, is_page))
            continue;
        if (!worker->may_outlive_the_run)
            return {};
        names.append(worker->saved.file.name);
    }
    return names;
}

void WorkerAgentManager::take_shared_workers_of_earlier_runs(SavedPageStore& store, BrowsingSession& session)
{
    for (auto& earlier : store.take_shared_workers_of_earlier_runs()) {
        auto url_of_origin = URL::Parser::basic_parse(earlier.worker.storage_key);
        // NB: Its pages find out that it is not there.
        if (!url_of_origin.has_value() || earlier.owners.is_empty()) {
            store.remove_file(earlier.worker.file.name);
            continue;
        }
        SharedWorkerKey key {
            .session_id = session.id(),
            .storage_key = { url_of_origin->origin() },
            .url = earlier.worker.url,
            .name = earlier.worker.name,
            .top_level_site = earlier.worker.top_level_site,
            .has_cross_site_ancestor = earlier.worker.has_cross_site_ancestor,
        };
        auto worker = adopt_ref(*new WorkerThatIsAway(move(key), move(earlier.worker)));
        worker->owners = move(earlier.owners);
        worker->ports = move(earlier.ports);
        worker->may_outlive_the_run = true;
        m_shared_workers_that_are_away.append(move(worker));
    }
}

void WorkerAgentManager::forget_shared_workers_with_session_cookies()
{
    auto workers = m_shared_workers_that_are_away;
    for (auto const& worker : workers) {
        if (worker->saved.had_session_cookies)
            forget_worker_that_is_away(worker, "its session cookies are gone"sv);
    }
}

void WorkerAgentManager::leave_shared_workers_to_next_run(AK::Duration time_left, Function<void()> on_done)
{
    m_on_left_to_next_run = move(on_done);
    // NB: One that always has something to do must not keep the others from being left.
    m_timer_to_leave_without_the_rest = Core::Timer::create_single_shot(AK::Duration::from_milliseconds(max<i64>(time_left.to_milliseconds(), 0) / 2), [this] {
        for (auto& entry : m_agents)
            entry.value.is_too_late_for_next_run = is_still_to_come_to_rest(entry.value);
        // NB: The timer outlives its own handler.
        Core::deferred_invoke([timer = m_timer_to_leave_without_the_rest] { });
        have_workers_at_rest_go_away();
    });
    m_timer_to_leave_without_the_rest->start();
    for (auto& entry : m_agents) {
        entry.value.timer_to_save = nullptr;
        save_in_a_while(entry.value);
    }
    have_workers_at_rest_go_away();
}

RefPtr<WorkerAgentManager::WorkerThatIsAway> WorkerAgentManager::find_worker_that_is_away(SharedWorkerKey const& key)
{
    auto worker = m_shared_workers_that_are_away.first_matching([&](auto const& worker) { return worker->key == key; });
    return worker.has_value() ? RefPtr<WorkerThatIsAway> { *worker } : nullptr;
}

// NB: Its pages would not hear of what the worker had for them.
void WorkerAgentManager::forget_worker_that_is_away(WorkerThatIsAway const& worker, StringView why)
{
    NonnullRefPtr protector { worker };
    if (!m_shared_workers_that_are_away.remove_first_matching([&](auto const& other) { return other.ptr() == &worker; }))
        return;
    dbgln("The saved shared worker {} is gone: {}", worker.key.url, why);
    if (auto* store = Application::the().saved_page_store())
        store->remove_file(worker.saved.file.name);
    auto pages = worker.owners;
    for (auto const& page : pages)
        PageKeeper::forget_page_that_is_away(page, "its shared worker is gone"sv);
}

ErrorOr<Web::SavedWorkerToLoad> WorkerAgentManager::bring_back(WorkerThatIsAway& worker)
{
    auto& store = *Application::the().saved_page_store();
    auto file = TRY(store.open_file(worker.saved.file.name));
    for (auto const& page : worker.owners)
        PageKeeper::shared_worker_goes_on(page);
    return Web::SavedWorkerToLoad {
        .file = move(file),
        .key = worker.saved.file.key,
        .environment = worker.saved.environment,
        .numbers_of_outside_ports = worker.ports->numbers(),
    };
}

bool WorkerAgentManager::has_no_owner(WorkerAgent const& agent)
{
    return agent.owners.is_empty() && agent.owners_that_are_away.is_empty();
}

// Null if the owner is only a frame of the page that the tab shows, or gone.
PageKeeper* WorkerAgentManager::page_keeper_of(Owner const& owner)
{
    auto* page = owner.client ? owner.client->page(owner.page_id) : nullptr;
    auto view = page ? page->traversable().view() : Optional<ViewImplementation&> {};
    return view.has_value() && &view->page() == page ? &view->page_keeper() : nullptr;
}

void WorkerAgentManager::forget_pages_that_are_away(WorkerAgent const& agent, StringView why)
{
    auto pages = agent.owners_that_are_away;
    auto owners = agent.owners;
    for (auto const& page : pages)
        PageKeeper::forget_page_that_is_away(page, why);
    for (auto const& owner : owners) {
        if (auto* keeper = page_keeper_of(owner))
            keeper->did_lose_shared_worker(why);
    }
}

void WorkerAgentManager::wait_until_state_is_loaded(WorkerAgent& agent, Owner owner, Web::HTML::WorkerAgentStartRequest request, Web::HTML::SerializedEnvironmentSettingsObject outside_settings)
{
    // NB: The owner can revoke the URL right after it asked for the worker.
    auto session = agent.client->session();
    auto script_blob_url = BlobURLHandle::for_url(session ? session->blob_url_store.ptr() : nullptr, request.url);
    agent.owners_that_wait.append({ move(owner), move(request), move(outside_settings), move(script_blob_url) });
}

// NB: What ends a process can be something else in it, such as the page that came back first. Nothing of the worker has run
//     by then, so what is in its file is still right for the others.
bool WorkerAgentManager::put_back_worker_whose_process_ended(WorkerAgent& agent)
{
    auto worker = agent.worker_in_file;
    if (!worker || worker->has_ended_a_process || worker->missed_something || worker->ports->have_too_much())
        return false;
    agent.worker_in_file = nullptr;
    worker->has_ended_a_process = true;
    worker->owners = move(agent.owners_that_are_away);

    auto const* process = agent.client->host();
    for (auto const& waiting : agent.owners_that_wait) {
        // NB: A page in the process is only left if the system had no thread for the worker.
        if (waiting.owner.client.ptr() == process && waiting.request.of_saved_page == Web::HTML::SharedWorkerOfSavedPage::No)
            notify_worker_script_load_failure(waiting.owner);
    }
    agent.owners.remove_all_matching([&](auto const& owner) { return owner.client.ptr() == process; });
    agent.owners_that_wait.remove_all_matching([&](auto const& waiting) {
        return !any_of(agent.owners, [&](auto const& owner) { return is_same_owner(owner, waiting.owner); });
    });
    agent.closing = agent.owners_that_wait.is_empty();
    if (agent.closing && worker->owners.is_empty()) {
        remove_file_of(*worker);
    } else {
        m_shared_workers_that_are_away.append(*worker);
        keep_for_later_runs(*worker);
    }

    // NB: The connection of the worker can still be tearing down.
    Core::deferred_invoke([this, agent_id = agent.id] {
        start_worker_again_for_owners_that_wait(agent_id);
    });
    return true;
}

void WorkerAgentManager::page_that_came_back_lost_its_worker(Owner const& owner)
{
    auto& keeper = *page_keeper_of(owner);
    if (keeper.page_goes_on_without_its_shared_workers())
        notify_worker_death(owner);
    else
        keeper.fail_to_return("its shared worker is not loaded"sv);
}

// The pages that know the worker from before are loaded again, and the others get a worker that starts from the network.
void WorkerAgentManager::state_of_worker_was_not_loaded(WorkerAgent& agent)
{
    if (auto worker = exchange(agent.worker_in_file, nullptr))
        remove_file_of(*worker);
    auto pages_that_are_away = move(agent.owners_that_are_away);
    Vector<Owner> pages_that_came_back;
    agent.owners.remove_all_matching([&](Owner const& owner) {
        if (owner.is_page_that_came_back)
            pages_that_came_back.append(owner);
        return owner.is_page_that_came_back;
    });
    agent.closing = agent.owners.is_empty();
    agent.outside_settings_owner = {};

    // NB: The connection of the worker can still be tearing down.
    Core::deferred_invoke([this, agent_id = agent.id] {
        start_worker_again_for_owners_that_wait(agent_id);
    });

    // NB: These can lead to the end of other workers, after which the agent is at another place.
    for (auto const& page : pages_that_are_away)
        PageKeeper::forget_page_that_is_away(page, "its shared worker is not loaded"sv);
    // NB: A page only waits for a worker that is loaded in its own process, so it can have gone on already.
    for (auto const& owner : pages_that_came_back) {
        if (page_keeper_of(owner))
            page_that_came_back_lost_its_worker(owner);
    }
}

void WorkerAgentManager::start_worker_again_for_owners_that_wait(Web::HTML::WorkerAgentId agent_id)
{
    auto entry = m_agents.find(agent_id);
    if (entry == m_agents.end() || !entry->value.is_loading_its_state)
        return;
    auto& agent = entry->value;
    auto owners = move(agent.owners_that_wait);
    owners.remove_all_matching([&](auto const& waiting) {
        return !any_of(agent.owners, [&](auto const& owner) { return is_same_owner(owner, waiting.owner); });
    });

    // NB: Those in the process of the worker were told so, and keep the port for the worker there.
    auto* host = agent.client->host();
    if (auto first = owners.find_first_index_if([&](auto const& waiting) { return waiting.owner.client.ptr() == host; }); first.has_value())
        owners.prepend(owners.take(*first));

    agent.client->forget_agent();
    remove_agent(agent_id, AgentRemovalCause::AgentTerminated);

    for (auto& waiting : owners) {
        auto const& owner = waiting.owner;
        auto client = owner.client.strong_ref();
        auto* page = client ? client->page(owner.page_id) : nullptr;
        if (!page)
            continue;
        auto outside_settings = page->hosted_environment(waiting.request.outside_settings.id);
        if (!outside_settings.has_value())
            continue;
        auto came_back = waiting.request.of_saved_page != Web::HTML::SharedWorkerOfSavedPage::No;
        // NB: The first of them starts the worker, under the number that all of them know, and the others join it.
        auto started = start_worker_agent(*client, owner.page_id, *outside_settings, move(waiting.request), agent_id);
        if (started.worker_end.has_value())
            client->async_start_worker_thread(started.worker_end.release_value(), Web::HTML::AgentType::SharedWorker, agent_id, {});
        if (started.agent_id != 0)
            continue;
        if (came_back && page_keeper_of(owner))
            page_that_came_back_lost_its_worker(owner);
        else
            notify_worker_script_load_failure(owner);
    }
}

void WorkerAgentManager::close_worker_agent(WebContentClient& client, Web::HTML::WorkerAgentId agent_id, Web::HTML::WorkerAgentOwnerToken owner_token)
{
    Owner identity {
        .client = client,
        .token = owner_token,
    };
    remove_owner(agent_id, identity);
}

void WorkerAgentManager::remove_web_content_owner(WebContentClient& client)
{
    Vector<Web::HTML::WorkerAgentId> agents_to_close;
    for (auto& entry : m_agents) {
        auto& agent = entry.value;
        agent.owners.remove_all_matching([&](Owner const& owner) {
            return owner.client.ptr() == &client;
        });
        forget_removed_outside_settings_owner(agent);
        if (has_no_owner(agent))
            agents_to_close.append(agent.id);
        else
            save_in_a_while(agent);
    }

    for (auto agent_id : agents_to_close)
        remove_agent(agent_id, AgentRemovalCause::OwnerSetEmptied);
}

void WorkerAgentManager::remove_web_content_page_owner(WebContentClient& client, Web::PageId page_id)
{
    Vector<Web::HTML::WorkerAgentId> agents_to_close;
    for (auto& entry : m_agents) {
        auto& agent = entry.value;
        auto did_remove_owner = agent.owners.remove_all_matching([&](Owner const& owner) {
            return owner.client.ptr() == &client && owner.page_id == page_id;
        });
        if (!did_remove_owner)
            continue;
        forget_removed_outside_settings_owner(agent);
        if (has_no_owner(agent))
            agents_to_close.append(agent.id);
        else
            save_in_a_while(agent);
    }

    for (auto agent_id : agents_to_close)
        remove_agent(agent_id, AgentRemovalCause::OwnerSetEmptied);
}

void WorkerAgentManager::remove_private_workers_without_owners()
{
    Vector<Web::HTML::WorkerAgentId> agents_to_close;
    for (auto const& entry : m_agents) {
        if (entry.value.client->is_private() == IsPrivate::Yes && entry.value.owners.is_empty())
            agents_to_close.append(entry.key);
    }

    for (auto agent_id : agents_to_close)
        remove_agent(agent_id, AgentRemovalCause::AgentTerminated);
}

void WorkerAgentManager::note_broadcast_message_for_workers_that_are_away(Web::HTML::BroadcastChannelMessage const& message, IPC::ConnectionBase const& source)
{
    SavedPage::OfSite channel { message.storage_key.to_string(), Utf16String::from_utf16(message.channel_name.view()) };
    for (auto& entry : m_agents) {
        auto& agent = entry.value;
        auto is_from_the_worker = agent.client.ptr() == &source || agent.client->has_dedicated_worker(source);
        if (agent.being_saved.has_value() && !is_from_the_worker && !agent.being_saved->channels_with_messages.contains_slow(channel))
            agent.being_saved->channels_with_messages.append(channel);
        if (auto& worker = agent.worker_in_file; worker && contains_thing_of_site(worker->saved.open_broadcast_channels, channel.storage_key, channel.name))
            worker->missed_something = true;
    }
    auto workers = m_shared_workers_that_are_away;
    for (auto const& worker : workers) {
        if (contains_thing_of_site(worker->saved.open_broadcast_channels, channel.storage_key, channel.name))
            forget_worker_that_is_away(worker, "it would have heard of something"sv);
    }
}

void WorkerAgentManager::service_worker_claimed_clients(BrowsingSession const& session, EventsWhileAway::ServiceWorkerClaimedClients const& claim)
{
    for (auto& entry : m_agents) {
        auto& agent = entry.value;
        if (agent.client->session() != &session)
            continue;
        if (agent.being_saved.has_value())
            agent.being_saved->is_outdated = true;
        if (agent.is_loading_its_state)
            agent.claims_while_away.append(claim);
        else if (agent.worker_in_file)
            agent.worker_in_file->missed_something = true;
    }
}

void WorkerAgentManager::database_was_replaced(u64 session_id, String const& storage_key, Optional<Utf16String> const& name)
{
    for (auto& entry : m_agents) {
        auto& agent = entry.value;
        // NB: Whether the worker has it open is only certain once its file is written.
        if (auto session = agent.client->session(); agent.being_saved.has_value() && session && session->id() == session_id)
            agent.being_saved->is_outdated = true;
        if (auto& worker = agent.worker_in_file; worker && worker->key.session_id == session_id && contains_thing_of_site(worker->saved.open_databases, storage_key, name))
            worker->missed_something = true;
    }
    auto workers = m_shared_workers_that_are_away;
    for (auto const& worker : workers) {
        if (worker->key.session_id == session_id && contains_thing_of_site(worker->saved.open_databases, storage_key, name))
            forget_worker_that_is_away(worker, "a database that it has open is another one now"sv);
    }
}

// https://html.spec.whatwg.org/multipage/web-messaging.html#dom-broadcastchannel-postmessage
// NB: The processes holding the destinations of step 6 are those hosting an environment whose storage key is
//     sourceStorageKey. Each finds the destinations among its own BroadcastChannel objects.
void WorkerAgentManager::post_broadcast_channel_message(Web::HTML::PostedBroadcastChannelMessage posted_message, CanonicalEnvironmentSettingsObject const& source_settings, IPC::ConnectionBase const& source_connection, IsPrivate is_private)
{
    // 4. Let sourceOrigin be this's relevant settings object's origin.
    // 5. Let sourceStorageKey be the result of running obtain a storage key for non-storage purposes with this's relevant
    //    settings object.
    // NB: The process posting the message names this's relevant settings object.
    auto source_storage_key = obtain_a_storage_key_for_non_storage_purposes(source_settings);
    Web::HTML::BroadcastChannelMessage message {
        .storage_key = source_storage_key,
        .channel_name = move(posted_message.channel_name),
        .source_origin = source_settings.origin(),
        .serialized_message = move(posted_message.serialized_message),
        .shared_store_lifeline = move(posted_message.shared_store_lifeline),
    };

    WebContentClient::for_each_client([&](auto& client) {
        if (&client == &source_connection || client.is_private() != is_private)
            return IterationDecision::Continue;
        if (!client.waits_for_saved_page() && client.hosts_an_environment_with_storage_key(source_storage_key)) {
            client.will_send_event();
            client.async_broadcast_channel_message(message);
        }
        return IterationDecision::Continue;
    });

    if (is_private == IsPrivate::No) {
        PageKeeper::broadcast_message_was_posted(message, source_connection);
        note_broadcast_message_for_workers_that_are_away(message, source_connection);
    }

    for_each_client_with_inside_settings([&](WebWorkerClient& client, CanonicalWorkerEnvironmentSettingsObject const& inside_settings) {
        if (&client != &source_connection && client.is_private() == is_private && !waits_with_its_page(client) && obtain_a_storage_key_for_non_storage_purposes(inside_settings) == source_storage_key)
            client.async_broadcast_channel_message(message);
        return IterationDecision::Continue;
    });
}

Vector<String> WorkerAgentManager::storage_keys_that_workers_share_with_others(WebContentClient const& host) const
{
    Vector<String> storage_keys;
    for (auto const& client : m_clients) {
        if (auto const* settings = client->inside_settings(); settings && client->host() == &host)
            append_storage_key_shared_with_others(storage_keys, *settings);
    }
    return storage_keys;
}

// NB: Such a worker hears of what is sent meanwhile with all else that its page missed.
bool WorkerAgentManager::waits_with_its_page(WebWorkerClient const& worker) const
{
    auto is_shared_worker = any_of(m_agents, [&](auto const& entry) { return entry.value.client.ptr() == &worker || entry.value.client->has_dedicated_worker(worker); });
    return !is_shared_worker && worker.host() && worker.host()->waits_for_saved_page();
}

void WorkerAgentManager::send_missed_message_to_dedicated_workers_of(WebContentPage const& page, Web::HTML::BroadcastChannelMessage const& message)
{
    for_each_client_with_inside_settings([&](WebWorkerClient& worker, CanonicalWorkerEnvironmentSettingsObject const& inside_settings) {
        if (page.has_dedicated_worker(worker) && obtain_a_storage_key_for_non_storage_purposes(inside_settings) == message.storage_key)
            worker.async_broadcast_channel_message(message);
        return IterationDecision::Continue;
    });
}

void WorkerAgentManager::for_each_request_server_site_bindings(Function<IterationDecision(RequestServerSiteBindings&)> const& callback)
{
    for_each_client_with_inside_settings([&](WebWorkerClient& client, auto const&) {
        return callback(client.request_server_site_bindings());
    });
}

WebContentClient* WorkerAgentManager::host_of_request_server_client(int client_id) const
{
    for (auto const& client : m_clients) {
        if (client->request_server_site_bindings().has_client(client_id))
            return client->host();
    }
    return nullptr;
}

ErrorOr<void> WorkerAgentManager::simulate_request_server_connection_loss_for_testing(WebContentClient& owner, Web::PageId page_id)
{
    auto is_owned_by_page = [&](WorkerAgent const& agent) {
        return any_of(agent.owners, [&](Owner const& candidate) {
            return candidate.client.ptr() == &owner && candidate.page_id == page_id;
        });
    };
    auto runs_a_shared_worker = [&](WebWorkerClient const& client) {
        return any_of(m_agents, [&](auto const& entry) { return entry.value.client.ptr() == &client; });
    };

    Vector<NonnullRefPtr<WebWorkerClient>> clients;
    for (auto& entry : m_agents) {
        auto& agent = entry.value;
        if (agent.client->is_open() && is_owned_by_page(agent))
            clients.append(agent.client);
    }
    for (auto& client : m_clients) {
        if (client->is_open() && client->host() == &owner && !runs_a_shared_worker(*client))
            clients.append(client);
    }

    for (auto& client : clients) {
        auto& bindings = client->request_server_site_bindings();
        Vector<Optional<Utf16String>> top_level_sites { OptionalNone {} };
        for (auto& top_level_site : bindings.top_level_sites())
            top_level_sites.append(move(top_level_site));

        for (auto const& top_level_site : top_level_sites) {
            auto request_server_connection = TRY(bindings.replace_client(top_level_site));
            auto response = client->send_sync_but_allow_failure<Messages::WebWorkerServer::SimulateRequestServerConnectionLossAndReconnectForTesting>(move(request_server_connection.end), request_server_connection.client_id, top_level_site);
            if (!response)
                return Error::from_string_literal("WebWorker disconnected while reconnecting to RequestServer");
        }
    }

    return {};
}

void WorkerAgentManager::notify_worker_script_load_failure(Owner const& owner)
{
    if (owner.client)
        owner.client->async_did_worker_agent_fail_loading_script(owner.token);
}

void WorkerAgentManager::notify_worker_content_security_policy_violation(Owner const& owner, u64 policy_index, String const& effective_directive, URL::URL const& resource)
{
    if (owner.client)
        owner.client->async_did_worker_agent_report_content_security_policy_violation(owner.token, policy_index, effective_directive, resource);
}

void WorkerAgentManager::notify_worker_close(Owner const& owner)
{
    if (owner.client)
        owner.client->async_did_worker_agent_close(owner.token);
}

void WorkerAgentManager::notify_worker_death(Owner const& owner)
{
    if (owner.client)
        owner.client->async_did_worker_agent_die(owner.token);
}

Optional<Vector<Web::OutsidePort>> WorkerAgentManager::take_ports_of_loaded_worker(Web::HTML::WorkerAgentId agent_id)
{
    // NB: Another worker took the place of this one.
    if (agent_id == 0)
        return {};
    auto entry = m_agents.find(agent_id);
    // NB: A worker that lost its last owner closes as soon as it goes on.
    if (entry == m_agents.end())
        return Vector<Web::OutsidePort> {};
    // NB: A process can ask twice, or for a worker that was never away.
    auto worker = entry->value.is_loading_its_state ? exchange(entry->value.worker_in_file, nullptr) : nullptr;
    if (!worker)
        return {};
    auto outside_ports = worker->ports->take();
    // NB: The worker is another one than in the file from now on.
    remove_file_of(*worker);
    if (outside_ports.is_error()) {
        warnln("Unable to give the ports of the shared worker {} back: {}", worker->key.url, outside_ports.error());
        return {};
    }
    return outside_ports.release_value();
}

void WorkerAgentManager::worker_did_finish_loading_script(Web::HTML::WorkerAgentId agent_id)
{
    auto maybe_agent = m_agents.find(agent_id);
    if (maybe_agent == m_agents.end())
        return;

    auto& agent = maybe_agent->value;
    if (agent.pending_start.has_value())
        return;
    agent.script_fetch = nullptr;
    agent.outside_settings_owner = {};
    // NB: A process can say so without having asked for the ports.
    if (auto worker = agent.is_loading_its_state ? exchange(agent.worker_in_file, nullptr) : nullptr)
        remove_file_of(*worker);
    agent.is_loading_its_state = false;
    NonnullRefPtr client = agent.client;
    for (auto& waiting : agent.owners_that_wait) {
        if (waiting.request.of_saved_page == Web::HTML::SharedWorkerOfSavedPage::No)
            agent.client->async_connect_shared_worker(move(waiting.request.outside_port), move(waiting.outside_settings));
    }
    agent.owners_that_wait.clear();
    auto session = agent.client->session();
    for (auto const& claim : exchange(agent.claims_while_away, {})) {
        if (session)
            session->service_worker_registry->shared_worker_hears_of_claim(client, claim);
    }
}

void WorkerAgentManager::worker_did_fail_loading_script(Web::HTML::WorkerAgentId agent_id)
{
    auto maybe_agent = m_agents.find(agent_id);
    if (maybe_agent == m_agents.end())
        return;

    auto& agent = maybe_agent->value;
    if (agent.closing)
        return;

    if (agent.is_loading_its_state)
        return state_of_worker_was_not_loaded(agent);

    agent.closing = true;
    agent.outside_settings_owner = {};
    auto owners = agent.owners;
    for (auto const& owner : owners)
        notify_worker_script_load_failure(owner);
    forget_pages_that_are_away(agent, "the script of its shared worker did not load"sv);

    Core::deferred_invoke([this, agent_id] {
        remove_agent(agent_id, AgentRemovalCause::AgentTerminated);
    });
}

void WorkerAgentManager::worker_did_report_outside_settings_content_security_policy_violation(Web::HTML::WorkerAgentId agent_id, u64 policy_index, String effective_directive, URL::URL resource)
{
    auto maybe_agent = m_agents.find(agent_id);
    if (maybe_agent == m_agents.end())
        return;

    // NB: Only the worker's script fetch uses outside settings as its client, so its violations are only reported
    //     until that fetch completes, and only to the owner that started the worker, while it still owns it.
    auto const& agent = maybe_agent->value;
    if (agent.closing || !agent.outside_settings_owner.has_value())
        return;
    notify_worker_content_security_policy_violation(*agent.outside_settings_owner, policy_index, effective_directive, resource);
}

void WorkerAgentManager::worker_did_close(Web::HTML::WorkerAgentId agent_id)
{
    auto maybe_agent = m_agents.find(agent_id);
    if (maybe_agent == m_agents.end())
        return;

    auto& agent = maybe_agent->value;
    if (agent.closing)
        return;

    agent.closing = true;
    auto owners = agent.owners;
    for (auto const& owner : owners)
        notify_worker_close(owner);
    forget_pages_that_are_away(agent, "its shared worker closed"sv);

    Core::deferred_invoke([this, agent_id] {
        remove_agent(agent_id, AgentRemovalCause::AgentTerminated);
    });
}

void WorkerAgentManager::shared_worker_did_close(Web::HTML::WorkerAgentId agent_id)
{
    // NB: The script can run on, and its thread with it, but no constructor may connect to this worker any more.
    auto maybe_agent = m_agents.find(agent_id);
    if (maybe_agent == m_agents.end())
        return;
    auto const& key = maybe_agent->value.shared_worker_key;
    if (m_shared_workers.get(key) == agent_id)
        m_shared_workers.remove(key);
}

void WorkerAgentManager::worker_did_die(Web::HTML::WorkerAgentId agent_id)
{
    auto maybe_agent = m_agents.find(agent_id);
    if (maybe_agent == m_agents.end())
        return;

    // A close we initiated is expected to drop the connection; any other loss must not look like a clean close.
    auto& agent = maybe_agent->value;
    if (agent.closing) {
        worker_did_close(agent_id);
        return;
    }

    if (agent.is_loading_its_state) {
        if (!put_back_worker_whose_process_ended(agent))
            state_of_worker_was_not_loaded(agent);
        return;
    }

    agent.closing = true;
    auto owners = agent.owners;
    for (auto const& owner : owners)
        notify_worker_death(owner);
    forget_pages_that_are_away(agent, "its shared worker is gone"sv);

    Core::deferred_invoke([this, agent_id] {
        remove_agent(agent_id, AgentRemovalCause::AgentTerminated);
    });
}

void WorkerAgentManager::remove_agent(Web::HTML::WorkerAgentId agent_id, AgentRemovalCause cause)
{
    auto maybe_agent = m_agents.find(agent_id);
    if (maybe_agent == m_agents.end())
        return;

    // A worker still reachable from an owner is actively needed, and closing it here would be the
    // wrapper-lifetime bug this ownership model exists to prevent.
    if (cause == AgentRemovalCause::OwnerSetEmptied) {
        VERIFY(has_no_owner(maybe_agent->value));

        // https://html.spec.whatwg.org/multipage/workers.html#in-extended-lifetime-worker
        // A shared worker with an extended lifetime stays protected for the extended lifetime shared worker timeout
        // after its owner set empties, and a new owner may connect to it meanwhile.
        auto& agent = maybe_agent->value;
        if (agent.extended_lifetime) {
            if (!agent.extended_lifetime_timer) {
                agent.extended_lifetime_timer = Core::Timer::create_single_shot(m_extended_lifetime_shared_worker_timeout, [this, agent_id] {
                    remove_agent(agent_id, AgentRemovalCause::ExtendedLifetimeEnded);
                });
                agent.extended_lifetime_timer->start();
            }
            return;
        }
    }

    auto agent = move(maybe_agent->value);
    m_agents.remove(agent_id);
    if (agent.being_saved.has_value())
        Application::the().saved_page_store()->remove_file(agent.being_saved->file.name);
    if (agent.worker_in_file)
        remove_file_of(*agent.worker_in_file);
    if (m_on_left_to_next_run) {
        // NB: Others can have waited for it.
        Core::deferred_invoke([this] {
            have_workers_at_rest_go_away();
        });
    }

    // NB: The extended lifetime timer may be what is removing the agent, so it outlives its own handler.
    if (agent.extended_lifetime_timer)
        Core::deferred_invoke([timer = move(agent.extended_lifetime_timer)] { });

    // NB: A new worker may have taken this one's place by now.
    if (m_shared_workers.get(agent.shared_worker_key) == agent_id)
        m_shared_workers.remove(agent.shared_worker_key);

    // NB: The owner of a page can be removing the agent from the destructor of the host, which nothing can take a
    //     reference to any more.
    if (agent.client->host()) {
        Core::deferred_invoke([host = agent.client->host()->make_weak_ptr<WebContentClient>()] {
            if (auto process = host.strong_ref())
                process->close_server_if_unused();
        });
    }

    agent.closing = true;
    if (agent.script_fetch)
        agent.script_fetch->cancel();
    agent.client->forget_inside_settings_of_closing_worker();

    // NB: A thread leaves as soon as it gets out of the builtin or the request it may be in, and nothing waits for it.
    //     Until it is gone, it counts toward the workers of its top-level site.
    if (agent.client->is_open())
        agent.client->async_close_worker();
}

void WorkerAgentManager::worker_thread_did_exit(WebWorkerClient& client)
{
    Vector<NonnullRefPtr<WebWorkerClient>> exited_clients;
    for (size_t i = m_clients.size(); i > 0; --i) {
        if (m_clients[i - 1].ptr() == &client)
            exited_clients.append(m_clients.take(i - 1));
    }
    // NB: The client is still tearing down its connection, so the last references to it go once it is done.
    Core::deferred_invoke([exited_clients = move(exited_clients)] { });
}

bool WorkerAgentManager::is_same_owner(Owner const& owner, Owner const& identity)
{
    return owner.token == identity.token && owner.client.ptr() == identity.client.ptr();
}

void WorkerAgentManager::forget_removed_outside_settings_owner(WorkerAgent& agent)
{
    if (!agent.outside_settings_owner.has_value())
        return;
    if (!any_of(agent.owners, [&](Owner const& owner) { return is_same_owner(owner, *agent.outside_settings_owner); }))
        agent.outside_settings_owner = {};
}

void WorkerAgentManager::remove_owner(Web::HTML::WorkerAgentId agent_id, Owner const& identity)
{
    auto maybe_agent = m_agents.find(agent_id);
    if (maybe_agent == m_agents.end())
        return;

    auto& agent = maybe_agent->value;
    auto agent_owned_by_specified_owner = agent.owners.remove_all_matching([&](Owner const& owner) {
        return is_same_owner(owner, identity);
    });
    forget_removed_outside_settings_owner(agent);

    if (!agent_owned_by_specified_owner)
        return;

    if (has_no_owner(agent))
        remove_agent(agent_id, AgentRemovalCause::OwnerSetEmptied);
    else
        save_in_a_while(agent);
}

}
