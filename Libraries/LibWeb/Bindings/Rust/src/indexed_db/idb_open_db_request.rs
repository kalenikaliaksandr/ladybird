/*
 * Copyright (c) 2024, Shannon Booth <shannon@serenityos.org>
 * Copyright (c) 2024, Jamie Mansfield <jmansfield@cadixdev.org>
 * Copyright (c) 2024-2025, stelar7 <dudedbz@gmail.com>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! IDBOpenDBRequest, https://w3c.github.io/IndexedDB/#idbopendbrequest

use core::ffi::c_void;
use core::ptr::NonNull;

use libjs_rust::api::{Trace, Vm};

use crate::bindings::event_target::CppEventTarget;
use crate::bindings::interface::{Ref, Wrappable, allocate, inherits};
use crate::indexed_db::idb_request::{IDBRequest, IDBRequestSource, SavedIDBRequest};
use crate::snapshot::prelude::*;

// https://w3c.github.io/IndexedDB/#idbopendbrequest
#[derive(Trace)]
#[repr(C)]
pub(crate) struct IDBOpenDBRequest {
    request: IDBRequest,
}

inherits!(IDBOpenDBRequest, IDBRequest, request);

impl Wrappable for IDBOpenDBRequest {
    fn created(this: Ref<Self>, _: &Vm) {
        this.request.event_target().set_owner(this);
    }

    fn cpp_parent(&self) -> Option<NonNull<c_void>> {
        self.request.cpp_parent()
    }

    fn get_the_parent(&self) -> Option<CppEventTarget> {
        // https://w3c.github.io/IndexedDB/#open-requests
        // An open request’s get the parent algorithm returns null.
        None
    }
}

impl IDBOpenDBRequest {
    // NOTE: The source of an open request is always null.
    pub(crate) fn create(vm: &Vm) -> Ref<IDBOpenDBRequest> {
        allocate(vm, |_| IDBOpenDBRequest {
            request: IDBRequest::new(IDBRequestSource::Empty),
        })
    }
}

impl SavedInterface for IDBOpenDBRequest {
    type Saved = SavedIDBRequest;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        let Self { request } = self;
        request.to_saved(writer)
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            request: IDBRequest::from_saved(saved, loader)?,
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: What it is of refers to it.
        Ok(())
    }
}
