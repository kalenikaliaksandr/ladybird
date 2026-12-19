/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Types.h>
#include <AK/kmalloc.h>

// A process-wide table of the heaps of each thread, as the thread last reported them. A thread can only visit its own
// heaps, so free space in the heaps of other threads is otherwise out of reach of a snapshot on the main thread. Once
// start() runs, ak_kmalloc_collect() reports the heaps of the calling thread unless it is the thread that called start(),
// and a thread that reported once reports again when it exits. Reports change nothing about when memory is released.
namespace AK::ThreadHeapReports {

static constexpr size_t partition_count = to_underlying(HeapPartition::String) + 1;
static constexpr size_t thread_name_size = 16;

struct PartitionTotals {
    size_t committed { 0 };
    size_t used { 0 };
    size_t pages { 0 };
};

struct Report {
    u64 thread_id { 0 };
    char thread_name[thread_name_size] {};
    // Monotonic nanoseconds, as AK::MonotonicTime counts them.
    i64 time_ns { 0 };
    bool thread_exited { false };
    PartitionTotals partitions[partition_count];
};

// Turns reports on for the rest of the life of the process. The calling thread does not report; a snapshot visits its
// heaps itself.
void start();

// Reports the heaps of the calling thread if reports are on.
void report_current_thread();

// Visits a copy of each report. Reports of threads that exited stay until the table needs their place.
void for_each(void (*visit)(Report const&, void* context), void* context);

}
