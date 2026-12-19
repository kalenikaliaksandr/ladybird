<!--
Copyright (c) 2026-present, the Ladybird developers.

SPDX-License-Identifier: BSD-2-Clause
-->

# Process statistics

Start Ladybird or WebDriver with `--stats-log-dir=/absolute/path` to record engine statistics. The
directory is created if necessary. Use a fresh directory and a separate browser profile for each
run. WebDriver forwards the option to the browser, which forwards it to its helper processes,
including helpers started later or restarted after a crash. A browser started with the option
never hands its URLs to a browser that is already running. Logging is disabled by default.

Each process appends UTF-8 JSON lines to `<directory>/<process>.<pid>.jsonl` and prints its file
path to stderr. Files are opened with mode 0600 and are closed on exec. Existing files are appended
to, never truncated. Opening failures fail startup. Writing failures print the path and error and
quit the process's event loop with exit code 1. A forcibly terminated process can leave an
incomplete final line.

Every record has these fields:

| Field | Meaning |
| --- | --- |
| `type` | `sample`, `event` or `snapshot` |
| `time_ns` | Integer nanoseconds from `CLOCK_MONOTONIC`, shared across processes on a host |
| `process` | `ladybird`, `ladybird-driver`, `ladybird-render`, `ladybird-net`, `ladybird-gpu`, `ladybird-image`, `ladybird-audio`, `ladybird-camera`, `ladybird-media`, or `ladybird-video` |
| `pid` | Integer operating system process ID |

For example:

```json
{"type":"sample","time_ns":1234567890,"process":"ladybird-render","pid":123,"values":{"gc.heap_blocks":42}}
{"type":"event","time_ns":1234567891,"process":"ladybird-render","pid":123,"name":"load","data":{"page_id":1,"navigable_id":"1:1","document_id":"1:1","url":"https://example.com/"}}
```

Samples have a `values` object containing only numbers with dotted keys. Each process takes an
initial sample after initialization and then samples every 100 ms on its main event loop. Busy
processes can delay samples. The logger neither interrupts JavaScript nor reads GC or graphics state
from another thread. Add process-specific counters in the callback passed to
`Core::StatsLog::start_sampling()` using `values.set("category.name"sv, value)`.

## Sample values

All sizes are bytes. Counts are integers. Duration units are given by their key suffixes.
Unsupported values are omitted, rather than reported as zero.

| Key | Source |
| --- | --- |
| `mimalloc.current_rss_bytes` | `mi_process_info()` current RSS estimate. On Linux mimalloc 2.2 uses its committed-byte count as the estimate, not actual process RSS. |
| `mimalloc.peak_rss_bytes` | `mi_process_info()` peak process RSS. On Linux this is `getrusage(RUSAGE_SELF).ru_maxrss`, converted to bytes. |
| `mimalloc.current_commit_bytes` | `mi_process_info()` current commit result |
| `mimalloc.peak_commit_bytes` | `mi_process_info()` peak commit result |
| `malloc.arena_bytes` | glibc `mallinfo2().arena`, memory obtained for system malloc arenas |
| `malloc.allocated_bytes` | glibc `mallinfo2().uordblks`, allocated arena bytes |
| `malloc.free_bytes` | glibc `mallinfo2().fordblks`, free arena bytes |
| `malloc.mmap_bytes` | glibc `mallinfo2().hblkhd`, memory obtained for system malloc mmap allocations |
| `gc.allocated_bytes_total` | Heap's existing cumulative allocation counter, including external allocation notifications and storage cells |
| `gc.allocated_bytes_since_gc` | Heap's existing allocation threshold counter, adjusted by external frees |
| `gc.heap_blocks` | Number of currently owned GC heap blocks |
| `gc.heap_block_bytes` | `gc.heap_blocks` times the heap block size, including block headers and unused cell slots |
| `gc.cell_allocators` | Number of registered type-isolating cell allocators in this heap |
| `gc.threshold_bytes` | Current GC allocation threshold |
| `gc.live_cell_bytes` | Cell slots surviving the most recently completed sweep |
| `gc.live_external_bytes` | External memory reported by those surviving cells |
| `gc.collections` | Number of collections started since logging was enabled |
| `gc.completed_collections` | Number of collections whose sweeps have finished |
| `gc.total_duration_ns` | Sum of active GC durations for completed collections |
| `gc.last_duration_ns` | Active duration of the last completed collection |
| `gpu.skia_resource_cache_bytes` | Compositor's main Skia GPU context resource cache usage |
| `requests.clients` | RequestServer's data client connection map size, excluding the browser control connection |
| `requests.transfer_leases` | RequestServer's outstanding request transfer lease map size |
| `dom.documents` | WebContent main event loop's registered document count, including detached and decoded SVG documents pending collection |
| `images.available_entries` | Sum of registered documents' lists of available images map sizes |
| `images.shared_requests` | Sum of registered documents' shared image request map sizes, including pending requests |
| `css.document_style_sheet_entries` | Sum of document style scopes' sheet vector sizes, excluding shadow scopes and adopted sheets |
| `fonts.face_entries` | Sum of registered documents' `FontFaceSet` sizes, including loading faces |
| `fonts.system_fallback_cache_entries` | Process-wide system fallback font cache map size, including cached misses, read under its mutex |
| `workers.agents` | Worker agents alive in this WebContent process, each on a thread of its own |
| `rendering.updates` | Main event loop's rendering updates run counter |
| `rendering.paints` | Main event loop's paint counter |
| `rendering.update_duration_us` | Main event loop's rendering update time counter, in microseconds |

