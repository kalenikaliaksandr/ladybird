/*
 * Copyright (c) 2018-2020, Andreas Kling <andreas@ladybird.org>
 * Copyright (c) 2021, Daniel Bertalan <dani@danielbertalan.dev>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AddOnlyAtomicSet.h>
#include <AK/AllocationSampler.h>
#include <AK/Assertions.h>
#include <AK/Atomic.h>
#include <AK/FFIHelpers.h>
#include <AK/Platform.h>
#include <AK/StdLibExtras.h>
#include <AK/ThreadHeapReports.h>
#include <AK/Time.h>
#include <AK/kmalloc.h>

#if __has_feature(address_sanitizer) || defined(__SANITIZE_ADDRESS__) || defined(HAS_THREAD_SANITIZER)
// LeakSanitizer does not reliably trace references stored in mimalloc-managed
// AK containers, and ThreadSanitizer cannot see memory being freed on one thread
// and reused on another inside mimalloc, so sanitizer builds fall back to the
// system allocator.
#    define AK_USE_SYSTEM_ALLOCATOR_INSTRUMENTED 1
#else
#    include <mimalloc.h>
#    ifdef AK_OS_MACOS
#        include <mach/vm_statistics.h>
#    endif
#    if defined(AK_OS_LINUX)
#        include <sys/prctl.h>
#        include <sys/syscall.h>
#        include <unistd.h>
#    elif defined(AK_OS_WINDOWS)
// NB: AK/Windows.h must come last.
#        include <AK/Windows.h>
#    else
#        include <pthread.h>
#    endif
#endif

#ifdef AK_USE_SYSTEM_ALLOCATOR_INSTRUMENTED

#    ifdef AK_OS_MACOS
#        include <malloc/malloc.h>
#    else
#        include <malloc.h>
#    endif

void* ak_kcalloc(size_t count, size_t size)
{
    return calloc(count, size);
}

void* ak_kmalloc(size_t size)
{
    return malloc(size);
}

void* ak_kmalloc(HeapPartition, size_t size)
{
    return ak_kmalloc(size);
}

void* ak_kmalloc_aligned(size_t size, size_t alignment)
{
    void* ptr = nullptr;
    if (posix_memalign(&ptr, alignment, size) != 0)
        return nullptr;
    return ptr;
}

void* ak_kmalloc_aligned(HeapPartition, size_t size, size_t alignment)
{
    return ak_kmalloc_aligned(size, alignment);
}

void* ak_krealloc(void* ptr, size_t size)
{
    return realloc(ptr, size);
}

void* ak_krealloc(HeapPartition, void* ptr, size_t size)
{
    return ak_krealloc(ptr, size);
}

size_t ak_kmalloc_usable_size(void const* ptr)
{
#    ifdef AK_OS_MACOS
    return malloc_size(ptr);
#    else
    return malloc_usable_size(const_cast<void*>(ptr));
#    endif
}

void ak_kfree(void* ptr)
{
    free(ptr);
}

void ak_kmalloc_collect()
{
}

void ak_kmalloc_did_fork()
{
}

void ak_kmalloc_visit_heap_pages(HeapPartition, void (*)(size_t, size_t, size_t, void*), void*)
{
}

void AK::ThreadHeapReports::start()
{
}

void AK::ThreadHeapReports::report_current_thread()
{
}

void AK::ThreadHeapReports::for_each(void (*)(Report const&, void*), void*)
{
}

extern "C" void ladybird_did_start_short_lived_thread()
{
}

extern "C" void ladybird_did_end_short_lived_thread()
{
}

#else

#    if defined(AK_OS_LINUX) || defined(AK_OS_MACOS) || defined(AK_OS_WINDOWS)
static struct MimallocConfiguration {
    MimallocConfiguration()
    {
#        ifdef AK_OS_MACOS
        // Keep mimalloc allocations separate from IOAccelerator, which uses mimalloc's default tag of 100.
        mi_option_set_default(mi_option_os_tag, VM_MEMORY_APPLICATION_SPECIFIC_1);
        // Avoid eagerly committing segments/arenas and purge abandoned pages when threads exit.
        mi_option_set_default(mi_option_eager_commit, 0);
        mi_option_set_default(mi_option_arena_eager_commit, 0);
        mi_option_set_default(mi_option_abandoned_page_purge, 1);
#        elif defined(AK_OS_WINDOWS)
        mi_option_set_default(mi_option_eager_commit, 0);
        mi_option_set_default(mi_option_purge_delay, 100);
#        else
        // mimalloc otherwise purges with MADV_DONTNEED, and every later reuse of a purged page takes a page fault.
        mi_option_set_default(mi_option_purge_decommits, 0);
#        endif
    }
} s_mimalloc_configuration;
#    endif

// A mimalloc heap belongs to the thread that made it: only that thread may allocate from it, but any thread may free
// its memory. When the thread exits, mimalloc deletes its heaps, and what is still allocated stays valid until freed.
static constexpr size_t PARTITION_COUNT = to_underlying(HeapPartition::String) + 1;
AK_TLS_INITIAL_EXEC static thread_local constinit mi_heap_t* s_partition_heaps[PARTITION_COUNT] {};

static mi_heap_t* heap_for_partition(HeapPartition partition)
{
    if (partition == HeapPartition::General)
        return mi_heap_get_default();
    auto*& heap = s_partition_heaps[to_underlying(partition)];
    if (!heap) [[unlikely]]
        heap = mi_heap_new();
    return heap;
}

// NB: While sampling is off, this flag is all that an allocation or a free reads beyond what mimalloc does.
static constinit AK::Atomic<bool> s_allocation_sampling_is_on { false };

void AK::AllocationSampler::Detail::turn_on_in_allocator()
{
    s_allocation_sampling_is_on.store(true, AK::memory_order_release);
}

static bool allocation_sampling_is_on()
{
    return s_allocation_sampling_is_on.load(AK::memory_order_relaxed);
}

// NB: The sampler leaves out the frames of these functions and of AllocationSampler::Detail::did_allocate(), so each
//     has a frame of its own.
NEVER_INLINE static void* sampled_kcalloc(size_t count, size_t size)
{
    auto* pointer = mi_calloc(count, size);
    AK::AllocationSampler::Detail::did_allocate(pointer, count * size, HeapPartition::General);
    return pointer;
}

NEVER_INLINE static void* sampled_kmalloc(HeapPartition partition, size_t size)
{
    auto* pointer = partition == HeapPartition::General ? mi_malloc(size) : mi_heap_malloc(heap_for_partition(partition), size);
    AK::AllocationSampler::Detail::did_allocate(pointer, size, partition);
    return pointer;
}

NEVER_INLINE static void* sampled_kmalloc_aligned(HeapPartition partition, size_t size, size_t alignment)
{
    auto* pointer = partition == HeapPartition::General ? mi_malloc_aligned(size, alignment) : mi_heap_malloc_aligned(heap_for_partition(partition), size, alignment);
    AK::AllocationSampler::Detail::did_allocate(pointer, size, partition);
    return pointer;
}

// A reallocation counts as a free and an allocation.
NEVER_INLINE static void* sampled_krealloc(HeapPartition partition, void* pointer, size_t size)
{
    if (pointer)
        AK::AllocationSampler::Detail::will_free(pointer);
    auto* new_pointer = partition == HeapPartition::General ? mi_realloc(pointer, size) : mi_heap_realloc(heap_for_partition(partition), pointer, size);
    AK::AllocationSampler::Detail::did_allocate(new_pointer, size, partition);
    return new_pointer;
}

// NB: The sampler forgets the allocation before mimalloc can hand its address to another thread.
NEVER_INLINE static void sampled_kfree(void* pointer)
{
    if (pointer)
        AK::AllocationSampler::Detail::will_free(pointer);
    mi_free(pointer);
}

void* ak_kcalloc(size_t count, size_t size)
{
    if (allocation_sampling_is_on()) [[unlikely]]
        return sampled_kcalloc(count, size);
    return mi_calloc(count, size);
}

void* ak_kmalloc(size_t size)
{
    if (allocation_sampling_is_on()) [[unlikely]]
        return sampled_kmalloc(HeapPartition::General, size);
    return mi_malloc(size);
}

void* ak_kmalloc(HeapPartition partition, size_t size)
{
    if (allocation_sampling_is_on()) [[unlikely]]
        return sampled_kmalloc(partition, size);
    return mi_heap_malloc(heap_for_partition(partition), size);
}

void* ak_kmalloc_aligned(size_t size, size_t alignment)
{
    if (allocation_sampling_is_on()) [[unlikely]]
        return sampled_kmalloc_aligned(HeapPartition::General, size, alignment);
    return mi_malloc_aligned(size, alignment);
}

void* ak_kmalloc_aligned(HeapPartition partition, size_t size, size_t alignment)
{
    if (allocation_sampling_is_on()) [[unlikely]]
        return sampled_kmalloc_aligned(partition, size, alignment);
    return mi_heap_malloc_aligned(heap_for_partition(partition), size, alignment);
}

void* ak_krealloc(void* ptr, size_t size)
{
    if (allocation_sampling_is_on()) [[unlikely]]
        return sampled_krealloc(HeapPartition::General, ptr, size);
    return mi_realloc(ptr, size);
}

void* ak_krealloc(HeapPartition partition, void* ptr, size_t size)
{
    if (allocation_sampling_is_on()) [[unlikely]]
        return sampled_krealloc(partition, ptr, size);
    return mi_heap_realloc(heap_for_partition(partition), ptr, size);
}

size_t ak_kmalloc_usable_size(void const* ptr)
{
    return mi_usable_size(ptr);
}

void ak_kfree(void* ptr)
{
    if (allocation_sampling_is_on()) [[unlikely]]
        return sampled_kfree(ptr);
    mi_free(ptr);
}

static void report_thread_heaps_after_collection();

void ak_kmalloc_collect()
{
    // mi_collect() only visits the calling thread's default heap, so its partitions have to be collected separately.
    for (auto* heap : s_partition_heaps) {
        if (heap)
            mi_heap_collect(heap, true);
    }

    mi_collect(true);
    report_thread_heaps_after_collection();
}

void ak_kmalloc_visit_heap_pages(HeapPartition partition, void (*visit)(size_t, size_t, size_t, void*), void* context)
{
    auto* heap = partition == HeapPartition::General ? mi_heap_get_default() : s_partition_heaps[to_underlying(partition)];
    if (!heap)
        return;
    struct Visitor {
        void (*visit)(size_t, size_t, size_t, void*);
        void* context;
    } visitor { visit, context };
    auto visit_area = [](mi_heap_t const*, mi_heap_area_t const* area, void*, size_t, void* argument) {
        auto const& visitor = *static_cast<Visitor const*>(argument);
        visitor.visit(area->full_block_size, area->committed, area->used * area->full_block_size, visitor.context);
        return true;
    };
    mi_heap_visit_blocks(heap, false, visit_area, &visitor);
}

namespace AK::ThreadHeapReports {

static constexpr size_t maximum_reports = 256;
static Report s_reports[maximum_reports];
static size_t s_report_count;
static Atomic<bool> s_reports_lock { false };
static Atomic<bool> s_reports_are_on { false };
static u64 s_thread_that_started;

static u64 current_thread_id()
{
#    if defined(AK_OS_LINUX)
    return static_cast<u64>(syscall(SYS_gettid));
#    elif defined(AK_OS_MACOS) || defined(AK_OS_IOS)
    u64 id = 0;
    pthread_threadid_np(nullptr, &id);
    return id;
#    elif defined(AK_OS_WINDOWS)
    return GetCurrentThreadId();
#    else
    return reinterpret_cast<u64>(pthread_self());
#    endif
}

static void read_current_thread_name(char (&name)[thread_name_size])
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

static void lock_reports()
{
    while (s_reports_lock.exchange(true, memory_order_acquire))
        atomic_pause();
}

static void unlock_reports()
{
    s_reports_lock.store(false, memory_order_release);
}

static void store(Report const& report)
{
    lock_reports();
    // A thread keeps its entry. A new thread takes a free entry, else that of the thread that exited longest ago.
    Report* slot = nullptr;
    for (size_t i = 0; i < s_report_count && !slot; ++i) {
        if (s_reports[i].thread_id == report.thread_id && !s_reports[i].thread_exited)
            slot = &s_reports[i];
    }
    if (!slot && s_report_count < maximum_reports)
        slot = &s_reports[s_report_count++];
    if (!slot) {
        for (size_t i = 0; i < s_report_count; ++i) {
            if (s_reports[i].thread_exited && (!slot || s_reports[i].time_ns < slot->time_ns))
                slot = &s_reports[i];
        }
    }
    if (slot)
        *slot = report;
    unlock_reports();
}

static void report_heaps(bool thread_exited)
{
    Report report;
    report.thread_id = current_thread_id();
    read_current_thread_name(report.thread_name);
    report.thread_exited = thread_exited;
    for (size_t partition = 0; partition < partition_count; ++partition) {
        auto add_page = [](size_t, size_t committed, size_t used, void* context) {
            auto& totals = *static_cast<PartitionTotals*>(context);
            totals.committed += committed;
            totals.used += used;
            ++totals.pages;
        };
        ak_kmalloc_visit_heap_pages(static_cast<HeapPartition>(partition), add_page, &report.partitions[partition]);
    }
    report.time_ns = MonotonicTime::now().nanoseconds();
    store(report);
}

// NB: Destructors of thread-local objects run before mimalloc lets go of the heaps of the thread.
struct ReportAtExit {
    ~ReportAtExit()
    {
        if (armed)
            report_heaps(true);
    }
    bool armed { false };
};

void start()
{
    s_thread_that_started = current_thread_id();
    s_reports_are_on.store(true, memory_order_release);
}

void report_current_thread()
{
    if (!s_reports_are_on.load(memory_order_acquire))
        return;
    static thread_local ReportAtExit s_report_at_exit;
    s_report_at_exit.armed = true;
    report_heaps(false);
}

void for_each(void (*visit)(Report const&, void*), void* context)
{
    Report copies[maximum_reports];
    lock_reports();
    auto count = s_report_count;
    for (size_t i = 0; i < count; ++i)
        copies[i] = s_reports[i];
    unlock_reports();
    for (size_t i = 0; i < count; ++i)
        visit(copies[i], context);
}

}

static void report_thread_heaps_after_collection()
{
    if (!AK::ThreadHeapReports::s_reports_are_on.load(AK::memory_order_relaxed))
        return;
    if (AK::ThreadHeapReports::current_thread_id() == AK::ThreadHeapReports::s_thread_that_started)
        return;
    AK::ThreadHeapReports::report_current_thread();
}

void ak_kmalloc_did_fork()
{
    // mimalloc scrambles the links between free blocks with keys that it takes from a random number generator of each
    // heap. The fork copied the state of those generators, so this process would give its new pages the same keys as
    // every other copy.
    mi_thread_reseed_heaps();
}

// MADV_FREE leaves the pages in this process until the system runs short of memory. That pays off when they get reused
// soon, which is not what happens to the memory of a thread that ended. mimalloc reads this option each time it purges.
// NB: A thread that starts while another ends can leave the wrong value behind, until the next one of them. All that
//     costs is the choice between two ways to purge.
#    ifdef AK_OS_LINUX
static AK::Atomic<size_t> s_short_lived_thread_count { 0 };
#    endif

extern "C" void ladybird_did_start_short_lived_thread()
{
#    ifdef AK_OS_LINUX
    if (s_short_lived_thread_count.fetch_add(1) == 0)
        mi_option_set(mi_option_purge_decommits, 1);
#    endif
}

extern "C" void ladybird_did_end_short_lived_thread()
{
#    ifdef AK_OS_LINUX
    if (s_short_lived_thread_count.fetch_sub(1) == 1)
        mi_option_set(mi_option_purge_decommits, 0);
#    endif
}

#endif

// NB: Each library that links a Rust crate with a per-thread pool has a copy of that pool, and each copy adds its own
//     release function.
static AddOnlyAtomicSet<void (*)(), 8> s_idle_thread_memory_releases;

extern "C" void ladybird_add_idle_thread_memory_release(void (*release)())
{
    s_idle_thread_memory_releases.add(release);
}

void ak_release_idle_thread_memory()
{
    s_idle_thread_memory_releases.for_each([](auto* release) {
        release();
        return IterationDecision::Continue;
    });
}

extern "C" void ladybird_release_idle_thread_memory()
{
    ak_release_idle_thread_memory();
}
