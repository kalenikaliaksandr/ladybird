/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/JsonArray.h>
#include <AK/NeverDestroyed.h>
#include <LibCore/Environment.h>
#include <LibCore/Timer.h>
#include <LibURL/Site.h>
#include <LibWebCommon/HTML/SerializationRecords.h>
#include <LibWebView/Application.h>
#include <LibWebView/CanonicalDocument.h>
#include <LibWebView/CanonicalSessionHistoryEntry.h>
#include <LibWebView/CanonicalTraversable.h>
#include <LibWebView/CanonicalWindow.h>
#include <LibWebView/FrameReport.h>
#include <LibWebView/PageKeeper.h>
#include <LibWebView/SavedPages.h>
#include <LibWebView/ViewImplementation.h>
#include <LibWebView/WebContentPage.h>

namespace WebView {

// How long a frame may take until it has nothing to do. What it is still busy with is then part of its answer.
static constexpr auto time_to_come_to_rest = AK::Duration::from_seconds(1);
static constexpr auto time_for_all_answers = AK::Duration::from_seconds(60);
static constexpr auto time_for_a_common_rest = AK::Duration::from_seconds(2);

// NB: As TransferType in LibWeb/Bindings/Rust/src/html/structured_serialize/mod.rs. A stream takes a port along.
enum class TransferType : u8 {
    MessagePort = 1,
    ReadableStream = 4,
    WritableStream = 5,
    TransformStream = 6,
    OffscreenCanvas = 8,
};

struct Traffic {
    FrameReport::Correspondent from;
    FrameReport::Correspondent to;
    u32 messages { 0 };
    u32 ports { 0 };
    u32 canvases { 0 };
};

static Vector<Traffic>& all_traffic()
{
    static NeverDestroyed<Vector<Traffic>> traffic;
    return *traffic;
}

static bool is_same(FrameReport::Correspondent const& a, FrameReport::Correspondent const& b)
{
    return a.document == b.document && a.name == b.name;
}

static Traffic& traffic_between(FrameReport::Correspondent from, FrameReport::Correspondent to)
{
    for (auto& traffic : all_traffic()) {
        if (is_same(traffic.from, from) && is_same(traffic.to, to))
            return traffic;
    }
    all_traffic().append({ move(from), move(to) });
    return all_traffic().last();
}

static String site_of(CanonicalDocument const& document)
{
    return URL::Site::obtain(document.origin()).serialize();
}

FrameReport::Correspondent::Correspondent(CanonicalDocument const& document)
    : document(document.id())
    , name(site_of(document))
{
    if (auto const* navigable = document.navigable())
        this->navigable = navigable->id();
}

FrameReport::Correspondent::Correspondent(StringView kind_of_worker)
    : name(MUST(String::from_utf8(kind_of_worker)))
{
}

bool FrameReport::is_on()
{
    static auto is_on = Core::Environment::has("LADYBIRD_DESCRIBE_FRAMES"sv);
    return is_on;
}

void FrameReport::note_message(Correspondent from, Correspondent to, Web::HTML::SerializedTransferRecord const& message)
{
    auto& traffic = traffic_between(move(from), move(to));
    ++traffic.messages;
    for (auto const& holder : message.transfer_data_holders) {
        auto const& data = holder.buffer().data();
        if (data.is_empty())
            continue;
        switch (static_cast<TransferType>(data.first())) {
        case TransferType::MessagePort:
        case TransferType::ReadableStream:
        case TransferType::WritableStream:
        case TransferType::TransformStream:
            ++traffic.ports;
            break;
        case TransferType::OffscreenCanvas:
            ++traffic.canvases;
            break;
        }
    }
}

void FrameReport::note_port(Correspondent from, Correspondent to)
{
    ++traffic_between(move(from), move(to)).ports;
}

HashMap<Web::HTML::CrossProcessId, NonnullRefPtr<FrameReport>>& FrameReport::reports_under_way()
{
    static NeverDestroyed<HashMap<Web::HTML::CrossProcessId, NonnullRefPtr<FrameReport>>> reports;
    return *reports;
}

void FrameReport::write_if_asked_for(CanonicalTraversable const& traversable, Function<void()> on_done)
{
    if (!is_on() || !Application::the().saved_page_store() || reports_under_way().contains(traversable.id()))
        return on_done();
    auto report = adopt_ref(*new FrameReport(traversable, move(on_done)));
    reports_under_way().set(traversable.id(), report);
    report->describe(traversable, "0"_string, "0"_string);

    // NB: A process saves one page at a time.
    Vector<NonnullRefPtr<WebContentPage>> pages;
    for (auto const& [page, roots] : report->m_roots_to_ask_about)
        pages.append(page);
    report->m_processes_left = pages.size();
    if (pages.is_empty())
        return report->write();
    report->m_timer = Core::Timer::create_single_shot(time_for_all_answers, [report = report.ptr()] { report->write(); });
    report->m_timer->start();
    for (auto const& page : pages) {
        page->async_find_traces_of_user([report, page](IPC::ReplyOr<String> reply) {
            if (!reports_under_way().contains(report->m_traversable))
                return;
            for (auto index : report->m_roots_to_ask_about.get(page).value())
                report->m_frames[index].description.set("traces_of_user"sv, reply.is_error() ? "its process is gone"_string : reply.value());
            report->ask_about_next_root(page);
        });
    }
}

FrameReport::FrameReport(CanonicalTraversable const& traversable, Function<void()> on_done)
    : m_traversable(traversable.id())
    , m_live_traversable(traversable.make_weak_ptr<CanonicalTraversable>())
    , m_url(traversable.active_document_url().serialize())
    , m_on_done(move(on_done))
{
}

static JsonArray size_of(Web::DevicePixelRect const& rect)
{
    JsonArray size;
    size.must_append(rect.width().value());
    size.must_append(rect.height().value());
    return size;
}

void FrameReport::describe(CanonicalNavigable const& navigable, String const& path, String const& path_of_root)
{
    auto const& document = navigable.active_document();
    auto const& host = document.host();
    auto const* parent = navigable.parent();
    auto is_root = !parent || parent->active_document().host() != host;

    JsonObject description;
    description.set("frame"sv, path);
    description.set("root"sv, is_root ? path : path_of_root);
    description.set("url"sv, navigable.active_document_url().serialize());
    description.set("site"sv, site_of(document));
    // NB: Only the size of a root is known here.
    if (auto const& viewport = navigable.viewport_rect(); viewport.has_value()) {
        description.set("size"sv, size_of(*viewport));
        description.set("visible"sv, size_of(navigable.viewport_intersection()));
    }
    description.set("is_loaded"sv, document.is_completely_loaded());
    description.set("is_navigating"sv, navigable.is_navigating());
    description.set("was_used"sv, document.relevant_global_object().has_sticky_activation() || (host && host->user_did_something()));
    if (auto entries = navigable.top_level_traversable().session_history().get_session_history_entries(navigable); entries.has_value())
        description.set("history_entries"sv, entries->size());
    if (is_root && (!host || !host->is_open()))
        description.set("report"sv, "no process has it"sv);
    else if (is_root)
        m_roots_to_ask_about.ensure(*host).append(m_frames.size());

    m_paths_of_documents.set(document.id(), path);
    m_frames.append({ navigable.id(), move(description) });
    for (size_t i = 0; i < navigable.children().size(); ++i)
        describe(*navigable.children()[i], MUST(String::formatted("{}.{}", path, i)), is_root ? path : path_of_root);
}

void FrameReport::ask_about_next_root(NonnullRefPtr<WebContentPage> const& page)
{
    auto& roots = m_roots_to_ask_about.find(page)->value;
    if (roots.is_empty()) {
        if (--m_processes_left == 0)
            write();
        return;
    }
    auto index = roots.take_first();
    auto& store = *Application::the().saved_page_store();
    auto scratch_page = store.create_page();
    if (scratch_page.is_error() || !page->is_open()) {
        note_answer(index, "it can't be asked"sv);
        return ask_about_next_root(page);
    }
    page->async_try_to_save_frame(m_frames[index].navigable, IPC::File::adopt_file(move(scratch_page.value().file)), scratch_page.value().page->key, SavedPageStore::build(), time_to_come_to_rest,
        [self = NonnullRefPtr { *this }, page, index, scratch_page = scratch_page.value().page](IPC::ReplyOr<Web::PageSavingResult> reply) {
            if (auto* store = Application::the().saved_page_store())
                store->remove_page(scratch_page);
            if (!reports_under_way().contains(self->m_traversable))
                return;
            self->note_answer(index, reply.is_error() ? "its process is gone"sv : reply.value().report.bytes_as_string_view());
            self->ask_about_next_root(page);
        });
}

// NB: The first line says whether the page could be saved.
void FrameReport::note_answer(size_t index, StringView report)
{
    auto lines = report.split_view('\n');
    auto& description = m_frames[index].description;
    description.set("report"sv, lines.is_empty() ? ""sv : lines.take_first());
    JsonArray reasons;
    for (auto line : lines)
        reasons.must_append(line);
    description.set("reasons"sv, move(reasons));
}

void FrameReport::write()
{
    auto protector = NonnullRefPtr { *this };
    if (!reports_under_way().remove(m_traversable))
        return;
    m_timer = nullptr;

    for (auto& frame : m_frames) {
        auto path = frame.description.get_string("frame"sv).release_value();
        JsonArray partners;
        auto messages_of_earlier_documents = 0u;
        auto path_of = [&](Correspondent const& correspondent) -> Optional<String> {
            if (!correspondent.document.has_value())
                return {};
            return m_paths_of_documents.get(*correspondent.document).copy();
        };
        auto note_partner = [&](Correspondent const& self, Correspondent const& other, StringView direction, Traffic const& traffic) {
            if (!self.document.has_value())
                return;
            if (path_of(self) != path) {
                if (self.navigable == frame.navigable)
                    messages_of_earlier_documents += traffic.messages;
                return;
            }
            JsonObject partner;
            partner.set("direction"sv, direction);
            if (auto path_of_other = path_of(other); path_of_other.has_value())
                partner.set("frame"sv, path_of_other.release_value());
            partner.set("name"sv, other.name);
            partner.set("messages"sv, traffic.messages);
            partner.set("ports"sv, traffic.ports);
            partner.set("canvases"sv, traffic.canvases);
            partners.must_append(move(partner));
        };
        for (auto const& traffic : all_traffic()) {
            note_partner(traffic.from, traffic.to, "to"sv, traffic);
            note_partner(traffic.to, traffic.from, "from"sv, traffic);
        }
        frame.description.set("partners"sv, move(partners));
        frame.description.set("messages_of_earlier_documents"sv, messages_of_earlier_documents);
        dbgln("Frame of the page {}: {}", m_url, frame.description.serialized());
    }
    if (!m_live_traversable || !m_live_traversable->view().has_value())
        return finish("the tab is gone"_string);
    m_live_traversable->view()->page_keeper().bring_parts_to_rest_for_testing({ .times = 50, .time_at_rest = {}, .limit = time_for_a_common_rest }, [report = NonnullRefPtr { *this }](String rests) {
        report->finish(move(rests));
    });
}

void FrameReport::finish(String rests)
{
    dbgln("Rests of the page {}: {}", m_url, rests);
    dbgln("Described {} frames of the page {}", m_frames.size(), m_url);
    m_on_done();
}

}
