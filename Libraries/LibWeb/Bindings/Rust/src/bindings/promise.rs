/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Promises as implementations hold them, https://webidl.spec.whatwg.org/#idl-promise: the PromiseCapability records
//! that LibWeb's C++ code calls WebIDL::Promise.

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::marker::PhantomData;
use core::ptr::NonNull;
use libjs_rust::api::native_steps::{
    Kept, Listed, NativeClosure, OnceSteps as OnceAlgorithm, PromiseContext, PromiseSteps,
};
use libjs_rust::api::snapshot::{StateOfEmbedderCell, kind_of_embedder_cell_with};
use libjs_rust::api::{native_steps, ref_cell_for_trace};
use std::rc::Rc;

use libjs_rust::api::{
    Array, CellHeader, CellRoot, DeferGc, EmbedderCell, EmbedderClass, EmbedderValue, Gc, Must, NativeFunction, Object,
    Promise, PromiseCapability, PromiseState, PropertyKey, Realm, RejectionOperation, Trace, Value, Visitor, Vm, call,
    new_promise_capability, safe_promise_resolve,
};
use libweb_rust::dom::bindings::UniqueTaskSource;

use crate::bindings::dom_node::DomNode;
use crate::bindings::environment_settings_object::{
    CppEnvironmentSettingsObject, relevant_settings_object, settings_object_of_realm,
};
use crate::bindings::interface::{
    settings_object_of_node_document, with_temporary_execution_context, with_temporary_execution_context_and_callbacks,
};
use crate::bindings::realm_data::is_of_another_world;
use crate::bindings::world::{BrandedCallContext, StoredValue, value_for_world_of_realm};
use crate::bindings::world_boundary::verify_value_is_of_world_of_realm;
use crate::bindings::{CallContext, Exception};
use crate::html::microtask_queue::queue_a_microtask_to_call;
use crate::snapshot::prelude::*;
use crate::snapshot::{Kind, Obstacle};

/// A Promise<T> value, https://webidl.spec.whatwg.org/#idl-promise
pub(crate) type WebIdlPromise = Gc<PromiseCapability>;

unsafe extern "C" {
    fn web_bindings_deferred_invoke(cell: *mut c_void, steps: unsafe extern "C" fn(*mut c_void));

    /// Queues a task on the task source, an HTML::Task::Source, that calls the steps with the cell, as
    /// HTML::queue_a_task() queues one without a document. The cell lives until then.
    fn web_bindings_queue_a_task(task_source: u8, cell: *mut c_void, steps: unsafe extern "C" fn(*mut c_void));

    /// Queues a global task on the task source, an HTML::Task::Source, with the global object of the settings object,
    /// that calls the steps with the cell, as HTML::queue_global_task() queues one. The cell lives until then. Returns
    /// the task's HTML::TaskID.
    fn web_bindings_queue_a_global_task(
        global_settings_object: *mut c_void,
        task_source: i32,
        priority: TaskPriority,
        cell: *mut c_void,
        discard_cell: *mut c_void,
        steps: unsafe extern "C" fn(*mut c_void),
    ) -> u64;

    /// Removes the tasks with the HTML::TaskIDs from the task queue of the event loop of the agent of the settings
    /// object's realm.
    fn web_bindings_remove_tasks(settings_object: *mut c_void, task_ids: ak::Span<'_, u64>);

    /// The HTML::TaskID of the task that the event loop of the agent of the settings object's realm is running.
    fn web_bindings_currently_running_task(settings_object: *mut c_void) -> u64;
}

/// The task sources of HTML::Task::Source that the bindings queue tasks on.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum TaskSource {
    Unspecified = 0,
    DOMManipulation = 1,
    UserInteraction = 2,
    Networking = 3,
    IdleTask = 5,
    PostedMessage = 6,
    TimerTask = 8,
    JavaScriptEngine = 9,
    Geolocation = 10,
    BitmapTask = 11,
    NavigationAndTraversal = 12,
    FileReading = 13,
    IntersectionObserver = 14,
    PerformanceTimeline = 15,
    CanvasBlobSerializationTask = 16,
    Clipboard = 17,
    Permissions = 18,
    FontLoading = 19,
    RemoteEvent = 20,
    DatabaseAccess = 22,
    WebSocket = 23,
    MediaCapabilities = 24,
    Gamepad = 25,
    WebGL = 26,
    Crypto = 27,
    Storage = 29,
}

// SAFETY: A task source holds no cells.
unsafe impl Trace for TaskSource {
    fn trace(&self, _: &mut Visitor) {}
}

/// The priority of a task, HTML::Task::Priority.
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum TaskPriority {
    Normal = 0,
    Idle = 1,
}

/// A task that queue_a_global_task() queued, an HTML::TaskID.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TaskId(u64);

impl TaskId {
    /// The HTML::TaskID of the task.
    pub(crate) fn host_id(self) -> u64 {
        self.0
    }
}

/// The promise that LibWeb's C++ code returns, a WebIDL::Promise.
///
/// # Safety
///
/// `promise` must be a live WebIDL::Promise.
pub(crate) unsafe fn promise_from_abi(promise: *mut c_void) -> WebIdlPromise {
    let promise = NonNull::new(promise.cast::<PromiseCapability>()).expect("LibWeb returns a promise");
    // SAFETY: The caller passes a live promise capability.
    unsafe { Gc::from_non_null(promise) }
}

/// A new promise in the realm, https://webidl.spec.whatwg.org/#a-new-promise
pub(crate) fn create_promise(vm: &Vm, realm: Gc<Realm>) -> WebIdlPromise {
    // 1. Let constructor be realm.[[Intrinsics]].[[%Promise%]].
    let constructor = realm.intrinsics().promise_constructor(vm);

    // 2. Return ? NewPromiseCapability(constructor).
    // NB: When called with %Promise%, NewPromiseCapability can't throw.
    new_promise_capability(vm, Value::from_object(constructor)).must()
}

/// A promise resolved with the value in the realm, https://webidl.spec.whatwg.org/#a-promise-resolved-with
pub(crate) fn create_resolved_promise(vm: &Vm, realm: Gc<Realm>, value: Value) -> WebIdlPromise {
    // 1. Let value be the result of converting x to an ECMAScript value.
    // 2. Let constructor be realm.[[Intrinsics]].[[%Promise%]].
    // 3. Let promiseCapability be ? NewPromiseCapability(constructor).
    let promise = create_promise(vm, realm);

    // 4. Perform ! Call(promiseCapability.[[Resolve]], undefined, « value »).
    resolve_promise(vm, promise, value);

    // 5. Return promiseCapability.
    promise
}

