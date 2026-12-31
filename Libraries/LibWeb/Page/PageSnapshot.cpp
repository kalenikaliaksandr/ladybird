/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/HashMap.h>
#include <AK/MemoryStream.h>
#include <AK/NeverDestroyed.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/ScopeGuard.h>
#include <AK/StringBuilder.h>
#include <LibCore/EventLoop.h>
#include <LibCore/ThreadEventQueue.h>
#include <LibCore/Timer.h>
#include <LibGC/Root.h>
#include <LibIPC/Decoder.h>
#include <LibURL/Parser.h>
#include <LibURL/RustIntegration.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/DOM/RustFFI.h>
#include <LibWeb/HTML/EventLoop/EventLoop.h>
#include <LibWeb/HTML/EventLoop/TaskQueue.h>
#include <LibWeb/HTML/LocalNavigable.h>
#include <LibWeb/HTML/WorkerGlobalScope.h>
#include <LibWeb/Page/Page.h>
#include <LibWeb/Page/PageSnapshot.h>
#include <LibWeb/Platform/ThreadPoolWork.h>
#include <LibWeb/Selection/Selection.h>
#include <LibWebCommon/HTML/PolicyContainers.h>

namespace Web {

// NB: Laid out as PageFileAbi in Bindings/Rust/src/snapshot/page_file.rs.
struct PageFileABI {
    FlatPtr file;
    u8 const* key;
    u8 const* release;
    size_t release_length;
    u8 const* commit;
    size_t commit_length;
    u64 committed_at;
};

// NB: Laid out as OutsidePortAbi in Bindings/Rust/src/snapshot/page_file.rs.
struct OutsidePortABI {
    u64 number;
    u64 link;
    HTML::TransferDataEncoder* const* messages;
    size_t message_count;
    // With the encoded handle, or null.
    HTML::TransferDataEncoder* transport;
};

// NB: Laid out as SavedWorkerAbi in Bindings/Rust/src/snapshot/page_file.rs.
struct SavedWorkerABI {
    FlatPtr file;
    u8 const* key;
    ReadonlyBytes url;
    u16 status;
    double time_origin;
    Array<ReadonlyBytes, 2> const* headers;
    size_t header_count;
    u64 const* numbers_of_outside_ports;
    size_t outside_port_count;
};

enum class WriteOutcome : u8 {
    Busy,
    RefusedForNow,
    Refused,
    Written,
};

enum class LoadOutcome : u8 {
    TooEarly,
    Refused,
    Loaded,
};

using AppendToReport = void (*)(void* context, u8 const* text, size_t length);
using AddRestrictedFrame = void (*)(void* frames, u32 window_number, HTML::CrossProcessId const& navigable_id, HTML::CrossProcessId const& document_id);

// NB: Laid out as WindowListenersAbi there.
struct WindowListenersABI {
    bool storage_events;
    bool cookie_changes;
};

extern "C" {
// Implemented in Bindings/Rust/src/snapshot/mod.rs. Nothing further up the stack may hold a cell that is not rooted.
void web_page_snapshot_collect_garbage();
// Implemented in Bindings/Rust/src/snapshot/page_file.rs.
WriteOutcome web_page_snapshot_write(DOM::Document&, bool is_last_try, bool stays_frozen, void** body, void* context, AppendToReport, void* frames, AddRestrictedFrame);
bool web_page_snapshot_write_file(void* body, PageFileABI const&, void* context, AppendToReport);
void web_page_snapshot_free_body(void* body);
void web_page_snapshot_response(DOM::Document&, void* context, AppendToReport);
void web_page_snapshot_list_kinds(FlatPtr file, u8 const* key, void* context, AppendToReport);
LoadOutcome web_page_snapshot_load(DOM::Document&, FlatPtr file, u8 const* key, OutsidePortABI const* ports, size_t port_count, bool goes_on_without_what_is_gone, void* context, AppendToReport, void (*on_loaded)(void* context));
void web_page_snapshot_hand_ports_over(void* context, void (*take)(void* context, OutsidePortABI const&));
bool web_page_snapshot_let_page_go_on(OutsidePortABI const* ports, size_t port_count);
void web_page_snapshot_end_page();
bool web_page_snapshot_write_shared_worker(HTML::WorkerGlobalScope*, void** body, void* context, void (*on_worker)(void*, ReadonlyBytes url, u16 status, double time_origin), void (*on_header)(void*, ReadonlyBytes name, ReadonlyBytes value), AppendToReport);
void* web_page_snapshot_meeting_with_shared_worker(SavedWorkerABI const&);
bool web_page_snapshot_give_ports_to_worker(void* meeting, OutsidePortABI const* ports, size_t port_count);
// For Bindings/Rust/src/snapshot/restrictions.rs.
void web_page_snapshot_origin_of_restricted_frame(u32 window_number, void* origin, void (*on_origin)(void*, URL::FFI::FfiOrigin const*));
bool web_page_snapshot_restrict_document_of_frame(DOM::Document&, u32 window_number, HTML::SandboxingFlagSet& sandboxing_flags, void* ancestor_origins, void (*on_ancestor_origin)(void*, URL::FFI::FfiOrigin const*));
WindowListenersABI web_page_snapshot_listeners_of_window(HTML::Window&);
using AppendBroadcastChannel = void (*)(void* context, ReadonlyBytes storage_key, FlatPtr name);
void web_page_snapshot_open_broadcast_channels(void* context, AppendBroadcastChannel);
void web_page_snapshot_open_broadcast_channels_of_workers(void* context, AppendBroadcastChannel);
}

static void append_to_report(void* context, u8 const* text, size_t length)
{
    static_cast<StringBuilder*>(context)->append(StringView { text, length });
}

static void add_restricted_frame(void* frames, u32 window_number, HTML::CrossProcessId const& navigable_id, HTML::CrossProcessId const& document_id)
{
    static_cast<Vector<RestrictedFrame>*>(frames)->append({ .window_number = window_number, .navigable_id = navigable_id, .document_id = document_id });
}

static FlatPtr take_native_handle(IPC::File& file)
{
#if defined(AK_OS_WINDOWS)
    return bit_cast<FlatPtr>(file.take_handle().release());
#else
    return static_cast<FlatPtr>(file.take_fd());
#endif
}

static Vector<OutsidePort> hand_outside_ports_over()
{
    Vector<OutsidePort> ports;
    web_page_snapshot_hand_ports_over(&ports, [](void* context, OutsidePortABI const& rust_port) {
        OutsidePort port { .number = rust_port.number, .link = rust_port.link, .messages = {}, .transport = {} };
        for (auto* message : ReadonlySpan<HTML::TransferDataEncoder*> { rust_port.messages, rust_port.message_count })
            port.messages.append(move(*adopt_own(*message)));
        if (rust_port.transport) {
            auto buffer = adopt_own(*rust_port.transport)->take_buffer();
            Queue<IPC::Attachment> attachments;
            for (auto& attachment : buffer.take_attachments())
                attachments.enqueue(move(attachment));
            FixedMemoryStream stream { buffer.data().span() };
            IPC::Decoder decoder { stream, attachments };
            port.transport = MUST(decoder.decode<IPC::TransportHandle>());
        }
        static_cast<Vector<OutsidePort>*>(context)->append(move(port));
    });
    return ports;
}

// NB: The callback has to pass the ports on to Rust, which takes over what they point to.
template<typename Callback>
static decltype(auto) with_rust_ports(Vector<OutsidePort> ports, Callback callback)
{
    Vector<Vector<HTML::TransferDataEncoder*>> messages;
    Vector<OutsidePortABI> rust_ports;
    messages.ensure_capacity(ports.size());
    for (auto& port : ports) {
        messages.unchecked_append({});
        for (auto& message : port.messages)
            messages.last().append(new HTML::TransferDataEncoder(message.take_buffer()));
        HTML::TransferDataEncoder* transport = nullptr;
        if (port.transport.has_value()) {
            transport = new HTML::TransferDataEncoder;
            MUST(transport->encode(*port.transport));
        }
        rust_ports.append({ port.number, port.link, messages.last().data(), messages.last().size(), transport });
    }
    return callback(rust_ports.span());
}

// The page that its last PageSaver left frozen, whose workers rest and whose ports are handed over.
static Optional<PageId>& page_that_stays_frozen()
{
    static Optional<PageId> page_id;
    return page_id;
}

// NB: Any thread may do this.
static bool write_body_to_file(void* body, IPC::File& file, SavedPageKey const& key, SavedPageBuild const& build, StringBuilder& error)
{
    PageFileABI page_file {
        .file = take_native_handle(file),
        .key = key.data(),
        .release = build.release.bytes().data(),
        .release_length = build.release.bytes().size(),
        .commit = build.commit.bytes().data(),
        .commit_length = build.commit.bytes().size(),
        .committed_at = build.committed_at,
    };
    return web_page_snapshot_write_file(body, page_file, &error, append_to_report);
}

bool event_loop_is_quiet()
{
    auto& event_loop = HTML::current_event_loop();
    return event_loop.microtask_queue_empty() && event_loop.task_queue().is_empty() && !event_loop.running_rendering_task();
}

static void append_broadcast_channel(void* context, ReadonlyBytes storage_key, FlatPtr name)
{
    auto& channels = *static_cast<Vector<OpenBroadcastChannel>*>(context);
    OpenBroadcastChannel channel { MUST(String::from_utf8(StringView { storage_key })), Utf16String::from_raw(name) };
    if (!channels.contains_slow(channel))
        channels.append(move(channel));
}

static EventsThatPageListensTo events_that_page_listens_to(DOM::Document& document)
{
    EventsThatPageListensTo listens_to;
    for (auto& hosted_document : document.page().fully_active_hosted_documents()) {
        if (auto window = hosted_document->window())
            listens_to.storage_events |= web_page_snapshot_listeners_of_window(*window).storage_events;
    }
    // NB: Only the document of the tab hears of changes of its cookies.
    if (auto window = document.window())
        listens_to.cookie_changes = web_page_snapshot_listeners_of_window(*window).cookie_changes;
    web_page_snapshot_open_broadcast_channels(&listens_to.broadcast_channels, append_broadcast_channel);
    web_page_snapshot_open_broadcast_channels_of_workers(&listens_to.broadcast_channels_of_workers, append_broadcast_channel);
    return listens_to;
}

class PageSaver final : public RefCounted<PageSaver> {
public:
    static RefPtr<PageSaver>& current()
    {
        static NeverDestroyed<RefPtr<PageSaver>> saver;
        return *saver;
    }