GC values belong to the main VM heap in WebContent. The logger never reads GC state from another
thread, so the heaps of workers, which run on threads of a WebContent process, are not sampled;
their memory and CPU time show in the process values. Live sizes and completed durations
start at zero until the first sweep finishes. Heap block bytes exclude the reserved address range,
unused type-isolated chunks, weak blocks, and blocks retained for reuse or awaiting background
decommit. They are not a measurement of resident memory or committed memory. No heap walk is
performed for a sample.

AK uses mimalloc on supported platforms except address and thread sanitizer builds, where its sample
keys are omitted. System malloc values are present on glibc 2.33 or newer and cover allocations
served by glibc, not allocations served by mimalloc or the GC block allocator. The Skia key is
omitted with CPU painting. Skia cache usage does not include every GPU allocation, driver
allocation, or backing store.

WebContent structural samples read existing container sizes in O(1) per registered document. They
enumerate the document registry without sorting it, walking trees, creating wrappers, or forcing a
render-thread read. Entries are counted per document and can refer to the same underlying image,
sheet, or font. Counts include detached documents until collection. The rendering counters are the
existing diagnostic counters and can be reset by the test-only internals API. DOM node and realm
counts have no existing constant-time total. Layout and paintable state belongs to the render
thread; its diagnostic accessor forces a synchronous read. Decoded image bytes require visiting
image data and SVG caches. These values are deliberately omitted.

## Events

Events have a `name` string and a `data` object. Navigation and document lifecycle events cover
top-level traversables. IDs are scoped to a browser instance. Cross-process IDs are strings of the
form `namespace:local`, preserving their exact values in floating-point JSON consumers.

| Name | Process | Data |
| --- | --- | --- |
| `navigation_start` | `ladybird` | `navigable_id` (cross-process ID string), `navigation_id` (string), `url` (string) |
| `DOMContentLoaded` | `ladybird-render` | `page_id` (integer), `navigable_id` (cross-process ID string), `document_id` (cross-process ID string), `url` (string) |
| `load` | `ladybird-render` | Same fields as `DOMContentLoaded` |
| `frame` | `ladybird-gpu` | `page_id` (integer), `changed` (boolean), `damage_x`, `damage_y`, `damage_width`, `damage_height` (integer device pixels) |
| `rendering_pending` | `ladybird-render` | `page_id` (integer), `navigable_id` (cross-process ID string), `pending` (boolean), `reasons` (object of integer counts) |
| `gc` | `ladybird-render` | `collection`, `duration_ns`, `pause_duration_ns`, `sweep_duration_ns`, `bytes_before`, `bytes_after`, `live_cell_bytes`, `live_external_bytes` (integers) |

