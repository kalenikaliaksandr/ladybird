/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The C ABI through which LibWebView's DisplayCaptureManager reaches the state machine. Each call that changes it
//! hands the commands it makes to a callback, in order, before it returns.

use std::ffi::c_void;

use crate::ffi_bytes::FfiBytes;
use crate::rust_panic::abort_on_panic;

use super::chosen_sources::prepare_chosen_source;
use super::{
    AskingDocument, Choice, ChoiceFailure, Command, Denial, DisplayCapture, DocumentId, Request, SelectionFailure,
    Source, SourcePicker, SurfaceKind, SurfaceKinds,
};

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum FfiDisplayCaptureSurfaceKind {
    Monitor,
    Window,
}

impl From<SurfaceKind> for FfiDisplayCaptureSurfaceKind {
    fn from(kind: SurfaceKind) -> Self {
        match kind {
            SurfaceKind::Monitor => Self::Monitor,
            SurfaceKind::Window => Self::Window,
        }
    }
}

impl From<FfiDisplayCaptureSurfaceKind> for SurfaceKind {
    fn from(kind: FfiDisplayCaptureSurfaceKind) -> Self {
        match kind {
            FfiDisplayCaptureSurfaceKind::Monitor => Self::Monitor,
            FfiDisplayCaptureSurfaceKind::Window => Self::Window,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum FfiDisplayCaptureDenial {
    CancelledByUser,
    NotAllowed,
    NotAvailable,
    AnotherRequestPending,
    Failed,
}

impl From<Denial> for FfiDisplayCaptureDenial {
    fn from(denial: Denial) -> Self {
        match denial {
            Denial::CancelledByUser => Self::CancelledByUser,
            Denial::NotAllowed => Self::NotAllowed,
            Denial::NotAvailable => Self::NotAvailable,
            Denial::AnotherRequestPending => Self::AnotherRequestPending,
            Denial::Failed => Self::Failed,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum FfiDisplayCaptureSelectionFailure {
    CancelledByUser,
    CancelledByHub,
    NotAvailable,
    Failed,
}

impl From<FfiDisplayCaptureSelectionFailure> for SelectionFailure {
    fn from(failure: FfiDisplayCaptureSelectionFailure) -> Self {
        match failure {
            FfiDisplayCaptureSelectionFailure::CancelledByUser => Self::CancelledByUser,
            FfiDisplayCaptureSelectionFailure::CancelledByHub => Self::CancelledByHub,
            FfiDisplayCaptureSelectionFailure::NotAvailable => Self::NotAvailable,
            FfiDisplayCaptureSelectionFailure::Failed => Self::Failed,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum FfiDisplayCaptureChoiceFailure {
    NotAvailable,
    Failed,
}

impl From<FfiDisplayCaptureChoiceFailure> for ChoiceFailure {
    fn from(failure: FfiDisplayCaptureChoiceFailure) -> Self {
        match failure {
            FfiDisplayCaptureChoiceFailure::NotAvailable => Self::NotAvailable,
            FfiDisplayCaptureChoiceFailure::Failed => Self::Failed,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum FfiDisplayCaptureSourcePicker {
    Server,
    Browser,
}

impl From<FfiDisplayCaptureSourcePicker> for SourcePicker {
    fn from(picker: FfiDisplayCaptureSourcePicker) -> Self {
        match picker {
            FfiDisplayCaptureSourcePicker::Server => Self::Server,
            FfiDisplayCaptureSourcePicker::Browser => Self::Browser,
        }
    }
}

/// A request, see display_capture::Request and display_capture::AskingDocument.
#[repr(C)]
pub struct FfiDisplayCaptureRequest {
    pub renderer: u64,
    pub page: u64,
    pub request_id: u64,
    /// Whether the page hosts the active document that the renderer named, as part of a tab. Without one, the fields
    /// of the document are not read.
    pub has_document: bool,
    pub document_namespace_id: u64,
    pub document_local_id: u64,
    pub tab: u64,
    pub is_allowed_by_permissions_policy: bool,
    pub is_secure_context: bool,
    pub tab_has_user_attention: bool,
    pub offer_monitors: bool,
    pub offer_windows: bool,
    pub picker: FfiDisplayCaptureSourcePicker,
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum FfiDisplayCaptureCommandKind {
    StartSelection,
    CancelSelection,
    RequestChoice,
    WithdrawChoice,
    UseChosenSource,
    EndSession,
    Grant,
    Deny,
    TabSharingChanged,
}

/// A command, see display_capture::Command, with the fields that its kind has, and 0, false or no bytes in the others.
/// The label is lent for the call that the command is handed to.
#[repr(C)]
pub struct FfiDisplayCaptureCommand {
    pub kind: FfiDisplayCaptureCommandKind,
    pub renderer: u64,
    pub page: u64,
    pub request_id: u64,
    pub session: u64,
    pub tab: u64,
    pub offer_monitors: bool,
    pub offer_windows: bool,
    pub surface_kind: FfiDisplayCaptureSurfaceKind,
    pub denial: FfiDisplayCaptureDenial,
    pub native_handle: u64,
    pub label: FfiBytes,
}

impl FfiDisplayCaptureCommand {
    fn new(kind: FfiDisplayCaptureCommandKind) -> Self {
        Self {
            kind,
            renderer: 0,
            page: 0,
            request_id: 0,
            session: 0,
            tab: 0,
            offer_monitors: false,
            offer_windows: false,
            surface_kind: FfiDisplayCaptureSurfaceKind::Monitor,
            denial: FfiDisplayCaptureDenial::Failed,
            native_handle: 0,
            label: FfiBytes::from_slice(&[]),
        }
    }

    fn from_command(command: &Command) -> Self {
        use FfiDisplayCaptureCommandKind as Kind;
        match *command {
            Command::StartSelection {
                renderer,
                session,
                surface_kinds,
            } => Self {
                renderer,
                session,
                offer_monitors: surface_kinds.monitors,
                offer_windows: surface_kinds.windows,
                ..Self::new(Kind::StartSelection)
            },
            Command::CancelSelection { renderer, session } => Self {
                renderer,
                session,
                ..Self::new(Kind::CancelSelection)
            },
            Command::RequestChoice {
                tab,
                session,
                surface_kinds,
            } => Self {
                tab,
                session,
                offer_monitors: surface_kinds.monitors,
                offer_windows: surface_kinds.windows,
                ..Self::new(Kind::RequestChoice)
            },
            Command::WithdrawChoice { tab, session } => Self {
                tab,
                session,
                ..Self::new(Kind::WithdrawChoice)
            },
            Command::UseChosenSource {
                renderer,
                session,
                kind,
                native_handle,
                ref label,
            } => Self {
                renderer,
                session,
                surface_kind: kind.into(),
                native_handle,
                label: FfiBytes::from_slice(label.as_bytes()),
                ..Self::new(Kind::UseChosenSource)
            },
            Command::EndSession { renderer, session } => Self {
                renderer,
                session,
                ..Self::new(Kind::EndSession)
            },
            Command::Grant {
                renderer,
                page,
                request_id,
                session,
                kind,
            } => Self {
                renderer,
                page,
                request_id,
                session,
                surface_kind: kind.into(),
                ..Self::new(Kind::Grant)
            },
            Command::Deny {
                renderer,
                page,
                request_id,
                denial,
            } => Self {
                renderer,
                page,
                request_id,
                denial: denial.into(),
                ..Self::new(Kind::Deny)
            },
            Command::TabSharingChanged { tab } => Self {
                tab,
                ..Self::new(Kind::TabSharingChanged)
            },
        }
    }
}

type OnCommand = unsafe extern "C" fn(ctx: *mut c_void, command: &FfiDisplayCaptureCommand);
type OnSharedSource =
    unsafe extern "C" fn(ctx: *mut c_void, session: u64, kind: FfiDisplayCaptureSurfaceKind, label: FfiBytes);
type OnSession = unsafe extern "C" fn(ctx: *mut c_void, session: u64);
type OnPlatformPayload = unsafe extern "C" fn(ctx: *mut c_void, platform_payload: FfiBytes);
type ReleaseKeptObject = unsafe extern "C" fn(object: *mut c_void);

/// An object of the C++ side that the machine keeps for a chosen source, and hands back to be released once it lets go
/// of it.
struct KeptObject {
    object: *mut c_void,
    release: ReleaseKeptObject,
}

impl Drop for KeptObject {
    fn drop(&mut self) {
        // SAFETY: Whoever handed the object over said that this may be called with it once.
        unsafe { (self.release)(self.object) };
    }
}

/// # Safety
/// `on_command` must be safe to call with `ctx`, and copies the label of a command if it keeps it.
unsafe fn report_commands(commands: &[Command], ctx: *mut c_void, on_command: OnCommand) {
    for command in commands {
        let ffi_command = FfiDisplayCaptureCommand::from_command(command);
        // SAFETY: The caller says so.
        unsafe { on_command(ctx, &ffi_command) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn display_capture_create() -> *mut DisplayCapture {
    abort_on_panic(|| Box::into_raw(Box::new(DisplayCapture::new())))
}

/// Returns false, making no command, if the renderer asked for what no renderer that follows the protocol asks for.
///
/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_request(
    machine: &mut DisplayCapture,
    request: &FfiDisplayCaptureRequest,
    ctx: *mut c_void,
    on_command: OnCommand,
) -> bool {
    abort_on_panic(|| {
        let document = request.has_document.then_some(AskingDocument {
            id: DocumentId {
                namespace_id: request.document_namespace_id,
                local_id: request.document_local_id,
            },
            tab: request.tab,
            is_allowed_by_permissions_policy: request.is_allowed_by_permissions_policy,
            is_secure_context: request.is_secure_context,
            tab_has_user_attention: request.tab_has_user_attention,
        });
        let request = Request {
            renderer: request.renderer,
            page: request.page,
            request_id: request.request_id,
            document,
            surface_kinds: SurfaceKinds {
                monitors: request.offer_monitors,
                windows: request.offer_windows,
            },
            picker: request.picker.into(),
        };
        let Ok(commands) = machine.request(request) else {
            return false;
        };
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
        true
    })
}

/// # Safety
/// `label` must lend its bytes for the call, and `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_choice_made(
    machine: &mut DisplayCapture,
    tab: u64,
    session: u64,
    kind: FfiDisplayCaptureSurfaceKind,
    native_handle: u64,
    label: FfiBytes,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        // SAFETY: The caller lends the bytes.
        let label = unsafe { label.to_string_lossy() };
        let commands = machine.choice_made(
            tab,
            session,
            Choice {
                kind: kind.into(),
                native_handle,
                label,
            },
        );
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// Prepares the platform payload of the source that the user chose for a session, which the renderer's server is to be
/// handed, and hands it to `on_payload`. What the server needs kept along with it, Hub keeps until it forgets the
/// session. Returns false, handing nothing, if the source cannot be handed over, such as when it is gone.
///
/// # Safety
/// `on_payload` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_prepare_chosen_source(
    machine: &mut DisplayCapture,
    session: u64,
    kind: FfiDisplayCaptureSurfaceKind,
    native_handle: u64,
    ctx: *mut c_void,
    on_payload: OnPlatformPayload,
) -> bool {
    abort_on_panic(|| {
        let prepared = match prepare_chosen_source(kind.into(), native_handle) {
            Ok(prepared) => prepared,
            Err(error) => {
                eprintln!("Unable to hand over the display that the user chose: {error}");
                return false;
            }
        };
        if let Some(kept) = prepared.kept
            && machine.keep_for_chosen_source(session, kept).is_err()
        {
            return false;
        }
        // SAFETY: The caller says so, and the payload lives for the call.
        unsafe { on_payload(ctx, FfiBytes::from_slice(&prepared.platform_payload)) };
        true
    })
}

/// Keeps the object for the session, as display_capture::DisplayCapture::keep_for_chosen_source() keeps what the
/// platform needs kept for a chosen source, and calls `release` with it once the machine lets go of it. That is at once,
/// returning false, if the session takes no chosen source.
///
/// # Safety
/// `release` must be safe to call with `object` once, during this call or any later one into the machine.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_keep_for_chosen_source(
    machine: &mut DisplayCapture,
    session: u64,
    object: *mut c_void,
    release: ReleaseKeptObject,
) -> bool {
    abort_on_panic(|| {
        machine
            .keep_for_chosen_source(session, Box::new(KeptObject { object, release }))
            .is_ok()
    })
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_choice_failed(
    machine: &mut DisplayCapture,
    tab: u64,
    session: u64,
    failure: FfiDisplayCaptureChoiceFailure,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.choice_failed(tab, session, failure.into());
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_source_taken_back(
    machine: &mut DisplayCapture,
    session: u64,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.source_taken_back(session);
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_choice_cancelled(
    machine: &mut DisplayCapture,
    tab: u64,
    session: u64,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.choice_cancelled(tab, session);
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `label` must lend its bytes for the call, and `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_source_selected(
    machine: &mut DisplayCapture,
    renderer: u64,
    session: u64,
    kind: FfiDisplayCaptureSurfaceKind,
    label: FfiBytes,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        // SAFETY: The caller lends the bytes.
        let label = unsafe { label.to_string_lossy() };
        let commands = machine.source_selected(
            renderer,
            session,
            Source {
                kind: kind.into(),
                label,
            },
        );
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_selection_failed(
    machine: &mut DisplayCapture,
    renderer: u64,
    session: u64,
    failure: FfiDisplayCaptureSelectionFailure,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.selection_failed(renderer, session, failure.into());
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_session_ended(
    machine: &mut DisplayCapture,
    renderer: u64,
    session: u64,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.session_ended(renderer, session);
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_start_failed(
    machine: &mut DisplayCapture,
    renderer: u64,
    page: u64,
    session: u64,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.start_failed(renderer, page, session);
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_document_gone(
    machine: &mut DisplayCapture,
    document_namespace_id: u64,
    document_local_id: u64,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.document_gone(DocumentId {
            namespace_id: document_namespace_id,
            local_id: document_local_id,
        });
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_page_closed(
    machine: &mut DisplayCapture,
    renderer: u64,
    page: u64,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.page_closed(renderer, page);
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_tab_closed(
    machine: &mut DisplayCapture,
    tab: u64,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.tab_closed(tab);
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_stop(
    machine: &mut DisplayCapture,
    tab: u64,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.stop(tab);
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// # Safety
/// `on_command` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_server_gone(
    machine: &mut DisplayCapture,
    renderer: u64,
    ctx: *mut c_void,
    on_command: OnCommand,
) {
    abort_on_panic(|| {
        let commands = machine.server_gone(renderer);
        // SAFETY: The caller says so.
        unsafe { report_commands(&commands, ctx, on_command) };
    });
}

/// Calls `on_source` for each live session of the tab, with a label that it lends for the call.
///
/// # Safety
/// `on_source` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_for_each_source_shared_by(
    machine: &DisplayCapture,
    tab: u64,
    ctx: *mut c_void,
    on_source: OnSharedSource,
) {
    abort_on_panic(|| {
        for (session, source) in machine.shared_by(tab) {
            let label = FfiBytes::from_slice(source.label.as_bytes());
            // SAFETY: The caller says so, and the label outlives the call.
            unsafe { on_source(ctx, session, source.kind.into(), label) };
        }
    });
}

/// # Safety
/// `on_session` must be safe to call with `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn display_capture_for_each_live_session_of_page(
    machine: &DisplayCapture,
    renderer: u64,
    page: u64,
    ctx: *mut c_void,
    on_session: OnSession,
) {
    abort_on_panic(|| {
        for session in machine.live_sessions_of_page(renderer, page) {
            // SAFETY: The caller says so.
            unsafe { on_session(ctx, session) };
        }
    });
}