    PageSaver(DOM::Document& document, IPC::File file, SavedPageKey const& key, SavedPageBuild build, AfterSavingPage after_saving, AK::Duration limit, Function<void(PageSavingResult, ReadonlySpan<RestrictedFrame>)> on_done)
        : m_document(GC::make_root(document))
        , m_file(move(file))
        , m_key(key)
        , m_build(move(build))
        , m_after_saving(after_saving)
        , m_deadline(MonotonicTime::now() + limit)
        , m_on_done(move(on_done))
    {
    }

    Page& page() { return m_document->page(); }

    void start()
    {
        // NB: Telling the page runs script, so it needs an event of its own.
        Core::deferred_invoke([self = NonnullRefPtr { *this }] { self->tell_page_once_quiet(); });
    }

    void let_page_go_on()
    {
        m_is_cancelled = true;
        // NB: The file is written from a copy of the page's state, so the page does not have to wait for its end.
        ends_early();
    }

private:
    static constexpr auto shortest_pause = AK::Duration::from_milliseconds(20);
    static constexpr auto longest_pause = AK::Duration::from_milliseconds(320);

    bool is_last_try() const { return MonotonicTime::now() >= m_deadline; }

    // NB: current() keeps this for as long as the timer runs.
    void try_again(AK::Duration pause = shortest_pause)
    {
        m_timer = Core::Timer::create_single_shot(pause, [this] { start(); });
        m_timer->start();
    }

