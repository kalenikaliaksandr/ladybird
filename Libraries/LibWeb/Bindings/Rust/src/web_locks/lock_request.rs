/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::cell::Cell;

use ak::Utf16String;
use libjs_rust::api::{EmbedderCell, EmbedderClass, EmbedderValue, Gc, Realm, Trace, Vm};

use crate::bindings::callback::PromiseCallbackFunction;
use crate::bindings::environment_settings_object::CppEnvironmentSettingsObject;
use crate::bindings::interface::Ref;
use crate::bindings::world::StoredPromise;
use crate::dom::abort_signal::AbortSignal;
use crate::web_locks::abstract_operations::queue_web_locks_task;
use crate::web_locks::agent::{self, EntryId};
use crate::web_locks::lock_manager::LockMode;

// https://w3c.github.io/web-locks/#lock-request
// NB: The lock table has the request's agent, clientId, manager, name and mode as well, under its id.
#[derive(Trace)]
pub(crate) struct LockRequest {
    #[gc(untraced)]
    pub(crate) id: EntryId,
    #[gc(untraced)]
    pub(crate) client_id: Utf16String,
    pub(crate) environment: CppEnvironmentSettingsObject,
    /// The realm of the LockManager object that the request came from, which the objects for the request are made in.
    pub(crate) realm: Gc<Realm>,
    #[gc(untraced)]
    pub(crate) name: Utf16String,
    #[gc(untraced)]
    pub(crate) mode: LockMode,
    pub(crate) callback: PromiseCallbackFunction,
    pub(crate) promise: StoredPromise,
    pub(crate) signal: Option<Ref<AbortSignal>>,
    pub(crate) abort_algorithm_id: Cell<Option<u64>>,
}

pub(crate) static LOCK_REQUEST_CLASS: EmbedderClass<LockRequest> = EmbedderClass::new("LockRequest");

impl EmbedderValue for LockRequest {
    const CLASS: &'static EmbedderClass<Self> = &LOCK_REQUEST_CLASS;
}

pub(crate) type LockRequestRef = Gc<EmbedderCell<LockRequest>>;

impl LockRequest {
    // https://w3c.github.io/web-locks/#signal-to-abort-the-request
    pub(crate) fn signal_to_abort_request(this: LockRequestRef, vm: &Vm, signal: &AbortSignal) {
        // 1. Enqueue the steps to abort the request request to the lock task queue.
        queue_web_locks_task(vm, this.realm, this, |vm, request| {
            agent::abort_request(vm, request);
        });

        // 2. Reject request’s promise with signal’s abort reason.
        this.promise.reject(vm, signal.reason());
    }
}