Navigation starts are recorded when the browser admits a navigation. Lifecycle markers are recorded
immediately before DOM event dispatch, excluding event handlers. Match them by `navigable_id`.
A navigation can move to a new WebContent process and page ID. Same-document navigations can have a
start without new lifecycle events. Canceled navigations may never produce lifecycle events.
Detached documents and decoded SVG image documents do not produce lifecycle markers.

GC events are written after sweeping finishes. Durations measure active collection work, excluding
idle time between incremental sweep slices. `pause_duration_ns` includes marking, finalization and
synchronous sweep or incremental-sweep setup.
`sweep_duration_ns` sums incremental block sweeps; `duration_ns` is their sum. `bytes_before` and
`bytes_after` count owned heap block bytes, including unused slots. They are not process RSS.

The compositor records a frame immediately before publishing its rendered surface to the browser.
GPU work has completed, or on Metal has been scheduled for the receiving surface to wait on.
This is a rendered-frame timestamp, not a hardware scanout timestamp. Child surfaces and screenshots
do not produce separate frame events. Match frames to lifecycle markers by `page_id`.

`changed` is the existing damage rectangle's non-emptiness. Damage is conservative: repainting can
produce identical colors. No readback or pixel hashing is performed. Fully suppressed frames do not
produce events. The last changed frame after a bounded quiet period gives a conservative estimate of
when the page finished painting. Animation and media can keep producing changed frames indefinitely.

## Pending rendering work

`rendering_pending` reports the page's active documents hosted in this WebContent process. Changes
coalesce across an HTML task and its microtasks, or at the Core event-loop boundary for other engine
callbacks. The first snapshot establishes state; subsequent snapshots are written only when totals
change. Replace snapshots by `(pid, page_id)` and combine live pages sharing `navigable_id` for
isolated frames. Absence of a snapshot is unknown, not idle.

Detached, destroyed and decoded SVG image documents are excluded. Hidden documents and frames with
no displayed viewport are excluded from every counter. Display eligibility uses the existing
container viewport report, visibility state and local-root viewport intersection. This excludes
zero-size, offscreen and undisplayed frames; it does not test pixel occlusion by other elements.
A newly attached child contributes after its first displayed viewport report. A stats-only display
eligibility notification is routed through the browser to isolated hosts, including descendants when
an embedding changes. It carries no presentation identities and does not change viewport geometry,
web visibility or rendering decisions.

`pending` is true when any of these `reasons` is nonzero. All keys are always present:

| Reason | Count |
| --- | --- |
| `needs_rendering_update` | Documents with an invalidation not consumed by a presentation commit or a no-op rendering update |
| `image_decodes` | Initial shared image decodes and window `createImageBitmap(Blob)` operations awaiting completion, failure or stop |
| `font_loads` | Entries in document `FontFaceSet` loading lists |
| `style_sheet_loads` | Pending stylesheet-request delayers plus pending CSS import rules |
| `resource_fetches_in_flight` | Window-client fetches through final response source completion, failure or cancellation |
| `scheduled_animation_frame_callbacks` | Window callbacks awaiting the next animation-frame callback batch |
| `load_event_delayers` | Existing document load-event delayers |
| `document_loads` | Documents whose readiness is not yet `complete` |

Counters describe engine registrations and overlap intentionally. Fetch completion observes the final
response's original body source, so unread queued bytes do not keep a completed transfer pending.
Operations are keyed by their GC cell and hold a weak document reference. Completion, cancellation
and finalization remove registrations without retaining resources or documents. Changes take O(1)
bookkeeping; snapshots aggregate the attached documents without walking DOM or layout trees.