    // NB: What the page is busy with may never end, and each try writes all of the page.
    void try_to_write_again()
    {
        auto pause = min(m_pause_after_writing, max(m_deadline - MonotonicTime::now(), shortest_pause));
        m_pause_after_writing = min(m_pause_after_writing + m_pause_after_writing, longest_pause);
        try_again(pause);
    }

    bool ends_early()
    {
        if (!m_on_done)
            return true;
        if (m_is_cancelled)
            finish({ .report = "refused\nthe page is to go on\n"_string });
        else if (!m_document->is_fully_active())
            finish({ .report = "refused\na page that went to another document before it was saved\n"_string });
        else
            return false;
        return true;
    }

    void tell_page_once_quiet()
    {
        if (ends_early())
            return;
        // A nested event loop has script waiting further up the stack, so wait for it to finish.
        if (Core::ThreadEventQueue::current().is_processing_nested() || (!event_loop_is_quiet() && !is_last_try())) {
            // NB: Script that never comes to an end can't be waited for.
            if (is_last_try())
                return finish({ .may_be_saved_later = true, .report = "refused\na script that waits for a nested event loop\n"_string });
            return try_again();
        }
        // NB: The page goes on in a process that does not know what the mouse was over.
        if (m_after_saving == AfterSavingPage::StayFrozen)
            page().tell_documents_that_mouse_left();
        page().tell_documents_to_freeze();
        Core::EventLoop::current().run_between_pumps([self = NonnullRefPtr { *this }] {
            self->write_page();
            return Core::BetweenPumps::Done;
        });
    }

