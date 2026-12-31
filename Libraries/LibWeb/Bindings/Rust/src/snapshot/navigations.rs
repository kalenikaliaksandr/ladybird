/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The navigations of a page that is about to be saved. The process of the page does not hear of all of them: the browser
//! process does the traversals, and the navigations of frames whose documents other processes have.

use std::collections::{HashMap, HashSet};

use ak::Utf16String;
use core::ffi::c_void;
use core::ptr::NonNull;
use libwebcommon_rust::html::cross_process_id::CrossProcessId;

use super::Obstacle;
use super::restrictions::{self, OpaqueRestrictions, Restriction};
use crate::dom::document::CppDocument;

unsafe extern "C" {
    fn web_page_snapshot_ask_for_navigations(
        document: *mut c_void,
        came_after_unhandled_messages: &mut bool,
        has_pending_history_steps: &mut bool,
        context: *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, &CrossProcessId, bool, bool, &Utf16String),
        on_restrictions: unsafe extern "C" fn(*mut c_void, &CrossProcessId, *mut c_void, &OpaqueRestrictions),
    ) -> bool;
}

pub(super) const IS_UNDER_WAY: &str = "a navigation to another document that is under way";
const MESSAGES_ARE_STILL_TO_COME: &str = "messages of the browser process that are still to come";
const TRAVERSAL_IS_UNDER_WAY: &str = "a step through the history of the page that is under way";

/// What the browser process says of the navigables of a page.
#[derive(Default)]
pub(super) struct Navigations {
    navigating: HashSet<(u64, u64)>,
    with_documents_requested_by_post: HashSet<(u64, u64)>,
    navigation_api_ids_of_active_entries: HashMap<(u64, u64), Utf16String>,
    /// Of the documents of frames that this process has.
    restrictions: HashMap<(u64, u64), Vec<Restriction>>,
}

impl Navigations {
    /// Asks once for all frames, while the page stands still. What has to be over before the page can be saved is an error.
    pub(super) fn of_page(document: &CppDocument) -> Result<Self, Obstacle> {
        unsafe extern "C" fn add(
            context: *mut c_void,
            id: &CrossProcessId,
            is_navigating: bool,
            was_post: bool,
            navigation_api_id: &Utf16String,
        ) {
            // SAFETY: The context is the state below.
            let navigations = unsafe { &mut *context.cast::<Navigations>() };
            if is_navigating {
                navigations.navigating.insert(key(*id));
            }
            if was_post {
                navigations.with_documents_requested_by_post.insert(key(*id));
            }
            navigations
                .navigation_api_ids_of_active_entries
                .insert(key(*id), navigation_api_id.clone());
        }

        unsafe extern "C" fn add_restrictions(
            context: *mut c_void,
            id: &CrossProcessId,
            document: *mut c_void,
            restrictions: &OpaqueRestrictions,
        ) {
            // SAFETY: The context is the state below, and the document is live.
            let (navigations, restrictions) = unsafe {
                let restrictions = restrictions::restrictions_in_the_browser_process(restrictions, document);
                (&mut *context.cast::<Navigations>(), restrictions)
            };
            navigations.restrictions.insert(key(*id), restrictions);
        }

        let mut navigations = Self::default();
        let mut came_after_unhandled_messages = false;
        let mut has_pending_history_steps = false;
        let context = NonNull::from(&mut navigations).cast().as_ptr();
        // SAFETY: The document is live, and the callback runs only during the call.
        let is_answered = unsafe {
            web_page_snapshot_ask_for_navigations(
                document.as_ptr(),
                &mut came_after_unhandled_messages,
                &mut has_pending_history_steps,
                context,
                add,
                add_restrictions,
            )
        };
        if !is_answered {
            Err(Obstacle::that_passes(
                "the browser process does not say in time whether the page navigates",
            ))
        } else if came_after_unhandled_messages {
            Err(Obstacle::that_passes(MESSAGES_ARE_STILL_TO_COME))
        } else if has_pending_history_steps {
            Err(Obstacle::that_passes(TRAVERSAL_IS_UNDER_WAY))
        } else {
            Ok(navigations)
        }
    }

    pub(super) fn is_navigating(&self, navigable: CrossProcessId) -> bool {
        self.navigating.contains(&key(navigable))
    }

    /// Whether a GET of its URL gives another document than the one that the navigable shows.
    pub(super) fn has_document_requested_by_post(&self, navigable: CrossProcessId) -> bool {
        self.with_documents_requested_by_post.contains(&key(navigable))
    }

    /// Whether the browser process will find what it keeps of the session history entry of a frame by the ID in the file.
    pub(super) fn has_active_entry(&self, navigable: CrossProcessId, navigation_api_id: &Utf16String) -> bool {
        self.navigation_api_ids_of_active_entries.get(&key(navigable)) == Some(navigation_api_id)
    }

    /// What the document that the navigable shows in this process was created with, and what the meta elements that it
    /// has now add to that. None for the page itself.
    pub(super) fn restrictions_of(&self, navigable: CrossProcessId) -> Option<&[Restriction]> {
        self.restrictions.get(&key(navigable)).map(Vec::as_slice)
    }
}

fn key(id: CrossProcessId) -> (u64, u64) {
    (id.namespace_id, id.local_id)
}