`pending: false` covers tracked work at that boundary. It does not mean a committed recording has
reached the browser. Combine it with lifecycle and frame events and a bounded quiet period. It does
not cover future timers, input, worker activity, animation or video frames. An ongoing animation-frame
callback loop remains pending. These signals do not promise permanent visual quiescence.

## Snapshots

A measurement can ask every process for a snapshot of what it knows about its memory. Each process opens
`<directory>/control.ndjson` for reading before it creates its log, creating the file if needed, and reads it from its
end, so requests written before the process started are not for it. A process whose log exists reads every request
written after that. On each sampling tick it reads the new complete lines of the file. Each line is a JSON object:

| Field | Meaning |
| --- | --- |
| `request` | Integer that identifies the request in the answers |
| `label` | String that the answers repeat |
| `floor` | `true` to give back memory before the snapshot, as described below |

The process answers each request with one record of type `snapshot` in its own log, with the request's `request`,
`label` and `floor`, and a `data` object. A busy process answers late, and a process that exits never answers, so wait
for each live process with a log, or for its exit. Sandboxed processes read the control file through the descriptor
they opened before the sandbox, so the sandboxes stay as they are.

With `floor`, a process first gives back what it can without changing what its caches keep: WebContent collects
garbage twice, finishes the sweep and returns freed heap blocks to the system; then every process collects the
mimalloc heaps of its main thread with purging set to decommit for that one collection, releases the memory that
the main thread keeps for its next jobs, and calls glibc's `malloc_trim(0)`. Other threads keep their allocator
caches.

Every process reports:

| Key of `data` | Content |
| --- | --- |
| `duration_ns` | Time taken by the floor and the snapshot |
| `mimalloc.reserved`, `mimalloc.committed` | `current` and `peak` bytes from `mi_stats_get()` |
| `mimalloc.threads` | Threads that use mimalloc |
| `mimalloc.arenas` | `[start, size]` of each mimalloc arena, so that its mappings can be found where the kernel does not show mapping names |
| `mimalloc.main_thread_heaps` | Per heap partition of the main thread: `committed` and `used` bytes, and `pages`, from `mi_heap_visit_blocks()` |
| `mimalloc.main_thread_size_classes` | `[block_size, committed, used, pages]` per block size, over the partitions of the main thread |
| `mimalloc.thread_heaps` | Per thread other than the main thread, as it last reported its heaps: `thread` (its name), `thread_id`, `time_ns` (when it reported, on the clock of `time_ns`), `exited`, and `heaps`: per heap partition `committed` and `used` bytes, and `pages` |
| `malloc` | glibc `mallinfo2()`: `arena`, `in_use`, `free`, `free_chunks`, `mmap`, `mmap_chunks`, `releasable_top` |

The heaps of other threads are not reachable from the main thread, so while logging is on each other thread reports its
own heaps to a table of the process each time it collects them, as threads do when they go idle, and once more when it
exits. A thread that never collects its heaps does not report, and a report can be old; `time_ns` tells how old. A
thread that exited keeps its report until the table needs the place, and mimalloc can give its pages to another thread,
which then counts them too. Reporting changes nothing about when memory is released. mimalloc keys are omitted without
mimalloc, and `malloc` without glibc 2.33.