    void write_page()
    {
        if (ends_early())
            return;
        // NB: The page may have started something when it was told to freeze.
        if (!event_loop_is_quiet() && !is_last_try())
            return try_again();

        auto start = MonotonicTime::now();
        // NB: A style change that no frame has shown yet can start transitions, whose events the page waits for.
        for (auto& document : page().fully_active_hosted_documents())
            document->update_layout(DOM::UpdateLayoutReason::PageSnapshot);
        page().freeze_documents();
        m_is_frozen = true;
        web_page_snapshot_collect_garbage();

        StringBuilder report;
        void* body = nullptr;
        m_restricted_frames.clear();
        auto outcome = web_page_snapshot_write(*m_document, is_last_try(), m_after_saving == AfterSavingPage::StayFrozen, &body, &report, append_to_report, &m_restricted_frames, add_restricted_frame);
        if (outcome == WriteOutcome::Written) {
            page().did_enter_or_leave_file();
            page().client().page_did_take_snapshot(m_restricted_frames, events_that_page_listens_to(*m_document));
        }
        if (outcome == WriteOutcome::Busy) {
            let_workers_and_ports_go_on();
            page().thaw_documents();
            return try_to_write_again();
        }
        if (outcome != WriteOutcome::Written || m_after_saving == AfterSavingPage::GoOn)
            have_page_go_on();

        PageSavingResult result {
            .is_saved = outcome == WriteOutcome::Written,
            .may_be_saved_later = outcome == WriteOutcome::RefusedForNow,
            .report = report.to_string_without_validation(),
            .pause_in_milliseconds = static_cast<double>((MonotonicTime::now() - start).to_microseconds()) / 1000,
            .outside_ports = {},
        };
        if (!result.is_saved)
            return finish(move(result));
        write_file(body, move(result));
    }

    void write_file(void* body, PageSavingResult result)
    {
        Platform::run_on_thread_pool<PageSavingResult>(
            [body, file = move(m_file), key = m_key, build = m_build, result = move(result)]() mutable {
                StringBuilder error;
                if (!write_body_to_file(body, file, key, build, error)) {
                    result.is_saved = false;
                    result.report = error.to_string_without_validation();
                }
                return move(result);
            },
            [self = NonnullRefPtr { *this }](PageSavingResult result) {
                if (!self->ends_early())
                    self->finish(move(result));
            });
    }

