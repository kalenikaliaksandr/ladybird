/*
 * Copyright (c) 2023, Andrew Kaster <akaster@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! NavigationHistoryEntry, https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigationhistoryentry

use core::ffi::c_void;
use core::ptr::NonNull;
use std::rc::Rc;

use ak::Utf16String;
use libjs_rust::api::{Trace, Vm};
use liburl_rust::url::ExcludeFragment;
use libweb_rust::dom::node_directory::unique_id_of;
use libweb_rust::html::directive_state::DirectiveState;
use libweb_rust::html::document_state::DocumentState;
use libweb_rust::html::session_history_entry::SessionHistoryEntry;
use libwebcommon_rust::referrer_policy::ReferrerPolicy;

use crate::bindings::WebIdlResult;
use crate::bindings::conversions::UsvString;
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::global_object::CppWindow;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::{self, BrandedCallContext, ToWorldValue, on_main_thread};
use crate::html::navigation_activation::SavedEntryOfActivation;
use crate::html::structured_serialize::structured_deserialize_for_storage;
use crate::snapshot::fields::SavedUrl;

fn hides_url_from_other_documents(request_referrer_policy: ReferrerPolicy) -> bool {
    matches!(
        request_referrer_policy,
        ReferrerPolicy::NoReferrer | ReferrerPolicy::Origin
    )
}

// https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigationhistoryentry
#[derive(Trace)]
pub(crate) struct NavigationHistoryEntry {
    event_target: CppEventTarget,
    window: CppWindow,

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#nhe-she
    #[gc(untraced = "a session history entry holds no cells")]
    session_history_entry: Rc<SessionHistoryEntry>,
}

impl Wrappable for NavigationHistoryEntry {
    fn created(this: Ref<Self>, _: &Vm) {
        this.event_target.set_owner(this);
    }

    fn cpp_parent(&self) -> Option<NonNull<c_void>> {
        self.event_target.as_cpp_parent()
    }
}

impl NavigationHistoryEntry {
    /// A new NavigationHistoryEntry in the relevant realm of the Window, whose session history entry is the entry.
    pub(crate) fn create(vm: &Vm, window: &CppWindow, session_history_entry: Rc<SessionHistoryEntry>) -> Ref<Self> {
        allocate(vm, |_| Self {
            event_target: CppEventTarget::new(),
            window: window.clone(),
            session_history_entry,
        })
    }

    pub(super) fn to_save(&self, vm: &Vm) -> SavedEntryOfActivation {
        let entry = &self.session_history_entry;
        let document_state = entry.document_state().expect("the entry has a document state");
        SavedEntryOfActivation {
            index: u32::try_from(self.index_of(vm)).ok(),
            key: entry.navigation_api_key(),
            id: entry.navigation_api_id(),
            url: SavedUrl((*entry.url()).clone()),
            is_of_same_document: entry.document_id()
                == Some(unique_id_of(
                    on_main_thread(vm),
                    self.window.associated_document().cell(),
                )),
            hides_url: hides_url_from_other_documents(document_state.request_referrer_policy()),
            state: entry.navigation_api_state().to_vec(),
        }
    }

    /// An entry of a loaded page that is no longer in the list of its Navigation, as another one replaced it.
    pub(super) fn restore_replaced(vm: &Vm, window: &CppWindow, saved: SavedEntryOfActivation) -> Ref<Self> {
        let document = window.associated_document();
        // NB: A document that its frame has left has no navigable. Its entries tell script nothing.
        let document_state_of_document = document
            .navigable()
            .and_then(|navigable| navigable.active_session_history_entry())
            .and_then(|entry| entry.document_state())
            .filter(|_| saved.is_of_same_document);
        let entry = SessionHistoryEntry::create(DirectiveState::create(None, None));
        entry.set_url(saved.url.0);
        entry.set_navigation_api_key(saved.key);
        entry.set_navigation_api_id(saved.id);
        entry.set_navigation_api_state(saved.state);
        entry.set_document_state(Some(document_state_of_document.unwrap_or_else(|| {
            let document_state = DocumentState::create(document.page().client().allocate_cross_process_id());
            if saved.hides_url {
                document_state.set_request_referrer_policy(ReferrerPolicy::NoReferrer);
            }
            document_state
        })));
        Self::create(vm, window, entry)
    }

    pub(crate) fn event_target(&self) -> &CppEventTarget {
        &self.event_target
    }

    pub(crate) fn session_history_entry(&self) -> &Rc<SessionHistoryEntry> {
        &self.session_history_entry
    }

    fn associated_document_is_fully_active(&self) -> bool {
        self.window.associated_document().is_fully_active()
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-navigationhistoryentry-url
    pub(crate) fn url(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<Option<UsvString>> {
        // The url getter steps are:
        // 1. Let document be this's relevant global object's associated Document.
        let document = self.window.associated_document();

        // 2. If document is not fully active, then return the empty string.
        if !document.is_fully_active() {
            return Ok(Some(UsvString::from_ascii(b"")));
        }

        // 3. Let she be this's session history entry.
        let she = &self.session_history_entry;

        // 4. If she's document does not equal document, and she's document state's request referrer policy
        //    is "no-referrer" or "origin", then return null.
        let document_state = she.document_state().expect("the entry has a document state");
        if she.document_id() != Some(unique_id_of(on_main_thread(cx.vm()), document.cell()))
            && hides_url_from_other_documents(document_state.request_referrer_policy())
        {
            return Ok(None);
        }

        // 5. Return she's URL, serialized.
        Ok(Some(UsvString::from_utf8(she.url().serialize(ExcludeFragment::No))))
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#concept-navigationhistoryentry-key
    pub(crate) fn key_of(&self) -> Utf16String {
        // The key of a NavigationHistoryEntry nhe is given by the return value of the following algorithm:
        // 1. If nhe's relevant global object's associated Document is not fully active, then return the empty string.
        if !self.associated_document_is_fully_active() {
            return Utf16String::default();
        }

        // 2. Return nhe's session history entry's navigation API key.
        self.session_history_entry.navigation_api_key()
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#concept-navigationhistoryentry-id
    pub(crate) fn id_of(&self) -> Utf16String {
        // The ID of a NavigationHistoryEntry nhe is given by the return value of the following algorithm:
        // 1. If nhe's relevant global object's associated Document is not fully active, then return the empty string.
        if !self.associated_document_is_fully_active() {
            return Utf16String::default();
        }

        // 2. Return nhe's session history entry's navigation API ID.
        self.session_history_entry.navigation_api_id()
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#concept-navigationhistoryentry-index
    pub(crate) fn index_of(&self, vm: &Vm) -> i64 {
        // The index of a NavigationHistoryEntry nhe is given by the return value of the following algorithm:
        // 1. If nhe's relevant global object's associated Document is not fully active, then return −1.
        if !self.associated_document_is_fully_active() {
            return -1;
        }

        // 2. Return the result of getting the navigation API entry index of this's session history entry
        // within this's relevant global object's navigation API.
        crate::html::navigation::navigation_of_window(vm, &self.window)
            .get_the_navigation_api_entry_index(&self.session_history_entry)
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-navigationhistoryentry-key
    pub(crate) fn key(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        Ok(self.key_of())
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-navigationhistoryentry-id
    pub(crate) fn id(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        Ok(self.id_of())
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-navigationhistoryentry-index
    pub(crate) fn index(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<i64> {
        Ok(self.index_of(cx.vm()))
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-navigationhistoryentry-samedocument
    pub(crate) fn same_document(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<bool> {
        // The sameDocument getter steps are:
        // 1. Let document be this's relevant global object's associated Document.
        let document = self.window.associated_document();

        // 2. If document is not fully active, then return false.
        if !document.is_fully_active() {
            return Ok(false);
        }

        // 3. Return true if this's session history entry's document equals document, and false otherwise.
        Ok(self.session_history_entry.document_id() == Some(unique_id_of(on_main_thread(cx.vm()), document.cell())))
    }

    // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-navigationhistoryentry-getstate
    pub(crate) fn get_state<'w>(&self, cx: &mut BrandedCallContext<'w>) -> WebIdlResult<world::Value<'w>> {
        // 1. If this's relevant global object's associated Document is not fully active, then return undefined.
        if !self.associated_document_is_fully_active() {
            return Ok(world::Value::UNDEFINED);
        }

        // 2. Return StructuredDeserialize(this's session history entry's navigation API state). Rethrow any exceptions.
        Ok(
            structured_deserialize_for_storage(cx, &self.session_history_entry.navigation_api_state())?
                .to_world_value(cx),
        )
    }
}
