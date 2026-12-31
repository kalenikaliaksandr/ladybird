/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteBuffer.h>
#include <AK/Function.h>
#include <AK/Noncopyable.h>
#include <AK/Optional.h>
#include <AK/Span.h>
#include <AK/String.h>
#include <AK/StringView.h>
#include <AK/Time.h>
#include <AK/Vector.h>
#include <AK/kmalloc.h>
#include <LibWebCommon/Export.h>

namespace Web::FFI {

struct IndexedDbBackend;

}

namespace Web::IndexedDB {

// Persistence receives opaque metadata and record rows; writes between begin_write() and end_write() are atomic.
class WEBCOMMON_API BackendPersistence {
public:
    virtual ~BackendPersistence() = default;

    // The last write of a database is the one that end_write() got last for it, or 0.
    using OnDatabase = Function<void(ReadonlyBytes name, ReadonlyBytes metadata, u64 last_write)>;
    // A record has no value here if it is larger than what load() was asked for, only its length.
    using OnRecord = Function<void(ReadonlyBytes database, u64 store, ReadonlyBytes key, Optional<ReadonlyBytes> value, size_t value_length, ReadonlyBytes index_keys)>;
    // Returns whether every row could be read; none is handed over if not.
    virtual bool load(StringView storage_key, size_t largest_value, OnDatabase const&, OnRecord const&) = 0;

    // The value of a record's row, if there is one that could be read.
    virtual Optional<ByteBuffer> read_value(StringView storage_key, ReadonlyBytes database, u64 store, ReadonlyBytes key) = 0;

    virtual void begin_write(StringView storage_key, ReadonlyBytes database) = 0;
    virtual void put_metadata(ReadonlyBytes metadata) = 0;
    virtual void put_record(u64 store, ReadonlyBytes key, ReadonlyBytes value, ReadonlyBytes index_keys) = 0;
    virtual void delete_record(u64 store, ReadonlyBytes key) = 0;
    virtual void delete_store(u64 store) = 0;
    virtual void delete_database() = 0;
    // Returns whether the changes were made.
    // A durable write returns only once its changes have reached the disk. The last write is the time of this one, in
    // milliseconds since the epoch.
    virtual bool end_write(u64 last_write, bool durable) = 0;

    // Delete all databases and records of the storage key in a single transaction.
    virtual bool delete_storage_key(StringView storage_key) = 0;
};

struct ParkedConnection {
    u64 id;
    Vector<u16> name;
    u64 version;
};

class WEBCOMMON_API Backend {
    AK_MAKE_NONCOPYABLE(Backend);
    AK_MAKE_NONMOVABLE(Backend);

public:
    AK_ALLOC_WITH_KMALLOC;

    Backend();

    // A backend that keeps its databases between runs in the persistence, which must outlive it.
    explicit Backend(BackendPersistence&);

    ~Backend();

    void connect_client(u64 client_id, StringView storage_key);
    ErrorOr<Vector<ParkedConnection>> connections_of(u64 client_id) const;
    ErrorOr<void> connect_again(u64 client_id, StringView storage_key, ReadonlySpan<ParkedConnection>);
    void disconnect_client(u64 client_id);

    // Returns false for bytes that don't decode as a request.
    bool handle_request(u64 client_id, ReadonlyBytes request);

    // Answers what the developer tools ask of a client's databases, encoded; none for bytes that don't decode as a
    // question.
    Optional<ByteBuffer> inspect(u64 client_id, ReadonlyBytes inspection);

    // Hands over each client's events since the last call, as one encoded list per client.
    void take_events(Function<void(u64 client_id, ReadonlyBytes events)> const&);

    // Hands over the databases that were upgraded or deleted since the last call.
    void take_replaced_databases(Function<void(String const& storage_key, ReadonlySpan<u16> name)> const&);

    Vector<String> storage_keys_written_since(UnixDateTime) const;
    // Another one after each change of a database of the storage key. It knows only the databases that were used in this
    // run, which are all if nothing persists them.
    String state_of_writes(StringView storage_key) const;

    u64 usage(StringView storage_key);

    // Aborts transactions and closes connections. Returns false, keeping affected databases, if row deletion fails.
    bool clear_storage_key(StringView storage_key);

private:
    FFI::IndexedDbBackend* m_backend { nullptr };
};

}
