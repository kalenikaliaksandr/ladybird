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
use crate::snapshot::prelude::*;
use crate::web_locks::abstract_operations::queue_web_locks_task;
use crate::web_locks::agent::{self, EntryId};
use crate::web_locks::lock_manager::LockMode;

// https://w3c.github.io/web-locks/#lock-request
// NB: The lock table has the request's agent, clientId, manager, name and mode as well, under its id.
#[derive(Trace, Snapshot)]
pub(crate) struct LockRequest {
    #[gc(untraced)]
    #[snapshot(made_again = "the process numbers its requests", init = agent::next_entry_id())]
    pub(crate) id: EntryId,
    #[snapshot("client")]
    pub(crate) environment: CppEnvironmentSettingsObject,
    /// The realm of the LockManager object that the request came from, which the objects for the request are made in.
    #[snapshot("realm")]
    pub(crate) realm: Gc<Realm>,
    #[gc(untraced)]
    #[snapshot("name")]
    pub(crate) name: Utf16String,
    #[gc(untraced)]
    #[snapshot("mode")]
    pub(crate) mode: LockMode,
    /// Whether the lock table answers the request at once, as one with ifAvailable or steal: it never waits in a queue.
    #[snapshot(made_again = "a page with such a request is refused", init = false)]
    pub(crate) is_answered_at_once: bool,
    #[snapshot("callback")]
    pub(crate) callback: PromiseCallbackFunction,
    #[snapshot("promise")]
    pub(crate) promise: StoredPromise,
    #[snapshot("signal")]
    pub(crate) signal: Option<Ref<AbortSignal>>,
    #[snapshot(made_again = "from the abort algorithms of the signal, once the request is made again")]
    pub(crate) abort_algorithm_id: Cell<Option<u64>>,
}

pub(crate) static LOCK_REQUEST_CLASS: EmbedderClass<LockRequest> = EmbedderClass::new("LockRequest");

impl EmbedderValue for LockRequest {
    const CLASS: &'static EmbedderClass<Self> = &LOCK_REQUEST_CLASS;
}

pub(crate) type LockRequestRef = Gc<EmbedderCell<LockRequest>>;

impl LockRequest {
    // https://w3c.github.io/web-locks/#signal-to-abort-the-request
    pub(crate) fn signal_to_abort_request(this: LockRequestRef, vm: &Vm) {
        let Some(signal) = this.signal else {
            return;
        };

        // 1. Enqueue the steps to abort the request request to the lock task queue.
        queue_web_locks_task(vm, this.realm, this, |vm, request| {
            agent::abort_request(vm, request);
        });

        // 2. Reject request’s promise with signal’s abort reason.
        this.promise.reject(vm, signal.reason());
    }
}
