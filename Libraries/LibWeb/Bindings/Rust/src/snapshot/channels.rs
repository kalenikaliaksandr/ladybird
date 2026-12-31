/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Message channels and ports, broadcast channels, workers and service workers.

use libjs_rust::api::EmbedderCell;
use libjs_rust::api::snapshot::GcCell;

use super::groups::{Group, KeptByStandard, NOTHING, object};
use super::interfaces::interface;
use crate::bindings::interface::Wrapped;
use crate::html::broadcast_channel::BroadcastChannel;
use crate::html::message_port::MessagePort;
use crate::html::shared_worker::SharedWorker;
use crate::html::worker::Worker;
use crate::service_worker::service_worker::ServiceWorker;
use crate::service_worker::service_worker_container::{PendingRequestRef, ServiceWorkerRequestKind, is_under_way};
use crate::service_worker::service_worker_registration::ServiceWorkerRegistration;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<BroadcastChannel>("BroadcastChannel"),
        interface::<crate::html::message_channel::MessageChannel>("MessageChannel"),
        interface::<MessagePort>("MessagePort"),
        interface::<ServiceWorker>("ServiceWorker"),
        interface::<ServiceWorkerRegistration>("ServiceWorkerRegistration"),
        interface::<SharedWorker>("SharedWorker"),
        interface::<Worker>("Worker"),
    ],
    window_parts: &[super::service_workers::PART],
    kept_by_standards: &[
        KeptByStandard {
            class: || <EmbedderCell<Wrapped<BroadcastChannel>> as GcCell>::CLASS,
            is_kept: |cell| object::<BroadcastChannel>(cell).is_strongly_referenced(),
        },
        KeptByStandard {
            class: || <EmbedderCell<Wrapped<MessagePort>> as GcCell>::CLASS,
            is_kept: |cell| object::<MessagePort>(cell).is_kept_alive(),
        },
        KeptByStandard {
            class: || <EmbedderCell<Wrapped<SharedWorker>> as GcCell>::CLASS,
            is_kept: |cell| object::<SharedWorker>(cell).has_running_worker(),
        },
        KeptByStandard {
            class: || <EmbedderCell<Wrapped<Worker>> as GcCell>::CLASS,
            is_kept: |cell| object::<Worker>(cell).agent().is_some(),
        },
    ],
    made_again: &[
        // What a worker runs with, whose state is in the record of its global scope.
        "DedicatedWorkerGlobalScope",
        "DedicatedWorkerGlobalScopeState",
        "PageHost",
        // The state of session history entries, which Hub has. The one of the current entry is made again from history.state.
        "SerializedTransferRecord",
        // One that is under way refuses the page, except for the one of the ready promise, which is asked for again. The
        // steps that read the body of a response for a cache keep theirs until they are collected.
        "ServiceWorkerPendingRequest",
        "SharedWorkerGlobalScope",
        "WorkerAgentParent",
        "WorkerEnvironmentSettingsObject",
        "WorkerGlobalScopeState",
        // Objects that only lead to something, like the navigator and the location of a window.
        "WorkerLocation",
        "WorkerNavigator",
    ],
    what_would_be_lost: &[("ServiceWorkerPendingRequest", |cell| {
        // SAFETY: The name is that of the class of the cell.
        let request: PendingRequestRef = unsafe { cell.cast_unchecked() };
        let is_lost = request.kind() != ServiceWorkerRequestKind::Ready && is_under_way(request);
        is_lost.then(|| super::service_workers::REQUEST_IS_UNDER_WAY.to_string())
    })],
    ..NOTHING
};
