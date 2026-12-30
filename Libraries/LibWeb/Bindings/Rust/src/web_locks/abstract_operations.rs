/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::ffi::c_void;

use ak::Utf16String;
use libjs_rust::api::{Gc, Realm, Trace, Vm};

use crate::bindings::callback::PromiseCallbackFunction;
use crate::bindings::environment_settings_object::{CppEnvironmentSettingsObject, settings_object_of_realm};
use crate::bindings::promise::{pending_steps, run_pending_steps};
use crate::storage_api::storage_key::obtain_a_storage_key;
use crate::web_locks::agent;

unsafe extern "C" {
    fn web_locks_queue_task(settings_object: *mut c_void, cell: *mut c_void, steps: unsafe extern "C" fn(*mut c_void));
    fn web_locks_queue_callback_task(
        callback: *mut c_void,
        cell: *mut c_void,
        steps: unsafe extern "C" fn(*mut c_void),
    );
}

// https://w3c.github.io/web-locks/#obtain-a-lock-manager
pub(crate) fn obtain_lock_manager(environment: &CppEnvironmentSettingsObject) -> Option<CppEnvironmentSettingsObject> {
    // 1. Let map be the result of obtaining a local storage bottle map given environment and "web-locks".
    // 2. If map is failure, then return failure.
    // NB: Obtaining the map fails when obtaining a storage key for environment fails.
    obtain_a_storage_key(environment)?;
    // Hub derives the manager key from this environment's canonical counterpart.
    Some(environment.clone())
}

pub(crate) fn queue_web_locks_task<C: Trace + Clone + 'static>(
    vm: &Vm,
    realm: Gc<Realm>,
    captures: C,
    steps: fn(&Vm, C),
) {
    let cell = pending_steps(vm, captures, steps);
    let settings_object = settings_object_of_realm(vm, realm);
    // SAFETY: LibWeb retains the settings object and the traced captures until the task runs.
    unsafe { web_locks_queue_task(settings_object.as_ptr(), cell, run_pending_steps) };
}

pub(crate) fn queue_web_locks_callback_task<C: Trace + Clone + 'static>(
    vm: &Vm,
    callback: &PromiseCallbackFunction,
    captures: C,
    steps: fn(&Vm, C),
) {
    let cell = pending_steps(vm, captures, steps);
    // SAFETY: LibWeb retains the callback and the traced captures until the task runs.
    unsafe { web_locks_queue_callback_task(callback.as_ptr(), cell, run_pending_steps) };
}

/// Terminates the remaining locks and requests of the client, an environment of the agent of this thread.
pub(crate) fn terminate_remaining_locks_and_requests_of_client(vm: &Vm, environment: &CppEnvironmentSettingsObject) {
    let client_id = Utf16String::from_utf8(&environment.id());
    queue_web_locks_task(vm, environment.realm(), client_id, |vm, client_id| {
        agent::terminate_remaining_locks_and_requests_of_client(vm, &client_id);
    });
}