/// A promise rejected with the reason in the realm, https://webidl.spec.whatwg.org/#a-promise-rejected-with
pub(crate) fn create_rejected_promise(vm: &Vm, realm: Gc<Realm>, reason: Value) -> WebIdlPromise {
    // 1. Let constructor be realm.[[Intrinsics]].[[%Promise%]].
    // 2. Let promiseCapability be ? NewPromiseCapability(constructor).
    let promise = create_promise(vm, realm);

    // 3. Perform ! Call(promiseCapability.[[Reject]], undefined, « r »).
    reject_promise(vm, promise, reason);

    // 4. Return promiseCapability.
    promise
}

/// A promise rejected with the exception, which is created in the realm of the promise.
pub(crate) fn create_rejected_promise_from_exception(vm: &Vm, realm: Gc<Realm>, exception: Exception) -> WebIdlPromise {
    let reason = exception_value(vm, realm, exception);
    create_rejected_promise(vm, realm, reason)
}

/// The value of an exception that is created in the realm.
pub(crate) fn exception_value(vm: &Vm, realm: Gc<Realm>, exception: Exception) -> Value {
    let _type_error_realm = vm.type_error_realm_scope(realm);
    with_temporary_execution_context(realm, || {
        CallContext::new(vm, realm).with_brand(|cx| exception.throw(cx)).value()
    })
}

/// The realm of the promise's [[Promise]], which its reactions run in.
pub(crate) fn promise_realm(promise: WebIdlPromise) -> Gc<Realm> {
    promise.promise().shape().realm()
}

/// The value that settles the promise, as script of the world of the promise's realm sees it: the value itself if it is
/// no object or an object of that world, and else the promise of the realm that mirrors it if it is a promise, or what
/// value_for_world_of_call() gives for any other object.
///
/// NB: Steps that pass on what one promise settled with to another, as the reason of a handler that script gave
///     NavigateEvent.intercept() to the promises of the navigation, can take a value of another world to a promise.
#[inline(always)]
fn value_for_world_of_promise(vm: &Vm, promise: WebIdlPromise, value: Value) -> Value {
    if !value.is_object() {
        return value;
    }
    let realm = promise_realm(promise);
    let value_realm = value.as_object().shape().realm();
    if value_realm == realm || !is_of_another_world(vm, realm, value_realm) {
        return value;
    }
    value_of_another_world_for_promise(vm, realm, value)
}

#[cold]
#[inline(never)]
fn value_of_another_world_for_promise(vm: &Vm, realm: Gc<Realm>, value: Value) -> Value {
    // NB: Cloning the value runs the getters of its objects, so it runs with an execution context of the realm.
    with_temporary_execution_context_and_callbacks(realm, || {
        // NB: A promise that settles another is script's own, which its world may still handle or report as
        //     unhandled, so the mirror leaves what that world observes of it alone, as for a stored promise.
        CallContext::new(vm, realm).with_brand(|cx| StoredValue::from(value).load_mirroring_a_promise(cx).raw())
    })
}

/// Resolves the promise with the value, https://webidl.spec.whatwg.org/#resolve
#[track_caller]
pub(crate) fn resolve_promise(vm: &Vm, promise: WebIdlPromise, value: Value) {
    // 1. If x is not given, then let it be the undefined value.
    // 2. Let value be the result of converting x to an ECMAScript value.
    let value = value_for_world_of_promise(vm, promise, value);

    verify_value_is_of_world_of_realm(
        vm,
        promise_realm(promise),
        value,
        "the value of a promise",
        &String::new,
    );

    // 3. Perform ! Call(p.[[Resolve]], undefined, « value »).
    // AD-HOC: We perform SafePromiseResolve instead, which never runs script.
    //         See https://github.com/whatwg/webidl/pull/1645
    safe_promise_resolve(vm, promise, value).must();
}

/// Rejects the promise with the reason, https://webidl.spec.whatwg.org/#reject
#[track_caller]
pub(crate) fn reject_promise(vm: &Vm, promise: WebIdlPromise, reason: Value) {
    let reason = value_for_world_of_promise(vm, promise, reason);

    verify_value_is_of_world_of_realm(
        vm,
        promise_realm(promise),
        reason,
        "the reason of a promise",
        &String::new,
    );

    // 1. Perform ! Call(p.[[Reject]], undefined, « r »).
    call(
        vm,
        Value::from_object(promise.reject().upcast::<Object>()),
        Value::UNDEFINED,
        &[reason],
    )
    .must();
}

/// Rejects the promise with the exception, which is created in the realm of the promise.
pub(crate) fn reject_promise_with_exception(vm: &Vm, promise: WebIdlPromise, exception: Exception) {
    let reason = exception_value(vm, promise_realm(promise), exception);
    reject_promise(vm, promise, reason);
}

/// What a native function that runs steps given by a plain function captures: the state that the steps are given, and
/// the steps, which the native function's behaviour itself cannot capture.
#[derive(Clone)]
pub(crate) struct NativeSteps<C, S> {
    pub(crate) captures: C,
    pub(crate) steps: S,
}

// SAFETY: The steps are a plain function, which holds no cells.
unsafe impl<C: Trace, S> Trace for NativeSteps<C, S> {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        self.captures.trace(visitor);
    }
}

impl PromiseContext<Value> for BrandedCallContext<'_> {
    fn rejected_promise(&self, reason: Value) -> Value {
        Value::from_object(create_rejected_promise(self.vm(), self.realm(), reason).promise())
    }
}

/// https://webidl.spec.whatwg.org/#dfn-perform-steps-once-promise-is-settled
#[derive(Trace)]
pub(crate) struct PromiseReaction<S: Listed> {
    realm: Gc<Realm>,
    steps: S,
    rejected: bool,
}

impl<S: Listed> PromiseReaction<S> {
    pub(super) fn steps(&self) -> &S {
        &self.steps
    }
}

impl<S: Listed + SnapshotField> SnapshotField for PromiseReaction<S> {
    fn wire() -> Wire {
        Wire::Record(vec![
            Field::new("realm", Wire::Reference),
            Field::new("steps", S::wire()),
            Field::new("upon rejection", Wire::Boolean),
        ])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let Self { realm, steps, rejected } = self;
        realm.write(writer);
        steps.write(writer);
        rejected.write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let wires = wire.fields()?;
        Ok(Self {
            realm: SnapshotField::read(loader, &wires[0].wire)?,
            steps: S::read(loader, &wires[1].wire)?,
            rejected: bool::read(loader, &wires[2].wire)?,
        })
    }
}

