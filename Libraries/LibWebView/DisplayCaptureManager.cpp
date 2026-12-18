/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibWebCommon/PermissionsPolicy/PermissionsPolicy.h>
#include <LibWebCommon/SecureContexts/AbstractOperations.h>
#include <LibWebView/CanonicalDocument.h>
#include <LibWebView/CanonicalNavigable.h>
#include <LibWebView/CanonicalTraversable.h>
#include <LibWebView/DisplayCaptureManager.h>
#include <LibWebView/ScreenCaptureServerControlClient.h>
#include <LibWebView/ViewImplementation.h>
#include <LibWebView/WebContentClient.h>
#include <LibWebView/WebContentPage.h>
#include <RustFFI.h>

namespace WebView {

using Commands = Vector<FFI::FfiDisplayCaptureCommand>;

static void collect_command(void* commands, FFI::FfiDisplayCaptureCommand const* command)
{
    static_cast<Commands*>(commands)->append(*command);
}

DisplayCaptureManager& DisplayCaptureManager::the()
{
    static auto& manager = *new DisplayCaptureManager;
    return manager;
}

DisplayCaptureManager::DisplayCaptureManager()
    : m_machine(*FFI::display_capture_create())
{
}

static FFI::FfiDisplayCaptureSurfaceKind ffi_surface_kind(ScreenCapture::SurfaceKind kind)
{
    switch (kind) {
    case ScreenCapture::SurfaceKind::Monitor:
        return FFI::FfiDisplayCaptureSurfaceKind::Monitor;
    case ScreenCapture::SurfaceKind::Window:
        return FFI::FfiDisplayCaptureSurfaceKind::Window;
    }
    VERIFY_NOT_REACHED();
}

static ScreenCapture::SurfaceKind surface_kind(FFI::FfiDisplayCaptureSurfaceKind kind)
{
    switch (kind) {
    case FFI::FfiDisplayCaptureSurfaceKind::Monitor:
        return ScreenCapture::SurfaceKind::Monitor;
    case FFI::FfiDisplayCaptureSurfaceKind::Window:
        return ScreenCapture::SurfaceKind::Window;
    }
    VERIFY_NOT_REACHED();
}

static ScreenCapture::DisplayCaptureDenial denial(FFI::FfiDisplayCaptureDenial denial)
{
    switch (denial) {
    case FFI::FfiDisplayCaptureDenial::CancelledByUser:
        return ScreenCapture::DisplayCaptureDenial::CancelledByUser;
    case FFI::FfiDisplayCaptureDenial::NotAllowed:
        return ScreenCapture::DisplayCaptureDenial::NotAllowed;
    case FFI::FfiDisplayCaptureDenial::NotAvailable:
        return ScreenCapture::DisplayCaptureDenial::NotAvailable;
    case FFI::FfiDisplayCaptureDenial::AnotherRequestPending:
        return ScreenCapture::DisplayCaptureDenial::AnotherRequestPending;
    case FFI::FfiDisplayCaptureDenial::Failed:
        return ScreenCapture::DisplayCaptureDenial::Failed;
    }
    VERIFY_NOT_REACHED();
}

static FFI::FfiDisplayCaptureSelectionFailure ffi_selection_failure(ScreenCapture::SelectionFailure failure)
{
    switch (failure) {
    case ScreenCapture::SelectionFailure::CancelledByUser:
        return FFI::FfiDisplayCaptureSelectionFailure::CancelledByUser;
    case ScreenCapture::SelectionFailure::CancelledByHub:
        return FFI::FfiDisplayCaptureSelectionFailure::CancelledByHub;
    case ScreenCapture::SelectionFailure::NotAvailable:
        return FFI::FfiDisplayCaptureSelectionFailure::NotAvailable;
    case ScreenCapture::SelectionFailure::Failed:
        return FFI::FfiDisplayCaptureSelectionFailure::Failed;
    }
    VERIFY_NOT_REACHED();
}

// NB: Commands for a process that is being destroyed are carried out too, as its pages close and it lets go of its
//     server, so this takes no reference to it.
static WebContentClient* renderer_with_child_id(u64 child_id)
{
    WebContentClient* renderer = nullptr;
    WebContentClient::for_each_client([&](WebContentClient& client) {
        if (client.child_id() != child_id)
            return IterationDecision::Continue;
        renderer = &client;
        return IterationDecision::Break;
    });
    return renderer;
}

static bool is_potentially_trustworthy(URL::Origin const& origin)
{
    return Web::SecureContexts::is_origin_potentially_trustworthy(origin) == Web::SecureContexts::Trustworthiness::PotentiallyTrustworthy;
}

// What Hub itself knows of the document that asks, which must be the active document of a navigable that the page
// hosts. A renderer that an attacker controls would say whatever lets it capture.
static Optional<FFI::FfiDisplayCaptureRequest> asking_document_facts(WebContentPage& page, Web::HTML::CrossProcessId document_id)
{
    // NB: A page can host a document before it has a view, and after its view is gone.
    if (!page.is_open() || !page.has_traversable())
        return {};
    auto* view = page.view_if_exists();
    if (!view)
        return {};
    auto tab_view = view->tab_view();
    if (!tab_view.has_value())
        return {};

    Optional<FFI::FfiDisplayCaptureRequest> facts;
    page.for_each_navigable_with_a_hosted_active_document([&](CanonicalNavigable const& navigable) {
        auto const& document = navigable.active_document();
        if (document.id() != document_id)
            return IterationDecision::Continue;
        auto top_level_origin = document.top_level_origin();
        if (!top_level_origin.has_value())
            return IterationDecision::Break;

        FFI::FfiDisplayCaptureRequest found {};
        found.has_document = true;
        found.document_namespace_id = document_id.namespace_id;
        found.document_local_id = document_id.local_id;
        found.tab = tab_view->view_id();

        // A window that is part of the tab is held to the document that it acts for too, or a frame could get past its
        // policy by opening one.
        auto const* owner_document = view->owner_document();
        found.is_allowed_by_permissions_policy = (!owner_document || owner_document->is_allowed_to_use(Web::PermissionsPolicy::PolicyControlledFeature::DisplayCapture))
            && Web::PermissionsPolicy::check_permissions_policy(document.permissions_policy(), Web::PermissionsPolicy::PolicyControlledFeature::DisplayCapture, document.origin(), document.origin()) == Web::PermissionsPolicy::FeatureValue::Enabled;

        // As for the camera and the microphone, a file: page counts as a secure context.
        auto is_file = top_level_origin->is_opaque() && view->url().scheme() == "file"sv;
        found.is_secure_context = is_file || (is_potentially_trustworthy(*top_level_origin) && is_potentially_trustworthy(document.origin()));

        // A tab that the user does not look at does not get to bring up the picker of the system, which shows over
        // whatever the user is doing.
        found.tab_has_user_attention = navigable.top_level_traversable().has_user_attention();

        facts = found;
        return IterationDecision::Break;
    });
    return facts;
}

void DisplayCaptureManager::did_request_display_capture(WebContentPage& page, u64 request_id, Web::HTML::CrossProcessId document_id, ScreenCapture::SelectionOptions options)
{
    auto& renderer = page.client();
    // NB: A server that died before Hub heard of it is forgotten first, so that the selection goes to its successor.
    renderer.forget_screen_capture_server_if_it_is_gone();

    auto request = asking_document_facts(page, document_id).value_or(FFI::FfiDisplayCaptureRequest {});
    request.renderer = renderer.child_id();
    request.page = page.id().value();
    request.request_id = request_id;
    request.offer_monitors = options.offer_monitors;
    request.offer_windows = options.offer_windows;

    Commands commands;
    if (!FFI::display_capture_request(&m_machine, &request, &commands, collect_command)) {
        renderer.did_misbehave("did_request_display_capture"sv, "no kind of surface is offered"sv);
        return;
    }
    carry_out(commands);
}

void DisplayCaptureManager::source_selected(WebContentClient& renderer, u64 session_id, ScreenCapture::SourceDescription const& source)
{
    Commands commands;
    auto label = source.label.bytes();
    FFI::display_capture_source_selected(&m_machine, renderer.child_id(), session_id, ffi_surface_kind(source.kind), { label.data(), label.size() }, &commands, collect_command);
    carry_out(commands);
}

void DisplayCaptureManager::selection_failed(WebContentClient& renderer, u64 session_id, ScreenCapture::SelectionFailure failure)
{
    Commands commands;
    FFI::display_capture_selection_failed(&m_machine, renderer.child_id(), session_id, ffi_selection_failure(failure), &commands, collect_command);
    carry_out(commands);
}

void DisplayCaptureManager::session_ended(WebContentClient& renderer, u64 session_id)
{
    Commands commands;
    FFI::display_capture_session_ended(&m_machine, renderer.child_id(), session_id, &commands, collect_command);
    carry_out(commands);
}

void DisplayCaptureManager::screen_capture_server_is_gone(WebContentClient& renderer)
{
    Commands commands;
    FFI::display_capture_server_gone(&m_machine, renderer.child_id(), &commands, collect_command);
    carry_out(commands);
}

void DisplayCaptureManager::did_fail_to_start_display_capture(WebContentPage& page, u64 session_id)
{
    Commands commands;
    FFI::display_capture_start_failed(&m_machine, page.client().child_id(), page.id().value(), session_id, &commands, collect_command);
    carry_out(commands);
}

void DisplayCaptureManager::document_did_go_away(Web::HTML::CrossProcessId document_id)
{
    Commands commands;
    FFI::display_capture_document_gone(&m_machine, document_id.namespace_id, document_id.local_id, &commands, collect_command);
    carry_out(commands);
}

void DisplayCaptureManager::page_did_close(WebContentPage& page)
{
    Commands commands;
    FFI::display_capture_page_closed(&m_machine, page.client().child_id(), page.id().value(), &commands, collect_command);
    carry_out(commands);
}

void DisplayCaptureManager::tab_will_close(u64 view_id)
{
    Commands commands;
    FFI::display_capture_tab_closed(&m_machine, view_id, &commands, collect_command);
    carry_out(commands);
}

void DisplayCaptureManager::stop_sharing(u64 view_id)
{
    Commands commands;
    FFI::display_capture_stop(&m_machine, view_id, &commands, collect_command);
    carry_out(commands);
}

Vector<ScreenCapture::SourceDescription> DisplayCaptureManager::sources_shared_by(u64 view_id) const
{
    Vector<ScreenCapture::SourceDescription> sources;
    FFI::display_capture_for_each_source_shared_by(&m_machine, view_id, &sources, [](void* sources, u64, FFI::FfiDisplayCaptureSurfaceKind kind, FFI::FfiBytes label) {
        static_cast<Vector<ScreenCapture::SourceDescription>*>(sources)->append({
            .kind = surface_kind(kind),
            .label = String::from_utf8_with_replacement_character(StringView { label.data, label.length }),
        });
    });
    return sources;
}

Vector<u64> DisplayCaptureManager::live_sessions_of(WebContentPage const& page) const
{
    Vector<u64> sessions;
    FFI::display_capture_for_each_live_session_of_page(&m_machine, page.client().child_id(), page.id().value(), &sessions, [](void* sessions, u64 session) {
        static_cast<Vector<u64>*>(sessions)->append(session);
    });
    return sessions;
}

void DisplayCaptureManager::carry_out(Commands const& commands)
{
    for (auto const& command : commands) {
        auto* renderer = renderer_with_child_id(command.renderer);
        switch (command.kind) {
        case FFI::FfiDisplayCaptureCommandKind::StartSelection: {
            // NB: The renderer asked for the request just now, so it is gone only if its connection closed while the
            //     commands were carried out, with its server.
            if (!renderer) {
                Commands server_gone_commands;
                FFI::display_capture_server_gone(&m_machine, command.renderer, &server_gone_commands, collect_command);
                carry_out(server_gone_commands);
                break;
            }
            if (auto result = renderer->start_display_capture_selection(command.session, { .offer_monitors = command.offer_monitors, .offer_windows = command.offer_windows }); result.is_error()) {
                warnln("Unable to start a display capture selection: {}", result.error());
                selection_failed(*renderer, command.session, ScreenCapture::SelectionFailure::Failed);
            }
            break;
        }
        case FFI::FfiDisplayCaptureCommandKind::CancelSelection:
            if (auto* server = renderer ? renderer->screen_capture_server() : nullptr)
                server->async_cancel_selection(command.session);
            break;
        case FFI::FfiDisplayCaptureCommandKind::EndSession:
            if (auto* server = renderer ? renderer->screen_capture_server() : nullptr)
                server->async_end_session(command.session);
            break;
        case FFI::FfiDisplayCaptureCommandKind::Grant:
            if (auto* page = renderer ? renderer->page(Web::PageId { command.page }) : nullptr)
                page->async_display_capture_granted(command.request_id, { .session_id = command.session, .kind = surface_kind(command.surface_kind) });
            break;
        case FFI::FfiDisplayCaptureCommandKind::Deny:
            if (auto* page = renderer ? renderer->page(Web::PageId { command.page }) : nullptr)
                page->async_display_capture_denied(command.request_id, denial(command.denial));
            break;
        case FFI::FfiDisplayCaptureCommandKind::TabSharingChanged:
            if (on_tab_sharing_change)
                on_tab_sharing_change(command.tab);
            break;
        }
    }
}

}
