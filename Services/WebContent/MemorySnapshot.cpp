/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/HashTable.h>
#include <AK/JsonArray.h>
#include <AK/JsonObject.h>
#include <AK/QuickSort.h>
#include <LibFetch/Fetch/Fetching/EngineFetching.h>
#include <LibGC/BlockAllocator.h>
#include <LibGC/Heap.h>
#include <LibWeb/Bindings/MainThreadVM.h>
#include <LibWeb/CSS/StyleSheetImport.h>
#include <LibWeb/CSS/StyleSheetState.h>
#include <LibWeb/DOM/CharacterData.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/DOM/Element.h>
#include <LibWeb/DOM/ShadowRoot.h>
#include <LibWeb/HTML/DecodedImageData.h>
#include <LibWeb/HTML/EventLoop/EventLoop.h>
#include <LibWeb/HTML/Scripting/ScriptRegistry.h>
#include <LibWeb/HTML/SharedResourceRequest.h>
#include <LibWeb/Internals/Internals.h>
#include <LibWeb/Layout/LayoutRustFFI.h>
#include <WebContent/MemorySnapshot.h>

// NB: What the Rust code that holds the text of style sheets and scripts reports about it, without decompressing it, in
//     Libraries/LibWeb/Rust/src/css/parser/sheet_source_text.rs and
//     Libraries/LibWeb/Bindings/Rust/src/html/script_registry.rs.
extern "C" {
struct SheetSourceMemory {
    size_t bytes;
    bool is_compressed;
    bool is_static;
};
struct RuleListSourceMemory {
    SheetSourceMemory text;
    size_t rules;
    size_t parse_identity;
};
bool web_css_rule_list_source_memory(Web::CSS::Parser::ValueParserFFI::NativeRuleList const*, RuleListSourceMemory*);

struct ScriptSourceMemory {
    size_t length_in_code_units;
    u8 bytes_per_code_unit;
    bool is_parked;
    size_t bytes;
    size_t code_identity;
};
bool web_html_script_sources_memory(Web::HTML::RustScriptSources const*, u64 script_id, ScriptSourceMemory*);
}

