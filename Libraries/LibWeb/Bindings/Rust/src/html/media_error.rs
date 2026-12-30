/*
 * Copyright (c) 2023, Tim Flynn <trflynn89@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! https://html.spec.whatwg.org/multipage/media.html#mediaerror

use ak::Utf16String;
use libjs_rust::api::{Trace, Vm};
use libweb_rust::dom::bindings::InterfaceObjectRef;

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable, allocate, interface_cell, interface_object_ref};
use crate::bindings::world::BrandedCallContext;
use crate::snapshot::prelude::*;

#[derive(Trace)]
pub(crate) struct MediaError {
    pub(crate) code: u16,
    pub(crate) message: Utf16String,
}

impl Wrappable for MediaError {}

impl MediaError {
    // https://html.spec.whatwg.org/multipage/media.html#dom-mediaerror-code
    pub(crate) fn code(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u16> {
        Ok(self.code)
    }

    // https://html.spec.whatwg.org/multipage/media.html#dom-mediaerror-message
    pub(crate) fn message(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        Ok(self.message.clone())
    }
}

pub(super) fn create_media_error(code: u8, message: &Utf16String) -> InterfaceObjectRef {
    let code = code.into();
    let message = message.clone();
    interface_object_ref(allocate(Vm::of_this_thread(), |_| MediaError { code, message }))
}

pub(super) fn media_error_message(media_error: InterfaceObjectRef) -> Utf16String {
    interface_cell(&media_error)
        .implementation::<MediaError>()
        .message
        .clone()
}

/// https://html.spec.whatwg.org/multipage/media.html#mediaerror
#[derive(Snapshot)]
pub(crate) struct SavedMediaError {
    #[snapshot("code")]
    code: u16,
    #[snapshot("message")]
    message: Utf16String,
}

impl SavedInterface for MediaError {
    type Saved = SavedMediaError;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self { code, message } = self;
        SavedMediaError {
            code: *code,
            message: message.clone(),
        }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            code: saved.code,
            message: saved.message,
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: The media element has its error.
        Ok(())
    }
}
