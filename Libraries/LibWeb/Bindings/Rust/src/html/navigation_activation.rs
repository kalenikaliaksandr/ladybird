/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! NavigationActivation, https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigationactivation

use core::cell::Cell;

use ak::Utf16String;
use libjs_rust::api::{RecordedCell, Trace, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::BrandedCallContext;
use crate::html::navigation_history_entry::NavigationHistoryEntry;
use crate::html::navigation_type::NavigationType;
use crate::snapshot::fields::SavedUrl;
use crate::snapshot::prelude::*;

/// A NavigationActivation in a page snapshot.
#[derive(Snapshot)]
pub(crate) struct SavedActivation {
    #[snapshot("navigationType")]
    pub(super) navigation_type: NavigationType,
    #[snapshot("entry")]
    pub(super) entry: SavedEntryOfActivation,
    #[snapshot("from")]
    pub(super) from: Option<SavedEntryOfActivation>,
}

#[derive(Snapshot)]
pub(crate) struct SavedEntryOfActivation {
    /// None for an entry that another one replaced.
    #[snapshot("index")]
    pub(super) index: Option<u32>,
    #[snapshot("key")]
    pub(super) key: Utf16String,
    #[snapshot("id")]
    pub(super) id: Utf16String,
    #[snapshot("url")]
    pub(super) url: SavedUrl,
    #[snapshot("sameDocument")]
    pub(super) is_of_same_document: bool,
    #[snapshot("hides its url")]
    pub(super) hides_url: bool,
    /// What StructuredSerializeForStorage made of it.
    #[snapshot("getState()")]
    pub(super) state: Vec<u8>,
}

// https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigationactivation
#[derive(Trace)]
pub(crate) struct NavigationActivation {
    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#nav-activation-old-entry
    from: RecordedCell<Option<Ref<NavigationHistoryEntry>>>,
    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#nav-activation-new-entry
    entry: RecordedCell<Ref<NavigationHistoryEntry>>,
    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#nav-activation-navigation-type
    #[gc(untraced = "an enum holds no cells")]
    navigation_type: Cell<NavigationType>,
}

impl Wrappable for NavigationActivation {}

impl NavigationActivation {
    pub(crate) fn create(
        vm: &Vm,
        from: Option<Ref<NavigationHistoryEntry>>,
        entry: Ref<NavigationHistoryEntry>,
        navigation_type: NavigationType,
    ) -> Ref<Self> {
        allocate(vm, |_| Self {
            from: RecordedCell::new(from),
            entry: RecordedCell::new(entry),
            navigation_type: Cell::new(navigation_type),
        })
    }

    pub(crate) fn set(
        &self,
        from: Option<Ref<NavigationHistoryEntry>>,
        entry: Ref<NavigationHistoryEntry>,
        navigation_type: NavigationType,
    ) {
        self.from.set(from);
        self.entry.set(entry);
        self.navigation_type.set(navigation_type);
    }

    pub(super) fn parts(
        &self,
    ) -> (
        Option<Ref<NavigationHistoryEntry>>,
        Ref<NavigationHistoryEntry>,
        NavigationType,
    ) {
        (self.from.get(), self.entry.get(), self.navigation_type.get())
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-navigationactivation-from
    pub(crate) fn from(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<Ref<NavigationHistoryEntry>>> {
        // The from getter steps are to return this's old entry.
        Ok(self.from.get())
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-navigationactivation-entry
    pub(crate) fn entry(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Ref<NavigationHistoryEntry>> {
        // The entry getter steps are to return this's new entry.
        Ok(self.entry.get())
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-navigationactivation-navigationtype
    pub(crate) fn navigation_type(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<NavigationType> {
        // The navigationType getter steps are to return this's navigation type.
        Ok(self.navigation_type.get())
    }
}
