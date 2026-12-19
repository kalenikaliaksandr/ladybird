/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AllocationSampler.h>
#include <AK/Atomic.h>
#include <AK/BitCast.h>
#include <AK/NumericLimits.h>
#include <AK/Optional.h>
#include <AK/Platform.h>
#include <AK/StackUnwinder.h>
#include <AK/StdLibExtras.h>
#include <AK/Time.h>
#include <math.h>

#if __has_feature(address_sanitizer) || defined(__SANITIZE_ADDRESS__) || defined(HAS_THREAD_SANITIZER)
// Sanitizer builds use the system allocator, whose allocations the sanitizers already track.
#    define AK_HAS_ALLOCATION_SAMPLER 0
#else
#    define AK_HAS_ALLOCATION_SAMPLER 1
#endif

#if AK_HAS_ALLOCATION_SAMPLER && !defined(AK_OS_WINDOWS)
#    include <pthread.h>
#    include <sched.h>
#    include <sys/mman.h>
#    include <unistd.h>
#endif
#if AK_HAS_ALLOCATION_SAMPLER && defined(AK_OS_LINUX)
#    include <sys/prctl.h>
#    include <sys/syscall.h>
#endif

#if AK_HAS_ALLOCATION_SAMPLER && defined(AK_OS_WINDOWS)
// NB: AK/Windows.h must come last.
#    include <AK/Windows.h>
#endif