/// For the list of waiting steps: steps that react_to_promise() was given, which the two functions hold that it makes.
pub(super) const fn reaction<S>(name: &'static str) -> Kind
where
    S: for<'p> PromiseSteps<BrandedCallContext<'p>, Value, Exception> + SnapshotField,
{
    native_steps::function::<PromiseReaction<S>>(name)
}

impl<S: for<'p> PromiseSteps<BrandedCallContext<'p>, Value, Exception>> NativeClosure for PromiseReaction<S> {
    fn call(&self, vm: &Vm) -> libjs_rust::api::ThrowCompletionOr<Value> {
        let cx = CallContext::new(vm, self.realm);
        let argument = vm.argument(0);
        cx.with_brand(|cx| {
            if self.rejected {
                self.steps.rejected(cx, argument)
            } else {
                self.steps.fulfilled(cx, argument)
            }
        })
        .map_err(|exception| cx.with_brand(|cx| exception.throw(cx)))
    }
}

/// Reacts to the promise with the steps, https://webidl.spec.whatwg.org/#dfn-perform-steps-once-promise-is-settled
pub(crate) fn react_to_promise<S: for<'p> PromiseSteps<BrandedCallContext<'p>, Value, Exception>>(
    vm: &Vm,
    promise: WebIdlPromise,
    steps: S,
) -> WebIdlPromise {
    let realm = promise_realm(promise);
    let name = const { PropertyKey::from_constant_string("") };

    // 1-2. Let onFulfilled be CreateBuiltinFunction(onFulfilledSteps, 1, "", « »).
    let on_fulfilled_function = NativeFunction::create_closure(
        vm,
        PromiseReaction {
            steps,
            realm,
            rejected: false,
        },
        1,
        &name,
        Some(realm),
        None,
    );

    // 3-4. Let onRejected be CreateBuiltinFunction(onRejectedSteps, 1, "", « »).
    let on_rejected_function = NativeFunction::create_closure(
        vm,
        PromiseReaction {
            steps,
            realm,
            rejected: true,
        },
        1,
        &name,
        Some(realm),
        None,
    );

    // 5. Let constructor be promise.[[Promise]].[[Realm]].[[Intrinsics]].[[%Promise%]].
    // 6. Let newCapability be ? NewPromiseCapability(constructor).
    let new_capability = create_promise(vm, realm);

    // 7. Perform PerformPromiseThen(promise.[[Promise]], onFulfilled, onRejected, newCapability).
    promise_object(promise).perform_then(
        vm,
        Value::from_object(on_fulfilled_function.upcast::<Object>()),
        Value::from_object(on_rejected_function.upcast::<Object>()),
        Some(new_capability),
    );

    // 8. Return newCapability.
    new_capability
}

/// Performs the steps upon rejection of the promise, https://webidl.spec.whatwg.org/#upon-rejection
pub(crate) fn upon_rejection<S: for<'p> PromiseSteps<BrandedCallContext<'p>, Value, Exception>>(
    vm: &Vm,
    promise: WebIdlPromise,
    steps: S,
) -> WebIdlPromise {
    react_to_promise(vm, promise, steps)
}

/// Marks the promise as handled, https://webidl.spec.whatwg.org/#mark-a-promise-as-handled
pub(crate) fn mark_promise_as_handled(vm: &Vm, promise: WebIdlPromise) {
    // To mark as handled a Promise<T> promise, set promise.[[Promise]].[[PromiseIsHandled]] to true.
    let promise_object = promise_object(promise);

    // AD-HOC: If the promise was already rejected, tell the host it is now handled, matching what
    //         PerformPromiseThen does when a handler is attached to a rejected promise. This pulls the
    //         promise out of the about-to-be-notified rejected promises list, so specs that reject a
    //         promise and then mark it as handled (the Streams API does this on every reader and writer
    //         release) don't leave a trail of queued unhandled-rejection notification tasks behind.
    if promise_object.state() == PromiseState::Rejected && !promise_object.is_handled() {
        vm.host_promise_rejection_tracker()(vm, promise_object, RejectionOperation::Handle);
    }

    promise_object.set_is_handled();
}

pub(crate) fn is_promise_pending(promise: WebIdlPromise) -> bool {
    promise_object(promise).state() == PromiseState::Pending
}

pub(crate) fn is_promise_fulfilled(promise: WebIdlPromise) -> bool {
    promise_object(promise).state() == PromiseState::Fulfilled
}

/// A promise that settles once every promise has, https://webidl.spec.whatwg.org/#waiting-for-all-promise
pub(crate) fn get_promise_for_wait_for_all(vm: &Vm, realm: Gc<Realm>, promises: &[WebIdlPromise]) -> WebIdlPromise {
    // 1. Let promise be a new promise of type Promise<sequence<T>> in realm.
    let promise = create_promise(vm, realm);

    // NB: Step 8 of waiting for all lets result be a list containing as many null values as there are promises, which
    //     only these success steps take.
    let result = Array::create_from(vm, realm, &vec![Value::NULL; promises.len()]);

    // 2. Let successSteps be the following steps, given results:
    // 3. Let failureSteps be the following steps, given reason:
    // 4. Wait for all with promises, given successSteps and failureSteps.
    wait_for_all_with_steps(vm, realm, promises, |_| WaitForAllSteps::SettlePromise {
        promise,
        result,
    });

    // 5. Return promise.
    promise
}

/// The success and failure steps of waiting for all of some promises: those of getting a promise to wait for all,
/// which settle a promise, with the result that the success steps take, or those that a caller gives with what they
/// capture, which ignore the result.
enum WaitForAllSteps {
    SettlePromise { promise: WebIdlPromise, result: Gc<Array> },
    Steps(Box<dyn WaitForAllCallbacks>),
}

// SAFETY: The promise and the result, or what the steps capture, are all the cells this reaches.
unsafe impl Trace for WaitForAllSteps {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        match self {
            Self::SettlePromise { promise, result } => {
                promise.trace(visitor);
                result.trace(visitor);
            }
            Self::Steps(steps) => steps.trace(visitor),
        }
    }
}

pub(crate) trait WaitForAllCallbacks: Kept {
    fn as_any(&self) -> &dyn core::any::Any;
    fn success(&self, vm: &Vm);
    fn failure(&self, vm: &Vm, reason: Value);
}

/// The state of waiting for all of some promises, https://webidl.spec.whatwg.org/#wait-for-all.
#[derive(Trace)]
struct WaitForAll {
    steps: WaitForAllSteps,
    realm: Gc<Realm>,
    rejected: Cell<bool>,
    #[gc(untraced)]
    total: usize,
    #[gc(untraced)]
    fulfilled_count: Cell<usize>,
}

