/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteBuffer.h>
#include <AK/ByteString.h>
#include <AK/Function.h>
#include <AK/JsonObject.h>
#include <AK/OwnPtr.h>
#include <AK/RefPtr.h>
#include <LibCore/Export.h>
#include <LibCore/Forward.h>

namespace Core {

// Owned by the process's main thread. Sampling and events run on that thread's event loop.
class CORE_API StatsLog {
    AK_MAKE_NONCOPYABLE(StatsLog);
    AK_MAKE_NONMOVABLE(StatsLog);

public:
    AK_ALLOC_WITH_KMALLOC;

    // The file in the directory that a measurement appends snapshot requests to, one JSON object per line.
    static constexpr StringView control_file_name = "control.ndjson"sv;
    // The file in the directory that turns on allocation sampling in each process that starts logging while it exists.
    static constexpr StringView allocation_sampling_file_name = "allocation-sampling.json"sv;

    // What a process adds to the snapshots that a measurement asks for.
    struct SnapshotHooks {
        // Gives back what the process can without changing what its caches keep, before a snapshot with the floor
        // option.
        Function<void()> release_for_floor;
        // Adds what the process knows about its memory to the data of a snapshot.
        Function<void(JsonObject&)> add_data;
    };

    // An empty directory leaves logging disabled, without opening a file or creating a timer.
    static ErrorOr<OwnPtr<StatsLog>> create(StringView directory, StringView process_name);
    static StatsLog* the();
    ~StatsLog();

    StringView directory() const { return m_directory; }
    StringView path() const { return m_path; }
    void start_sampling(Function<void(JsonObject&)> = {});
    void set_snapshot_hooks(SnapshotHooks);
    void event(StringView name, JsonObject data);

    // What every process reports in a snapshot: the figures of its allocators and the address ranges of mimalloc's
    // arenas. Also for processes that log from Rust.
    static void add_process_memory(JsonObject&);
    // Collects the allocator of the calling thread and gives its free pages back to the system at once.
    static void release_process_memory_for_floor();
    // Turns on allocation sampling if the directory has an allocation sampling file that asks for it. Call it on the
    // main thread before the sandbox. Also for processes that log from Rust.
    static void start_allocation_sampling_if_asked(StringView directory);

private:
    StatsLog(ByteString directory, ByteString path, ByteString process_name, NonnullOwnPtr<File>, OwnPtr<File> control_file);
    void sample();
    void answer_snapshot_requests();
    void take_snapshot(StringView request_line);
    void write_record(JsonObject);

    ByteString m_directory;
    ByteString m_path;
    ByteString m_process_name;
    NonnullOwnPtr<File> m_file;
    OwnPtr<File> m_control_file;
    ByteBuffer m_unread_requests;
    RefPtr<Timer> m_timer;
    Function<void(JsonObject&)> m_collect_values;
    SnapshotHooks m_snapshot_hooks;
};

}
