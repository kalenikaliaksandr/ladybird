/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The scroll offsets that the boxes of a page loaded from a file had when it was saved.
//!
//! Such a box can be too short for its offset until what the page fetches again is there. So its scrollable overflow area
//! includes what it showed for as long as something is loading that can change the layout.

use core::ffi::c_void;
use core::ptr::NonNull;

use super::cssom_view::element_scroll_offset;
use super::document::request_rendering_update;
use super::document_load_event_delayer::anything_is_delaying_the_load_event;
use super::entry_node::EntryNode;
use super::node::NodeCell;
use super::node_ref::NodeRef;
use super::pseudo_element::has_scrolled_pseudo_element;
use super::tree::shadow_including_inclusive_descendants;
use crate::css::css_pixels::CssPixelPoint;
use crate::css::style::scope_sheets::layout_node_arena_host;
use crate::layout::layout_changes;
use crate::render_state::DocumentHost;

unsafe extern "C" {
    /// A timer, started already, that calls `steps` with `cell`, which it keeps alive.
    fn web_platform_timer_create_single_shot(
        milliseconds: u64,
        cell: *mut c_void,
        steps: unsafe extern "C" fn(*mut c_void),
    ) -> NonNull<c_void>;
}

/// How long something that never answers can keep the offsets in range. Proxies commonly wait this long for a server
/// before they answer in its place, so what is still to come after it most likely never comes.
const LONGEST_TIME_IN_RANGE_IN_MILLISECONDS: u64 = 60_000;

/// Keeps `offset` in the scroll range of `scrolled`, the document for its viewport or an element in it.
pub(super) fn keep_in_range_while_loading(document: NodeRef, scrolled: NodeRef, offset: CssPixelPoint) {
    if offset.is_zero() {
        return;
    }
    if let Some(host) = layout_node_arena_host(document, true) {
        host.keeps_saved_scroll_offsets_in_range().set(true);
        let_go_in_the_end(document);
        if scrolled == document {
            layout_changes::keep_saved_scroll_offset_in_range(host, None, offset);
        } else {
            scrolled_element_has_style_node(scrolled, offset);
        }
    }
}

fn let_go_in_the_end(document: NodeRef) {
    unsafe extern "C" fn let_go_although_something_is_loading(document: *mut c_void) {
        // SAFETY: The timer keeps the document alive.
        let document = unsafe { NodeRef::from_cell_unchecked(NonNull::new_unchecked(document.cast())) };
        if let Some(host) = host_that_keeps_offsets(document) {
            let_go(host);
            request_rendering_update(document);
        }
    }

    let timer = document.document_core().longest_time_of_saved_scroll_offsets();
    if !timer.is_set() {
        // SAFETY: The document is live, and its member keeps the timer alive.
        timer.set(unsafe {
            web_platform_timer_create_single_shot(
                LONGEST_TIME_IN_RANGE_IN_MILLISECONDS,
                core::ptr::from_ref::<NodeCell>(document.cell()).cast_mut().cast(),
                let_go_although_something_is_loading,
            )
        });
    }
}

fn let_go(host: &DocumentHost) {
    host.keeps_saved_scroll_offsets_in_range().set(false);
    layout_changes::let_go_of_saved_scroll_offsets(host);
}

/// NB: The layout knows an element by its style node, which the element of a loaded page gets after its offset.
pub(super) fn scrolled_element_has_style_node(element: NodeRef, offset: CssPixelPoint) {
    if let Some(style_node) = element.style_node_id()
        && let Some(host) = host_that_keeps_offsets(element.document())
    {
        layout_changes::keep_saved_scroll_offset_in_range(host, Some(style_node), offset);
    }
}

fn host_that_keeps_offsets(document: NodeRef) -> Option<&'static DocumentHost> {
    layout_node_arena_host(document, false).filter(|host| host.keeps_saved_scroll_offsets_in_range().get())
}

/// Lets go of the offsets once nothing is loading anymore, and answers whether that leaves something to lay out.
///
/// NB: A layout requests the fonts and some of the images that it needs, so only what follows one can ask.
pub(super) fn let_go_once_loaded(document: NodeRef) -> bool {
    let Some(host) = host_that_keeps_offsets(document) else {
        return false;
    };
    if host.is_loading_fonts().get() || anything_is_delaying_the_load_event(document) {
        return false;
    }
    document
        .document_core()
        .longest_time_of_saved_scroll_offsets()
        .stop_and_clear();
    let_go(host);
    true
}

fn something_has_loaded(document: NodeRef) {
    if host_that_keeps_offsets(document).is_some() {
        request_rendering_update(document);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_dom_document_keeps_saved_scroll_offsets_in_range(document: EntryNode<'_>) -> bool {
    host_that_keeps_offsets(document.enter().1).is_some()
}

/// Hears of everything that can end the delay of the load event of the document, also in its frames.
#[unsafe(no_mangle)]
pub extern "C" fn rust_dom_document_something_has_loaded(document: EntryNode<'_>) {
    something_has_loaded(document.enter().1);
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_dom_document_has_scrolled_element(document: EntryNode<'_>) -> bool {
    shadow_including_inclusive_descendants(document.enter().1)
        .filter(|node| node.is_element())
        .any(|element| !element_scroll_offset(element).is_zero() || has_scrolled_pseudo_element(element))
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_dom_document_set_is_loading_fonts(document: EntryNode<'_>, is_loading_fonts: bool) {
    let (_, document) = document.enter();
    if let Some(host) = layout_node_arena_host(document, false) {
        host.is_loading_fonts().set(is_loading_fonts);
        something_has_loaded(document);
    }
}
