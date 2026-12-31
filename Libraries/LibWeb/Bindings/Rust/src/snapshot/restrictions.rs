/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a document may not do: its sandboxing flags and policies, and what the browser process says of its origin.
//!
//! A loaded page has to be as restricted as it was. The file says how that is, and after loading every document is
//! compared with it, whichever way it got its restrictions.
//!
//! The file never gives a frame any right. A frame that had just those that loading gives it by its attributes gets them that
//! way. Any other frame gets them from the browser process, which kept what it created the document of the frame with.
//! Whatever the document got since then has no such record, so a frame that has any of that is refused. Only the policies of
//! meta elements come back by themselves, with the elements: they are refused if the elements are not in the document as
//! they were, for the page itself too.

use core::ffi::c_void;

use ak::{Span, Utf16String};
use libjs_rust::api::Vm;
use liburl_rust::FfiOrigin;
use liburl_rust::origin::Origin;
use libweb_rust::dom::bindings as dom_bindings;
use libweb_rust::dom::node_ref::NodeRef;
use libwebcommon_rust::html::sandboxing_flag_set::SandboxingFlagSet;

use super::groups::{Group, NOTHING};
use super::prelude::*;
use super::window::{WindowPart, window_of};
use super::{is_page, response_of, to_utf8};
use crate::bindings::environment_settings_object::on_origin;
use crate::bindings::world::on_main_thread;
use crate::dom::document::CppDocument;

pub(super) const GROUP: Group = Group {
    window_parts: &[WindowPart {
        name: "restrictions",
        wire: Vec::<Restriction>::wire,
        write: |writer, _| {
            let document = window_of(writer.realm()).associated_document();
            let restrictions = restrictions_of(&document);
            if is_page(writer, &document)
                && let Some(name) = first_difference(&policies_of_loaded_page(&document), &restrictions)
            {
                writer.refuse(format!("a page whose {name} loading would not give back"));
            }
            restrictions.write(writer);
        },
        read: |loader, wire| {
            let saved = Vec::<Restriction>::read(loader, wire)?;
            after_insertion(loader, Stage::Observers, move |loader| {
                let loaded = restrictions_of(&window_of(loader.realm()).associated_document());
                first_difference(&saved, &loaded)
                    .or_else(|| first_difference(&loaded, &saved))
                    .map_or(Ok(()), |name| {
                        Err(Refusal::new(format!(
                            "the {name} of a document would not be what they were"
                        )))
                    })
            });
            Ok(())
        },
    }],
    ..NOTHING
};

/// The name of the first of all restrictions.
pub(super) const SANDBOXING_FLAGS: &str = "sandboxing flags";

#[derive(Snapshot)]
pub(super) struct Restriction {
    #[snapshot("name")]
    name: Utf16String,
    #[snapshot("values")]
    values: Vec<Utf16String>,
}

/// The name of a restriction that `others` do not have, or have with other values.
fn first_difference(restrictions: &[Restriction], others: &[Restriction]) -> Option<String> {
    let is_the_same = |restriction: &&Restriction| {
        others
            .iter()
            .any(|other| other.name == restriction.name && other.values == restriction.values)
    };
    let restriction = restrictions.iter().find(|restriction| !is_the_same(restriction))?;
    Some(to_utf8(&restriction.name))
}

/// Lends the status and the headers of the response that the document of a page came with.
fn with_response_of<R>(document_of_page: &CppDocument, f: impl FnOnce(u16, Span<'_, LentHeader<'_>>) -> R) -> R {
    let response = response_of(document_of_page).unwrap_or_default();
    let mut lines = response.lines();
    let status = lines.next().and_then(|status| status.parse().ok()).unwrap_or(200);
    let headers: Vec<_> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| LentHeader {
            name: Span::new(name.as_bytes()),
            value: Span::new(value.as_bytes()),
        })
        .collect();
    f(status, Span::new(&headers))
}

/// The policies that a page has after loading: a policy of a meta element that is gone, or that changed, is not among them.
fn policies_of_loaded_page(document: &CppDocument) -> Vec<Restriction> {
    let mut policies = Vec::new();
    with_response_of(document, |status, headers| {
        // SAFETY: The document is live, and everything is lent for the call.
        unsafe {
            web_page_snapshot_policies_of_loaded_page(
                document.as_ptr(),
                status,
                headers,
                (&raw mut policies).cast(),
                append,
            );
        }
    });
    policies
}

/// What a frame is restricted by that the frame which loading makes in its place would not be, or the other way round.
pub(super) fn what_a_new_frame_has_otherwise(
    document: &CppDocument,
    frame: Option<NodeRef>,
    document_around_it: &CppDocument,
    document_of_page: &CppDocument,
) -> Option<String> {
    let mut of_new_frame = Vec::new();
    // SAFETY: The documents are live, and everything is lent for the call.
    with_response_of(document_of_page, |status, headers| unsafe {
        web_page_snapshot_restrictions_of_new_frame(
            document.as_ptr(),
            frame
                .map_or(core::ptr::null(), |frame| core::ptr::from_ref(frame.cell()))
                .cast(),
            document_around_it.as_ptr(),
            document_of_page.as_ptr(),
            status,
            headers,
            (&raw mut of_new_frame).cast(),
            append,
        );
    });
    first_difference(&of_new_frame, &restrictions_of(document))
}