static WAIT_FOR_ALL_CLASS: EmbedderClass<WaitForAll> = EmbedderClass::new("WaitForAll");

impl EmbedderValue for WaitForAll {
    const CLASS: &'static EmbedderClass<Self> = &WAIT_FOR_ALL_CLASS;
}

impl WaitForAll {
    // 2. Let successSteps be the following steps, given results:
    fn success_steps(&self, vm: &Vm) {
        let (promise, result) = match &self.steps {
            WaitForAllSteps::SettlePromise { promise, result } => (*promise, *result),
            WaitForAllSteps::Steps(steps) => return steps.success(vm),
        };
        with_temporary_execution_context_and_callbacks(self.realm, || {
            // 1. Resolve promise with results.
            resolve_promise(vm, promise, Value::from_object(result.upcast::<Object>()));
        });
    }

    // 3. Let failureSteps be the following steps, given reason:
    fn failure_steps(&self, vm: &Vm, reason: Value) {
        let promise = match &self.steps {
            WaitForAllSteps::SettlePromise { promise, .. } => *promise,
            WaitForAllSteps::Steps(steps) => return steps.failure(vm, reason),
        };
        with_temporary_execution_context_and_callbacks(self.realm, || {
            // 1. Reject promise with reason.
            reject_promise(vm, promise, reason);
        });
    }
}

impl WaitForAll {
    fn write_state(&self, writer: &mut Writer<'_>) {
        let Self {
            steps: made_again!("the kind of the promise says which they are"),
            realm,
            rejected,
            total,
            fulfilled_count,
        } = self;
        realm.write(writer);
        rejected.write(writer);
        total.write(writer);
        fulfilled_count.write(writer);
    }

    fn read_state(steps: WaitForAllSteps, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        fn next<T: SnapshotField>(loader: &mut Loader<'_>) -> Result<T, Refusal> {
            T::read(loader, &T::wire())
        }
        Ok(Self {
            steps,
            realm: next(loader)?,
            rejected: next(loader)?,
            total: next(loader)?,
            fulfilled_count: next(loader)?,
        })
    }

    fn wire_of_state(steps: Wire) -> Wire {
        Wire::Record(vec![
            Field::new("steps", steps),
            Field::new("realm", Wire::Reference),
            Field::new("rejected", Wire::Boolean),
            Field::new("total", Wire::Unsigned),
            Field::new("fulfilledCount", Wire::Unsigned),
        ])
    }
}

/// What is waited for is a promise for the values, see get_promise_for_wait_for_all().
struct SettlesPromise;

impl StateOfEmbedderCell for SettlesPromise {
    type Value = WaitForAll;

    fn wire() -> Wire {
        WaitForAll::wire_of_state(Wire::Record(vec![
            Field::new("promise", Wire::Reference),
            Field::new("result", Wire::Reference),
        ]))
    }