namespace AK::AllocationSampler {

#if !AK_HAS_ALLOCATION_SAMPLER

bool start(Settings)
{
    return false;
}

State state()
{
    return {};
}

void for_each_row(void (*)(Row const&, void*), void*)
{
}

void for_each_own_mapping(void (*)(FlatPtr, size_t, void*), void*)
{
}

SuspendOnCurrentThread::SuspendOnCurrentThread() = default;

SuspendOnCurrentThread::~SuspendOnCurrentThread() = default;

void Detail::did_allocate(void*, size_t, HeapPartition)
{
}

void Detail::will_free(void*)
{
}

#else

// NB: Every table lives in memory that the profiler maps itself, so that taking a sample never allocates through the
//     functions that it samples. Taking a sample holds a lock; a free that finds its sample in the table of live
//     samples takes none.

static constexpr size_t maximum_supported_depth = 128;
// The frames of the profiler itself that a walk passes before it reaches the caller of the ak_k* function: those of
// did_allocate() and of the sampled_* function of kmalloc.cpp.
static constexpr size_t frames_of_profiler = 2;

static constexpr MemoryOrder relaxed = memory_order_relaxed;

// Written once by start(), which writes the mean interval last, so a thread that reads a mean interval sees the rest.
static size_t s_mean_interval;
static size_t s_maximum_depth;
static size_t s_large_allocation_size;
static i64 s_started_ns;
static Atomic<bool> s_started { false };

static Atomic<bool> s_lock { false };

static void lock_tables()
{
    size_t spins = 0;
    while (s_lock.exchange(true, memory_order_acquire)) {
        while (s_lock.load(relaxed)) {
            if (++spins < 64) {
                atomic_pause();
                continue;
            }
#    if defined(AK_OS_WINDOWS)
            SwitchToThread();
#    else
            sched_yield();
#    endif
        }
    }
}

static void unlock_tables()
{
    s_lock.store(false, memory_order_release);
}

// The memory that the profiler maps. An entry whose size is 0 was given back.
struct OwnMapping {
    FlatPtr start;
    size_t size;
};
static constexpr size_t maximum_own_mappings = 512;
static OwnMapping s_own_mappings[maximum_own_mappings];
static size_t s_own_mapping_count;

static void* map_memory(size_t size)
{
    if (atomic_load(&s_own_mapping_count, relaxed) == maximum_own_mappings)
        return nullptr;
#    if defined(AK_OS_WINDOWS)
    auto* address = VirtualAlloc(nullptr, size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    if (!address)
        return nullptr;
#    else
    auto* address = mmap(nullptr, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (address == MAP_FAILED)
        return nullptr;
#        if defined(AK_OS_LINUX) && defined(PR_SET_VMA) && defined(PR_SET_VMA_ANON_NAME)
    (void)prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, address, size, "allocation sampler");
#        endif
#    endif
    auto index = atomic_load(&s_own_mapping_count, relaxed);
    s_own_mappings[index] = { reinterpret_cast<FlatPtr>(address), size };
    atomic_store(&s_own_mapping_count, index + 1, memory_order_release);
    return address;
}

static void unmap_memory(void* address)
{
    auto count = atomic_load(&s_own_mapping_count, relaxed);
    for (size_t i = 0; i < count; ++i) {
        auto& mapping = s_own_mappings[i];
        if (mapping.start != reinterpret_cast<FlatPtr>(address))
            continue;
#    if defined(AK_OS_WINDOWS)
        VirtualFree(address, 0, MEM_RELEASE);
#    else
        munmap(address, mapping.size);
#    endif
        atomic_store(&mapping.size, static_cast<size_t>(0), relaxed);
        return;
    }
}

// The figures of a row: live, cumulative and peak, each as bytes, count, samples and variance.
static constexpr size_t live_figures = 0;
static constexpr size_t cumulative_figures = 4;
static constexpr size_t peak_figures = 8;

struct Entry {
    u64 key;
    u32 first_frame;
    u16 depth;
    u8 thread_name;
    u8 partition;
    i64 figures[12];
};

// Entries never move once added, and readers see those below the published count without taking the lock. The first
// entry takes the samples whose stacks do not fit.
static constexpr size_t entries_per_chunk = 1024;
static constexpr size_t maximum_entry_chunks = 128;
static Entry* s_entry_chunks[maximum_entry_chunks];
static size_t s_entry_count;
static constexpr u32 overflow_entry = 0;

static Entry& entry_at(size_t index)
{
    return atomic_load(&s_entry_chunks[index / entries_per_chunk], relaxed)[index % entries_per_chunk];
}

static constexpr size_t frames_per_chunk = 64 * 1024;
static constexpr size_t maximum_frame_chunks = 64;
static FlatPtr* s_frame_chunks[maximum_frame_chunks];
static size_t s_frame_count;

static FlatPtr const* frames_at(size_t first_frame)
{
    return atomic_load(&s_frame_chunks[first_frame / frames_per_chunk], relaxed) + first_frame % frames_per_chunk;
}

// Finds entries by key under the lock: entry index plus one, or 0 for an empty slot.
static u32* s_index;
static size_t s_index_capacity;

static constexpr size_t maximum_thread_names = 256;
static constexpr size_t thread_name_size = 16;
static char s_thread_names[maximum_thread_names][thread_name_size];
static size_t s_thread_name_count;

// The live samples, by address. A generation is a table of buckets of one cache line of addresses each, followed by
// a cache line of their samples. When the newest generation gets a quarter full, a generation four times as large
// takes new samples, and the older ones keep theirs until they are freed.
static constexpr size_t slots_per_bucket = 8;
struct LiveBucket {
    FlatPtr addresses[slots_per_bucket];
    u64 samples[slots_per_bucket];
};
struct LiveGeneration {
    LiveBucket* buckets;
    size_t bucket_bits;
    i64 count;
};
static constexpr size_t maximum_live_generations = 6;
static constexpr size_t first_live_generation_bucket_bits = 9;
static LiveGeneration s_live_generations[maximum_live_generations];
static size_t s_live_generation_count;

// Totals over the process. Frees change them without the lock.
static u64 s_samples;
static u64 s_large_samples;
static u64 s_sampled_frees;
static u64 s_untracked_samples;
static u64 s_overflowed_samples;
static u64 s_skipped_nested_allocations;
static i64 s_live_bytes;
static i64 s_live_count;
static i64 s_live_samples;
static i64 s_maximum_live_bytes;
static i64 s_high_water_bytes;
static i64 s_high_water_ns;
static u64 s_high_water_copies;

struct ThreadState {
    i64 bytes_until_sample { 0 };
    u64 random_state { 0 };
    FlatPtr stack_top { 0 };
    bool has_countdown { false };
    bool has_stack_top { false };
    bool is_sampling { false };
    u8 thread_name { 0 };
    u32 suspensions { 0 };
    char cached_thread_name[thread_name_size] {};
};

// NB: Trivially destructible, so that allocations of a thread that exits can still use it.
AK_TLS_INITIAL_EXEC static thread_local constinit ThreadState s_thread {};

static u64 mix(u64 value)
{
    value ^= value >> 30;
    value *= 0xbf58476d1ce4e5b9ULL;
    value ^= value >> 27;
    value *= 0x94d049bb133111ebULL;
    value ^= value >> 31;
    return value;
}

static u64 next_random(ThreadState& thread)
{
    auto value = thread.random_state;
    value ^= value >> 12;
    value ^= value << 25;
    value ^= value >> 27;
    thread.random_state = value;
    return value * 0x2545f4914f6cdd1dULL;
}

// An exponentially distributed number of bytes around the mean interval.
static i64 draw_interval(ThreadState& thread)
{
    auto uniform = (static_cast<double>(next_random(thread) >> 11) + 1.0) / 9007199254740992.0;
    return max<i64>(1, static_cast<i64>(-log(uniform) * static_cast<double>(s_mean_interval)));
}

static void start_countdown(ThreadState& thread)
{
    static Atomic<u64> s_thread_counter { 0 };
    auto seed = mix(reinterpret_cast<FlatPtr>(&thread) ^ static_cast<u64>(MonotonicTime::now().nanoseconds()) ^ mix(s_thread_counter.fetch_add(1, relaxed)));
    thread.random_state = seed ? seed : 1;
    thread.bytes_until_sample = draw_interval(thread);
    thread.has_countdown = true;
}

#    if defined(AK_OS_LINUX)
static bool is_main_thread()
{
    return syscall(SYS_gettid) == getpid();
}
#    endif

// The end of the calling thread's stack, or 0 where it cannot be told.
static FlatPtr current_thread_stack_top([[maybe_unused]] bool may_read_files)
{
#    if defined(AK_OS_MACOS) || defined(AK_OS_IOS)
    return reinterpret_cast<FlatPtr>(pthread_get_stackaddr_np(pthread_self()));
#    elif defined(AK_OS_WINDOWS)
    ULONG_PTR low_limit = 0;
    ULONG_PTR high_limit = 0;
    GetCurrentThreadStackLimits(&low_limit, &high_limit);
    return static_cast<FlatPtr>(high_limit);
#    elif defined(AK_OS_LINUX)
    // glibc finds the stack of the main thread in /proc/self/maps, which a sandbox can refuse to open.
    if (!may_read_files && is_main_thread())
        return 0;
    pthread_attr_t attributes;
    if (pthread_getattr_np(pthread_self(), &attributes) != 0)
        return 0;
    void* address = nullptr;
    size_t size = 0;
    auto result = pthread_attr_getstack(&attributes, &address, &size);
    pthread_attr_destroy(&attributes);
    return result == 0 ? reinterpret_cast<FlatPtr>(address) + size : 0;
#    else
    return 0;
#    endif
}

static void read_thread_name(char (&name)[thread_name_size])
{
    __builtin_memset(name, 0, thread_name_size);
#    if defined(AK_OS_LINUX)
    if (prctl(PR_GET_NAME, name, 0, 0, 0) != 0)
        name[0] = 0;
#    elif defined(AK_OS_MACOS) || defined(AK_OS_IOS)
    char long_name[64] {};
    if (pthread_getname_np(pthread_self(), long_name, sizeof(long_name)) == 0)
        __builtin_memcpy(name, long_name, thread_name_size - 1);
#    endif
    name[thread_name_size - 1] = 0;
}

static bool equal_names(char const (&a)[thread_name_size], char const (&b)[thread_name_size])
{
    return __builtin_memcmp(a, b, thread_name_size) == 0;
}

// The index of a thread name, or 0, the empty name, when the table is full. Holds the lock.
static u8 intern_thread_name(char const (&name)[thread_name_size])
{
    auto count = s_thread_name_count;
    for (size_t i = 0; i < count; ++i) {
        if (equal_names(s_thread_names[i], name))
            return static_cast<u8>(i);
    }
    if (count == maximum_thread_names)
        return 0;
    __builtin_memcpy(s_thread_names[count], name, thread_name_size);
    atomic_store(&s_thread_name_count, count + 1, memory_order_release);
    return static_cast<u8>(count);
}

static u64 key_of(FlatPtr const* frames, size_t depth, u8 thread_name, HeapPartition partition)
{
    u64 key = mix(depth + (static_cast<u64>(thread_name) << 16) + (static_cast<u64>(partition) << 24));
    for (size_t i = 0; i < depth; ++i)
        key = mix(key ^ frames[i]);
    return key;
}

// Holds the lock.
static bool grow_index()
{
    auto capacity = s_index_capacity ? s_index_capacity * 2 : 4096;
    auto* index = static_cast<u32*>(map_memory(capacity * sizeof(u32)));
    if (!index)
        return false;
    auto count = s_entry_count;
    for (size_t i = 0; i < count; ++i) {
        auto slot = entry_at(i).key & (capacity - 1);
        while (index[slot])
            slot = (slot + 1) & (capacity - 1);
        index[slot] = static_cast<u32>(i + 1);
    }
    if (s_index)
        unmap_memory(s_index);
    s_index = index;
    s_index_capacity = capacity;
    return true;
}

// The first frame of room for a stack of `depth` frames, or nothing when the frame chunks are full. Holds the lock.
static Optional<u32> allocate_frames(size_t depth)
{
    if (depth == 0)
        return 0;
    auto first = s_frame_count;
    if (first % frames_per_chunk + depth > frames_per_chunk)
        first = (first / frames_per_chunk + 1) * frames_per_chunk;
    auto chunk = first / frames_per_chunk;
    if (chunk >= maximum_frame_chunks)
        return {};
    if (!s_frame_chunks[chunk]) {
        auto* frames = static_cast<FlatPtr*>(map_memory(frames_per_chunk * sizeof(FlatPtr)));
        if (!frames)
            return {};
        atomic_store(&s_frame_chunks[chunk], frames, memory_order_release);
    }
    s_frame_count = first + depth;
    return static_cast<u32>(first);
}

// Adds an entry and publishes it, or returns nothing when the tables are full. Holds the lock.
static Optional<u32> add_entry(u64 key, FlatPtr const* frames, size_t depth, u8 thread_name, HeapPartition partition)
{
    auto index = s_entry_count;
    auto chunk = index / entries_per_chunk;
    if (chunk >= maximum_entry_chunks)
        return {};
    if ((index + 1) * 2 > s_index_capacity && !grow_index())
        return {};
    if (!s_entry_chunks[chunk]) {
        auto* entries = static_cast<Entry*>(map_memory(entries_per_chunk * sizeof(Entry)));
        if (!entries)
            return {};
        atomic_store(&s_entry_chunks[chunk], entries, memory_order_release);
    }
    auto first_frame = allocate_frames(depth);
    if (!first_frame.has_value())
        return {};
    if (depth > 0)
        __builtin_memcpy(const_cast<FlatPtr*>(frames_at(*first_frame)), frames, depth * sizeof(FlatPtr));

    auto& entry = entry_at(index);
    entry.key = key;
    entry.first_frame = *first_frame;
    entry.depth = static_cast<u16>(depth);
    entry.thread_name = thread_name;
    entry.partition = static_cast<u8>(partition);

    auto slot = key & (s_index_capacity - 1);
    while (s_index[slot])
        slot = (slot + 1) & (s_index_capacity - 1);
    s_index[slot] = static_cast<u32>(index + 1);
    atomic_store(&s_entry_count, index + 1, memory_order_release);
    return static_cast<u32>(index);
}

// Holds the lock.
static u32 find_or_add_entry(FlatPtr const* frames, size_t depth, u8 thread_name, HeapPartition partition)
{
    auto key = key_of(frames, depth, thread_name, partition);
    for (auto slot = key & (s_index_capacity - 1); s_index[slot]; slot = (slot + 1) & (s_index_capacity - 1)) {
        auto index = s_index[slot] - 1;
        auto const& entry = entry_at(index);
        if (entry.key != key || entry.depth != depth || entry.thread_name != thread_name || entry.partition != static_cast<u8>(partition) || index == overflow_entry)
            continue;
        if (depth == 0 || __builtin_memcmp(frames_at(entry.first_frame), frames, depth * sizeof(FlatPtr)) == 0)
            return index;
    }
    if (auto index = add_entry(key, frames, depth, thread_name, partition); index.has_value())
        return *index;
    atomic_fetch_add(&s_overflowed_samples, static_cast<u64>(1), relaxed);
    return overflow_entry;
}

static u64 hash_address(FlatPtr address)
{
    return (static_cast<u64>(address) >> 3) * 0x9e3779b97f4a7c15ULL;
}

static LiveBucket& bucket_of(LiveGeneration const& generation, u64 hash)
{
    return generation.buckets[hash >> (64 - generation.bucket_bits)];
}

// Holds the lock.
static bool add_live_generation()
{
    auto count = s_live_generation_count;
    if (count == maximum_live_generations)
        return false;
    auto bucket_bits = first_live_generation_bucket_bits + 2 * count;
    auto* buckets = static_cast<LiveBucket*>(map_memory((size_t { 1 } << bucket_bits) * sizeof(LiveBucket)));
    if (!buckets)
        return false;
    s_live_generations[count] = { buckets, bucket_bits, 0 };
    atomic_store(&s_live_generation_count, count + 1, memory_order_release);
    return true;
}

static bool insert_into_generation(LiveGeneration& generation, FlatPtr address, u64 hash, u64 sample)
{
    auto& bucket = bucket_of(generation, hash);
    for (size_t slot = 0; slot < slots_per_bucket; ++slot) {
        // NB: Only the holder of the lock fills a slot, so an empty slot stays empty until it does.
        if (atomic_load(&bucket.addresses[slot], relaxed) != 0)
            continue;
        atomic_store(&bucket.samples[slot], sample, relaxed);
        atomic_store(&bucket.addresses[slot], address, memory_order_release);
        atomic_fetch_add(&generation.count, static_cast<i64>(1), relaxed);
        return true;
    }
    return false;
}

// Holds the lock.
static bool insert_live_sample(FlatPtr address, u64 sample)
{
    auto hash = hash_address(address);
    auto const& newest = s_live_generations[s_live_generation_count - 1];
    auto slots = (size_t { 1 } << newest.bucket_bits) * slots_per_bucket;
    if (atomic_load(&newest.count, relaxed) * 4 > static_cast<i64>(slots))
        (void)add_live_generation();
    for (size_t generation = s_live_generation_count; generation-- > 0;) {
        if (insert_into_generation(s_live_generations[generation], address, hash, sample))
            return true;
    }
    // Every bucket that the address can go to is full.
    return add_live_generation() && insert_into_generation(s_live_generations[s_live_generation_count - 1], address, hash, sample);
}

struct Contribution {
    i64 bytes;
    i64 count;
    i64 variance;
};

static Contribution contribution_of(size_t usable_size, float weight)
{
    auto w = static_cast<double>(weight);
    auto bytes = static_cast<double>(usable_size);
    // NB: An allocation sampled with probability p weighs w = 1 / p, and adds (1 - p) / p^2 = w^2 - w times its
    //     squared size to the variance of the estimate.
    return {
        static_cast<i64>(bytes * w + 0.5),
        static_cast<i64>(w * count_scale + 0.5),
        static_cast<i64>((w * w - w) * bytes * bytes / variance_scale + 0.5),
    };
}

static void add_to_figures(Entry& entry, size_t first, Contribution const& contribution, i64 sign)
{
    atomic_fetch_add(&entry.figures[first], sign * contribution.bytes, relaxed);
    atomic_fetch_add(&entry.figures[first + 1], sign * contribution.count, relaxed);
    atomic_fetch_add(&entry.figures[first + 2], sign, relaxed);
    atomic_fetch_add(&entry.figures[first + 3], sign * contribution.variance, relaxed);
}

static u64 sample_word(u32 entry, float weight)
{
    return (static_cast<u64>(entry) << 32) | bit_cast<u32>(weight);
}

// Copies the live figures of every row to its peak figures when the live bytes pass the last high-water mark by a few
// percent, at most four times a second. Holds the lock.
static void copy_peak_if_new_high_water(i64 live_bytes)
{
    if (live_bytes > atomic_load(&s_maximum_live_bytes, relaxed))
        atomic_store(&s_maximum_live_bytes, live_bytes, relaxed);
    auto mark = atomic_load(&s_high_water_bytes, relaxed);
    if (live_bytes < mark + max<i64>(mark / 25, 256 * KiB))
        return;
    auto now = MonotonicTime::now().nanoseconds();
    if (now - atomic_load(&s_high_water_ns, relaxed) < 250'000'000)
        return;
    auto count = s_entry_count;
    for (size_t i = 0; i < count; ++i) {
        auto& entry = entry_at(i);
        for (size_t figure = 0; figure < 4; ++figure)
            atomic_store(&entry.figures[peak_figures + figure], atomic_load(&entry.figures[live_figures + figure], relaxed), relaxed);
    }
    atomic_store(&s_high_water_bytes, live_bytes, relaxed);
    atomic_store(&s_high_water_ns, now, relaxed);
    atomic_fetch_add(&s_high_water_copies, static_cast<u64>(1), relaxed);
}

struct StackRange {
    FlatPtr low;
    FlatPtr high;
};

static bool read_stack_words(void* context, FlatPtr address, FlatPtr* words)
{
    auto const& range = *static_cast<StackRange const*>(context);
    if (address < range.low || address >= range.high || range.high - address < 2 * sizeof(FlatPtr))
        return false;
    auto const* stack_words = reinterpret_cast<FlatPtr const*>(address);
    words[0] = stack_words[0];
    words[1] = stack_words[1];
    return true;
}

NEVER_INLINE static void take_sample(ThreadState& thread, void* pointer, size_t size, HeapPartition partition, float weight)
{
    if (!thread.has_stack_top) {
        thread.stack_top = current_thread_stack_top(false);
        thread.has_stack_top = true;
    }

    // NB: The walk reads only between this frame and the end of the stack of the thread, so a frame pointer that code
    //     without frame pointers left behind ends the walk rather than leading anywhere else.
    FlatPtr frames[maximum_supported_depth];
    size_t depth = 0;
    if (thread.stack_top) {
        auto frame_pointer = reinterpret_cast<FlatPtr>(__builtin_frame_address(0));
        StackRange range { frame_pointer, thread.stack_top };
        StackFrameWalk walk { 0, frame_pointer, read_stack_words, &range };
        for (size_t step = 0; depth < s_maximum_depth && step < s_maximum_depth + frames_of_profiler; ++step) {
            if (!walk.move_to_caller() || !walk.program_counter())
                break;
            if (step >= frames_of_profiler)
                frames[depth++] = walk.program_counter();
            if (!walk.frame_pointer())
                break;
        }
    }

    char name[thread_name_size];
    read_thread_name(name);
    auto contribution = contribution_of(ak_kmalloc_usable_size(pointer), weight);
    auto address = reinterpret_cast<FlatPtr>(pointer);
    auto is_large = size >= s_large_allocation_size;

    lock_tables();
    if (!equal_names(name, thread.cached_thread_name)) {
        thread.thread_name = intern_thread_name(name);
        __builtin_memcpy(thread.cached_thread_name, name, thread_name_size);
    }
    auto entry_index = find_or_add_entry(frames, depth, thread.thread_name, partition);
    auto& entry = entry_at(entry_index);
    add_to_figures(entry, cumulative_figures, contribution, 1);
    atomic_fetch_add(&s_samples, static_cast<u64>(1), relaxed);
    if (is_large)
        atomic_fetch_add(&s_large_samples, static_cast<u64>(1), relaxed);
    if (insert_live_sample(address, sample_word(entry_index, weight))) {
        add_to_figures(entry, live_figures, contribution, 1);
        atomic_fetch_add(&s_live_count, contribution.count, relaxed);
        atomic_fetch_add(&s_live_samples, static_cast<i64>(1), relaxed);
        auto live_bytes = atomic_fetch_add(&s_live_bytes, contribution.bytes, relaxed) + contribution.bytes;
        copy_peak_if_new_high_water(live_bytes);
    } else {
        atomic_fetch_add(&s_untracked_samples, static_cast<u64>(1), relaxed);
    }
    unlock_tables();
}

void Detail::did_allocate(void* pointer, size_t size, HeapPartition partition)
{
    auto mean_interval = atomic_load(&s_mean_interval, memory_order_acquire);
    if (!pointer || !mean_interval)
        return;
    auto& thread = s_thread;
    if (thread.suspensions) [[unlikely]]
        return;
    float weight = 1;
    if (size < s_large_allocation_size) {
        auto bytes = static_cast<i64>(max<size_t>(size, 1));
        thread.bytes_until_sample -= bytes;
        if (thread.bytes_until_sample > 0) [[likely]]
            return;
        if (!thread.has_countdown) {
            start_countdown(thread);
            thread.bytes_until_sample -= bytes;
            if (thread.bytes_until_sample > 0)
                return;
        }
        thread.bytes_until_sample = draw_interval(thread);
        weight = static_cast<float>(1.0 / -expm1(-static_cast<double>(bytes) / static_cast<double>(mean_interval)));
    }
    if (thread.is_sampling) {
        atomic_fetch_add(&s_skipped_nested_allocations, static_cast<u64>(1), relaxed);
        return;
    }
    thread.is_sampling = true;
    take_sample(thread, pointer, size, partition, weight);
    thread.is_sampling = false;
}

void Detail::will_free(void* pointer)
{
    auto address = reinterpret_cast<FlatPtr>(pointer);
    auto hash = hash_address(address);
    for (auto generation = atomic_load(&s_live_generation_count, memory_order_acquire); generation-- > 0;) {
        auto& live_generation = s_live_generations[generation];
        auto& bucket = bucket_of(live_generation, hash);
        for (size_t slot = 0; slot < slots_per_bucket; ++slot) {
            if (atomic_load(&bucket.addresses[slot], relaxed) != address)
                continue;
            auto sample = atomic_load(&bucket.samples[slot], relaxed);
            atomic_store(&bucket.addresses[slot], static_cast<FlatPtr>(0), memory_order_release);
            atomic_fetch_sub(&live_generation.count, static_cast<i64>(1), relaxed);

            auto contribution = contribution_of(ak_kmalloc_usable_size(pointer), bit_cast<float>(static_cast<u32>(sample)));
            add_to_figures(entry_at(sample >> 32), live_figures, contribution, -1);
            atomic_fetch_sub(&s_live_bytes, contribution.bytes, relaxed);
            atomic_fetch_sub(&s_live_count, contribution.count, relaxed);
            atomic_fetch_sub(&s_live_samples, static_cast<i64>(1), relaxed);
            atomic_fetch_add(&s_sampled_frees, static_cast<u64>(1), relaxed);
            return;
        }
    }
}

bool start(Settings settings)
{
    if (settings.mean_interval == 0)
        return false;
    bool expected = false;
    if (!s_started.compare_exchange_strong(expected, true))
        return false;

    s_maximum_depth = min(settings.maximum_depth, maximum_supported_depth);
    s_large_allocation_size = settings.mean_interval > NumericLimits<size_t>::max() / 16 ? NumericLimits<size_t>::max() : settings.mean_interval * 16;

    lock_tables();
    auto has_tables = add_live_generation() && add_entry(0, nullptr, 0, 0, HeapPartition::General).has_value();
    atomic_store(&s_thread_name_count, static_cast<size_t>(1), memory_order_release);
    unlock_tables();
    if (!has_tables)
        return false;

    s_thread.stack_top = current_thread_stack_top(true);
    s_thread.has_stack_top = true;
    s_started_ns = MonotonicTime::now().nanoseconds();
    atomic_store(&s_mean_interval, settings.mean_interval, memory_order_release);
    Detail::turn_on_in_allocator();
    return true;
}

State state()
{
    State state;
    if (!atomic_load(&s_mean_interval, memory_order_acquire))
        return state;
    state.running = true;
    state.mean_interval = s_mean_interval;
    state.maximum_depth = s_maximum_depth;
    state.large_allocation_size = s_large_allocation_size;
    state.started_ns = s_started_ns;
    state.samples = atomic_load(&s_samples, relaxed);
    state.large_samples = atomic_load(&s_large_samples, relaxed);
    state.sampled_frees = atomic_load(&s_sampled_frees, relaxed);
    state.untracked_samples = atomic_load(&s_untracked_samples, relaxed);
    state.overflowed_samples = atomic_load(&s_overflowed_samples, relaxed);
    state.skipped_nested_allocations = atomic_load(&s_skipped_nested_allocations, relaxed);
    state.live_bytes = atomic_load(&s_live_bytes, relaxed);
    state.live_count = atomic_load(&s_live_count, relaxed);
    state.live_samples = atomic_load(&s_live_samples, relaxed);
    state.maximum_live_bytes = atomic_load(&s_maximum_live_bytes, relaxed);
    state.high_water_bytes = atomic_load(&s_high_water_bytes, relaxed);
    state.high_water_ns = atomic_load(&s_high_water_ns, relaxed);
    state.high_water_copies = atomic_load(&s_high_water_copies, relaxed);
    state.rows = atomic_load(&s_entry_count, memory_order_acquire);
    for_each_own_mapping([](FlatPtr, size_t size, void* context) { *static_cast<size_t*>(context) += size; }, &state.own_bytes);
    return state;
}

void for_each_row(void (*visit)(Row const&, void*), void* context)
{
    auto count = atomic_load(&s_entry_count, memory_order_acquire);
    auto names = atomic_load(&s_thread_name_count, memory_order_acquire);
    for (size_t i = 0; i < count; ++i) {
        auto const& entry = entry_at(i);
        auto figures = [&](size_t first) {
            return Figures {
                atomic_load(&entry.figures[first], relaxed),
                atomic_load(&entry.figures[first + 1], relaxed),
                atomic_load(&entry.figures[first + 2], relaxed),
                atomic_load(&entry.figures[first + 3], relaxed),
            };
        };
        Row row;
        row.frames = { frames_at(entry.first_frame), entry.depth };
        if (entry.thread_name < names)
            row.thread_name = StringView { s_thread_names[entry.thread_name], __builtin_strlen(s_thread_names[entry.thread_name]) };
        row.partition = static_cast<HeapPartition>(entry.partition);
        row.is_overflow = i == overflow_entry;
        row.live = figures(live_figures);
        row.cumulative = figures(cumulative_figures);
        row.peak = figures(peak_figures);
        visit(row, context);
    }
}

SuspendOnCurrentThread::SuspendOnCurrentThread()
{
    ++s_thread.suspensions;
}

SuspendOnCurrentThread::~SuspendOnCurrentThread()
{
    --s_thread.suspensions;
}

void for_each_own_mapping(void (*visit)(FlatPtr, size_t, void*), void* context)
{
    auto count = atomic_load(&s_own_mapping_count, memory_order_acquire);
    for (size_t i = 0; i < count; ++i) {
        auto size = atomic_load(&s_own_mappings[i].size, relaxed);
        if (size)
            visit(s_own_mappings[i].start, size, context);
    }
}

#endif

}
