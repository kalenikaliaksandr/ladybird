/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The callbacks of the event listeners that LibWeb creates for itself, whose objects are built-in functions.

use ak::Utf16FlyString;
use libjs_rust::api::native_steps::{Answer, Listed, NativeClosure};
use libjs_rust::api::{Gc, NativeFunction, Object, PropertyKey, ThrowCompletionOr, Trace, Value, Vm};
use libweb_rust::dom::bindings::{self as dom_bindings, ListenerSteps};
use libweb_rust::dom::node::NodeCell;

use crate::bindings::callback::CallbackInterface;
use crate::bindings::cpp_cell::{CppCell, WeakCppCell};
use crate::bindings::dom_node::DomNode;
use crate::bindings::environment_settings_object::{CppEnvironmentSettingsObject, settings_object_of_realm};
use crate::bindings::interface::realm_of_node_document;
use crate::bindings::world::on_main_thread;
use crate::dom::event::AnyEvent;
use crate::dom::event_target::{FlattenedOptions, add_an_event_listener};

/// What an event listener of LibWeb does with an event, and what it captures.
pub(crate) trait NativeEventListener: Listed {
    fn handle_event(&self, vm: &Vm, event: AnyEvent);
}

/// The behaviour of the built-in function of an event listener of LibWeb. It runs the steps with the event that its
/// first argument is the wrapper of, or does nothing if it is not one, and returns undefined.
#[derive(Trace)]
pub(crate) struct NativeEventListenerFunction<S: Listed>(S);

impl<S: Listed> NativeEventListenerFunction<S> {
    pub(crate) fn steps(&self) -> &S {
        &self.0
    }
}

impl<S: NativeEventListener> NativeClosure for NativeEventListenerFunction<S> {
    fn call(&self, vm: &Vm) -> ThrowCompletionOr<Value> {
        if let Some(event) = AnyEvent::of_value(vm.argument(0)) {
            self.0.handle_event(vm, event);
        }
        Ok(Value::UNDEFINED)
    }
}

/// A callback whose object is CreateBuiltinFunction(behaviour, 0, "", « », realm) in the realm of the settings object,
/// which is its callback context.
fn create_native_callback(
    vm: &Vm,
    settings_object: &CppEnvironmentSettingsObject,
    behaviour: impl NativeClosure,
) -> CallbackInterface {
    let function = NativeFunction::create_closure(
        vm,
        behaviour,
        0,
        const { &PropertyKey::from_constant_string("") },
        Some(settings_object.realm()),
        None,
    );
    CallbackInterface::create(vm, function.upcast(), settings_object)
}

/// Runs `steps` with each event of the type `event_type` at `target`.
pub(crate) fn add_native_event_listener(
    vm: &Vm,
    target: &NodeCell,
    event_type: Utf16FlyString,
    steps: impl NativeEventListener,
) {
    let settings_object = settings_object_of_realm(vm, realm_of_node_document(target));
    let callback = create_native_callback(vm, &settings_object, NativeEventListenerFunction(steps));
    let callback = callback.cell();
    add_an_event_listener(
        vm,
        dom_bindings::event_target_of_node(target),
        event_type,
        Some((callback.callback_object(), callback.callback_context())),
        Some(callback),
        FlattenedOptions::default(),
    );
}

#[derive(Trace)]
pub(crate) struct ElementListener {
    #[gc(untraced = "the reference is weak")]
    element: WeakCppCell,
    #[gc(untraced)]
    steps: ListenerSteps,
}

impl NativeEventListener for ElementListener {
    fn handle_event(&self, vm: &Vm, event: AnyEvent) {
        // SAFETY: The weak reference is to a node.
        let element = self
            .element
            .get()
            .and_then(|cell| unsafe { DomNode::from_ptr(cell.as_ptr()) });
        if let Some(element) = element {
            self.steps.run(on_main_thread(vm), element.cell(), event.cell());
        }
    }
}

/// Runs `steps` for `element` with each event of the type `event_type` at `target`, which does not keep the element
/// alive.
pub(crate) fn listen_for_events(
    target: &NodeCell,
    event_type: Utf16FlyString,
    element: &NodeCell,
    steps: ListenerSteps,
) {
    let vm = Vm::of_this_thread();
    // SAFETY: The element is live.
    let element = unsafe { CppCell::from_raw(DomNode::from(element).as_ptr()) };
    let listener = ElementListener {
        element: WeakCppCell::new(vm, &element),
        steps,
    };
    add_native_event_listener(vm, target, event_type, listener);
}

/// Whether the object is the callback of a listener that the engine added for itself, and adds again with what it is for.
pub(crate) fn is_callback_of_engine(callback: Gc<Object>) -> bool {
    let function = callback.downcast::<NativeFunction>();
    let steps = function.as_ref().and_then(|function| function.steps());
    steps.is_some_and(|steps| matches!(steps.answer(), Answer::MadeAgain(_)))
}
