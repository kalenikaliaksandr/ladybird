/*
 * Copyright (c) 2024, Andrew Kaster <andrew@ladybird.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! ServiceWorker, https://w3c.github.io/ServiceWorker/#serviceworker-interface

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::ptr::NonNull;

use ak::Utf16String;
use libjs_rust::api::{Gc, GcRefCell, MarkedVec, Realm, Trace, Value, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::conversions::UsvString;
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::realm_data::realm_data;
use crate::bindings::world::{self, BrandedCallContext, StoredValue};
use crate::dom::event::Event;
use crate::html::message_port::StructuredSerializeOptions;
use crate::html::structured_serialize::transfer_record::{TransferRecord, TransferRecordRef};
use crate::html::structured_serialize::{TransferListEntry, structured_serialize_with_transfer};
use crate::service_worker::{LiveObjects, ServiceWorkerDescriptor};
use crate::snapshot::prelude::*;

unsafe extern "C" {
    /// Sends the message to the service worker, with the realm's settings object as its source. LibWeb takes the
    /// record over.
    fn web_service_worker_post_message_to_service_worker(
        settings_object: *mut c_void,
        service_worker_id: u64,
        record: *mut c_void,
    );
}

// https://w3c.github.io/ServiceWorker/#enumdef-serviceworkerstate
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ServiceWorkerState {
    Parsed,
    Installing,
    Installed,
    Activating,
    Activated,
    Redundant,
}

impl ServiceWorkerState {
    pub(crate) fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Parsed),
            1 => Some(Self::Installing),
            2 => Some(Self::Installed),
            3 => Some(Self::Activating),
            4 => Some(Self::Activated),
            5 => Some(Self::Redundant),
            _ => None,
        }
    }
}

// https://w3c.github.io/ServiceWorker/#serviceworker-interface
#[derive(Trace)]
pub(crate) struct ServiceWorker {
    event_target: CppEventTarget,
    realm: Gc<Realm>,

    /// The id of the service worker that the object represents.
    id: u64,
    #[gc(untraced)]
    script_url: UsvString,
    #[gc(untraced)]
    state: Cell<ServiceWorkerState>,

    /// The messages for the service worker of an object of a saved page, until the Hub said whether that is still the one
    /// with the id.
    messages_until_worker_is_known: GcRefCell<Option<Vec<TransferRecordRef>>>,
}

impl Wrappable for ServiceWorker {
    fn created(this: Ref<Self>, vm: &Vm) {
        this.event_target.set_owner(this);
        SERVICE_WORKER_OBJECTS.with_borrow_mut(|objects| objects.add(vm, this));

        // 3. Set objectMap[serviceWorker] to serviceWorkerObj.
        realm_data(vm, this.realm)
            .service_worker_objects
            .borrow_mut(vm)
            .push(this);
    }

    fn relevant_realm(&self) -> Option<Gc<Realm>> {
        Some(self.realm)
    }

    fn cpp_parent(&self) -> Option<NonNull<c_void>> {
        self.event_target.as_cpp_parent()
    }
}

thread_local! {
    static SERVICE_WORKER_OBJECTS: RefCell<LiveObjects<ServiceWorker>> = const { RefCell::new(LiveObjects::new()) };
}

pub(crate) fn forget_service_worker_objects_of_agent() {
    SERVICE_WORKER_OBJECTS.with_borrow_mut(LiveObjects::clear);
}

impl ServiceWorker {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn script_url_string(&self) -> String {
        self.script_url.to_utf8()
    }

    // https://w3c.github.io/ServiceWorker/#dom-serviceworker-scripturl
    pub(crate) fn script_url(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<UsvString> {
        // The scriptURL getter steps are to return the service worker's serialized script url.
        Ok(self.script_url.clone())
    }

    // https://w3c.github.io/ServiceWorker/#dom-serviceworker-state
    pub(crate) fn state(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<ServiceWorkerState> {
        // The state attribute must return the value (in ServiceWorkerState enumeration) to which it was last set.
        Ok(self.state.get())
    }

    // https://w3c.github.io/ServiceWorker/#service-worker-postmessage
    pub(crate) fn post_message<'w>(
        &self,
        cx: &mut BrandedCallContext<'w>,
        message: world::Value<'w>,
        transfer: MarkedVec<'_, StoredValue>,
    ) -> WebIdlResult<()> {
        // 1. Let options be «[ "transfer" → transfer ]».
        // 2. Invoke postMessage(message, options) with message and options as the arguments.
        self.post_message_steps(cx, message.raw(), &transfer.values())
    }

    // https://w3c.github.io/ServiceWorker/#service-worker-postmessage-options
    pub(crate) fn post_message_with_options<'w>(
        &self,
        cx: &mut BrandedCallContext<'w>,
        message: world::Value<'w>,
        options: StructuredSerializeOptions<'_>,
    ) -> WebIdlResult<()> {
        self.post_message_steps(cx, message.raw(), &options.transfer.values())
    }

    // https://w3c.github.io/ServiceWorker/#service-worker-postmessage-options
    fn post_message_steps(
        &self,
        cx: &BrandedCallContext<'_>,
        message: Value,
        transfer: &[impl TransferListEntry],
    ) -> WebIdlResult<()> {
        // 1. Let serviceWorker be the service worker represented by this.
        // 2. Let incumbentSettings be the incumbent settings object.
        // 3. Let incumbentGlobal be incumbentSettings's global object.
        // NB: LibWeb reads the settings object when it sends the message.

        // 4. Let serializeWithTransferResult be StructuredSerializeWithTransfer(message, options["transfer"]). Rethrow
        //    any exceptions.
        let serialize_with_transfer_result = structured_serialize_with_transfer(cx, message, transfer)?;

        if let Some(messages) = &mut *self.messages_until_worker_is_known.borrow_mut(cx.vm()) {
            messages.push(serialize_with_transfer_result);
            return Ok(());
        }
        self.send_message(cx.vm(), serialize_with_transfer_result);
        Ok(())
    }

    // https://w3c.github.io/ServiceWorker/#service-worker-postmessage-options
    fn send_message(&self, vm: &Vm, serialize_with_transfer_result: TransferRecordRef) {
        // 5. If the result of running the Should Skip Event algorithm with "message" and serviceWorker is true, then
        //    return.
        // 6. Run these substeps in parallel:
        // NB: The Hub runs step 5 and the substeps, and the service worker's process queues the task.
        // SAFETY: The realm is live, and LibWeb takes the record over.
        unsafe {
            web_service_worker_post_message_to_service_worker(
                settings_object_of_realm(Vm::of_this_thread(), self.realm).as_ptr(),
                self.id,
                TransferRecord::into_cpp(serialize_with_transfer_result, vm).into_raw(),
            );
        }
    }

    /// Tells the object of a saved page what its service worker is now, or None if there is none with its id and script
    /// URL any more.
    pub(crate) fn worker_is_known(&self, vm: &Vm, worker: Option<&ServiceWorkerDescriptor>) {
        // NB: Sending one allocates.
        let to_send = MarkedVec::new(vm);
        match &*self.messages_until_worker_is_known.borrow() {
            Some(messages) => to_send.extend_from_slice(messages),
            None => return,
        }
        *self.messages_until_worker_is_known.borrow_mut(vm) = None;
        for &message in to_send.values().iter() {
            if worker.is_some() {
                self.send_message(vm, message);
            } else {
                TransferRecord::discard(message);
            }
        }
        let state = worker.map_or(ServiceWorkerState::Redundant, |worker| worker.state);
        if self.state.replace(state) != state {
            self.fire_statechange();
        }
    }

    fn fire_statechange(&self) {
        let event = Event::create("statechange", false, false, false);
        event.core().set_is_trusted(true);
        self.event_target.dispatch_event(event);
    }

    pub(crate) fn is_the_one_of(&self, worker: &ServiceWorkerDescriptor) -> bool {
        self.id == worker.id && self.script_url_string() == worker.script_url
    }
}

// https://w3c.github.io/ServiceWorker/#get-the-service-worker-object
pub(crate) fn get_the_service_worker_object(
    vm: &Vm,
    realm: Gc<Realm>,
    service_worker: &ServiceWorkerDescriptor,
) -> Ref<ServiceWorker> {
    // 1. Let objectMap be environment's service worker object map.
    let data = realm_data(vm, realm);
    if let Some(service_worker_object) = data
        .service_worker_objects
        .borrow()
        .iter()
        .find(|object| object.is_the_one_of(service_worker))
    {
        // 3. Return objectMap[serviceWorker].
        return *service_worker_object;
    }

    // 2. If objectMap[serviceWorker] does not exist, then:
    // 1. Let serviceWorkerObj be a new ServiceWorker in environment's Realm, and associate it with serviceWorker.
    // 2. Set serviceWorkerObj's state to serviceWorker's state.
    let service_worker_object = allocate(vm, |_| ServiceWorker {
        event_target: CppEventTarget::new(),
        realm,
        id: service_worker.id,
        script_url: UsvString::from_utf8(&service_worker.script_url),
        state: Cell::new(service_worker.state),
        messages_until_worker_is_known: GcRefCell::new(None),
    });

    // 3. Return objectMap[serviceWorker].
    service_worker_object
}

// https://w3c.github.io/ServiceWorker/#update-state-algorithm
pub(crate) fn service_worker_state_changed(vm: &Vm, realm: Gc<Realm>, worker: &ServiceWorkerDescriptor) {
    // 4. For each settingsObject of settingsObjects, queue a task on settingsObject's responsible event loop in the DOM
    //    manipulation task source to run the following steps:
    let objects = SERVICE_WORKER_OBJECTS.with_borrow(|objects| {
        objects.matching(vm, |object| {
            settings_object_of_realm(vm, object.realm).realm() == realm && object.id == worker.id
        })
    });

    // 1. Let objectMap be settingsObject's service worker object map.
    // 2. If objectMap[worker] does not exist, then abort these steps.
    // 3. Let workerObj be objectMap[worker].
    for worker_object in objects.values().iter() {
        // 4. Set workerObj's state to state.
        worker_object.state.set(worker.state);

        // 5. Fire an event named statechange at workerObj.
        worker_object.fire_statechange();
    }
}

named_values!(ServiceWorkerState {
    ServiceWorkerState::Parsed => "parsed",
    ServiceWorkerState::Installing => "installing",
    ServiceWorkerState::Installed => "installed",
    ServiceWorkerState::Activating => "activating",
    ServiceWorkerState::Activated => "activated",
    ServiceWorkerState::Redundant => "redundant",
});

/// https://w3c.github.io/ServiceWorker/#serviceworker-interface
#[derive(Snapshot)]
pub(crate) struct SavedServiceWorker {
    #[snapshot("event target")]
    event_target: CppEventTarget,
    /// The number that the browser has for the service worker in its store.
    #[snapshot("id")]
    id: u64,
    #[snapshot("script url")]
    script_url: Utf16String,
    #[snapshot("state")]
    state: ServiceWorkerState,
}

impl SavedInterface for ServiceWorker {
    type Saved = SavedServiceWorker;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        let Self {
            event_target,
            realm: made_again!("that of the record"),
            id,
            script_url,
            state,
            messages_until_worker_is_known,
        } = self;
        if messages_until_worker_is_known.borrow().is_some() {
            writer.refuse_for_now(crate::snapshot::service_workers::REQUEST_IS_UNDER_WAY);
        }
        SavedServiceWorker {
            event_target: event_target.clone(),
            id: *id,
            script_url: script_url.clone().into(),
            state: state.get(),
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            event_target: saved.event_target,
            realm: loader.realm(),
            id: saved.id,
            script_url: UsvString::from_utf16_string(&saved.script_url),
            state: Cell::new(saved.state),
            messages_until_worker_is_known: GcRefCell::new(Some(Vec::new())),
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: The record of the window says which objects are in its map.
        Ok(())
    }
}
