/*
 * Copyright (c) 2024, Tim Ledbetter <tim.ledbetter@ladybird.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! ServiceWorkerRegistration, https://w3c.github.io/ServiceWorker/#serviceworkerregistration-interface

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::ptr::NonNull;

use ak::Utf16String;
use libjs_rust::api::{Gc, Realm, RecordedCell, Trace, Vm};

use crate::bindings::conversions::UsvString;
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::global_object::service_worker_global_scope_from_global_object;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::realm_data::realm_data;
use crate::bindings::world::{self, BrandedCallContext, StoredPromise};
use crate::bindings::{Exception, WebIdlResult};
use crate::dom::event::Event;
use crate::html::worker::WorkerType;
use crate::service_worker::navigation_preload_manager::NavigationPreloadManager;
use crate::service_worker::service_worker::{ServiceWorker, ServiceWorkerState, get_the_service_worker_object};
use crate::service_worker::service_worker_container::{ServiceWorkerJobType, schedule_job};
use crate::service_worker::{LiveObjects, ServiceWorkerDescriptor, ServiceWorkerRegistrationSnapshot};
use crate::snapshot::prelude::*;

// https://w3c.github.io/ServiceWorker/#enumdef-serviceworkerupdateviacache
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ServiceWorkerUpdateViaCache {
    #[default]
    Imports,
    All,
    None,
}

impl ServiceWorkerUpdateViaCache {
    pub(crate) fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Imports),
            1 => Some(Self::All),
            2 => Some(Self::None),
            _ => None,
        }
    }
}

// https://w3c.github.io/ServiceWorker/#serviceworkerregistration-interface
#[derive(Trace)]
pub(crate) struct ServiceWorkerRegistration {
    event_target: CppEventTarget,
    realm: Gc<Realm>,

    // https://w3c.github.io/ServiceWorker/#serviceworkerregistration-service-worker-registration
    // NB: That of a saved page may have another one by now.
    #[gc(untraced)]
    id: Cell<u64>,
    #[gc(untraced)]
    scope_url: UsvString,
    #[gc(untraced)]
    update_via_cache: Cell<ServiceWorkerUpdateViaCache>,

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-installing
    installing: RecordedCell<Option<Ref<ServiceWorker>>>,
    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-waiting
    waiting: RecordedCell<Option<Ref<ServiceWorker>>>,
    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-active
    active: RecordedCell<Option<Ref<ServiceWorker>>>,

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-navigationpreload
    navigation_preload: RecordedCell<Option<Ref<NavigationPreloadManager>>>,
}

impl Wrappable for ServiceWorkerRegistration {
    fn created(this: Ref<Self>, vm: &Vm) {
        this.event_target.set_owner(this);
        REGISTRATION_OBJECTS.with_borrow_mut(|objects| objects.add(vm, this));
    }

    fn relevant_realm(&self) -> Option<Gc<Realm>> {
        Some(self.realm)
    }

    fn cpp_parent(&self) -> Option<NonNull<c_void>> {
        self.event_target.as_cpp_parent()
    }
}

thread_local! {
    static REGISTRATION_OBJECTS: RefCell<LiveObjects<ServiceWorkerRegistration>> =
        const { RefCell::new(LiveObjects::new()) };
}

pub(crate) fn forget_registration_objects_of_agent() {
    REGISTRATION_OBJECTS.with_borrow_mut(LiveObjects::clear);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceWorkerRegistrationSlot {
    Installing,
    Waiting,
    Active,
}

impl ServiceWorkerRegistrationSlot {
    pub(crate) fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Installing),
            1 => Some(Self::Waiting),
            2 => Some(Self::Active),
            _ => None,
        }
    }
}

impl ServiceWorkerRegistration {
    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-installing
    pub(crate) fn installing(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<Ref<ServiceWorker>>> {
        // installing attribute must return the value to which it was last set.
        Ok(self.installing.get())
    }

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-waiting
    pub(crate) fn waiting(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<Ref<ServiceWorker>>> {
        // waiting attribute must return the value to which it was last set.
        Ok(self.waiting.get())
    }

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-active
    pub(crate) fn active(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<Ref<ServiceWorker>>> {
        // active attribute must return the value to which it was last set.
        Ok(self.active.get())
    }

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-navigationpreload
    pub(crate) fn navigation_preload(
        &self,
        cx: &BrandedCallContext<'_>,
    ) -> WebIdlResult<Ref<NavigationPreloadManager>> {
        // The navigationPreload getter steps are to return the service worker registration's
        // NavigationPreloadManager object.
        if let Some(manager) = self.navigation_preload.get() {
            return Ok(manager);
        }
        let manager = NavigationPreloadManager::create(cx.vm(), self.realm, self.id.get());
        self.navigation_preload.set(Some(manager));
        Ok(manager)
    }

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-scope
    pub(crate) fn scope(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<UsvString> {
        // The scope getter steps are to return the service worker registration's serialized scope url.
        Ok(self.scope_url.clone())
    }

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-updateviacache
    pub(crate) fn update_via_cache(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<ServiceWorkerUpdateViaCache> {
        // The updateViaCache getter steps are to return the service worker registration's update via cache mode.
        Ok(self.update_via_cache.get())
    }

    // https://w3c.github.io/ServiceWorker/#service-worker-registration-update
    pub(crate) fn update<'w>(&self, cx: &mut BrandedCallContext<'w>) -> WebIdlResult<world::Promise<'w>> {
        let vm = cx.vm();

        // 1. Let registration be the service worker registration.
        // 2. Let newestWorker be the result of running Get Newest Worker algorithm passing registration as its
        //    argument.
        // NB: The Hub gets the newest worker again when the job runs.
        let newest_worker = self.installing.get().or(self.waiting.get()).or(self.active.get());

        // 3. If newestWorker is null, return a promise rejected with an "InvalidStateError" DOMException and abort
        //    these steps.
        let Some(newest_worker) = newest_worker else {
            return Ok(StoredPromise::create_rejected_with_exception(
                vm,
                self.realm,
                Exception::dom("InvalidStateError", "The registration has no service worker to update"),
            )
            .load(cx));
        };

        // 4. If this's relevant global object globalObject is a ServiceWorkerGlobalScope object, and globalObject's
        //    associated service worker's state is "installing", return a promise rejected with an "InvalidStateError"
        //    DOMException and abort these steps.
        if service_worker_global_scope_from_global_object(self.realm.global_object())
            .is_some_and(|global_scope| global_scope.service_worker().state == ServiceWorkerState::Installing)
        {
            return Ok(StoredPromise::create_rejected_with_exception(
                vm,
                self.realm,
                Exception::dom(
                    "InvalidStateError",
                    "An installing service worker cannot update its registration",
                ),
            )
            .load(cx));
        }

        // 5. Let promise be a promise.
        let promise = StoredPromise::create(vm, self.realm);

        // 6. Let job be the result of running Create Job with update, registration's storage key, registration's scope
        //    url, newestWorker's script url, promise, and this's relevant settings object.
        // 7. Set job's worker type to newestWorker's type.
        // 8. Invoke Schedule Job with job.
        // NB: The Hub sets the job's worker type to the newest worker's type.
        schedule_job(
            vm,
            self.realm,
            promise,
            ServiceWorkerJobType::Update,
            &self.scope_url.to_utf8(),
            Some(&newest_worker.script_url_string()),
            WorkerType::Classic,
            self.update_via_cache.get(),
            Some(self.id.get()),
        );

        // 9. Return promise.
        Ok(promise.load(cx))
    }

    // https://w3c.github.io/ServiceWorker/#navigator-service-worker-unregister
    pub(crate) fn unregister<'w>(&self, cx: &mut BrandedCallContext<'w>) -> WebIdlResult<world::Promise<'w>> {
        // NOTE: The unregister() method unregisters the service worker registration. It is important to note that the
        //       currently controlled service worker client's active service worker's containing service worker
        //       registration is effective until all the service worker clients (including itself) using this service
        //       worker registration unload. That is, the unregister() method only affects subsequent navigations.

        // 1. Let registration be the service worker registration.
        // 2. Let promise be a new promise.
        let promise = StoredPromise::create(cx.vm(), self.realm);

        // 3. Let job be the result of running Create Job with unregister, registration's storage key, registration's
        //    scope url, null, promise, and this's relevant settings object.
        // 4. Invoke Schedule Job with job.
        schedule_job(
            cx.vm(),
            self.realm,
            promise,
            ServiceWorkerJobType::Unregister,
            &self.scope_url.to_utf8(),
            None,
            WorkerType::Classic,
            self.update_via_cache.get(),
            None,
        );

        // 5. Return promise.
        Ok(promise.load(cx))
    }
}

impl ServiceWorkerRegistration {
    /// Tells the object of a saved page what the registration with its scope is now, or None if there is none.
    pub(crate) fn registration_is_known(&self, vm: &Vm, registrations: &[ServiceWorkerRegistrationSnapshot]) {
        let scope_url = self.scope_url.to_utf8();
        let registration = registrations
            .iter()
            .find(|registration| registration.scope_url == scope_url);
        if let Some(registration) = registration {
            self.id.set(registration.id);
            self.update_via_cache.set(registration.update_via_cache);
        }
        for (attribute, worker) in [
            (
                &self.installing,
                registration.and_then(|registration| registration.installing_worker.as_ref()),
            ),
            (
                &self.waiting,
                registration.and_then(|registration| registration.waiting_worker.as_ref()),
            ),
            (
                &self.active,
                registration.and_then(|registration| registration.active_worker.as_ref()),
            ),
        ] {
            attribute.set(worker.map(|worker| get_the_service_worker_object(vm, self.realm, worker)));
        }
    }
}

// https://w3c.github.io/ServiceWorker/#update-registration-state-algorithm
pub(crate) fn service_worker_registration_state_changed(
    vm: &Vm,
    realm: Gc<Realm>,
    registration_id: u64,
    target: ServiceWorkerRegistrationSlot,
    source: Option<ServiceWorkerDescriptor>,
) {
    // 2. For each registrationObject in registrationObjects:
    //    1. Queue a task to set the installing attribute of registrationObject to null if registration's installing
    //       worker is null, or the result of getting the service worker object that represents registration's
    //       installing worker in registrationObject's relevant settings object.
    // NB: The waiting and active attributes are set in the same way.
    let objects = REGISTRATION_OBJECTS.with_borrow(|objects| {
        objects.matching(vm, |object| {
            settings_object_of_realm(vm, object.realm).realm() == realm && object.id.get() == registration_id
        })
    });
    for registration_object in objects.values().iter() {
        let worker = source
            .as_ref()
            .map(|source| get_the_service_worker_object(vm, registration_object.realm, source));
        let attribute = match target {
            ServiceWorkerRegistrationSlot::Installing => &registration_object.installing,
            ServiceWorkerRegistrationSlot::Waiting => &registration_object.waiting,
            ServiceWorkerRegistrationSlot::Active => &registration_object.active,
        };
        attribute.set(worker);
    }
}

pub(crate) fn service_worker_registration_update_via_cache_changed(
    vm: &Vm,
    realm: Gc<Realm>,
    registration_id: u64,
    update_via_cache: ServiceWorkerUpdateViaCache,
) {
    let objects = REGISTRATION_OBJECTS.with_borrow(|objects| {
        objects.matching(vm, |object| {
            settings_object_of_realm(vm, object.realm).realm() == realm && object.id.get() == registration_id
        })
    });
    for registration_object in objects.values().iter() {
        registration_object.update_via_cache.set(update_via_cache);
    }
}

// https://w3c.github.io/ServiceWorker/#installation-algorithm
pub(crate) fn service_worker_update_found(vm: &Vm, realm: Gc<Realm>, registration_id: u64) {
    // 9. For each settingsObject of settingsObjects, queue a task on settingsObject's responsible event loop in the DOM
    //    manipulation task source to run the following steps:
    // NB: The task is the one of the message from the Hub.
    // 1. Let registrationObjects be every ServiceWorkerRegistration object in settingsObject's realm, whose service
    //    worker registration is registration.
    let objects = REGISTRATION_OBJECTS.with_borrow(|objects| {
        objects.matching(vm, |object| {
            settings_object_of_realm(vm, object.realm).realm() == realm && object.id.get() == registration_id
        })
    });

    // 2. For each registrationObject of registrationObjects, fire an event on registrationObject named updatefound.
    for registration_object in objects.values().iter() {
        let event = Event::create("updatefound", false, false, false);
        event.core().set_is_trusted(true);
        registration_object.event_target.dispatch_event(event);
    }
}

// https://w3c.github.io/ServiceWorker/#get-the-service-worker-registration-object
pub(crate) fn get_the_service_worker_registration_object(
    vm: &Vm,
    realm: Gc<Realm>,
    registration: &ServiceWorkerRegistrationSnapshot,
) -> Ref<ServiceWorkerRegistration> {
    // 1. Let objectMap be environment's service worker registration object map.
    let data = realm_data(vm, realm);
    if let Some(registration_object) = data
        .service_worker_registration_objects
        .borrow()
        .iter()
        .find(|object| object.id.get() == registration.id && object.scope_url.to_utf8() == registration.scope_url)
    {
        // NB: A register or update job can have changed the registration's update via cache mode.
        registration_object.update_via_cache.set(registration.update_via_cache);

        // 3. Return objectMap[registration].
        return *registration_object;
    }

    // 2. If objectMap[registration] does not exist, then:
    // 1. Let registrationObject be a new ServiceWorkerRegistration in environment's Realm.
    // 2. Set registrationObject's service worker registration to registration.
    // 3. Set registrationObject's installing attribute to null.
    // 4. Set registrationObject's waiting attribute to null.
    // 5. Set registrationObject's active attribute to null.
    let registration_object = allocate(vm, |_| ServiceWorkerRegistration {
        event_target: CppEventTarget::new(),
        realm,
        id: Cell::new(registration.id),
        scope_url: UsvString::from_utf8(&registration.scope_url),
        update_via_cache: Cell::new(registration.update_via_cache),
        installing: RecordedCell::new(None),
        waiting: RecordedCell::new(None),
        active: RecordedCell::new(None),
        navigation_preload: RecordedCell::new(None),
    });

    // 6. If registration's installing worker is not null, then set registrationObject's installing attribute to the
    //    result of getting the service worker object that represents registration's installing worker in environment.
    if let Some(installing_worker) = &registration.installing_worker {
        registration_object
            .installing
            .set(Some(get_the_service_worker_object(vm, realm, installing_worker)));
    }

    // 7. If registration's waiting worker is not null, then set registrationObject's waiting attribute to the result
    //    of getting the service worker object that represents registration's waiting worker in environment.
    if let Some(waiting_worker) = &registration.waiting_worker {
        registration_object
            .waiting
            .set(Some(get_the_service_worker_object(vm, realm, waiting_worker)));
    }

    // 8. If registration's active worker is not null, then set registrationObject's active attribute to the result of
    //    getting the service worker object that represents registration's active worker in environment.
    if let Some(active_worker) = &registration.active_worker {
        registration_object
            .active
            .set(Some(get_the_service_worker_object(vm, realm, active_worker)));
    }

    // 9. Set objectMap[registration] to registrationObject.
    data.service_worker_registration_objects
        .borrow_mut(vm)
        .push(registration_object);

    // 3. Return objectMap[registration].
    registration_object
}

named_values!(ServiceWorkerUpdateViaCache {
    ServiceWorkerUpdateViaCache::Imports => "imports",
    ServiceWorkerUpdateViaCache::All => "all",
    ServiceWorkerUpdateViaCache::None => "none",
});

/// https://w3c.github.io/ServiceWorker/#serviceworkerregistration-interface
#[derive(Snapshot)]
pub(crate) struct SavedServiceWorkerRegistration {
    #[snapshot("event target")]
    event_target: CppEventTarget,
    /// The number that the browser has for the service worker registration in its store.
    #[snapshot("id")]
    id: u64,
    #[snapshot("scope url")]
    scope_url: Utf16String,
    #[snapshot("update via cache mode")]
    update_via_cache: ServiceWorkerUpdateViaCache,
    #[snapshot("installing")]
    installing: Option<Ref<ServiceWorker>>,
    #[snapshot("waiting")]
    waiting: Option<Ref<ServiceWorker>>,
    #[snapshot("active")]
    active: Option<Ref<ServiceWorker>>,
}

impl SavedInterface for ServiceWorkerRegistration {
    type Saved = SavedServiceWorkerRegistration;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        let Self {
            event_target,
            // NB: That of the record.
            realm: _,
            id,
            scope_url,
            update_via_cache,
            installing,
            waiting,
            active,
            navigation_preload,
        } = self;
        if navigation_preload.get().is_some() {
            writer.refuse("NavigationPreloadManager: one that the page asked for");
        }
        SavedServiceWorkerRegistration {
            event_target: event_target.clone(),
            id: id.get(),
            scope_url: scope_url.clone().into(),
            update_via_cache: update_via_cache.get(),
            installing: installing.get(),
            waiting: waiting.get(),
            active: active.get(),
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            event_target: saved.event_target,
            realm: loader.realm(),
            id: Cell::new(saved.id),
            scope_url: UsvString::from_utf16_string(&saved.scope_url),
            update_via_cache: Cell::new(saved.update_via_cache),
            installing: RecordedCell::new(saved.installing),
            waiting: RecordedCell::new(saved.waiting),
            active: RecordedCell::new(saved.active),
            navigation_preload: RecordedCell::new(None),
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: The record of the window says which objects are in its map.
        Ok(())
    }
}
