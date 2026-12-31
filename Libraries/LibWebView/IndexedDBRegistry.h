/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteBuffer.h>
#include <AK/Function.h>
#include <AK/HashMap.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/Optional.h>
#include <AK/String.h>
#include <AK/Time.h>
#include <AK/kmalloc.h>
#include <LibWebCommon/IndexedDB/Backend.h>
#include <LibWebCommon/Page/PageId.h>
#include <LibWebView/Export.h>
#include <LibWebView/Forward.h>

namespace WebView {

class WEBVIEW_API IndexedDBClientOwner {
public:
    virtual ~IndexedDBClientOwner() = default;

    virtual void indexed_db_events(u64 client_id, ByteBuffer events) = 0;

    // A client of the owner changed a database. The page is the one that the client was connected for.
    virtual void indexed_db_client_wrote(Optional<Web::PageId>) { }
};

struct ParkedIndexedDBClient {
    String storage_key;
    Vector<Web::IndexedDB::ParkedConnection> connections;
};

// Hub binds clients to storage keys derived from their environments; agents can't choose a storage key.
class WEBVIEW_API IndexedDBRegistry {
public:
    AK_ALLOC_WITH_KMALLOC;

    static IndexedDBRegistry& the();

    Optional<u64> connect(BrowsingSession&, String const& storage_key, IndexedDBClientOwner&, Optional<Web::PageId> = {});

    ErrorOr<Vector<ParkedIndexedDBClient>> clients_of(IndexedDBClientOwner const&) const;

    // Returns false for a request that doesn't decode, which marks the process that sent it as misbehaving.
    bool handle_request(IndexedDBClientOwner&, u64 client_id, ReadonlyBytes request);

    // Answers what the developer tools ask of a client's databases. Returns none for a question that is for another
    // process's client, or doesn't decode.
    Optional<ByteBuffer> inspect(IndexedDBClientOwner&, u64 client_id, ReadonlyBytes inspection);

    void disconnect(IndexedDBClientOwner&, u64 client_id);
    void remove_owner(IndexedDBClientOwner&);
    void remove_session(u64 session_id);

    bool clear_site_data_since(BrowsingSession&, UnixDateTime, Function<bool(String const& storage_key)> const& matches = {});
    void clear_site_data_of(BrowsingSession&, String const& storage_key);

    u64 usage(BrowsingSession&, String const& storage_key);
    // Another one after each change of a database of the storage key.
    String state_of_writes(BrowsingSession&, String const& storage_key);

private:
    IndexedDBRegistry() = default;

    bool clear_storage_keys(BrowsingSession&, ReadonlySpan<String> storage_keys);

    struct Client {
        u64 session_id { 0 };
        String storage_key;
        IndexedDBClientOwner* owner { nullptr };
        Optional<Web::PageId> page_id;
    };

    Web::IndexedDB::Backend& backend_for_session(BrowsingSession&);
    Web::IndexedDB::Backend& backend_of_client(Client const&);
    void deliver_events(Web::IndexedDB::Backend&);

    HashMap<u64, NonnullOwnPtr<Web::IndexedDB::Backend>> m_backends;
    HashMap<u64, Client> m_clients;
    u64 m_next_client_id { 0 };
};

}