    fn write(cell: &WaitForAll, writer: &mut Writer<'_>) {
        if let WaitForAllSteps::SettlePromise { promise, result } = &cell.steps {
            promise.write(writer);
            result.write(writer);
        }
        cell.write_state(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<WaitForAll, Refusal> {
        let steps = WaitForAllSteps::SettlePromise {
            promise: WebIdlPromise::read(loader, wire)?,
            result: SnapshotField::read(loader, wire)?,
        };
        WaitForAll::read_state(steps, loader)
    }
}

/// Steps of type S that wait_for_all() was given.
struct WaitForAllOf<S>(PhantomData<S>);

impl<S: WaitForAllCallbacks + SnapshotField> StateOfEmbedderCell for WaitForAllOf<S> {
    type Value = WaitForAll;

    fn wire() -> Wire {
        WaitForAll::wire_of_state(S::wire())
    }

    fn write(cell: &WaitForAll, writer: &mut Writer<'_>) {
        if let WaitForAllSteps::Steps(steps) = &cell.steps {
            steps_of_type::<S>(steps.as_any()).write(writer);
        }
        cell.write_state(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<WaitForAll, Refusal> {
        let steps = S::read(loader, &wire.fields()?[0].wire)?;
        WaitForAll::read_state(WaitForAllSteps::Steps(Box::new(steps)), loader)
    }
}

/// For the list of waiting steps: steps that wait_for_all() was given.
pub(super) const fn waiting_for_all<S: WaitForAllCallbacks + SnapshotField>(name: &'static str) -> Kind {
    kind_of_embedder_cell_with::<WaitForAllOf<S>>(name)
}

static PROMISE_FOR_WAIT_FOR_ALL: Kind =
    kind_of_embedder_cell_with::<SettlesPromise>("webidl/get a promise to wait for all/successSteps and failureSteps");

/// Waits for all of the promises, https://webidl.spec.whatwg.org/#wait-for-all, then performs the success steps, which
/// ignore the results, or the failure steps given the reason, with the captures.
pub(crate) fn wait_for_all<S: WaitForAllCallbacks + Listed>(
    vm: &Vm,
    realm: Gc<Realm>,
    promises: &[WebIdlPromise],
    steps: S,
) {
    wait_for_all_with_steps(vm, realm, promises, |_| WaitForAllSteps::Steps(Box::new(steps)));
}

// NB: The steps are made in the allocation of the state, which traces them, so that no collection can happen while
//     only the heap memory of a box holds what they capture.
fn wait_for_all_with_steps(
    vm: &Vm,
    realm: Gc<Realm>,
    promises: &[WebIdlPromise],
    make_steps: impl FnOnce(&DeferGc<'_>) -> WaitForAllSteps,
) {
    let name = const { PropertyKey::from_constant_string("") };

    // 1. Let fullfilledCount be 0.
    // 2. Let rejected be false.
    // 5. Let total be promises’s size.
    // 8. Let result be a list containing total null values.
    // OPTIMIZATION: Only the success steps of getting a promise to wait for all take the result, so only they keep
    //               one, see get_promise_for_wait_for_all().
    let total = promises.len();
    let state = WAIT_FOR_ALL_CLASS.allocate(vm, |defer| WaitForAll {
        steps: make_steps(defer),
        realm,
        rejected: Cell::new(false),
        total,
        fulfilled_count: Cell::new(0),
    });

    // 3. Let rejectionHandlerSteps be the following steps given arg:
    // 4. Let rejectionHandler be CreateBuiltinFunction(rejectionHandlerSteps, 1, "", « »).
    let rejection_handler =
        NativeFunction::create_closure(vm, WaitForAllRejected { state }, 1, &name, Some(realm), None);

    // 6. If total is 0, then:
    if total == 0 {
        // 1. Queue a microtask to perform successSteps given « ».
        queue_a_microtask(vm, realm, state, |vm, state| state.success_steps(vm));

        // 2. Return.
        return;
    }

    // 7. Let index be 0.
    // 9. For each promise of promises:
    for (index, each_promise) in promises.iter().enumerate() {
        // 1. Let promiseIndex be index.
        let promise_index = u32::try_from(index).expect("a list of promises fits an array");

        // 2. Let fulfillmentHandler be the following steps given arg:
        // 3. Let fulfillmentHandler be CreateBuiltinFunction(fulfillmentHandler, 1, "", « »).
        let fulfillment_handler = NativeFunction::create_closure(
            vm,
            WaitForAllFulfilled { state, promise_index },
            1,
            &name,
            Some(realm),
            None,
        );

        // 4. Perform PerformPromiseThen(promise, fulfillmentHandler, rejectionHandler).
        promise_object(*each_promise).perform_then(
            vm,
            Value::from_object(fulfillment_handler.upcast::<Object>()),
            Value::from_object(rejection_handler.upcast::<Object>()),
            None,
        );

        // 5. Set index to index + 1.
    }
}

/// Reject the first time any promise rejects, https://webidl.spec.whatwg.org/#wait-for-all
#[derive(Trace, Snapshot)]
pub(crate) struct WaitForAllRejected {
    #[snapshot("wait for all")]
    state: Gc<EmbedderCell<WaitForAll>>,
}

impl NativeClosure for WaitForAllRejected {
    fn call(&self, vm: &Vm) -> libjs_rust::api::ThrowCompletionOr<Value> {
        let state = self.state;
        // 1. If rejected is true, abort these steps.
        if state.rejected.get() {
            return Ok(Value::UNDEFINED);
        }

        // 2. Set rejected to true.
        state.rejected.set(true);

        // 3. Perform failureSteps given arg.
        // NB: A promise waited for can be of another world than the realm, whose script gets the reason as its own
        //     world sees it.
        state.failure_steps(vm, value_for_world_of_realm(vm, state.realm, vm.argument(0)));
        Ok(Value::UNDEFINED)
    }
}

/// Set result[promiseIndex] and count the fulfillment, https://webidl.spec.whatwg.org/#wait-for-all
#[derive(Trace, Snapshot)]
pub(crate) struct WaitForAllFulfilled {
    #[snapshot("wait for all")]
    state: Gc<EmbedderCell<WaitForAll>>,
    #[snapshot("promiseIndex")]
    promise_index: u32,
}

impl NativeClosure for WaitForAllFulfilled {
    fn call(&self, vm: &Vm) -> libjs_rust::api::ThrowCompletionOr<Value> {
        let Self { state, promise_index } = *self;
        // 1. Set result[promiseIndex] to arg.
        // NB: As the reason of failureSteps, the value is as script of the world of the realm sees it.
        if let WaitForAllSteps::SettlePromise { result, .. } = &state.steps {
            let value = value_for_world_of_realm(vm, state.realm, vm.argument(0));
            result
                .create_data_property(vm, &PropertyKey::from(promise_index), value, None, None)
                .must();
        }

        // 2. Set fullfilledCount to fullfilledCount + 1.
        state.fulfilled_count.set(state.fulfilled_count.get() + 1);

        // 3. If fullfilledCount equals total, then perform successSteps given result.
        if state.fulfilled_count.get() == state.total {
            state.success_steps(vm);
        }
        Ok(Value::UNDEFINED)
    }
}

/// Queues a microtask that performs the steps with the captures,
/// https://html.spec.whatwg.org/multipage/webappapis.html#queue-a-microtask
pub(crate) fn queue_a_microtask<C: Trace + Copy + 'static>(vm: &Vm, realm: Gc<Realm>, captures: C, steps: fn(&Vm, C)) {
    let function = NativeFunction::create_closure(
        vm,
        Microtask { captures, steps },
        0,
        const { &PropertyKey::from_constant_string("") },
        Some(realm),
        None,
    );
    queue_a_microtask_to_call(vm, realm, function.upcast::<Object>());
}

#[derive(Trace)]
pub(crate) struct Microtask<C: Trace> {
    captures: C,
    #[gc(untraced)]
    steps: fn(&Vm, C),
}

impl<C: Trace + Copy + 'static> NativeClosure for Microtask<C> {
    fn call(&self, vm: &Vm) -> libjs_rust::api::ThrowCompletionOr<Value> {
        (self.steps)(vm, self.captures);
        Ok(Value::UNDEFINED)
    }
}

/// Steps with what they capture, which run once, later, from a task or in parallel. They run as C++ code would, with
/// no function of their own on the stack.
trait DeferredSteps: Trace {
    fn run(&self, vm: &Vm);
}

struct CapturedSteps<C> {
    captures: C,
    steps: fn(&Vm, C),
}

// SAFETY: The steps are a plain function, which holds no cells.
unsafe impl<C: Trace> Trace for CapturedSteps<C> {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        self.captures.trace(visitor);
    }
}

impl<C: Trace + Clone + 'static> DeferredSteps for CapturedSteps<C> {
    fn run(&self, vm: &Vm) {
        (self.steps)(vm, self.captures.clone());
    }
}

/// Captured steps that run with an execution context of the realm on the stack.
struct CapturedStepsInRealm<C> {
    realm: Gc<Realm>,
    steps: CapturedSteps<C>,
}

// SAFETY: The realm and what the steps capture are all the cells this holds.
unsafe impl<C: Trace> Trace for CapturedStepsInRealm<C> {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        self.realm.trace(visitor);
        self.steps.trace(visitor);
    }
}

impl<C: Trace + Clone + 'static> DeferredSteps for CapturedStepsInRealm<C> {
    fn run(&self, vm: &Vm) {
        with_temporary_execution_context_and_callbacks(self.realm, || self.steps.run(vm));
    }
}

/// The cell that keeps deferred steps and what they capture alive until they run.
pub(crate) struct PendingSteps(RefCell<Option<Box<dyn DeferredSteps>>>, StepsAreOf);

/// Whom deferred steps belong to, for what a page snapshot has to say about them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepsAreOf {
    /// They run if a fetch is stopped or ends, so they are of no use once it is over.
    EndOfFetch,
    SomethingElse,
}

impl PendingSteps {
    pub(crate) fn are_of(&self) -> StepsAreOf {
        self.1
    }

    pub(crate) fn have_run(&self) -> bool {
        self.0.borrow().is_none()
    }
}