    void let_workers_and_ports_go_on()
    {
        if (exchange(m_is_frozen, false))
            VERIFY(web_page_snapshot_let_page_go_on(nullptr, 0));
    }

    // NB: Script can't run where this is called from. The page stays frozen until it does, so that resume is the first
    //     that it hears.
    void have_page_go_on()
    {
        if (exchange(m_page_goes_on, true))
            return;
        Core::deferred_invoke([self = NonnullRefPtr { *this }] {
            self->let_workers_and_ports_go_on();
            self->page().let_documents_go_on();
        });
    }

    void finish(PageSavingResult result)
    {
        auto on_done = move(m_on_done);
        if (current() == this)
            current() = nullptr;
        if (!result.is_saved || m_after_saving == AfterSavingPage::GoOn) {
            have_page_go_on();
        } else {
            result.outside_ports = hand_outside_ports_over();
            page_that_stays_frozen() = page().client().id();
        }
        on_done(move(result), m_restricted_frames);
    }

    GC::Root<DOM::Document> m_document;
    IPC::File m_file;
    SavedPageKey m_key;
    SavedPageBuild m_build;
    AfterSavingPage m_after_saving;
    MonotonicTime m_deadline;
    AK::Duration m_pause_after_writing { shortest_pause };
    Function<void(PageSavingResult, ReadonlySpan<RestrictedFrame>)> m_on_done;
    Vector<RestrictedFrame> m_restricted_frames;
    RefPtr<Core::Timer> m_timer;
    bool m_is_frozen { false };
    bool m_page_goes_on { false };
    bool m_is_cancelled { false };
};

void save_page(DOM::Document& document, IPC::File file, SavedPageKey const& key, SavedPageBuild build, AfterSavingPage after_saving, AK::Duration limit, Function<void(PageSavingResult, ReadonlySpan<RestrictedFrame>)> on_done)
{
    if (PageSaver::current())
        return on_done({ .may_be_saved_later = true, .report = "refused\nanother page is being saved\n"_string }, {});
    auto saver = adopt_ref(*new PageSaver(document, move(file), key, move(build), after_saving, limit, move(on_done)));
    PageSaver::current() = saver;
    saver->start();
}

bool is_saving_a_page()
{
    return PageSaver::current();
}

void let_saved_page_go_on(Page& page, Vector<OutsidePort> outside_ports)
{
    if (auto saver = PageSaver::current(); saver && &saver->page() == &page)
        return saver->let_page_go_on();
    if (page_that_stays_frozen() != page.client().id())
        return;
    auto has_all_ports = with_rust_ports(move(outside_ports), [](auto ports) {
        return web_page_snapshot_let_page_go_on(ports.data(), ports.size());
    });
    if (!has_all_ports)
        return;
    page_that_stays_frozen() = {};
    page.let_documents_go_on();
}

String traces_of_user(Page& page)
{
    auto has_edits = false;
    auto is_scrolled = false;
    auto has_selection = false;
    for (auto const& navigable : page.hosted_navigables()) {
        auto document = navigable->active_document();
        if (!document)
            continue;
        has_edits |= document->had_user_edits();
        is_scrolled |= !navigable->viewport_scroll_offset().is_zero() || DOM::RustFFI::rust_dom_document_has_scrolled_element(document.ptr());
        auto selection = document->selection_object();
        has_selection |= selection && !selection->is_collapsed();
    }
    StringBuilder traces;
    if (has_edits)
        traces.append("edits "sv);
    if (is_scrolled)
        traces.append("scroll positions "sv);
    if (has_selection)
        traces.append("a selection "sv);
    return MUST(String::from_utf8(traces.string_view().trim_whitespace()));
}

void close_saved_page(Page& page)
{
    if (auto saver = PageSaver::current(); saver && &saver->page() == &page)
        saver->let_page_go_on();
    if (page_that_stays_frozen() != page.client().id())
        return;
    page_that_stays_frozen() = {};
    web_page_snapshot_end_page();
    page.destroy_frozen_documents();
}

WorkerSavingResult save_shared_worker(HTML::WorkerGlobalScope& global_scope, IPC::File file, SavedPageKey const& key, SavedPageBuild const& build)
{
    if (Core::ThreadEventQueue::current().is_processing_nested() || !event_loop_is_quiet())
        return { .report = "it has something to do\n"_string };
    web_page_snapshot_collect_garbage();

    struct Saved {
        StringBuilder report;
        SavedWorkerEnvironment environment;
    } saved;
    void* body = nullptr;
    auto is_written = web_page_snapshot_write_shared_worker(
        &global_scope, &body, &saved,
        [](void* context, ReadonlyBytes url, u16 status, double time_origin) {
            auto& environment = static_cast<Saved*>(context)->environment;
            environment.url = URL::Parser::basic_parse(StringView { url }).value_or({});
            environment.response_status = status;
            environment.time_origin = time_origin;
        },
        [](void* context, ReadonlyBytes name, ReadonlyBytes value) {
            static_cast<Saved*>(context)->environment.response_headers.append({ ByteString { name }, ByteString { value } });
        },
        [](void* context, u8 const* text, size_t length) { static_cast<Saved*>(context)->report.append(StringView { text, length }); });
    if (is_written && !write_body_to_file(body, file, key, build, saved.report)) {
        VERIFY(web_page_snapshot_let_page_go_on(nullptr, 0));
        is_written = false;
    }
    if (!is_written)
        return { .report = saved.report.to_string_without_validation() };
    Vector<OpenBroadcastChannel> broadcast_channels;
    web_page_snapshot_open_broadcast_channels(&broadcast_channels, append_broadcast_channel);
    web_page_snapshot_open_broadcast_channels_of_workers(&broadcast_channels, append_broadcast_channel);
    return {
        .is_saved = true,
        .report = {},
        .environment = move(saved.environment),
        .broadcast_channels = move(broadcast_channels),
        .outside_ports = hand_outside_ports_over(),
    };
}

void let_saved_shared_worker_go_on(Vector<OutsidePort> outside_ports)
{
    // NB: The browser process gives back exactly what it got.
    auto has_all_ports = with_rust_ports(move(outside_ports), [](auto ports) {
        return web_page_snapshot_let_page_go_on(ports.data(), ports.size());
    });
    VERIFY(has_all_ports);
}

void end_saved_shared_worker()
{
    web_page_snapshot_end_page();
}

HTML::PageSnapshotMeeting meeting_with_saved_shared_worker(SavedWorkerToLoad worker)
{
    auto url = worker.environment.url.serialize();
    Vector<Array<ReadonlyBytes, 2>> headers;
    for (auto const& header : worker.environment.response_headers)
        headers.append({ header.name.bytes(), header.value.bytes() });
    return HTML::PageSnapshotMeeting { web_page_snapshot_meeting_with_shared_worker({
        .file = take_native_handle(worker.file),
        .key = worker.key.data(),
        .url = url.bytes(),
        .status = worker.environment.response_status,
        .time_origin = worker.environment.time_origin,
        .headers = headers.data(),
        .header_count = headers.size(),
        .numbers_of_outside_ports = worker.numbers_of_outside_ports.data(),
        .outside_port_count = worker.numbers_of_outside_ports.size(),
    }) };
}

bool give_ports_to_saved_shared_worker(void* meeting, Vector<OutsidePort> outside_ports)
{
    return with_rust_ports(move(outside_ports), [&](auto ports) {
        return web_page_snapshot_give_ports_to_worker(meeting, ports.data(), ports.size());
    });
}

String response_of_document_for_snapshots(DOM::Document& document)
{
    StringBuilder response;
    web_page_snapshot_response(document, &response, append_to_report);
    return response.to_string_without_validation();
}

String kinds_of_saved_page(IPC::File file, SavedPageKey const& key)
{
    StringBuilder kinds;
    web_page_snapshot_list_kinds(take_native_handle(file), key.data(), &kinds, append_to_report);
    return kinds.to_string_without_validation();
}

// The frames that a page has while it is loaded, and the documents that were made for them so far.
struct RestrictedFramesOfLoadingPage {
    Vector<RestrictedFrameToLoad> to_make;
    HashMap<HTML::CrossProcessId, u32> window_numbers_of_documents;
};

static RestrictedFramesOfLoadingPage* s_restricted_frames { nullptr };

Optional<u32> window_number_in_saved_page(DOM::Document const& document)
{
    if (!s_restricted_frames)
        return {};
    return s_restricted_frames->window_numbers_of_documents.get(document.id()).copy();
}

// NB: A document with an opaque origin gets a new one, as every such document does.
void web_page_snapshot_origin_of_restricted_frame(u32 window_number, void* origin, void (*on_origin)(void*, URL::FFI::FfiOrigin const*))
{
    if (!s_restricted_frames)
        return;
    auto frame = s_restricted_frames->to_make.first_matching([&](auto const& frame) { return frame.window_number == window_number; });
    if (frame.has_value() && !frame->restrictions.origin.is_opaque())
        URL::RustIntegration::lend_origin_to_ffi(frame->restrictions.origin, [&](auto const& ffi_origin) { on_origin(origin, &ffi_origin); });
}

// NB: The browser process gives its own document the same rights, by the same number.
bool web_page_snapshot_restrict_document_of_frame(DOM::Document& document, u32 window_number, HTML::SandboxingFlagSet& sandboxing_flags, void* ancestor_origins, void (*on_ancestor_origin)(void*, URL::FFI::FfiOrigin const*))
{
    if (!s_restricted_frames)
        return false;
    auto index = s_restricted_frames->to_make.find_first_index_if([&](auto const& frame) { return frame.window_number == window_number; });
    if (!index.has_value())
        return false;
    auto restrictions = s_restricted_frames->to_make.take(*index).restrictions;
    auto origin = document.origin();
    if (origin.is_opaque() ? !restrictions.origin.is_opaque() : !origin.is_same_origin(restrictions.origin))
        return false;
    document.set_permissions_policy(move(restrictions.permissions_policy));
    document.set_policy_container(HTML::create_a_policy_container_from_serialized_policy_container(restrictions.policy_container));
    document.set_opener_policy(move(restrictions.opener_policy));
    sandboxing_flags = restrictions.sandboxing_flags;
    for (auto const& ancestor_origin : restrictions.ancestor_origins)
        URL::RustIntegration::lend_origin_to_ffi(ancestor_origin, [&](auto const& ffi_origin) { on_ancestor_origin(ancestor_origins, &ffi_origin); });
    s_restricted_frames->window_numbers_of_documents.set(document.id(), window_number);
    return true;
}

// NB: A process loads one saved page, as its first one.
class SavedPageLoader final : public RefCounted<SavedPageLoader> {
public:
    static void start(DOM::Document& document, SavedPageToLoad saved_page)
    {
        current() = adopt_ref(*new SavedPageLoader(document, move(saved_page)));
        current()->load_once_complete();
    }

