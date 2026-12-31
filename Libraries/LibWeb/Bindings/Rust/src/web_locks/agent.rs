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
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;

use ak::Utf16String;
use libjs_rust::api::{DeferGc, EmbedderCell, EmbedderClass, EmbedderValue, Gc, GcRefCell, Trace, Vm};

use crate::bindings::Exception;
use crate::bindings::environment_settings_object::CppEnvironmentSettingsObject;
use crate::bindings::interface::with_temporary_execution_context_and_callbacks;
use crate::bindings::world::{StoredPromise, with_call_context};
use crate::snapshot::to_utf8;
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
    /// Has the environment hold a lock that it held when its page was saved. False if it cannot be granted now.
    fn web_locks_hold_again(environment: *mut c_void, id: u64, name: usize, shared: bool) -> bool;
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
    requests_to_make_again: GcRefCell<Vec<(u64, LockRequestRef)>>,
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
        requests_to_make_again: GcRefCell::default(),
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

/// The names of the locks that the agents of the process wait for, with the thread of each agent.
static WAITED_FOR: Mutex<Vec<(ThreadId, String)>> = Mutex::new(Vec::new());

fn waited_for() -> MutexGuard<'static, Vec<(ThreadId, String)>> {
    WAITED_FOR.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether another agent of the process waits for a lock of this name as well. Nothing says which of them asked first.
pub(crate) fn is_waited_for_by_another_agent(name: &Utf16String) -> bool {
    let name = to_utf8(name);
    let this_thread = std::thread::current().id();
    waited_for()
        .iter()
        .any(|(thread, other)| *thread != this_thread && *other == name)
}

fn forget_request(request: LockRequestRef) {
    let name = to_utf8(&request.name);
    let this_thread = std::thread::current().id();
    let mut waited_for = waited_for();
    if let Some(index) = waited_for
        .iter()
        .position(|(thread, other)| *thread == this_thread && *other == name)
    {
        waited_for.swap_remove(index);
    }
}

pub(crate) fn keep_request(vm: &Vm, id: EntryId, request: LockRequestRef) {
    waited_for().push((std::thread::current().id(), to_utf8(&request.name)));
    agent_objects(vm).requests.borrow_mut(vm).insert(id, request);
}

pub(crate) fn take_request(vm: &Vm, id: EntryId) -> Option<LockRequestRef> {
    let request = existing_agent_objects()?.requests.borrow_mut(vm).remove(&id);
    request.inspect(|request| forget_request(*request))
}

pub(crate) fn keep_lock(vm: &Vm, id: EntryId, lock: LockDataRef) {
    agent_objects(vm).locks.borrow_mut(vm).insert(id, lock);
}

pub(crate) fn take_lock(vm: &Vm, id: EntryId) -> Option<LockDataRef> {
    existing_agent_objects()?.locks.borrow_mut(vm).remove(&id)
}

/// The locks that the client holds, in the order in which it was granted them.
pub(crate) fn locks_of_client(_: &DeferGc<'_>, environment: &CppEnvironmentSettingsObject) -> Vec<LockDataRef> {
    let mut locks: Vec<LockDataRef> = existing_agent_objects().map_or_else(Vec::new, |objects| {
        let locks = objects.locks.borrow();
        let locks = locks
            .values()
            .filter(|lock| lock.environment.as_ptr() == environment.as_ptr());
        locks.copied().collect()
    });
    locks.sort_by_key(|lock| lock.id);
    locks
}

/// The requests of the client that wait, each with its place among those of the agent.
pub(crate) fn requests_of_client(
    _: &DeferGc<'_>,
    environment: &CppEnvironmentSettingsObject,
) -> Vec<(u64, LockRequestRef)> {
    let mut requests: Vec<LockRequestRef> = existing_agent_objects().map_or_else(Vec::new, |objects| {
        objects.requests.borrow().values().copied().collect()
    });
    requests.sort_by_key(|request| request.id);
    let requests = (0..).zip(requests);
    requests
        .filter(|(_, request)| request.environment.as_ptr() == environment.as_ptr())
        .collect()
}

pub(crate) fn is_waiting(request: LockRequestRef) -> bool {
    existing_agent_objects().is_some_and(|objects| objects.requests.borrow().contains_key(&request.id))
}

pub(crate) fn has_query_of_client(environment: &CppEnvironmentSettingsObject) -> bool {
    existing_agent_objects().is_some_and(|objects| {
        let queries = objects.queries.borrow();
        queries
            .values()
            .any(|(other, _)| other.as_ptr() == environment.as_ptr())
    })
}

/// Takes a lock of a page that is loaded again. False if another client has it now, or waits for it.
pub(crate) fn hold_again(vm: &Vm, lock: LockDataRef) -> bool {
    // SAFETY: The lock lends its environment and name for this call.
    let is_held = unsafe {
        web_locks_hold_again(
            lock.environment.as_ptr(),
            lock.id,
            lock.name.raw_identity(),
            lock.mode == LockMode::Shared,
        )
    };
    if is_held {
        keep_lock(vm, lock.id, lock);
    }
    is_held
}

/// Keeps the requests of a client that is loaded until request_again() makes them.
pub(crate) fn keep_requests_to_make_again(vm: &Vm, _: &DeferGc<'_>, requests: Vec<(u64, LockRequestRef)>) {
    agent_objects(vm).requests_to_make_again.borrow_mut(vm).extend(requests);
}

/// Makes the requests of all clients of a page that was loaded, in their old order.
pub(crate) fn request_again(vm: &Vm, _: &DeferGc<'_>) {
    let Some(objects) = existing_agent_objects() else {
        return;
    };
    let mut requests = core::mem::take(&mut *objects.requests_to_make_again.borrow_mut(vm));
    requests.sort_by_key(|(place, _)| *place);
    for (_, request) in requests {
        if let Some(signal) = request.signal {
            request.abort_algorithm_id.set(signal.id_of_algorithm_for(request));
        }
        keep_request(vm, request.id, request);
        request_lock(request, false, false);
    }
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
    let is_client =
        |environment: &CppEnvironmentSettingsObject| Utf16String::from_utf8(&environment.id()) == *client_id;
    if let Some(objects) = existing_agent_objects() {
        objects.requests.borrow_mut(vm).retain(|_, request| {
            let is_of_client = is_client(&request.environment);
            if is_of_client {
                forget_request(*request);
            }
            !is_of_client
        });
        objects
            .locks
            .borrow_mut(vm)
            .retain(|_, lock| !is_client(&lock.environment));
        objects
            .queries
            .borrow_mut(vm)
            .retain(|_, (environment, _)| !is_client(environment));
    }
}

pub(crate) fn shut_down() {
    waited_for().retain(|(thread, _)| *thread != std::thread::current().id());
    if let Some((_, root)) = AGENT_OBJECTS.take() {
        // SAFETY: The root is the one agent_objects() created, and the heap it is in is alive.
        unsafe { gc_root_destroy(root.as_ptr()) };
    }
}