// SAFETY: The steps that have not run are all the cells this reaches.
unsafe impl Trace for PendingSteps {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        // SAFETY: Nothing takes the steps while a collection traces them.
        if let Some(steps) = unsafe { ref_cell_for_trace(&self.0) } {
            steps.trace(visitor);
        }
    }
}

static PENDING_STEPS_CLASS: EmbedderClass<PendingSteps> = EmbedderClass::new("PendingSteps");

impl EmbedderValue for PendingSteps {
    const CLASS: &'static EmbedderClass<Self> = &PENDING_STEPS_CLASS;
}

trait Waiting: Kept {
    fn as_any(&self) -> &dyn core::any::Any;
    fn run(&self, vm: &Vm);
}

impl<S: OnceAlgorithm> Waiting for S {
    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn run(&self, vm: &Vm) {
        self.clone().run(vm);
    }
}

struct WaitingSteps(RefCell<Option<Box<dyn Waiting>>>);

// SAFETY: As for PendingSteps, the cell keeps the captures alive until the call returns.
unsafe impl Trace for WaitingSteps {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        // SAFETY: Nothing takes the steps while a collection traces them.
        if let Some(steps) = unsafe { ref_cell_for_trace(&self.0) } {
            steps.trace(visitor);
        }
    }
}

static WAITING_STEPS_CLASS: EmbedderClass<WaitingSteps> = EmbedderClass::new("WaitingSteps");

impl WaitingSteps {
    fn allocate(vm: &Vm, steps: impl OnceAlgorithm) -> Gc<EmbedderCell<Self>> {
        WAITING_STEPS_CLASS.allocate(vm, |_| Self(RefCell::new(Some(Box::new(steps)))))
    }
}

impl EmbedderValue for WaitingSteps {
    const CLASS: &'static EmbedderClass<Self> = &WAITING_STEPS_CLASS;
}

fn steps_of_type<S: 'static>(steps: &dyn core::any::Any) -> &S {
    steps.downcast_ref().expect("the kind of a cell is that of its steps")
}

/// Steps of type S that run once, of a timer for example.
struct OnceStepsOf<S>(PhantomData<S>);

impl<S: OnceAlgorithm + SnapshotField> StateOfEmbedderCell for OnceStepsOf<S> {
    type Value = WaitingSteps;

    fn wire() -> Wire {
        S::wire()
    }

    fn write(cell: &WaitingSteps, writer: &mut Writer<'_>) {
        if let Some(steps) = &*cell.0.borrow() {
            steps_of_type::<S>(steps.as_any()).write(writer);
        }
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<WaitingSteps, Refusal> {
        Ok(WaitingSteps(RefCell::new(Some(Box::new(S::read(loader, wire)?)))))
    }
}

/// For the list of waiting steps: steps that OnceSteps::new() was given.
pub(super) const fn once<S: OnceAlgorithm + SnapshotField>(name: &'static str) -> Kind {
    kind_of_embedder_cell_with::<OnceStepsOf<S>>(name)
}

/// Steps that ran, which somebody still refers to.
struct StepsThatRan;

impl StateOfEmbedderCell for StepsThatRan {
    type Value = WaitingSteps;

    fn wire() -> Wire {
        Wire::Record(Vec::new())
    }

