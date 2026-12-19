/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AllocationSampler.h>
#include <AK/Array.h>
#include <AK/HashMap.h>
#include <AK/JsonArray.h>
#include <AK/JsonValue.h>
#include <AK/LexicalPath.h>
#include <AK/QuickSort.h>
#include <AK/StringBuilder.h>
#include <AK/ThreadHeapReports.h>
#include <AK/Time.h>
#include <AK/kmalloc.h>
#include <LibCore/Directory.h>
#include <LibCore/EventLoop.h>
#include <LibCore/File.h>
#include <LibCore/StatsLog.h>
#include <LibCore/System.h>
#include <LibCore/Timer.h>

#if !__has_feature(address_sanitizer) && !defined(__SANITIZE_ADDRESS__) && !defined(HAS_THREAD_SANITIZER)
#    include <mimalloc-stats.h>
#    include <mimalloc.h>
#    define HAVE_MIMALLOC 1
#endif

#if defined(__GLIBC__)
#    include <malloc.h>
#    if __GLIBC_PREREQ(2, 33)
#        define HAVE_MALLINFO2 1
#    endif
#endif

namespace Core {

// NB: Not a static data member, since a thread-local member of a DLL-exported class cannot be exported.
static constinit thread_local StatsLog* s_instance = nullptr;

StatsLog* StatsLog::the()
{
    return s_instance;
}

static OwnPtr<File> open_control_file(ByteString const& path)
{
    // NB: Opening the file for appending creates it, so that the file this process reads from exists.
    if (auto creator = File::open(path, File::OpenMode::Write | File::OpenMode::Append | File::OpenMode::NoFollow, 0600); creator.is_error()) {
        warnln("Could not create stats control file '{}': {}", path, creator.error());
        return {};
    }
    auto file = File::open(path, File::OpenMode::Read | File::OpenMode::NoFollow | File::OpenMode::Nonblocking);
    if (file.is_error()) {
        warnln("Could not open stats control file '{}': {}", path, file.error());
        return {};
    }
    // Requests written before this process started are not for it.
    if (auto result = file.value()->seek(0, SeekMode::FromEndPosition); result.is_error()) {
        warnln("Could not seek in stats control file '{}': {}", path, result.error());
        return {};
    }
    return file.release_value();
}

ErrorOr<OwnPtr<StatsLog>> StatsLog::create(StringView directory, StringView process_name)
{
    if (directory.is_empty())
        return OwnPtr<StatsLog> {};
    if (!LexicalPath(directory).is_absolute())
        return Error::from_string_literal("--stats-log-dir must be an absolute path");
    VERIFY(!s_instance);
    if (auto result = Directory::create(directory, Directory::CreateDirectories::Yes); result.is_error()) {
        warnln("Could not create stats log directory '{}': {}", directory, result.error());
        return result.release_error();
    }
    start_allocation_sampling_if_asked(directory);
    AK::ThreadHeapReports::start();
    // NB: The control file is opened before the log exists, so a process whose log a measurement sees reads every
    //     request that the measurement writes from then on.
    auto control_file = open_control_file(ByteString::formatted("{}/{}", directory, control_file_name));
    auto path = ByteString::formatted("{}/{}.{}.jsonl", directory, process_name, System::getpid());
    auto file = File::open(path, File::OpenMode::Write | File::OpenMode::Append | File::OpenMode::NoFollow | File::OpenMode::Nonblocking, 0600);
    if (file.is_error()) {
        warnln("Could not open stats log '{}': {}", path, file.error());
        return file.release_error();
    }
    if (!S_ISREG(TRY(file.value()->stat()).st_mode)) {
        warnln("Stats log '{}' is not a regular file", path);
        return Error::from_string_literal("Stats log must be a regular file");
    }
    return adopt_own(*new StatsLog(directory, move(path), process_name, file.release_value(), move(control_file)));
}

StatsLog::StatsLog(ByteString directory, ByteString path, ByteString process_name, NonnullOwnPtr<File> file, OwnPtr<File> control_file)
    : m_directory(move(directory))
    , m_path(move(path))
    , m_process_name(move(process_name))
    , m_file(move(file))
    , m_control_file(move(control_file))
{
    s_instance = this;
    warnln("Stats log: {}", m_path);
}

StatsLog::~StatsLog()
{
    if (m_timer)
        m_timer->stop();
    s_instance = nullptr;
}

void StatsLog::start_sampling(Function<void(JsonObject&)> collect_values)
{
    VERIFY(!m_timer);
    m_collect_values = move(collect_values);
    m_timer = Timer::create_repeating(AK::Duration::from_milliseconds(100), [this] { sample(); });
    m_timer->start();
    sample();
}

void StatsLog::set_snapshot_hooks(SnapshotHooks hooks)
{
    m_snapshot_hooks = move(hooks);
}

void StatsLog::sample()
{
    JsonObject values;
#ifdef HAVE_MIMALLOC
    size_t current_rss = 0, peak_rss = 0, current_commit = 0, peak_commit = 0;
    mi_process_info(nullptr, nullptr, nullptr, &current_rss, &peak_rss, &current_commit, &peak_commit, nullptr);
    values.set("mimalloc.current_rss_bytes"sv, current_rss);
    values.set("mimalloc.peak_rss_bytes"sv, peak_rss);
    values.set("mimalloc.current_commit_bytes"sv, current_commit);
    values.set("mimalloc.peak_commit_bytes"sv, peak_commit);
#endif
#ifdef HAVE_MALLINFO2
    auto info = mallinfo2();
    values.set("malloc.arena_bytes"sv, info.arena);
    values.set("malloc.allocated_bytes"sv, info.uordblks);
    values.set("malloc.free_bytes"sv, info.fordblks);
    values.set("malloc.mmap_bytes"sv, info.hblkhd);
#endif
    if (m_collect_values)
        m_collect_values(values);
    JsonObject record;
    record.set("type"sv, "sample"sv);
    record.set("values"sv, move(values));
    write_record(move(record));

    answer_snapshot_requests();
}

void StatsLog::answer_snapshot_requests()
{
    if (!m_control_file)
        return;
    Array<u8, 4096> buffer;
    while (true) {
        auto bytes = m_control_file->read_some(buffer);
        if (bytes.is_error() || bytes.value().is_empty())
            break;
        m_unread_requests.append(bytes.value());
    }
    while (true) {
        auto unread = m_unread_requests.bytes();
        Optional<size_t> newline;
        for (size_t i = 0; i < unread.size() && !newline.has_value(); ++i) {
            if (unread[i] == '\n')
                newline = i;
        }
        if (!newline.has_value())
            break;
        take_snapshot(StringView { unread.slice(0, *newline) });
        m_unread_requests = MUST(ByteBuffer::copy(unread.slice(*newline + 1)));
    }
}

void StatsLog::take_snapshot(StringView request_line)
{
    auto request = JsonValue::from_string(request_line);
    if (request.is_error() || !request.value().is_object()) {
        warnln("Ignoring a malformed stats snapshot request: {}", request_line);
        return;
    }
    auto const& object = request.value().as_object();
    auto floor = object.get_bool("floor"sv).value_or(false);

    auto started = MonotonicTime::now();
    if (floor) {
        if (m_snapshot_hooks.release_for_floor)
            m_snapshot_hooks.release_for_floor();
        release_process_memory_for_floor();
    }
    // NB: The snapshot frees what it allocates before the next one, so samples of it would only stand in the way.
    AK::AllocationSampler::SuspendOnCurrentThread suspension;
    JsonObject data;
    add_process_memory(data);
    if (m_snapshot_hooks.add_data)
        m_snapshot_hooks.add_data(data);
    data.set("duration_ns"sv, (MonotonicTime::now() - started).to_nanoseconds());

    JsonObject record;
    record.set("type"sv, "snapshot"sv);
    record.set("request"sv, object.get_u64("request"sv).value_or(0));
    if (auto label = object.get_string("label"sv); label.has_value())
        record.set("label"sv, *label);
    record.set("floor"sv, floor);
    record.set("data"sv, move(data));
    write_record(move(record));
}

static constexpr Array partition_names { "General"sv, "ArrayBuffer"sv, "Buffer"sv, "Layout"sv, "String"sv };

// What the allocation sampler knows, for a snapshot. The table keeps the rows with the most live bytes until the others
// hold under 1 % of them, and the rows with the most peak or cumulative bytes, and adds up the others in `rest`.
static void add_allocation_samples(JsonObject& data)
{
    auto state = AK::AllocationSampler::state();
    if (!state.running)
        return;

    struct SampledRow {
        AK::AllocationSampler::Row row;
        bool is_kept { false };
    };
    Vector<SampledRow> rows;
    rows.ensure_capacity(state.rows);
    AK::AllocationSampler::for_each_row([](auto const& row, void* context) { static_cast<Vector<SampledRow>*>(context)->append({ row }); }, &rows);

    using Figures = AK::AllocationSampler::Figures;
    static constexpr size_t rows_kept_per_metric = 1000;
    static constexpr size_t most_live_rows_kept = 20000;
    Vector<size_t> order;
    order.ensure_capacity(rows.size());
    for (size_t i = 0; i < rows.size(); ++i)
        order.unchecked_append(i);
    i64 positive_live_bytes = 0;
    for (auto const& row : rows)
        positive_live_bytes += max<i64>(0, row.row.live.bytes);
    struct Metric {
        Figures (*figures_of)(AK::AllocationSampler::Row const&);
        bool keeps_most_live_bytes;
    };
    Array<Metric, 3> metrics {
        Metric { [](AK::AllocationSampler::Row const& row) { return row.live; }, true },
        Metric { [](AK::AllocationSampler::Row const& row) { return row.peak; }, false },
        Metric { [](AK::AllocationSampler::Row const& row) { return row.cumulative; }, false },
    };
    for (auto const& metric : metrics) {
        quick_sort(order, [&](size_t a, size_t b) { return metric.figures_of(rows[a].row).bytes > metric.figures_of(rows[b].row).bytes; });
        auto left_out = positive_live_bytes;
        for (size_t i = 0; i < order.size(); ++i) {
            auto bytes = metric.figures_of(rows[order[i]].row).bytes;
            auto keeps_more = metric.keeps_most_live_bytes && i < most_live_rows_kept && left_out * 100 > positive_live_bytes;
            if (bytes <= 0 || (i >= rows_kept_per_metric && !keeps_more))
                break;
            rows[order[i]].is_kept = true;
            left_out -= bytes;
        }
    }

    auto add = [](Figures& total, Figures const& figures) {
        total.bytes += figures.bytes;
        total.count += figures.count;
        total.samples += figures.samples;
        total.variance += figures.variance;
    };
    auto figures_json = [](JsonArray& array, Figures const& figures) {
        array.must_append(figures.bytes);
        array.must_append(static_cast<double>(figures.count) / AK::AllocationSampler::count_scale);
        array.must_append(figures.samples);
        array.must_append(static_cast<double>(figures.variance) * AK::AllocationSampler::variance_scale);
    };

    HashMap<ByteString, size_t> stack_indices;
    JsonArray stacks;
    JsonArray table;
    Figures rest_live, rest_cumulative, rest_peak;
    size_t rest_rows = 0;
    quick_sort(order, [&](size_t a, size_t b) { return rows[a].row.live.bytes > rows[b].row.live.bytes; });
    for (auto index : order) {
        auto const& [row, is_kept] = rows[index];
        if (!is_kept) {
            add(rest_live, row.live);
            add(rest_cumulative, row.cumulative);
            add(rest_peak, row.peak);
            ++rest_rows;
            continue;
        }
        i64 stack_index = -1;
        if (!row.is_overflow) {
            ByteString key { ReadonlyBytes { reinterpret_cast<u8 const*>(row.frames.data()), row.frames.size() * sizeof(FlatPtr) } };
            stack_index = stack_indices.ensure(key, [&] {
                JsonArray frames;
                for (auto frame : row.frames)
                    frames.must_append(frame);
                stacks.must_append(move(frames));
                return stacks.size() - 1;
            });
        }
        JsonArray entry;
        entry.must_append(stack_index);
        entry.must_append(String::from_utf8_with_replacement_character(row.thread_name));
        entry.must_append(partition_names[to_underlying(row.partition)]);
        figures_json(entry, row.live);
        figures_json(entry, row.cumulative);
        figures_json(entry, row.peak);
        table.must_append(move(entry));
    }

    JsonObject allocations;
    allocations.set("mean_interval_bytes"sv, state.mean_interval);
    allocations.set("maximum_depth"sv, state.maximum_depth);
    allocations.set("large_allocation_bytes"sv, state.large_allocation_size);
    allocations.set("started_ns"sv, state.started_ns);
    allocations.set("samples"sv, state.samples);
    allocations.set("large_samples"sv, state.large_samples);
    allocations.set("sampled_frees"sv, state.sampled_frees);
    allocations.set("untracked_samples"sv, state.untracked_samples);
    allocations.set("overflowed_samples"sv, state.overflowed_samples);
    allocations.set("skipped_nested_allocations"sv, state.skipped_nested_allocations);
    allocations.set("live_bytes"sv, state.live_bytes);
    allocations.set("live_count"sv, static_cast<double>(state.live_count) / AK::AllocationSampler::count_scale);
    allocations.set("live_samples"sv, state.live_samples);
    allocations.set("maximum_live_bytes"sv, state.maximum_live_bytes);
    allocations.set("high_water_bytes"sv, state.high_water_bytes);
    allocations.set("high_water_ns"sv, state.high_water_ns);
    allocations.set("high_water_copies"sv, state.high_water_copies);
    allocations.set("own_bytes"sv, state.own_bytes);
    JsonArray own_mappings;
    AK::AllocationSampler::for_each_own_mapping([](FlatPtr start, size_t size, void* context) {
        JsonArray mapping;
        mapping.must_append(start);
        mapping.must_append(size);
        static_cast<JsonArray*>(context)->must_append(move(mapping));
    },
        &own_mappings);
    allocations.set("own_mappings"sv, move(own_mappings));
    JsonArray columns;
    for (auto column : { "stack"sv, "thread"sv, "partition"sv, "live_bytes"sv, "live_count"sv, "live_samples"sv, "live_variance"sv, "cumulative_bytes"sv, "cumulative_count"sv, "cumulative_samples"sv, "cumulative_variance"sv, "peak_bytes"sv, "peak_count"sv, "peak_samples"sv, "peak_variance"sv })
        columns.must_append(column);
    allocations.set("columns"sv, move(columns));
    allocations.set("stacks"sv, move(stacks));
    allocations.set("rows"sv, move(table));
    JsonArray rest;
    rest.must_append(rest_rows);
    figures_json(rest, rest_live);
    figures_json(rest, rest_cumulative);
    figures_json(rest, rest_peak);
    allocations.set("rest"sv, move(rest));
    data.set("allocations"sv, move(allocations));
}

// The heaps of the other threads, as each thread last reported them (see AK/ThreadHeapReports.h).
[[maybe_unused]] static JsonArray thread_heap_reports()
{
    JsonArray reports;
    AK::ThreadHeapReports::for_each([](AK::ThreadHeapReports::Report const& report, void* context) {
        JsonObject partitions;
        for (size_t index = 0; index < partition_names.size(); ++index) {
            auto const& totals = report.partitions[index];
            if (totals.pages == 0)
                continue;
            JsonObject heap;
            heap.set("committed"sv, totals.committed);
            heap.set("used"sv, totals.used);
            heap.set("pages"sv, totals.pages);
            partitions.set(partition_names[index], move(heap));
        }
        JsonObject entry;
        entry.set("thread"sv, String::from_utf8_with_replacement_character({ report.thread_name, __builtin_strlen(report.thread_name) }));
        entry.set("thread_id"sv, report.thread_id);
        entry.set("time_ns"sv, report.time_ns);
        entry.set("exited"sv, report.thread_exited);
        entry.set("heaps"sv, move(partitions));
        static_cast<JsonArray*>(context)->must_append(move(entry));
    },
        &reports);
    return reports;
}

void StatsLog::add_process_memory([[maybe_unused]] JsonObject& data)
{
    AK::AllocationSampler::SuspendOnCurrentThread suspension;
#ifdef HAVE_MIMALLOC
    mi_stats_t stats {};
    mi_stats_get(sizeof(stats), &stats);
    auto count = [](mi_stat_count_t const& stat) {
        JsonObject object;
        object.set("current"sv, stat.current);
        object.set("peak"sv, stat.peak);
        return object;
    };
    JsonObject mimalloc;
    mimalloc.set("reserved"sv, count(stats.reserved));
    mimalloc.set("committed"sv, count(stats.committed));
    mimalloc.set("threads"sv, stats.threads.current);

    // NB: The address ranges of the arenas tell mimalloc's memory apart where the kernel does not show the names of
    //     mappings. Arena IDs count from 1, and an ID past the last arena has no area.
    JsonArray arenas;
    for (mi_arena_id_t id = 1; id <= 256; ++id) {
        size_t size = 0;
        auto* start = mi_arena_area(id, &size);
        if (!start)
            continue;
        JsonArray arena;
        arena.must_append(reinterpret_cast<FlatPtr>(start));
        arena.must_append(size);
        arenas.must_append(move(arena));
    }
    mimalloc.set("arenas"sv, move(arenas));

    struct Totals {
        size_t committed { 0 };
        size_t used { 0 };
        size_t pages { 0 };
    };
    struct Visit {
        Totals heap;
        HashMap<size_t, Totals>* size_classes { nullptr };
    };
    HashMap<size_t, Totals> size_classes;
    JsonObject heaps;
    auto add_page = [](size_t block_size, size_t committed, size_t used, void* context) {
        auto& visit = *static_cast<Visit*>(context);
        for (auto* totals : { &visit.heap, &visit.size_classes->ensure(block_size) }) {
            totals->committed += committed;
            totals->used += used;
            ++totals->pages;
        }
    };
    for (size_t index = 0; index < partition_names.size(); ++index) {
        Visit visit { .heap = {}, .size_classes = &size_classes };
        ak_kmalloc_visit_heap_pages(static_cast<HeapPartition>(index), add_page, &visit);
        if (visit.heap.pages == 0)
            continue;
        JsonObject heap;
        heap.set("committed"sv, visit.heap.committed);
        heap.set("used"sv, visit.heap.used);
        heap.set("pages"sv, visit.heap.pages);
        heaps.set(partition_names[index], move(heap));
    }
    mimalloc.set("main_thread_heaps"sv, move(heaps));
    auto block_sizes = size_classes.keys();
    quick_sort(block_sizes);
    JsonArray classes;
    for (auto block_size : block_sizes) {
        auto const& totals = size_classes.get(block_size).value();
        JsonArray size_class;
        size_class.must_append(block_size);
        size_class.must_append(totals.committed);
        size_class.must_append(totals.used);
        size_class.must_append(totals.pages);
        classes.must_append(move(size_class));
    }
    mimalloc.set("main_thread_size_classes"sv, move(classes));
    mimalloc.set("thread_heaps"sv, thread_heap_reports());
    data.set("mimalloc"sv, move(mimalloc));
#endif
#ifdef HAVE_MALLINFO2
    auto info = mallinfo2();
    JsonObject malloc;
    malloc.set("arena"sv, info.arena);
    malloc.set("in_use"sv, info.uordblks);
    malloc.set("free"sv, info.fordblks);
    malloc.set("free_chunks"sv, info.ordblks);
    malloc.set("mmap"sv, info.hblkhd);
    malloc.set("mmap_chunks"sv, info.hblks);
    malloc.set("releasable_top"sv, info.keepcost);
    data.set("malloc"sv, move(malloc));
#endif
    add_allocation_samples(data);
}

void StatsLog::release_process_memory_for_floor()
{
    ak_release_idle_thread_memory();
#ifdef HAVE_MIMALLOC
    // NB: Purging with decommit for this one collection hands the pages back now, rather than when the system runs
    //     short of memory.
    auto purge_decommits = mi_option_get(mi_option_purge_decommits);
    mi_option_set(mi_option_purge_decommits, 1);
    ak_kmalloc_collect();
    mi_option_set(mi_option_purge_decommits, purge_decommits);
#endif
#if defined(__GLIBC__)
    malloc_trim(0);
#endif
}

void StatsLog::start_allocation_sampling_if_asked(StringView directory)
{
    auto path = ByteString::formatted("{}/{}", directory, allocation_sampling_file_name);
    auto file = File::open(path, File::OpenMode::Read | File::OpenMode::NoFollow);
    if (file.is_error())
        return;
    auto contents = file.value()->read_until_eof();
    if (contents.is_error()) {
        warnln("Could not read the allocation sampling file '{}': {}", path, contents.error());
        return;
    }
    auto json = JsonValue::from_string(StringView { contents.value().bytes() });
    if (json.is_error() || !json.value().is_object()) {
        warnln("Ignoring the allocation sampling file '{}', which is not a JSON object", path);
        return;
    }
    auto const& object = json.value().as_object();
    AK::AllocationSampler::Settings settings;
    settings.mean_interval = object.get_u64("mean_interval_bytes"sv).value_or(settings.mean_interval);
    settings.maximum_depth = object.get_u64("maximum_depth"sv).value_or(settings.maximum_depth);
    if (settings.mean_interval == 0)
        return;
    if (!AK::AllocationSampler::start(settings))
        warnln("Could not start allocation sampling: this build has no allocation sampler");
}

void StatsLog::event(StringView name, JsonObject data)
{
    JsonObject record;
    record.set("type"sv, "event"sv);
    record.set("name"sv, name);
    record.set("data"sv, move(data));
    write_record(move(record));
}

void StatsLog::write_record(JsonObject record)
{
    record.set("time_ns"sv, MonotonicTime::now().nanoseconds());
    record.set("process"sv, m_process_name.view());
    record.set("pid"sv, System::getpid());
    StringBuilder builder;
    record.serialize(builder);
    builder.append('\n');
    if (auto result = m_file->write_until_depleted(builder.string_view().bytes()); result.is_error()) {
        warnln("Could not write stats log '{}': {}", m_path, result.error());
        // A partial timeline must not be mistaken for a successful measurement.
        EventLoop::current().quit(1);
    }
}

}
