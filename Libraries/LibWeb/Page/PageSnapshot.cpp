/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/NeverDestroyed.h>
#include <AK/StringBuilder.h>
#include <LibCore/EventLoop.h>
#include <LibCore/ThreadEventQueue.h>
#include <LibCore/Timer.h>
#include <LibGC/Root.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/DOM/RustFFI.h>
#include <LibWeb/HTML/EventLoop/EventLoop.h>
#include <LibWeb/HTML/EventLoop/TaskQueue.h>
#include <LibWeb/HTML/LocalNavigable.h>
#include <LibWeb/Page/Page.h>
#include <LibWeb/Page/PageSnapshot.h>
#include <LibWeb/Platform/ThreadPoolWork.h>
#include <LibWeb/Selection/Selection.h>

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

extern "C" {
// Implemented in Bindings/Rust/src/snapshot/mod.rs. Nothing further up the stack may hold a cell that is not rooted.
void web_page_snapshot_collect_garbage();
// Implemented in Bindings/Rust/src/snapshot/page_file.rs.
WriteOutcome web_page_snapshot_write(DOM::Document&, bool is_last_try, void** body, void* context, AppendToReport);
bool web_page_snapshot_write_file(void* body, PageFileABI const&, void* context, AppendToReport);
void web_page_snapshot_free_body(void* body);
void web_page_snapshot_response(DOM::Document&, void* context, AppendToReport);
void web_page_snapshot_list_kinds(FlatPtr file, u8 const* key, void* context, AppendToReport);
LoadOutcome web_page_snapshot_load(DOM::Document&, FlatPtr file, u8 const* key, void* context, AppendToReport);
}

static void append_to_report(void* context, u8 const* text, size_t length)
{
    static_cast<StringBuilder*>(context)->append(StringView { text, length });
}

static FlatPtr take_native_handle(IPC::File& file)
{
#if defined(AK_OS_WINDOWS)
    return bit_cast<FlatPtr>(file.take_handle().release());
#else
    return static_cast<FlatPtr>(file.take_fd());
#endif
}

static bool event_loop_is_quiet()
{
    auto& event_loop = HTML::main_thread_event_loop();
    return event_loop.microtask_queue_empty() && event_loop.task_queue().is_empty() && !event_loop.running_rendering_task();
}

class PageSaver final : public RefCounted<PageSaver> {
public:
    static RefPtr<PageSaver>& current()
    {
        static NeverDestroyed<RefPtr<PageSaver>> saver;
        return *saver;
    }

    PageSaver(DOM::Document& document, IPC::File file, SavedPageKey const& key, SavedPageBuild build, AfterSavingPage after_saving, AK::Duration limit, Function<void(PageSavingResult)> on_done)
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
        if (m_is_writing_file)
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
        page().freeze_documents();
        m_is_frozen = true;
        web_page_snapshot_collect_garbage();

        StringBuilder report;
        void* body = nullptr;
        auto outcome = web_page_snapshot_write(*m_document, is_last_try(), &body, &report, append_to_report);
        if (outcome == WriteOutcome::Written) {
            page().did_enter_or_leave_file();
            page().client().page_did_take_snapshot();
        }
        if (outcome != WriteOutcome::Written || m_after_saving == AfterSavingPage::GoOn)
            thaw();
        if (outcome == WriteOutcome::Busy)
            return try_to_write_again();

        PageSavingResult result {
            .is_saved = outcome == WriteOutcome::Written,
            .may_be_saved_later = outcome == WriteOutcome::RefusedForNow,
            .report = report.to_string_without_validation(),
            .pause_in_milliseconds = static_cast<double>((MonotonicTime::now() - start).to_microseconds()) / 1000,
        };
        if (!result.is_saved)
            return finish(move(result));
        write_file(body, move(result));
    }

    void write_file(void* body, PageSavingResult result)
    {
        auto file = take_native_handle(m_file);
        m_is_writing_file = true;
        Platform::run_on_thread_pool<PageSavingResult>(
            [body, file, key = m_key, build = m_build, result = move(result)]() mutable {
                PageFileABI page_file {
                    .file = file,
                    .key = key.data(),
                    .release = build.release.bytes().data(),
                    .release_length = build.release.bytes().size(),
                    .commit = build.commit.bytes().data(),
                    .commit_length = build.commit.bytes().size(),
                    .committed_at = build.committed_at,
                };
                StringBuilder error;
                if (!web_page_snapshot_write_file(body, page_file, &error, append_to_report)) {
                    result.is_saved = false;
                    result.report = error.to_string_without_validation();
                }
                return move(result);
            },
            [self = NonnullRefPtr { *this }](PageSavingResult result) {
                if (!self->m_is_cancelled)
                    self->finish(move(result));
            });
    }

    void thaw()
    {
        if (exchange(m_is_frozen, false))
            page().thaw_documents();
    }

    void finish(PageSavingResult result)
    {
        if (current() == this)
            current() = nullptr;
        if (!result.is_saved || m_after_saving == AfterSavingPage::GoOn) {
            thaw();
            // NB: Script can't run where this is called from.
            Core::deferred_invoke([document = m_document] { document->page().tell_documents_to_resume(); });
        }
        m_on_done(move(result));
    }

    GC::Root<DOM::Document> m_document;
    IPC::File m_file;
    SavedPageKey m_key;
    SavedPageBuild m_build;
    AfterSavingPage m_after_saving;
    MonotonicTime m_deadline;
    AK::Duration m_pause_after_writing { shortest_pause };
    Function<void(PageSavingResult)> m_on_done;
    RefPtr<Core::Timer> m_timer;
    bool m_is_frozen { false };
    bool m_is_writing_file { false };
    bool m_is_cancelled { false };
};

void save_page(DOM::Document& document, IPC::File file, SavedPageKey const& key, SavedPageBuild build, AfterSavingPage after_saving, AK::Duration limit, Function<void(PageSavingResult)> on_done)
{
    if (PageSaver::current())
        return on_done({ .may_be_saved_later = true, .report = "refused\nanother page is being saved\n"_string });
    auto saver = adopt_ref(*new PageSaver(document, move(file), key, move(build), after_saving, limit, move(on_done)));
    PageSaver::current() = saver;
    saver->start();
}

void let_saved_page_go_on(Page& page)
{
    if (auto saver = PageSaver::current(); saver && &saver->page() == &page)
        return saver->let_page_go_on();
    page.tell_documents_to_resume();
    page.thaw_documents();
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

        StringBuilder report;
        auto outcome = web_page_snapshot_load(*m_document, take_native_handle(m_saved_page.file), m_saved_page.key.data(), &report, append_to_report);
        VERIFY(outcome != LoadOutcome::TooEarly);
        auto is_loaded = outcome == LoadOutcome::Loaded;
        auto& page = m_document->page();
        if (is_loaded)
            report_frames_again(*m_document);
        page.client().page_did_load_saved_page(m_document->id(), is_loaded, report.to_string_without_validation());
        // NB: The process ends with a page that can't be loaded.
        if (!is_loaded)
            return;
        page.did_enter_or_leave_file();

        // NB: The page hears that it goes on before anything else, so no task of it may come first.
        page.tell_documents_to_resume();
        page.tell_of_change_of_system_focus_since(m_saved_page.had_system_focus);
        page.tell_documents_of_visibility_state();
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