    fn write(_: &WaitingSteps, _: &mut Writer<'_>) {}

    fn read(_: &mut Loader<'_>, _: &Wire) -> Result<WaitingSteps, Refusal> {
        Ok(WaitingSteps(RefCell::new(None)))
    }
}

static STEPS_THAT_RAN: Kind = kind_of_embedder_cell_with::<StepsThatRan>("steps that ran");

/// The kinds of cells that hold steps, besides those that the list of waiting steps defines.
pub(crate) static KINDS_OF_WAITING_CELLS: [&Kind; 2] = [&PROMISE_FOR_WAIT_FOR_ALL, &STEPS_THAT_RAN];

/// The kind of a cell that holds steps, or why no file has them. None if the cell is another one.
pub(crate) fn kind_of_waiting_cell(cell: Gc<CellHeader>) -> Option<Result<&'static Kind, Obstacle>> {
    if let Some(cell) = cell.downcast::<EmbedderCell<WaitingSteps>>() {
        return Some(match &*cell.0.borrow() {
            Some(steps) => native_steps::kind_of_steps(steps.as_ref()),
            None => Ok(&STEPS_THAT_RAN),
        });
    }
    let cell = cell.downcast::<EmbedderCell<WaitForAll>>()?;
    Some(match &cell.steps {
        WaitForAllSteps::SettlePromise { .. } => Ok(&PROMISE_FOR_WAIT_FOR_ALL),
        WaitForAllSteps::Steps(steps) => native_steps::kind_of_steps(steps.as_ref()),
    })
}

/// What a page loses with a cell of steps that nothing in its file refers to: whoever holds it has no place for it there.
pub(crate) fn what_is_lost_with_waiting_steps(cell: Gc<CellHeader>) -> Option<Obstacle> {
    let cell = cell.downcast::<EmbedderCell<WaitingSteps>>()?;
    let steps = cell.0.borrow();
    let steps = steps.as_ref()?;
    let name = steps.name();
    match steps.answer() {
        native_steps::Answer::MadeAgain(_) => None,
        native_steps::Answer::Written(_) | native_steps::Answer::PartOf(_) => {
            Some(format!("{name}: waits, and nothing in the page's file would tell").into())
        }
        _ => native_steps::kind_of_steps(steps.as_ref()).err(),
    }
}

/// A single invocation shared by the waiter's copies, including those held outside the heap.
#[derive(Clone, Copy, Trace, Snapshot)]
pub(crate) struct OnceSteps(#[snapshot("steps")] Gc<EmbedderCell<WaitingSteps>>);

impl OnceSteps {
    pub(crate) fn new<S: OnceAlgorithm>(vm: &Vm, steps: S) -> Self {
        Self(WaitingSteps::allocate(vm, steps))
    }

    /// The steps, if they are of the type and did not run.
    pub(crate) fn downcast<S: OnceAlgorithm + Clone>(self) -> Option<S> {
        let steps = self.0.0.borrow();
        steps.as_ref()?.as_any().downcast_ref::<S>().cloned()
    }

    /// Whether a loaded page makes them again with what they belong to.
    pub(crate) fn are_made_again(self) -> bool {
        let steps = self.0.0.borrow();
        steps
            .as_ref()
            .is_some_and(|steps| matches!(steps.answer(), native_steps::Answer::MadeAgain(_)))
    }

    pub(crate) fn rooted(self) -> RootedOnceSteps {
        RootedOnceSteps(CellRoot::new(self.0))
    }

    pub(crate) fn run(self, vm: &Vm) {
        self.0.0.borrow().as_ref().expect("waiting steps run once").run(vm);
        self.0.0.take();
    }
}

pub(crate) fn timer_steps(vm: &Vm, steps: impl OnceAlgorithm) -> *mut c_void {
    WaitingSteps::allocate(vm, steps).as_ptr().cast()
}

pub(crate) unsafe extern "C" fn run_single_shot_timer(cell: *mut c_void) {
    // SAFETY: The timer passes the WaitingSteps cell it was given and keeps it alive.
    let (vm, cell) = unsafe {
        (
            crate::bindings::cpp_cell::vm_of_cell(cell),
            Gc::from_non_null(NonNull::new_unchecked(cell.cast())),
        )
    };
    OnceSteps(cell).run(vm);
}

/// A restartable timer keeps its captures between firings, including when it is stopped.
pub(crate) unsafe extern "C" fn run_restartable_timer(cell: *mut c_void, _: usize) {
    // SAFETY: The timer passes the WaitingSteps cell it was given and keeps it alive.
    let (vm, cell) = unsafe {
        (
            crate::bindings::cpp_cell::vm_of_cell(cell),
            Gc::from_non_null(NonNull::new_unchecked(cell.cast::<EmbedderCell<WaitingSteps>>())),
        )
    };
    cell.0
        .borrow()
        .as_ref()
        .expect("a restartable timer retains its steps")
        .run(vm);
}

pub(crate) struct RootedOnceSteps(CellRoot<EmbedderCell<WaitingSteps>>);

impl RootedOnceSteps {
    pub(crate) fn run(self) {
        OnceSteps(self.0.cell()).run(Vm::of_this_thread());
    }
}

#[derive(Trace)]
struct ThreadPoolSteps<C: Trace + 'static, T: 'static> {
    captures: C,
    #[gc(untraced)]
    result: Rc<Cell<Option<T>>>,
    #[gc(untraced)]
    on_complete: fn(&Vm, C, T),
}

impl<C: Trace + Clone, T> Clone for ThreadPoolSteps<C, T> {
    fn clone(&self) -> Self {
        Self {
            captures: self.captures.clone(),
            result: self.result.clone(),
            on_complete: self.on_complete,
        }
    }
}

/// Runs `work` on the thread pool, and then `on_complete` with the captures and the result on the event loop of this
/// thread, unless the agent has gone away by then.
pub(crate) fn run_on_thread_pool<C: Trace + Clone + 'static, T: Send + 'static>(
    vm: &Vm,
    work: impl FnOnce() -> T + Send + 'static,
    captures: C,
    on_complete: fn(&Vm, C, T),
) {
    let result = Rc::new(Cell::new(None));
    let captures = ThreadPoolSteps {
        captures,
        result: result.clone(),
        on_complete,
    };
    // NB: A page whose steps wait for the thread pool is not saved until they ran.
    let steps = allocate_pending_steps(
        vm,
        StepsAreOf::SomethingElse,
        captures,
        |vm, steps: ThreadPoolSteps<C, T>| {
            let result = steps.result.take().expect("the work has a result");
            (steps.on_complete)(vm, steps.captures, result);
        },
    );
    let steps = CellRoot::new(steps);
    libweb_rust::thread_pool::run_on_thread_pool(work, move |value| {
        result.set(Some(value));
        // SAFETY: The root keeps the cell of the steps alive.
        unsafe { run_pending_steps(steps.cell().as_ptr().cast()) };
    });
}

pub(crate) fn pending_steps<C: Trace + Clone + 'static>(vm: &Vm, captures: C, steps: fn(&Vm, C)) -> *mut c_void {
    pending_steps_of(vm, StepsAreOf::SomethingElse, captures, steps)
}

/// As pending_steps(), for the steps that a fetch controller runs if its fetch is stopped or ends.
pub(crate) fn pending_steps_of_fetch<C: Trace + Clone + 'static>(
    vm: &Vm,
    captures: C,
    steps: fn(&Vm, C),
) -> *mut c_void {
    pending_steps_of(vm, StepsAreOf::EndOfFetch, captures, steps)
}

fn pending_steps_of<C: Trace + Clone + 'static>(
    vm: &Vm,
    of: StepsAreOf,
    captures: C,
    steps: fn(&Vm, C),
) -> *mut c_void {
    allocate_pending_steps(vm, of, captures, steps).as_ptr().cast()
}

fn allocate_pending_steps<C: Trace + Clone + 'static>(
    vm: &Vm,
    of: StepsAreOf,
    captures: C,
    steps: fn(&Vm, C),
) -> Gc<EmbedderCell<PendingSteps>> {
    PENDING_STEPS_CLASS.allocate(vm, |_| {
        let steps: Box<dyn DeferredSteps> = Box::new(CapturedSteps { captures, steps });
        PendingSteps(RefCell::new(Some(steps)), of)
    })
}

pub(crate) unsafe extern "C" fn run_pending_steps(cell: *mut c_void) {
    // SAFETY: LibWeb passes the cell that pending_steps() made, which it kept alive.
    let (vm, cell) = unsafe {
        (
            crate::bindings::cpp_cell::vm_of_cell(cell),
            Gc::from_non_null(NonNull::new_unchecked(cell.cast::<EmbedderCell<PendingSteps>>())),
        )
    };
    cell.0.borrow().as_ref().expect("deferred steps run once").run(vm);
    cell.0.take();
}

/// Defers steps to the event loop without pushing an execution context.
pub(crate) fn deferred_invoke<C: Trace + Clone + 'static>(vm: &Vm, captures: C, steps: fn(&Vm, C)) {
    let cell = pending_steps(vm, captures, steps);
    // SAFETY: The cell is live.
    unsafe { web_bindings_deferred_invoke(cell, run_pending_steps) };
}

