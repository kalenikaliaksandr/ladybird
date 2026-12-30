/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Only the issuing agent holds the GC objects. Hub sends notices back to its lock task queue.

use core::cell::Cell;
use core::ffi::c_void;
use core::ptr::NonNull;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use ak::Utf16String;
use libjs_rust::api::{EmbedderCell, EmbedderClass, EmbedderValue, Gc, GcRefCell, Trace, Vm};

use crate::bindings::Exception;
use crate::bindings::environment_settings_object::CppEnvironmentSettingsObject;
use crate::bindings::interface::with_temporary_execution_context_and_callbacks;
use crate::bindings::world::{StoredPromise, with_call_context};
use crate::web_locks::abstract_operations::queue_web_locks_callback_task;
use crate::web_locks::lock::LockDataRef;
use crate::web_locks::lock_manager::{LockInfo, LockManager, LockManagerSnapshot, LockMode};
use crate::web_locks::lock_request::LockRequestRef;

pub(crate) type EntryId = u64;

unsafe extern "C" {
    fn gc_root_create(cell: *mut c_void) -> *mut c_void;
    fn gc_root_destroy(root: *mut c_void);
    fn web_locks_request(environment: *mut c_void, id: u64, name: usize, shared: bool, if_available: bool, steal: bool);
    fn web_locks_query(environment: *mut c_void, id: u64);
    fn web_locks_abort(environment: *mut c_void, id: u64);
    fn web_locks_release(environment: *mut c_void, id: u64);
    fn web_locks_read_snapshot(
        notice: *const c_void,
        context: *mut c_void,
        append: unsafe extern "C" fn(*mut c_void, usize, usize, bool, bool),
    );
}

#[derive(Trace)]
struct AgentObjects {
    requests: GcRefCell<HashMap<EntryId, LockRequestRef>>,
    locks: GcRefCell<HashMap<EntryId, LockDataRef>>,
    queries: GcRefCell<HashMap<EntryId, (CppEnvironmentSettingsObject, StoredPromise)>>,
}

static AGENT_OBJECTS_CLASS: EmbedderClass<AgentObjects> = EmbedderClass::new("WebLocksAgentObjects");

impl EmbedderValue for AgentObjects {
    const CLASS: &'static EmbedderClass<Self> = &AGENT_OBJECTS_CLASS;
}

type AgentObjectsRef = Gc<EmbedderCell<AgentObjects>>;

thread_local! {
    // NB: Keeping the root here lets the leak checker see it as reachable.
    static AGENT_OBJECTS: Cell<Option<(AgentObjectsRef, NonNull<c_void>)>> = const { Cell::new(None) };
}

/// Requests and queries on all threads share the process ID space.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_entry_id() -> EntryId {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn agent_objects(vm: &Vm) -> AgentObjectsRef {
    if let Some((objects, _)) = AGENT_OBJECTS.get() {
        return objects;
    }
    let objects = AGENT_OBJECTS_CLASS.allocate(vm, |_| AgentObjects {
        requests: GcRefCell::new(HashMap::new()),
        locks: GcRefCell::new(HashMap::new()),
        queries: GcRefCell::new(HashMap::new()),
    });
    // NB: The objects live as long as the agent of the thread, which roots their cell.
    // SAFETY: The cell is a live cell of the heap.
    let root = NonNull::new(unsafe { gc_root_create(objects.as_ptr().cast()) }).expect("a root is allocated");
    AGENT_OBJECTS.set(Some((objects, root)));
    objects
}

fn existing_agent_objects() -> Option<AgentObjectsRef> {
    AGENT_OBJECTS.get().map(|(objects, _)| objects)
}

pub(crate) fn keep_request(vm: &Vm, id: EntryId, request: LockRequestRef) {
    agent_objects(vm).requests.borrow_mut(vm).insert(id, request);
}

pub(crate) fn take_request(vm: &Vm, id: EntryId) -> Option<LockRequestRef> {
    existing_agent_objects()?.requests.borrow_mut(vm).remove(&id)
}

pub(crate) fn keep_lock(vm: &Vm, id: EntryId, lock: LockDataRef) {
    agent_objects(vm).locks.borrow_mut(vm).insert(id, lock);
}

pub(crate) fn take_lock(vm: &Vm, id: EntryId) -> Option<LockDataRef> {
    existing_agent_objects()?.locks.borrow_mut(vm).remove(&id)
}

pub(crate) fn request_lock(request: LockRequestRef, if_available: bool, steal: bool) {
    // SAFETY: The rooted request lends its environment and name for this call.
    unsafe {
        web_locks_request(
            request.environment.as_ptr(),
            request.id,
            request.name.raw_identity(),
            request.mode == LockMode::Shared,
            if_available,
            steal,
        );
    }
}

pub(crate) fn query(vm: &Vm, environment: CppEnvironmentSettingsObject, promise: StoredPromise) {
    let id = next_entry_id();
    let settings = environment.as_ptr();
    agent_objects(vm)
        .queries
        .borrow_mut(vm)
        .insert(id, (environment, promise));
    // SAFETY: The pending query keeps its environment alive.
    unsafe { web_locks_query(settings, id) };
}