A process that samples allocations (see [Allocation sampling](#allocation-sampling)) adds `allocations`:

| Key of `allocations` | Content |
| --- | --- |
| `mean_interval_bytes`, `maximum_depth`, `large_allocation_bytes` | The settings; allocations of at least `large_allocation_bytes` are always sampled |
| `started_ns` | When sampling started, on the clock of `time_ns`; older allocations are not sampled |
| `samples`, `large_samples`, `sampled_frees` | Samples taken, those of them of large allocations, and frees of sampled allocations |
| `untracked_samples` | Samples that the table of live samples had no room for; they count in the cumulative figures only |
| `overflowed_samples` | Samples whose stack the tables had no room for; they count in the row whose `stack` is -1 |
| `skipped_nested_allocations` | Allocations that the profiler made while taking a sample, which are not sampled |
| `live_bytes`, `live_count`, `live_samples` | Weighted usable bytes and weighted count of the live sampled allocations, and their samples |
| `maximum_live_bytes` | The highest `live_bytes` seen at a sample |
| `high_water_bytes`, `high_water_ns`, `high_water_copies` | `live_bytes` when the peak figures were last copied, when that was, and how many copies there were |
| `own_bytes`, `own_mappings` | Memory that the profiler maps for its tables, and `[start, size]` of each mapping |
| `columns` | The names of the fields of a row of `rows` |
| `stacks` | Call stacks as arrays of return addresses minus one, innermost first, starting at the caller of the `ak_k*` function |
| `rows` | Per call stack, thread name and heap partition: `stack` (an index into `stacks`, or -1), `thread`, `partition`, and four figures each for `live`, `cumulative` and `peak` |
| `rest` | The number of rows left out of `rows`, then the same twelve figures summed over them |

The four figures are weighted usable bytes, weighted count, the number of samples behind them, and an unbiased
estimate of the variance of the bytes in square bytes, from which the standard error of a sum of rows follows.
`live` are the allocations that are still live, `cumulative` all sampled allocations since sampling started, and
`peak` the live figures at the last copy: a copy is taken when `live_bytes` passes `high_water_bytes` by 4 % and at
least 256 KiB, at most four times a second, so `maximum_live_bytes` can be higher. `rows` keeps the rows with the most
live bytes, at least 1000 of them and more until the others hold under 1 % of the live bytes (at most 20000), the 1000
with the most peak bytes and the 1000 with the most cumulative bytes, ordered by live bytes; the rest are summed in
`rest`. Addresses are those of the process; resolve them with its mappings.

WebContent adds:

| Key of `data` | Content |
| --- | --- |
| `gc` | `Heap::census()` of the main thread's heap (as `internals.heapCensus()`), with `compaction_recoverable_bytes`: the block bytes that a compaction could free |
| `mappings` | `start`, `end`, `kind` and `owner` of the address ranges the process knows: the GC heap region |
| `documents` | Per document of the main event loop: `id`, `url`, `fully_active` and `inputs` (below); for fully active documents with a navigable, `style` as `internals.styleMemoryReport()` returns it, and `layout` with `owners`, `slots`, `liveRows` and `layoutNodes` |
| `caches` | `http_memory_cache_bytes`, `http_memory_cache_mapped_bodies` and `http_memory_cache_partitions` of the main thread's HTTP memory cache |
| `workers.agents` | Worker agents alive in this process |

The `inputs` of a document are what its memory is made from, from a walk of the document and its shadow trees:

| Key of `inputs` | Content |
| --- | --- |
| `nodes`, `elements`, `text_nodes`, `attributes`, `shadow_roots` | Counts; text nodes include CDATA sections, and attributes are those of the list as last written |
| `text_code_units` | Total length of the text nodes in UTF-16 code units |
| `style_sheets` | `count` of the sheets of the document and its shadow trees, adopted and imported ones included, and their `top_level_rules`; per parse, which documents can share, its `rules` (nested ones included), the `source_bytes` that its text takes up now (compressed or not; user agent sheets, which live in the program, left out), and how many texts are `compressed`; `parses` counts the parses |
| `scripts` | The scripts of the document's script registry, which keeps their source for as long as the document lives: `count`, `codes` (scripts can share one text, which the totals count once), `code_units`, `text_bytes` (what the texts take up while present), `bytes` (what they take up now, with parked texts compressed), `parked`, and the `largest` 20 by size: `url`, `inline`, `code_units`, `bytes_per_code_unit` (1 or 2, as stored), `bytes`, `parked` |
| `images` | The decoded images of the document's image requests, each once: `count`, `bytes` (what the image data reports as its memory: the encoded bytes it keeps and its current frame), and the `largest` 20: `url`, `bytes`, `vector`, and for bitmaps their natural `width` and `height` |

Workers, eval and `new Function` sources are not in the script registry. The number of functions of a script and how
many of them are compiled have no cheap list; the GC census counts `SharedFunctionInstanceData` and `Executable` cells
for the whole heap. Worker heaps belong to their threads and are not reported. The style and layout reports read the render state of each
document as `internals` does, which waits for a frame in flight.

The compositor adds `skia.resource_bytes`, `skia.resource_count`, `skia.purgeable_bytes` and `skia.limit_bytes` of its
main Skia GPU context's resource cache, which count budgeted resources only, and:

| Key of `data` | Content |
| --- | --- |
| `skia.resources_by_kind` | Every GPU resource that Skia's memory dump lists, in its cache or not, budgeted or not, and the memory it wraps, grouped by `type` (`Surface`, `StencilAttachment`, `Buffer Object`), `category` (`Scratch`, `Other`, or the tag of its key), `wrapped`, and `size_class`: `count`, `bytes`, `purgeable_bytes` |
| `gpu_surfaces` | The GPU surfaces that the compositor holds, per `purpose` and `page_id` where a page is known: `backing-store-front`, `backing-store-back`, `tiles`, `spare-tiles`, `tile-raster-scratch`, `nested-context`, `drag-images`, and the rasters of the caches of each context, `vector-image-rasters` and `repeated-tile-rasters`; each with `count`, `pixels` and `bytes` at four bytes per pixel, or eight for an extended range. Each surface counts once |

Canvases, WebGL drawing buffers, video frames and Skia's own atlases and attachments are in the dump, not in
`gpu_surfaces`. With CPU painting the compositor adds nothing.

The network process adds `requests.clients` and `requests.transfer_leases`, as in its samples.

## Allocation sampling

AK can sample the live allocations that go through its `ak_k*` functions, which every allocation of engine code, C++
and Rust, goes through, on every thread. It is off unless the directory has a file `allocation-sampling.json` when a
process starts logging; a measurement writes it before it starts the browser. The process reads it before its sandbox,
and allocations made before then are not sampled. A renderer copied from the zygote reads it when it starts logging,
after the copy, and the network process, which logs from Rust, reads it in its C++ entry point before the service
starts. The file is a JSON object:

| Field | Meaning |
| --- | --- |
| `mean_interval_bytes` | Mean of the bytes a thread allocates between two samples; default 32768; 0 leaves sampling off |
| `maximum_depth` | Most return addresses a sample keeps; default 64, at most 128 |

Each thread counts down a random number of bytes, drawn from an exponential distribution with that mean, and samples
the allocation that reaches zero, so an allocation of `s` bytes is sampled with probability `1 - exp(-s / mean)` and
its sample weighs the inverse of that. Allocations of at least 16 times the mean are always sampled, with weight 1. A
sample records the call stack by walking frame pointers within the stack of its thread, the thread name, the heap
partition and the usable size. A free of a sampled allocation removes it again; a reallocation counts as a free and
an allocation. Code without frame pointers, such as some system libraries and generated code, can end a stack early.

A snapshot leaves the allocations that it makes for itself out of the samples, since it frees them before the next
one; frees of sampled allocations still count. While sampling is off, an allocation or a free reads one more flag. While it is on, each allocation counts down, each
free looks its address up in the table of live samples, and each sample walks the stack and takes a lock. The tables
live in memory that the profiler maps itself.

## Sandboxing and overhead

Each helper opens its own file and the control file before installing its sandbox. Linux retains the open
descriptors. macOS grants write access to that exact log file; the control file is read through the descriptor that
was opened before the sandbox. Sandboxes remain enabled. The directory must be
absolute and files must be regular files. Symlinks are rejected. The macOS ProcessReaper is a system-library-only watchdog without an engine
event loop and does not participate in stats logging.

Logging disabled leaves no logger, sampling timer or pending-work state. Hooks check a
constant-initialized thread-local pointer before collecting statistics. Logging enabled adds JSON
serialization, synchronous file writes and a read of the control file per sample, so use a local filesystem for
performance investigation. A snapshot walks the allocator's pages of the main thread, and in WebContent the GC heap
and the documents, so it pauses the process for as long as that takes.