/// What a document has otherwise than the browser process created it with. Its own meta elements may have added to that.
pub(super) fn what_is_not_as_created(document: &CppDocument, in_the_browser_process: &[Restriction]) -> Option<String> {
    first_difference(in_the_browser_process, &restrictions_of(document))
}

/// The origin that the browser process has for the window with that number in the file. None if that is an opaque one.
pub(super) fn origin_of_restricted_frame(window_number: u32) -> Option<Origin> {
    let mut origin: Option<Origin> = None;
    // SAFETY: on_origin takes the origin, which is lent for the call.
    unsafe {
        web_page_snapshot_origin_of_restricted_frame(window_number, (&raw mut origin).cast(), on_origin);
    }
    origin
}

/// Gives the first document of a frame what the browser process has for the window with that number in the file. False if it
/// has nothing for it, or if the document has another origin.
pub(super) fn restrict_document_of_frame(vm: &Vm, document: &CppDocument, window_number: u32) -> bool {
    unsafe extern "C" fn append_origin(origins: *mut c_void, origin: *const FfiOrigin) {
        // SAFETY: These are the ancestor origins below, and the origin is lent for the call.
        unsafe { (*origins.cast::<Vec<Origin>>()).push((*origin).to_origin()) };
    }

    let mut sandboxing_flags = SandboxingFlagSet::default();
    let mut ancestor_origins = Vec::<Origin>::new();
    // SAFETY: The document is live, and append_origin takes the ancestor origins.
    let is_restricted = unsafe {
        web_page_snapshot_restrict_document_of_frame(
            document.as_ptr(),
            window_number,
            &mut sandboxing_flags,
            (&raw mut ancestor_origins).cast(),
            append_origin,
        )
    };
    if is_restricted {
        let cx = on_main_thread(vm);
        dom_bindings::set_document_active_sandboxing_flag_set(cx, document.cell(), sandboxing_flags);
        dom_bindings::set_document_internal_ancestor_origin_objects_list(cx, document.cell(), ancestor_origins);
        document.set_ancestor_origins_list(document.ancestor_origins_list_creation_steps(vm));
    }
    is_restricted
}

#[repr(C)]
struct LentHeader<'a> {
    name: Span<'a, u8>,
    value: Span<'a, u8>,
}

#[repr(C)]
struct LentRestriction<'a> {
    name: Span<'a, u8>,
    values: Span<'a, Span<'a, u8>>,
}

type OnRestriction = unsafe extern "C" fn(*mut c_void, LentRestriction<'_>);

/// HTML::DocumentRestrictions.
#[repr(C)]
pub(super) struct OpaqueRestrictions {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn web_page_snapshot_origin_of_restricted_frame(
        window_number: u32,
        origin: *mut c_void,
        on_origin: unsafe extern "C" fn(*mut c_void, *const FfiOrigin),
    );
    fn web_page_snapshot_restrict_document_of_frame(
        document: *mut c_void,
        window_number: u32,
        sandboxing_flags: &mut SandboxingFlagSet,
        ancestor_origins: *mut c_void,
        on_ancestor_origin: unsafe extern "C" fn(*mut c_void, *const FfiOrigin),
    ) -> bool;
    fn web_page_snapshot_restrictions_in_the_browser_process(
        restrictions: &OpaqueRestrictions,
        document: *mut c_void,
        context: *mut c_void,
        on_restriction: OnRestriction,
    );
    fn web_page_snapshot_policies_of_loaded_page(
        document: *mut c_void,
        status: u16,
        headers: Span<'_, LentHeader<'_>>,
        context: *mut c_void,
        on_restriction: OnRestriction,
    );
    fn web_page_snapshot_restrictions(document: *mut c_void, context: *mut c_void, on_restriction: OnRestriction);
    fn web_page_snapshot_restrictions_of_new_frame(
        document_of_frame: *mut c_void,
        container: *const c_void,
        document_around_it: *mut c_void,
        document_of_page: *mut c_void,
        status: u16,
        headers: Span<'_, LentHeader<'_>>,
        context: *mut c_void,
        on_restriction: OnRestriction,
    );
}

unsafe extern "C" fn append(restrictions: *mut c_void, restriction: LentRestriction<'_>) {
    let to_string = |bytes: Span<'_, u8>| Utf16String::from_utf8(&String::from_utf8_lossy(bytes.as_slice()));
    // SAFETY: The context is the list that the callers here lend.
    let restrictions = unsafe { &mut *restrictions.cast::<Vec<Restriction>>() };
    restrictions.push(Restriction {
        name: to_string(restriction.name),
        values: restriction.values.as_slice().iter().copied().map(to_string).collect(),
    });
}

/// # Safety
///
/// The document must be a live one.
pub(super) unsafe fn restrictions_in_the_browser_process(
    of_document: &OpaqueRestrictions,
    document: *mut c_void,
) -> Vec<Restriction> {
    let mut restrictions = Vec::new();
    // SAFETY: Guaranteed by the caller, and the list is lent for the call.
    unsafe {
        web_page_snapshot_restrictions_in_the_browser_process(
            of_document,
            document,
            (&raw mut restrictions).cast(),
            append,
        );
    };
    restrictions
}

fn restrictions_of(document: &CppDocument) -> Vec<Restriction> {
    let mut restrictions = Vec::new();
    // SAFETY: The document is live, and the list is lent for the call.
    unsafe { web_page_snapshot_restrictions(document.as_ptr(), (&raw mut restrictions).cast(), append) };
    restrictions
}
