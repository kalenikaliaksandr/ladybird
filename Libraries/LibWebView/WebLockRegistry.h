/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/WeakPtr.h>
#include <AK/kmalloc.h>
#include <LibIPC/Connection.h>
#include <LibWebCommon/StorageAPI/StorageKey.h>
#include <LibWebCommon/WebLocks/Messages.h>
#include <LibWebView/Export.h>
#include <LibWebView/Forward.h>

namespace WebView {

class WEBVIEW_API WebLockClient {
public:
    virtual ~WebLockClient();
    virtual void send_web_lock_notice(Web::WebLocks::Notice) = 0;

    void submit_web_lock_command(BrowsingSession const&, CanonicalEnvironmentSettingsObject const&, Web::WebLocks::Command);
    bool hold_again(BrowsingSession const&, CanonicalEnvironmentSettingsObject const&, Web::WebLocks::Command);
    void add_dedicated_worker(Web::HTML::EnvironmentId const&, u64 token, WebWorkerClient&);
    // Those of its workers as well.
    void for_each_dedicated_worker(Function<void(WebWorkerClient const&)> const&) const;
    bool has_dedicated_worker(IPC::ConnectionBase const&) const;
    void end_web_lock_client();
    void end_web_lock_environment(Web::HTML::EnvironmentId const&);

private:
    struct Worker {
        Web::HTML::EnvironmentId owner;
        u64 token;
        WeakPtr<WebWorkerClient> client;
    };
    void remove_web_locks(Optional<Web::HTML::EnvironmentId> const&, Optional<u64> worker_token = {});
    Vector<Worker> m_workers;
    bool m_ended { false };
};

class WEBVIEW_API WebLockRegistry {
public:
    AK_ALLOC_WITH_KMALLOC;

    static WebLockRegistry& the();

    struct Key {
        u64 session_id;
        Web::StorageAPI::StorageKey storage_key;
        Utf16String top_level_site;
        bool operator==(Key const&) const = default;
    };

    void handle(WebLockClient&, Key const&, Web::WebLocks::Command);

    // Grants a page that is loaded from a file a lock that it held when it was saved. Returns false if another client
    // holds the lock or waits for it.
    bool hold_again(WebLockClient&, Key const&, Web::WebLocks::Command);

    void remove(WebLockClient&, Optional<Web::HTML::EnvironmentId> const&);
    // Whether the client holds or waits for a lock.
    bool has_locks(WebLockClient const&) const;

private:
    struct Entry {
        WebLockClient* client;
        u64 id;
        Web::WebLocks::LockInfo info;
    };
    struct Manager {
        Key key;
        Vector<Entry> held;
        Vector<Entry> pending;

        bool can_share_with_holders(Web::WebLocks::LockInfo const&) const;
        void process_queue(Utf16String const&);
        void handle(WebLockClient&, Web::WebLocks::Command);
        bool hold_again(WebLockClient&, Web::WebLocks::Command);
        bool is_empty() const { return held.is_empty() && pending.is_empty(); }
    };
    size_t ensure_manager(Key const&);

    Vector<Manager> m_managers;
};

}
