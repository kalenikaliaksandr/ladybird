/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AnyOf.h>
#include <AK/HashTable.h>
#include <LibWebView/BrowsingSession.h>
#include <LibWebView/CanonicalEnvironmentSettingsObject.h>
#include <LibWebView/WebLockRegistry.h>
#include <LibWebView/WebWorkerClient.h>

namespace WebView {

using namespace Web::WebLocks;

WebLockRegistry& WebLockRegistry::the()
{
    static auto* registry = new WebLockRegistry;
    return *registry;
}

WebLockClient::~WebLockClient()
{
    end_web_lock_client();
}

void WebLockClient::add_dedicated_worker(Web::HTML::EnvironmentId const& owner, u64 token, WebWorkerClient& worker)
{
    if (m_ended)
        return worker.end_web_lock_client();
    m_workers.remove_all_matching([](auto const& entry) { return !entry.client; });
    m_workers.append({ owner, token, worker.make_weak_ptr<WebWorkerClient>() });
}

void WebLockClient::for_each_dedicated_worker(Function<void(WebWorkerClient const&)> const& callback) const
{
    for (auto const& worker : m_workers) {
        if (auto client = worker.client.strong_ref()) {
            callback(*client);
            client->for_each_dedicated_worker(callback);
        }
    }
}

bool WebLockClient::has_dedicated_worker(IPC::ConnectionBase const& connection) const
{
    auto has_it = false;
    for_each_dedicated_worker([&](WebWorkerClient const& worker) { has_it |= &worker == &connection; });
    return has_it;
}

void WebLockClient::remove_web_locks(Optional<Web::HTML::EnvironmentId> const& environment, Optional<u64> worker_token)
{
    if (!worker_token.has_value())
        WebLockRegistry::the().remove(*this, environment);
    m_workers.remove_all_matching([&](auto const& worker) {
        if (environment.has_value() && worker.owner != *environment)
            return false;
        if (worker_token.has_value() && worker.token != *worker_token)
            return false;
        if (auto client = worker.client.strong_ref())
            client->end_web_lock_client();
        return true;
    });
}

void WebLockClient::end_web_lock_client()
{
    if (exchange(m_ended, true))
        return;
    remove_web_locks({});
}

void WebLockClient::end_web_lock_environment(Web::HTML::EnvironmentId const& environment)
{
    remove_web_locks(environment);
}

static Optional<WebLockRegistry::Key> lock_manager_key(BrowsingSession const& session, CanonicalEnvironmentSettingsObject const& environment)
{
    auto key = obtain_a_storage_key(environment);
    auto site = network_isolation_top_level_site(environment);
    if (!key.has_value() || !site.has_value())
        return {};
    // Storage maps opaque file origins to a shared bucket. Locks keep the actual origin's nonce.
    if (environment.origin().is_opaque_file_origin())
        key->origin = environment.origin();
    return WebLockRegistry::Key { session.id(), key.release_value(), site.release_value() };
}

void WebLockClient::submit_web_lock_command(BrowsingSession const& session, CanonicalEnvironmentSettingsObject const& environment, Command command)
{
    if (m_ended || environment.id() != command.environment_id)
        return;
    if (command.operation == Operation::TerminateWorker)
        return remove_web_locks(environment.id(), command.id);
    auto key = lock_manager_key(session, environment);
    if (!key.has_value())
        return send_web_lock_notice({ command.id, Outcome::Refused });
    WebLockRegistry::the().handle(*this, *key, move(command));
}

bool WebLockClient::hold_again(BrowsingSession const& session, CanonicalEnvironmentSettingsObject const& environment, Command request)
{
    if (m_ended || environment.id() != request.environment_id)
        return false;
    auto key = lock_manager_key(session, environment);
    return key.has_value() && WebLockRegistry::the().hold_again(*this, *key, move(request));
}

// https://w3c.github.io/web-locks/#grantable
bool WebLockRegistry::Manager::can_share_with_holders(LockInfo const& request) const
{
    return !any_of(held, [&](auto const& entry) {
        return entry.info.name == request.name && (!entry.info.shared || !request.shared);
    });
}

// https://w3c.github.io/web-locks/#process-the-lock-request-queue
void WebLockRegistry::Manager::process_queue(Utf16String const& name)
{
    for (;;) {
        auto index = pending.find_first_index_if([&](auto const& entry) { return entry.info.name == name; });
        if (!index.has_value() || !can_share_with_holders(pending[*index].info))
            return;
        held.append(pending.take(*index));
        auto& lock = held.last();
        lock.info.held = true;
        lock.client->send_web_lock_notice({ lock.id, Outcome::Granted });
        if (!lock.info.shared)
            return;
    }
}

void WebLockRegistry::Manager::handle(WebLockClient& client, Command command)
{
    auto matches = [&](Entry const& entry) {
        return entry.client == &client && entry.id == command.id && entry.info.client_id == command.environment_id;
    };
    switch (command.operation) {
    case Operation::Query: {
        Notice result { command.id, Outcome::Snapshot };
        for (auto const& lock : held)
            result.locks.append(lock.info);
        for (auto const& request : pending)
            result.locks.append(request.info);
        return client.send_web_lock_notice(move(result));
    }
    case Operation::Release:
    case Operation::Abort: {
        // An abort can race the grant before the callback removes its abort algorithm.
        if (command.operation == Operation::Abort) {
            if (auto index = pending.find_first_index_if(matches); index.has_value()) {
                auto removed = pending.take(*index);
                return process_queue(removed.info.name);
            }
        }
        if (auto index = held.find_first_index_if(matches); index.has_value()) {
            auto removed = held.take(*index);
            client.send_web_lock_notice({ command.id, Outcome::Released });
            process_queue(removed.info.name);
        }
        return;
    }
    case Operation::Request:
        break;
    default:
        return client.send_web_lock_notice({ command.id, Outcome::Refused });
    }

    auto const& name = command.name;
    if (command.id == 0 || name.utf16_view().starts_with(u'-') || (command.steal && (command.shared || command.if_available)) || any_of(held, matches) || any_of(pending, matches))
        return client.send_web_lock_notice({ command.id, Outcome::Refused });

    Entry request { &client, command.id, { name, command.environment_id, command.shared, false } };
    if (command.steal) {
        held.remove_all_matching([&](auto const& lock) {
            if (lock.info.name != name)
                return false;
            lock.client->send_web_lock_notice({ lock.id, Outcome::Stolen });
            return true;
        });
        pending.prepend(move(request));
    } else {
        if (command.if_available && (!can_share_with_holders(request.info) || any_of(pending, [&](auto const& entry) { return entry.info.name == name; })))
            return client.send_web_lock_notice({ command.id, Outcome::Unavailable });
        pending.append(move(request));
    }
    process_queue(name);
}

bool WebLockRegistry::Manager::hold_again(WebLockClient& client, Command request)
{
    LockInfo lock { request.name, request.environment_id, request.shared, true };
    if (request.id == 0 || lock.name.utf16_view().starts_with(u'-') || !can_share_with_holders(lock) || any_of(pending, [&](auto const& entry) { return entry.info.name == lock.name; }))
        return false;
    held.append({ &client, request.id, move(lock) });
    return true;
}

size_t WebLockRegistry::ensure_manager(Key const& key)
{
    if (auto index = m_managers.find_first_index_if([&](auto const& manager) { return manager.key == key; }); index.has_value())
        return *index;
    m_managers.append({ key, {}, {} });
    return m_managers.size() - 1;
}

void WebLockRegistry::handle(WebLockClient& client, Key const& key, Command command)
{
    auto index = ensure_manager(key);
    auto& manager = m_managers[index];
    manager.handle(client, move(command));
    if (manager.is_empty())
        m_managers.remove(index);
}

bool WebLockRegistry::hold_again(WebLockClient& client, Key const& key, Command request)
{
    auto index = ensure_manager(key);
    auto& manager = m_managers[index];
    auto is_held = manager.hold_again(client, move(request));
    if (manager.is_empty())
        m_managers.remove(index);
    return is_held;
}

void WebLockRegistry::remove(WebLockClient& client, Optional<Web::HTML::EnvironmentId> const& environment)
{
    m_managers.remove_all_matching([&](Manager& manager) {
        HashTable<Utf16String> changed;
        auto remove = [&](Entry const& entry) {
            if (entry.client != &client || (environment.has_value() && entry.info.client_id != *environment))
                return false;
            changed.set(entry.info.name);
            return true;
        };
        manager.pending.remove_all_matching(remove);
        manager.held.remove_all_matching(remove);
        for (auto const& name : changed)
            manager.process_queue(name);
        return manager.is_empty();
    });
}

bool WebLockRegistry::has_locks(WebLockClient const& client) const
{
    auto is_of_client = [&](Entry const& entry) { return entry.client == &client; };
    return any_of(m_managers, [&](auto const& manager) {
        return any_of(manager.held, is_of_client) || any_of(manager.pending, is_of_client);
    });
}

}