pub(crate) fn abort_request(vm: &Vm, request: LockRequestRef) {
    take_request(vm, request.id);
    // SAFETY: The request retains the environment until this task ends.
    unsafe { web_locks_abort(request.environment.as_ptr(), request.id) };
}

pub(crate) fn release_lock(lock: LockDataRef) {
    if existing_agent_objects().is_some_and(|objects| objects.locks.borrow().contains_key(&lock.id)) {
        // SAFETY: The lock retains its environment until Hub acknowledges the release.
        unsafe { web_locks_release(lock.environment.as_ptr(), lock.id) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rust_web_locks_granted(id: EntryId) {
    let vm = Vm::of_this_thread();
    if let Some(request) = take_request(vm, id) {
        with_temporary_execution_context_and_callbacks(request.realm, || LockManager::grant_request(vm, request));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rust_web_locks_unavailable(id: EntryId) {
    let vm = Vm::of_this_thread();
    if let Some(request) = take_request(vm, id) {
        queue_web_locks_callback_task(vm, &request.callback, request, |vm, request| {
            let result = request.callback.invoke(vm, (), (libjs_rust::api::Value::NULL,));
            request.promise.resolve(vm, result);
        });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rust_web_locks_stolen(id: EntryId) {
    let vm = Vm::of_this_thread();
    if let Some(lock) = take_lock(vm, id) {
        with_temporary_execution_context_and_callbacks(lock.realm, || {
            lock.released_promise
                .reject_with_exception(vm, Exception::dom("AbortError", "Lock was stolen"));
        });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rust_web_locks_released(id: EntryId) {
    let vm = Vm::of_this_thread();
    if let Some(lock) = take_lock(vm, id) {
        with_temporary_execution_context_and_callbacks(lock.realm, || {
            lock.released_promise.resolve(vm, lock.waiting_promise);
        });
    }
}

fn take_query(vm: &Vm, id: EntryId) -> Option<StoredPromise> {
    existing_agent_objects()?
        .queries
        .borrow_mut(vm)
        .remove(&id)
        .map(|(_, promise)| promise)
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rust_web_locks_refused(id: EntryId) {
    let vm = Vm::of_this_thread();
    let promise = take_query(vm, id)
        .or_else(|| take_request(vm, id).map(|request| request.promise))
        .or_else(|| take_lock(vm, id).map(|lock| lock.released_promise));
    if let Some(promise) = promise {
        with_temporary_execution_context_and_callbacks(promise.realm(), || {
            promise.reject_with_exception(
                vm,
                Exception::dom("SecurityError", "No lock manager for this environment"),
            );
        });
    }
}

// https://w3c.github.io/web-locks/#snapshot-the-lock-state
/// # Safety
/// The caller lends a live WebLocks::Notice for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rust_web_locks_snapshot(id: EntryId, notice: *const c_void) {
    unsafe extern "C" fn append(context: *mut c_void, name: usize, client_id: usize, shared: bool, held: bool) {
        // SAFETY: The caller transfers both strings and forwards the snapshot below.
        let (snapshot, name, client_id) = unsafe {
            (
                &mut *context.cast::<LockManagerSnapshot>(),
                Utf16String::from_raw_owned(name),
                Utf16String::from_raw_owned(client_id),
            )
        };
        let entries = if held {
            &mut snapshot.held
        } else {
            &mut snapshot.pending
        };
        entries.get_or_insert_default().push(LockInfo {
            name: Some(name),
            client_id: Some(client_id),
            mode: Some(if shared { LockMode::Shared } else { LockMode::Exclusive }),
        });
    }

    let vm = Vm::of_this_thread();
    let Some(promise) = take_query(vm, id) else { return };
    let mut snapshot = LockManagerSnapshot {
        held: Some(Vec::new()),
        pending: Some(Vec::new()),
    };
    // SAFETY: C++ lends the notice and calls append synchronously.
    unsafe { web_locks_read_snapshot(notice, (&raw mut snapshot).cast(), append) };
    with_temporary_execution_context_and_callbacks(promise.realm(), || {
        with_call_context(vm, promise.realm(), |cx| promise.resolve(vm, snapshot.into_js(cx)));
    });
}

/// Terminates the remaining locks and requests of the client, which is an environment of the agent of this thread.
/// This runs on the lock task queue.
pub(crate) fn terminate_remaining_locks_and_requests_of_client(vm: &Vm, client_id: &Utf16String) {
    if let Some(objects) = existing_agent_objects() {
        objects
            .requests
            .borrow_mut(vm)
            .retain(|_, request| request.client_id != *client_id);
        objects
            .locks
            .borrow_mut(vm)
            .retain(|_, lock| lock.client_id != *client_id);
        objects
            .queries
            .borrow_mut(vm)
            .retain(|_, (environment, _)| Utf16String::from_utf8(&environment.id()) != *client_id);
    }
}

pub(crate) fn shut_down() {
    if let Some((_, root)) = AGENT_OBJECTS.take() {
        // SAFETY: The root is the one agent_objects() created, and the heap it is in is alive.
        unsafe { gc_root_destroy(root.as_ptr()) };
    }
}
