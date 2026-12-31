/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/Environment.h>
#include <LibCore/File.h>
#include <LibCore/Timer.h>
#include <LibWebCommon/Fetch/Infrastructure/URL.h>
#include <LibWebView/Application.h>
#include <LibWebView/CanonicalDocument.h>
#include <LibWebView/CanonicalTraversable.h>
#include <LibWebView/PageKeeper.h>
#include <LibWebView/ProcessManager.h>
#include <LibWebView/ViewImplementation.h>
#include <LibWebView/WebContentClient.h>
#include <LibWebView/WebContentPage.h>

namespace WebView {

static constexpr auto time_to_load_page = AK::Duration::from_seconds(10);

PageKeeper::PageKeeper(ViewImplementation& view)
    : m_view(view)
{
}

PageKeeper::~PageKeeper() = default;

// The path in LADYBIRD_LOAD_PAGE of a file that internals.savePage() wrote, with its key and the response of its document
// beside it. The first page that the browser loads is that one.
static Optional<ByteString> path_of_page_to_load_for_testing()
{
    auto path = Core::Environment::get("LADYBIRD_LOAD_PAGE"sv);
    if (!path.has_value() || path->is_empty())
        return {};
    return ByteString { *path };
}

static ErrorOr<PageKeeper::PageToReturnTo> open_page_for_testing(ByteString const& path)
{
    auto read_file = [&](StringView extension) -> ErrorOr<ByteBuffer> {
        auto file = TRY(Core::File::open(ByteString::formatted("{}.{}", path, extension), Core::File::OpenMode::Read));
        return file->read_until_eof();
    };
    auto page = adopt_ref(*new SavedPage);
    auto key = TRY(read_file("key"sv));
    if (key.size() != page->key.size())
        return Error::from_string_literal("The key of the page has another length");
    key.bytes().copy_to(page->key.span());

    auto response = TRY(read_file("response"sv));
    auto lines = StringView { response.bytes() }.split_view('\n');
    if (lines.is_empty())
        return Error::from_string_literal("The page has no response");
    page->response_status = lines.first().to_number<u16>().value_or(200);
    for (auto line : lines.span().slice(1)) {
        // NB: No header has no name.
        if (line.starts_with(':')) {
            page->is_controlled_by_service_worker = true;
            continue;
        }
        auto colon = line.find(':');
        if (!colon.has_value())
            return Error::from_string_literal("The response of the page is damaged");
        page->response_headers.append({ line.substring_view(0, *colon), line.substring_view(*colon + 1) });
    }
    auto file = TRY(Core::File::open(path, Core::File::OpenMode::Read));
    auto page_key = page->key;
    return PageKeeper::PageToReturnTo {
        .page = move(page),
        .to_load = { .file = IPC::File::adopt_file(move(file)), .key = page_key, .was_visible = true, .had_system_focus = true },
    };
}

Optional<PageKeeper::PageToReturnTo> PageKeeper::take_page_of(Web::HTML::PendingSessionHistoryEntryDescriptor const& entry)
{
    static bool s_page_for_testing_is_taken = false;
    if (auto path = path_of_page_to_load_for_testing(); path.has_value() && !s_page_for_testing_is_taken && Web::Fetch::Infrastructure::is_http_or_https_scheme(entry.url.scheme())) {
        s_page_for_testing_is_taken = true;
        auto page = open_page_for_testing(*path);
        if (!page.is_error()) {
            m_is_returning = true;
            return page.release_value();
        }
        warnln("Unable to load the page {}: {}", *path, page.error());
    }

    return {};
}

bool PageKeeper::shows_returning_page() const
{
    return m_is_returning && m_view.traversable().active_document().is_of_saved_page();
}

void PageKeeper::did_change_active_document()
{
    m_loads_page_once_process_is_gone = false;
    if (!shows_returning_page())
        return stop_returning();
    m_return_timer = Core::Timer::create_single_shot(time_to_load_page, [this] {
        warnln("The page {} is loaded again: the renderer did not answer in time", m_view.url());
        fail_to_return();
    });
    m_return_timer->start();
}

bool PageKeeper::did_load_saved_page(Web::HTML::CrossProcessId document_id, bool is_loaded, StringView report)
{
    if (!shows_returning_page() || m_view.traversable().active_document().id() != document_id)
        return false;
    if (auto path = path_of_page_to_load_for_testing(); path.has_value()) {
        warnln("PAGE SNAPSHOT: {}", report);
        auto file = Core::File::open(ByteString::formatted("{}.load-result", *path), Core::File::OpenMode::Write);
        if (file.is_error() || file.value()->write_until_depleted(report.bytes()).is_error())
            warnln("Unable to say what became of the page {}", *path);
    }
    if (!is_loaded) {
        fail_to_return();
        return false;
    }
    stop_returning();
    return true;
}

void PageKeeper::stop_returning()
{
    m_is_returning = false;
    m_return_timer = nullptr;
}

// NB: Some objects of the page may have no state, so its process has to go. The page is loaded once it is gone.
void PageKeeper::fail_to_return()
{
    stop_returning();
    m_loads_page_once_process_is_gone = true;
    NonnullRefPtr client = m_view.page().client();
    (void)Application::process_manager().terminate_child(client->child_id(), Core::Process::TerminationMode::Forceful);
    // NB: The end of the process is noticed some time later, and a navigation that is handed to it until then is lost.
    client->shutdown();
}

bool PageKeeper::did_lose_process()
{
    auto loads_page = exchange(m_loads_page_once_process_is_gone, false) || m_is_returning;
    stop_returning();
    return loads_page;
}

}
