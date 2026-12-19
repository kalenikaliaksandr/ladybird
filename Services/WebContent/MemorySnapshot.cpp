/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/JsonArray.h>
#include <AK/JsonObject.h>
#include <LibFetch/Fetch/Fetching/EngineFetching.h>
#include <LibGC/BlockAllocator.h>
#include <LibGC/Heap.h>
#include <LibWeb/Bindings/MainThreadVM.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/HTML/EventLoop/EventLoop.h>
#include <LibWeb/Internals/Internals.h>
#include <WebContent/MemorySnapshot.h>

namespace WebContent {

void add_memory_snapshot(GC::Heap& heap, JsonObject& data)
{
    data.set("gc"sv, heap.census());

    // NB: The address range of the heap region tells the GC's memory apart where the kernel does not show the names of
    //     mappings.
    JsonObject heap_region;
    heap_region.set("start"sv, GC::BlockAllocator::heap_region_start());
    heap_region.set("end"sv, GC::BlockAllocator::heap_region_end());
    heap_region.set("kind"sv, "gc"sv);
    heap_region.set("owner"sv, "heap"sv);
    JsonArray mappings;
    mappings.must_append(move(heap_region));
    data.set("mappings"sv, move(mappings));

    JsonArray documents;
    auto all_documents = Web::HTML::main_thread_event_loop().documents_in_this_event_loop_matching([](auto&) { return true; });
    for (auto const& document : all_documents) {
        JsonObject entry;
        if (auto const& id = document->optional_id(); id.has_value())
            entry.set("id"sv, MUST(String::formatted("{}", *id)));
        entry.set("url"sv, document->url().serialize());
        // NB: Only these documents have render state that the reports can read.
        auto has_render_state = document->is_fully_active() && document->navigable() && !document->is_decoded_svg();
        entry.set("fully_active"sv, has_render_state);
        if (has_render_state) {
            entry.set("style"sv, Web::Internals::Internals::style_memory_report_of(*document));
            entry.set("layout"sv, Web::Internals::Internals::layout_memory_report_of(*document));
        }
        documents.must_append(move(entry));
    }
    data.set("documents"sv, move(documents));

    auto http_memory_cache = Web::Fetch::Fetching::http_memory_cache_usage();
    JsonObject caches;
    caches.set("http_memory_cache_bytes"sv, http_memory_cache.bytes_in_memory);
    caches.set("http_memory_cache_mapped_bodies"sv, http_memory_cache.mapped_bodies);
    caches.set("http_memory_cache_partitions"sv, http_memory_cache.partitions);
    data.set("caches"sv, move(caches));

    JsonObject workers;
    workers.set("agents"sv, Web::Bindings::worker_agent_count());
    data.set("workers"sv, move(workers));
}

}