    static bool is_waiting_for(DOM::Document const& document)
    {
        return current() && current()->m_document.ptr() == &document;
    }

private:
    static RefPtr<SavedPageLoader>& current()
    {
        static NeverDestroyed<RefPtr<SavedPageLoader>> loader;
        return *loader;
    }

    SavedPageLoader(DOM::Document& document, SavedPageToLoad saved_page)
        : m_document(GC::make_root(document))
        , m_saved_page(move(saved_page))
    {
    }

    // NB: The document's own load, of nothing, is over after a few turns of the event loop. current() keeps this for as long
    //     as the timer runs.
    void load_once_complete()
    {
        m_timer = Core::Timer::create_single_shot(AK::Duration::from_milliseconds(1), [this] {
            Core::deferred_invoke([self = NonnullRefPtr { *this }] {
                if (self->m_document->has_been_destroyed())
                    current() = nullptr;
                else if (Core::ThreadEventQueue::current().is_processing_nested() || !self->m_document->is_fully_active() || !self->m_document->is_completely_loaded())
                    self->load_once_complete();
                else
                    self->load();
            });
        });
        m_timer->start();
    }

    void load()
    {
        current() = nullptr;
        // NB: The scripts of the page know the tab as it was. What is different by now they hear once they can run.
        m_document->set_initial_visibility_state(m_saved_page.was_visible ? HTML::VisibilityState::Visible : HTML::VisibilityState::Hidden);

        struct Context {
            GC::Ref<DOM::Document> document;
            StringBuilder report {};

            // NB: The process ends in here with a page that is not to go on.
            void tell(bool is_loaded)
            {
                if (is_loaded)
                    report_frames_again(*document);
                document->page().freeze_documents();
                document->page().client().page_did_load_saved_page(document->id(), is_loaded, report.to_string_without_validation());
            }
        };
        RestrictedFramesOfLoadingPage restricted_frames { .to_make = move(m_saved_page.restricted_frames), .window_numbers_of_documents = {} };
        s_restricted_frames = &restricted_frames;
        ScopeGuard forget_restricted_frames = [] { s_restricted_frames = nullptr; };
        // NB: What the page began to do before it was saved is there again as it loads, and resume comes first.
        m_document->page().freeze_documents();
        Context context { *m_document };
        auto outcome = with_rust_ports(move(m_saved_page.outside_ports), [&](auto ports) {
            return web_page_snapshot_load(*m_document, take_native_handle(m_saved_page.file), m_saved_page.key.data(), ports.data(), ports.size(), m_saved_page.goes_on_without_what_is_gone, &context, [](void* context, u8 const* text, size_t length) { append_to_report(&static_cast<Context*>(context)->report, text, length); }, [](void* context) { static_cast<Context*>(context)->tell(true); });
        });
        VERIFY(outcome != LoadOutcome::TooEarly);
        if (outcome == LoadOutcome::Refused)
            return context.tell(false);
        auto& page = m_document->page();
        page.did_enter_or_leave_file();

        // NB: What happened while the page was away has come from the browser process by now, and the event that hands it out
        //     comes before those from here.
        page.tell_documents_to_resume_and_thaw_them();
        Core::deferred_invoke([document = m_document, had_system_focus = m_saved_page.had_system_focus] {
            auto& page = document->page();
            page.tell_documents_of_visibility_state();
            page.tell_of_change_of_system_focus_since(had_system_focus);
        });
    }

    // Each frame was made before its element was in the document, and a script in another process sees only frames whose
    // elements are.
    static void report_frames_again(DOM::Document& document_of_tab)
    {
        for (auto const& navigable : document_of_tab.navigable()->hosted_inclusive_descendant_navigables()) {
            auto document = navigable->active_document();
            if (!document)
                continue;
            document->report_container_state_of_child_navigables();
            // NB: The frames in the file were made before those that load again, wherever their elements are.
            Vector<HTML::CrossProcessId> child_navigable_ids;
            for (auto const& child_navigable : document->document_tree_child_navigables())
                child_navigable_ids.append(child_navigable->id());
            document->page().client().page_did_report_order_of_child_navigables(navigable->id(), child_navigable_ids);
        }
    }

    GC::Root<DOM::Document> m_document;
    SavedPageToLoad m_saved_page;
    RefPtr<Core::Timer> m_timer;
};

bool is_waiting_for_saved_page(DOM::Document const& document)
{
    return SavedPageLoader::is_waiting_for(document);
}

void load_saved_page(DOM::Document& document, SavedPageToLoad saved_page)
{
    SavedPageLoader::start(document, move(saved_page));
}

}
