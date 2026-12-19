/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Noncopyable.h>
#include <AK/Span.h>
#include <AK/StringView.h>
#include <AK/Types.h>
#include <AK/kmalloc.h>

// A sampling profiler of the live allocations that go through the ak_k* functions, on every thread. It is off until
// start() turns it on, and while it is off an allocation or a free reads one flag and does nothing else.
//
// A thread samples an allocation each time it has allocated a random number of bytes, with an exponential distribution
// around the mean interval, so an allocation of s bytes is sampled with probability 1 - exp(-s / mean), and a sample
// weighs the inverse of that. Allocations of at least large_allocation_size are always sampled, with weight 1. Each
// sample adds its weighted usable size to the figures of its call stack, thread name and heap partition, and a free of
// a sampled allocation takes them away again.
namespace AK::AllocationSampler {

struct Settings {
    // The mean of the bytes that a thread allocates between two samples.
    size_t mean_interval { 32 * KiB };
    // The most return addresses that a sample keeps.
    size_t maximum_depth { 64 };
};

// Weighted counts are in these units, so that the fractions of allocations add up.
static constexpr i64 count_scale = 1 << 16;
// Variances are in these units of square bytes, so that they fit.
static constexpr i64 variance_scale = 1 << 20;

// Turns sampling on for the rest of the life of the process. Call it on the main thread before the sandbox, since the
// stack bounds of the main thread come from a file. Returns false where the build has no sampler, where sampling runs
// already, or where the settings switch it off.
bool start(Settings);

struct Figures {
    // The weighted usable bytes of the allocations.
    i64 bytes { 0 };
    // The weighted number of allocations, in units of count_scale.
    i64 count { 0 };
    // The samples behind the figures.
    i64 samples { 0 };
    // An unbiased estimate of the variance of `bytes`, in units of variance_scale.
    i64 variance { 0 };
};

// One call stack of one thread name and heap partition.
struct Row {
    // Return addresses, minus one, from the caller of the ak_k* function outwards. Empty for the row that takes the
    // samples whose stacks did not fit in the tables.
    ReadonlySpan<FlatPtr> frames;
    StringView thread_name;
    HeapPartition partition { HeapPartition::General };
    bool is_overflow { false };
    // The allocations that are still live.
    Figures live;
    // Every sampled allocation since sampling started, freed or not.
    Figures cumulative;
    // The live figures at the moment of the last copy, which is taken when the sampled live bytes of the process reach
    // a new high-water mark.
    Figures peak;
};

struct State {
    bool running { false };
    size_t mean_interval { 0 };
    size_t maximum_depth { 0 };
    size_t large_allocation_size { 0 };
    // Monotonic nanoseconds, as AK::MonotonicTime counts them.
    i64 started_ns { 0 };
    u64 samples { 0 };
    u64 large_samples { 0 };
    u64 sampled_frees { 0 };
    // Samples that a free cannot find, because the table of live samples was full. They count in the cumulative figures.
    u64 untracked_samples { 0 };
    // Samples whose stack went to the overflow row, because the table of stacks or of frames was full.
    u64 overflowed_samples { 0 };
    // Allocations that the profiler made itself while taking a sample, which are never sampled.
    u64 skipped_nested_allocations { 0 };
    i64 live_bytes { 0 };
    i64 live_count { 0 };
    i64 live_samples { 0 };
    i64 maximum_live_bytes { 0 };
    // The live bytes of the process when the peak figures were last copied, and when that was.
    i64 high_water_bytes { 0 };
    i64 high_water_ns { 0 };
    u64 high_water_copies { 0 };
    size_t rows { 0 };
    // Memory that the profiler maps for its tables.
    size_t own_bytes { 0 };
};

State state();

// Visits every row. The figures of a row can change during the visit, and rows can be added.
void for_each_row(void (*visit)(Row const&, void* context), void* context);

// Visits the memory that the profiler mapped for its tables.
void for_each_own_mapping(void (*visit)(FlatPtr start, size_t size, void* context), void* context);

// Leaves the allocations of the calling thread out of the samples while it lives, such as those that a snapshot makes
// for itself. Frees of sampled allocations still count. Nests.
class SuspendOnCurrentThread {
    AK_MAKE_NONCOPYABLE(SuspendOnCurrentThread);
    AK_MAKE_NONMOVABLE(SuspendOnCurrentThread);

public:
    SuspendOnCurrentThread();
    ~SuspendOnCurrentThread();
};

namespace Detail {

// What the ak_k* functions call while sampling is on.
void did_allocate(void* pointer, size_t size, HeapPartition);
void will_free(void* pointer);

// Makes the ak_k* functions call the ones above. Defined in kmalloc.cpp.
void turn_on_in_allocator();

}

}