/// Performs the steps with the captures in parallel, https://html.spec.whatwg.org/multipage/infrastructure.html#in-parallel,
/// with an execution context of the realm on the stack.
// NB: The context is of the realm itself, not of the realm of its settings object, which for a realm of a wrapper world
//     other than the main one is the principal realm of the main world.
pub(crate) fn in_parallel<C: Trace + Clone + 'static>(vm: &Vm, realm: Gc<Realm>, captures: C, steps: fn(&Vm, C)) {
    let cell = PENDING_STEPS_CLASS.allocate(vm, |_| {
        let steps: Box<dyn DeferredSteps> = Box::new(CapturedStepsInRealm {
            realm,
            steps: CapturedSteps { captures, steps },
        });
        PendingSteps(RefCell::new(Some(steps)), StepsAreOf::SomethingElse)
    });
    // SAFETY: The cell is live.
    unsafe { web_bindings_deferred_invoke(cell.as_ptr().cast(), run_pending_steps) };
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#queue-a-task
pub(crate) fn queue_a_task<C: Trace + Clone + 'static>(
    vm: &Vm,
    task_source: TaskSource,
    captures: C,
    steps: fn(&Vm, C),
) {
    let cell = pending_steps(vm, captures, steps);
    // SAFETY: The cell is live, and is the one that the steps take.
    unsafe { queue_a_task_with_cell(task_source, cell, run_pending_steps) };
}

/// Queues a task on the task source that runs the steps with the cell, which it keeps alive until then.
///
/// # Safety
///
/// `cell` must be a live cell of the type that the steps take.
pub(crate) unsafe fn queue_a_task_with_cell(
    task_source: TaskSource,
    cell: *mut c_void,
    steps: unsafe extern "C" fn(*mut c_void),
) {
    // SAFETY: Guaranteed by the caller.
    unsafe { web_bindings_queue_a_task(task_source as u8, cell, steps) };
}

/// Queues a global task on the task source, given the global object, that performs the steps with the captures,
/// https://html.spec.whatwg.org/multipage/webappapis.html#queue-a-global-task. As with queue_a_task(), the steps run
/// with no execution context of their own on the stack.
pub(crate) fn queue_a_global_task<C: Trace + Clone + 'static>(
    vm: &Vm,
    global: Gc<Object>,
    task_source: TaskSource,
    captures: C,
    steps: fn(&Vm, C),
) -> TaskId {
    queue_a_global_task_with_priority(vm, global, task_source, TaskPriority::Normal, captures, steps)
}

/// Queues a global task as queue_a_global_task() does, with the priority.
pub(crate) fn queue_a_global_task_with_priority<C: Trace + Clone + 'static>(
    vm: &Vm,
    global: Gc<Object>,
    task_source: TaskSource,
    priority: TaskPriority,
    captures: C,
    steps: fn(&Vm, C),
) -> TaskId {
    let cell = pending_steps(vm, captures, steps);
    let global_settings_object = relevant_settings_object(global);
    // SAFETY: The settings object and the cell are live.
    TaskId(unsafe {
        web_bindings_queue_a_global_task(
            global_settings_object.as_ptr(),
            task_source as i32,
            priority,
            cell,
            core::ptr::null_mut(),
            run_pending_steps,
        )
    })
}

/// Queues a global task on the unique task source, given the global object of the settings object, that performs the
/// steps with the captures as queue_a_global_task() does.
pub(crate) fn queue_a_global_task_on_unique_task_source<C: Trace + Clone + 'static>(
    vm: &Vm,
    global_settings_object: &CppEnvironmentSettingsObject,
    task_source: &UniqueTaskSource,
    captures: C,
    steps: fn(&Vm, C),
) {
    let cell = pending_steps(vm, captures, steps);
    // SAFETY: The settings object and the cell are live.
    unsafe {
        web_bindings_queue_a_global_task(
            global_settings_object.as_ptr(),
            task_source.id(),
            TaskPriority::Normal,
            cell,
            core::ptr::null_mut(),
            run_pending_steps,
        )
    };
}

/// Queues a global task as queue_a_global_task() does. If the document of the global object is destroyed before the task
/// runs, the discard steps are performed with the captures instead.
pub(crate) fn queue_a_global_task_with_discard_steps<C: Trace + Clone + 'static>(
    vm: &Vm,
    global: Gc<Object>,
    task_source: TaskSource,
    captures: C,
    steps: fn(&Vm, C),
    discard_steps: fn(&Vm, C),
) {
    let cell = pending_steps(vm, captures.clone(), steps);
    let discard_cell = pending_steps(vm, captures, discard_steps);
    let global_settings_object = relevant_settings_object(global);
    // SAFETY: The settings object and the cells are live.
    unsafe {
        web_bindings_queue_a_global_task(
            global_settings_object.as_ptr(),
            task_source as i32,
            TaskPriority::Normal,
            cell,
            discard_cell,
            run_pending_steps,
        )
    };
}

/// Queues an element task on the task source given the element, that performs the steps with the captures,
/// https://html.spec.whatwg.org/multipage/webappapis.html#queue-an-element-task. As with queue_a_task(), the steps run
/// with no execution context of their own on the stack.
pub(crate) fn queue_an_element_task<C: Trace + Clone + 'static>(
    vm: &Vm,
    element: &DomNode,
    task_source: TaskSource,
    captures: C,
    steps: fn(&Vm, C),
) {
    // 1. Let global be element's relevant global object.
    // NB: The relevant settings object of the node document only names the global object that the task is queued for,
    //     which every world shares.
    let global_settings_object = settings_object_of_node_document(element.cell());

    // 2. Queue a global task given source, global, and steps.
    let cell = pending_steps(vm, captures, steps);
    // SAFETY: The settings object and the cell are live.
    unsafe {
        web_bindings_queue_a_global_task(
            global_settings_object.as_ptr(),
            task_source as i32,
            TaskPriority::Normal,
            cell,
            core::ptr::null_mut(),
            run_pending_steps,
        )
    };
}

/// Removes the tasks from the task queue of the event loop of the realm's agent.
pub(crate) fn remove_tasks(realm: Gc<Realm>, tasks: &[TaskId]) {
    let task_ids: Vec<u64> = tasks.iter().map(|task| task.0).collect();
    let settings_object = settings_object_of_realm(Vm::of_this_thread(), realm);
    // SAFETY: The settings object is live, and the task IDs are lent for the call.
    unsafe { web_bindings_remove_tasks(settings_object.as_ptr(), ak::Span::new(&task_ids)) };
}

/// The task that the event loop of the realm's agent is running.
pub(crate) fn currently_running_task(realm: Gc<Realm>) -> TaskId {
    let settings_object = settings_object_of_realm(Vm::of_this_thread(), realm);
    // SAFETY: The settings object is live.
    TaskId(unsafe { web_bindings_currently_running_task(settings_object.as_ptr()) })
}

/// The [[Promise]] of a promise capability that LibWeb created, which is a Promise.
pub(crate) fn promise_object(promise: WebIdlPromise) -> Gc<Promise> {
    promise
        .promise()
        .downcast::<Promise>()
        .expect("the promise of a capability that the bindings create is a Promise")
}
