/*
 * Copyright (c) 2023, Luke Wilde <lukew@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! XMLHttpRequestUpload, https://xhr.spec.whatwg.org/#xmlhttprequestupload

use core::ffi::c_void;
use core::ptr::NonNull;

use libjs_rust::api::{Trace, Vm};

use super::xml_http_request_event_target::XMLHttpRequestEventTarget;
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::interface::{Ref, Wrappable, allocate, inherits};
use crate::snapshot::prelude::*;

// https://xhr.spec.whatwg.org/#xmlhttprequestupload
#[derive(Trace)]
#[repr(C)]
pub(crate) struct XMLHttpRequestUpload {
    target: XMLHttpRequestEventTarget,
}

inherits!(XMLHttpRequestUpload, XMLHttpRequestEventTarget, target);

impl Wrappable for XMLHttpRequestUpload {
    fn created(this: Ref<Self>, _: &Vm) {
        this.event_target().set_owner(this);
    }

    fn cpp_parent(&self) -> Option<NonNull<c_void>> {
        self.target.cpp_parent()
    }
}

impl XMLHttpRequestUpload {
    pub(crate) fn create(vm: &Vm) -> Ref<Self> {
        allocate(vm, |_| Self {
            target: XMLHttpRequestEventTarget::new(),
        })
    }

    pub(crate) fn event_target(&self) -> &CppEventTarget {
        self.target.event_target()
    }
}

/// https://xhr.spec.whatwg.org/#xmlhttprequestupload
#[derive(Snapshot)]
pub(crate) struct SavedXMLHttpRequestUpload {
    #[snapshot("event target")]
    event_target: CppEventTarget,
}

impl SavedInterface for XMLHttpRequestUpload {
    type Saved = SavedXMLHttpRequestUpload;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self { target } = self;
        SavedXMLHttpRequestUpload {
            event_target: target.event_target().clone(),
        }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            target: XMLHttpRequestEventTarget::of_snapshot(saved.event_target),
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: Its XMLHttpRequest refers to it.
        Ok(())
    }
}
