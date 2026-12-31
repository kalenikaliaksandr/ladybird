/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a client of service workers has of them, https://w3c.github.io/ServiceWorker/
//!
//! The service workers and their registrations are the browser's, and may have changed since the page was saved. So a
//! loaded page asks for them, and take_news() tells its objects with the events that they would have had: `statechange`
//! for a service worker whose state is another one, which is "redundant" if it is gone, and `controllerchange` if the
//! page has another controller. If its registration is gone, a page has none, and hears nothing.

use ak::Utf16String;
use libjs_rust::api::{DeferGc, MarkedVec, Realm, Trace, Vm};

use super::is_page;
use super::prelude::*;
use super::window::WindowPart;
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::interface::Ref;
use crate::bindings::realm_data::{RealmData, realm_data};
use crate::bindings::world::StoredPromise;
use crate::dom::document::CppDocument;
use crate::service_worker::ServiceWorkerRegistrationSnapshot;
use crate::service_worker::service_worker::ServiceWorker;
use crate::service_worker::service_worker_container::{
    ServiceWorkerContainer, active_service_worker_of, enable_client_message_queue, notify_controller_change,
    request_news_of_saved_objects,
};
use crate::service_worker::service_worker_registration::ServiceWorkerRegistration;

pub(crate) const REQUEST_IS_UNDER_WAY: &str = "a request about service workers that is under way";

pub(super) fn has_controller(document: &CppDocument) -> bool {
    active_service_worker_of(document.relevant_settings_object().realm()).is_some()
}

/// The service worker that controls a client.
#[derive(Snapshot)]
struct SavedController {
    #[snapshot("id")]
    id: u64,
    #[snapshot("script url")]
    script_url: Utf16String,
}

#[derive(Snapshot, Trace)]
struct SavedServiceWorkers {
    #[snapshot("service worker object map")]
    service_worker_objects: Vec<Ref<ServiceWorker>>,
    #[snapshot("service worker registration object map")]
    registration_objects: Vec<Ref<ServiceWorkerRegistration>>,
    #[snapshot("ready promise")]
    ready_promise: Option<StoredPromise>,
    #[gc(untraced)]
    #[snapshot("active service worker")]
    controller: Option<SavedController>,
    #[snapshot("client message queue is enabled")]
    is_client_message_queue_enabled: bool,
}

impl SavedServiceWorkers {
    fn of(writer: &mut Writer<'_>, data: &RealmData) -> Self {
        let queue = &data.service_worker_client_message_queue;
        if queue.has_messages() {
            writer.refuse_for_now("a message of a service worker on its way");
        }
        let controller = active_service_worker_of(writer.realm());
        let hears_of_service_workers = data
            .service_worker_container
            .get()
            .is_some_and(|container| container.has_event_listeners());
        // NB: Frames and workers come back as other clients, so what a service worker sends them meanwhile would be lost.
        if hears_of_service_workers {
            match window_from_global_object(writer.realm().global_object()) {
                None => writer.refuse("a worker that listens to service workers"),
                Some(window) if !is_page(writer, &window.associated_document()) => {
                    writer.refuse("a frame that listens to service workers");
                }
                Some(_) => {}
            }
        }
        Self {
            service_worker_objects: data.service_worker_objects.borrow().clone(),
            registration_objects: data.service_worker_registration_objects.borrow().clone(),
            ready_promise: data
                .service_worker_container
                .get()
                .and_then(|container| container.saved_ready_promise(writer)),
            controller: controller.map(|controller| SavedController {
                id: controller.id,
                script_url: Utf16String::from_utf8(&controller.script_url),
            }),
            is_client_message_queue_enabled: queue.is_enabled(),
        }
    }

    fn restore(self, vm: &Vm, _: &DeferGc<'_>, realm: Gc<Realm>) {
        let data = realm_data(vm, realm);
        let has_objects = !self.service_worker_objects.is_empty() || !self.registration_objects.is_empty();
        *data.service_worker_objects.borrow_mut(vm) = self.service_worker_objects;
        *data.service_worker_registration_objects.borrow_mut(vm) = self.registration_objects;
        if self.is_client_message_queue_enabled {
            enable_client_message_queue(vm, realm);
        }
        if let Some(ready_promise) = self.ready_promise {
            ServiceWorkerContainer::of_service_worker_client(vm, realm).restore_ready_promise(vm, ready_promise);
        }
        let has_other_controller = match (self.controller, active_service_worker_of(realm)) {
            (Some(before), Some(now)) => before.id != now.id || before.script_url.to_utf8() != now.script_url,
            // NB: A service worker can take over a page while that is in its file.
            (None, Some(_)) => true,
            (_, None) => false,
        };
        if has_other_controller {
            ServiceWorkerContainer::of_service_worker_client(vm, realm).note_other_controller_than_when_saved();
        }
        if has_objects || has_other_controller {
            request_news_of_saved_objects(vm, realm);
        }
    }
}

/// Brings the objects of a saved page up to date with the registrations that there are.
pub(crate) fn take_news(vm: &Vm, realm: Gc<Realm>, registrations: &[ServiceWorkerRegistrationSnapshot]) {
    let data = realm_data(vm, realm);
    let (service_worker_objects, registration_objects) = (MarkedVec::new(vm), MarkedVec::new(vm));
    service_worker_objects.extend_from_slice(&data.service_worker_objects.borrow());
    registration_objects.extend_from_slice(&data.service_worker_registration_objects.borrow());
    let service_worker_of = |object: &ServiceWorker| {
        let workers_of = |registration: &'_ ServiceWorkerRegistrationSnapshot| {
            let ServiceWorkerRegistrationSnapshot {
                installing_worker,
                waiting_worker,
                active_worker,
                ..
            } = registration;
            [installing_worker.clone(), waiting_worker.clone(), active_worker.clone()]
        };
        let mut service_workers = registrations.iter().flat_map(workers_of).flatten();
        service_workers.find(|service_worker| object.is_the_one_of(service_worker))
    };
    // NB: The browser may give the number of a service worker that is gone to another one.
    data.service_worker_objects
        .borrow_mut(vm)
        .retain(|object| service_worker_of(object).is_some());
    for registration_object in registration_objects.values().iter() {
        registration_object.registration_is_known(vm, registrations);
    }
    for service_worker_object in service_worker_objects.values().iter() {
        let service_worker = service_worker_of(service_worker_object);
        service_worker_object.worker_is_known(vm, service_worker.as_ref());
    }
    if ServiceWorkerContainer::of_service_worker_client(vm, realm).take_other_controller_than_when_saved() {
        notify_controller_change(vm, realm);
    }
}

pub(super) const PART: WindowPart = WindowPart {
    name: "service workers",
    wire: SavedServiceWorkers::wire,
    write: |writer, data| SavedServiceWorkers::of(writer, data).write(writer),
    read: |loader, wire| {
        let saved = SavedServiceWorkers::read(loader, wire)?;
        after_insertion(loader, Stage::Observers, move |loader| {
            saved.restore(loader.vm(), loader.defer_gc(), loader.realm());
            Ok(())
        });
        Ok(())
    },
};