namespace WebContent {

static constexpr size_t largest_items_listed = 20;

// The nodes of the document and of its shadow trees, and their text and attributes.
static JsonObject dom_inputs(Web::DOM::Document& document)
{
    u64 nodes = 0;
    u64 elements = 0;
    u64 text_nodes = 0;
    u64 text_code_units = 0;
    u64 attributes = 0;
    auto count = [&](Web::DOM::Node& node) {
        ++nodes;
        if (auto* element = as_if<Web::DOM::Element>(node)) {
            ++elements;
            attributes += element->attribute_list_as_last_written().size();
        } else if (node.is_text()) {
            ++text_nodes;
            text_code_units += static_cast<Web::DOM::CharacterData&>(node).length_in_utf16_code_units();
        }
        return Web::TraversalDecision::Continue;
    };
    document.for_each_in_inclusive_subtree(count);
    u64 shadow_roots = 0;
    document.for_each_shadow_root([&](Web::DOM::ShadowRoot& shadow_root) {
        ++shadow_roots;
        shadow_root.for_each_in_subtree(count);
    });
    JsonObject inputs;
    inputs.set("nodes"sv, nodes);
    inputs.set("elements"sv, elements);
    inputs.set("text_nodes"sv, text_nodes);
    inputs.set("text_code_units"sv, text_code_units);
    inputs.set("attributes"sv, attributes);
    inputs.set("shadow_roots"sv, shadow_roots);
    return inputs;
}

// The style sheets of the document and of its shadow trees, imported ones included. Documents that share a parse share
// its text, so totals count each parse once.
static JsonObject style_sheet_inputs(Web::DOM::Document& document)
{
    u64 sheets = 0;
    u64 top_level_rules = 0;
    u64 rules = 0;
    u64 source_bytes = 0;
    u64 compressed_sheets = 0;
    HashTable<size_t> parses;
    Function<void(Web::CSS::StyleSheetState&)> add_sheet = [&](Web::CSS::StyleSheetState& sheet) {
        ++sheets;
        top_level_rules += sheet.native_rules().size();
        RuleListSourceMemory memory {};
        if (web_css_rule_list_source_memory(sheet.native_rules().handle(), &memory) && parses.set(memory.parse_identity) == HashSetResult::InsertedNewEntry) {
            rules += memory.rules;
            if (!memory.text.is_static)
                source_bytes += memory.text.bytes;
            if (memory.text.is_compressed)
                ++compressed_sheets;
        }
        for (auto const& import : sheet.import_rules()) {
            if (auto* imported = import->loaded_style_sheet())
                add_sheet(*imported);
        }
    };
    document.style_scope().for_each_css_and_adopted_style_sheet(add_sheet);
    document.for_each_shadow_root([&](Web::DOM::ShadowRoot& shadow_root) {
        shadow_root.style_scope().for_each_css_and_adopted_style_sheet(add_sheet);
    });
    JsonObject inputs;
    inputs.set("count"sv, sheets);
    inputs.set("top_level_rules"sv, top_level_rules);
    inputs.set("parses"sv, parses.size());
    inputs.set("rules"sv, rules);
    inputs.set("source_bytes"sv, source_bytes);
    inputs.set("compressed"sv, compressed_sheets);
    return inputs;
}

// The scripts of the document's script registry, which holds their source code for as long as the document lives.
// Scripts that share their code count it once in the totals.
static JsonObject script_inputs(Web::DOM::Document& document)
{
    struct Script {
        String url;
        bool is_inline { false };
        ScriptSourceMemory memory {};
    };
    Vector<Script> scripts;
    HashTable<size_t> codes;
    u64 code_units = 0;
    u64 text_bytes = 0;
    u64 bytes = 0;
    u64 parked = 0;
    auto const& registry = document.script_registry();
    for (auto const& [script_id, description] : registry.scripts()) {
        Script script;
        if (!web_html_script_sources_memory(registry.sources(), script_id, &script.memory))
            continue;
        script.is_inline = description.is_inline_source;
        script.url = description.url.has_value() ? description.url->serialize() : description.display_url.to_well_formed_utf8();
        if (codes.set(script.memory.code_identity) == HashSetResult::InsertedNewEntry) {
            code_units += script.memory.length_in_code_units;
            text_bytes += script.memory.length_in_code_units * script.memory.bytes_per_code_unit;
            bytes += script.memory.bytes;
            if (script.memory.is_parked)
                ++parked;
        }
        scripts.append(move(script));
    }
    quick_sort(scripts, [](auto const& a, auto const& b) { return a.memory.length_in_code_units * a.memory.bytes_per_code_unit > b.memory.length_in_code_units * b.memory.bytes_per_code_unit; });
    JsonArray largest;
    for (size_t i = 0; i < min(scripts.size(), largest_items_listed); ++i) {
        auto const& script = scripts[i];
        JsonObject entry;
        entry.set("url"sv, script.url);
        entry.set("inline"sv, script.is_inline);
        entry.set("code_units"sv, script.memory.length_in_code_units);
        entry.set("bytes_per_code_unit"sv, script.memory.bytes_per_code_unit);
        entry.set("bytes"sv, script.memory.bytes);
        entry.set("parked"sv, script.memory.is_parked);
        largest.must_append(move(entry));
    }
    JsonObject inputs;
    inputs.set("count"sv, scripts.size());
    inputs.set("codes"sv, codes.size());
    inputs.set("code_units"sv, code_units);
    // NB: What the texts take up while present, and what they take up now, with the parked ones compressed.
    inputs.set("text_bytes"sv, text_bytes);
    inputs.set("bytes"sv, bytes);
    inputs.set("parked"sv, parked);
    inputs.set("largest"sv, move(largest));
    return inputs;
}

// The images that the document requested, each decoded image once. Bytes are what the image data reports as its memory:
// the encoded bytes it keeps and its current frame.
static JsonObject image_inputs(Web::DOM::Document& document)
{
    struct Image {
        String url;
        Web::HTML::DecodedImageData const* data { nullptr };
        size_t bytes { 0 };
    };
    Vector<Image> images;
    HashTable<Web::HTML::DecodedImageData const*> seen;
    u64 bytes = 0;
    for (auto const& [key, request] : document.shared_resource_requests()) {
        if (!request)
            continue;
        auto data = request->image_data();
        if (!data || seen.set(data.ptr()) != HashSetResult::InsertedNewEntry)
            continue;
        // NB: As DecodedImageData::external_memory_size() and natural_size() do, which LibWeb does not export.
        auto const& type_info = data->type_info();
        auto image_bytes = type_info.external_memory_size ? type_info.external_memory_size(reinterpret_cast<GC::Cell const*>(data.ptr())) : 0;
        Image image { request->url().serialize(), data.ptr(), image_bytes };
        bytes += image.bytes;
        images.append(move(image));
    }
    quick_sort(images, [](auto const& a, auto const& b) { return a.bytes > b.bytes; });
    JsonArray largest;
    for (size_t i = 0; i < min(images.size(), largest_items_listed); ++i) {
        auto const& image = images[i];
        JsonObject entry;
        entry.set("url"sv, image.url);
        entry.set("bytes"sv, image.bytes);
        entry.set("vector"sv, image.data->is_vector());
        // NB: The natural size of a vector image can take a style update of its document, which a snapshot leaves out.
        if (!image.data->is_vector()) {
            Web::Layout::RustFFI::FfiNaturalSize size {};
            Web::Layout::RustFFI::rust_image_data_natural_size(const_cast<Web::HTML::DecodedImageData*>(image.data), 0, &size);
            if (size.width.has_value())
                entry.set("width"sv, size.width->to_double());
            if (size.height.has_value())
                entry.set("height"sv, size.height->to_double());
        }
        largest.must_append(move(entry));
    }
    JsonObject inputs;
    inputs.set("count"sv, images.size());
    inputs.set("bytes"sv, bytes);
    inputs.set("largest"sv, move(largest));
    return inputs;
}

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
        auto inputs = dom_inputs(*document);
        inputs.set("style_sheets"sv, style_sheet_inputs(*document));
        inputs.set("scripts"sv, script_inputs(*document));
        inputs.set("images"sv, image_inputs(*document));
        entry.set("inputs"sv, move(inputs));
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
