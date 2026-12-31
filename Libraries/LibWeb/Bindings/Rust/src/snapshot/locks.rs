/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The locks of a client, https://w3c.github.io/web-locks/
//!
//! A page has no locks while it is only a file. So a loaded one takes those that it held again, and is refused if it
//! cannot have one: it would go on as their holder. Its requests join the queues again, in their old order.

use libjs_rust::api::{Promise, PromiseState, Trace};

use super::groups::{Group, NOTHING};
use super::interfaces::{interface, internal};
use super::prelude::*;
use super::window::WindowPart;
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::web_locks::agent;
use crate::web_locks::lock::{Lock, LockData, LockDataRef};
use crate::web_locks::lock_request::{LockRequest, LockRequestRef};

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<Lock>(),
        internal::<LockData>("lock"),
        internal::<LockRequest>("lock request"),
    ],
    window_parts: &[WindowPart {
        name: "locks",
        wire: SavedLocks::wire,
        write: |writer, _| SavedLocks::of(writer).write(writer),
        read: |loader, wire| {
            let saved = SavedLocks::read(loader, wire)?;
            after_insertion(loader, Stage::Observers, move |loader| saved.restore(loader));
            Ok(())
        },
    }],
    ..NOTHING
};

#[derive(Snapshot, Trace)]
struct SavedLocks {
    #[snapshot("held lock set")]
    held: Vec<LockDataRef>,
    /// With the place of each among the requests of all windows of the page.
    #[snapshot("lock request queue")]
    requests: Vec<(u64, LockRequestRef)>,
}

impl SavedLocks {
    fn of(writer: &mut Writer<'_>) -> Self {
        let environment = settings_object_of_realm(writer.vm(), writer.realm());
        let held = agent::locks_of_client(writer.defer_gc(), &environment);
        let requests = agent::requests_of_client(writer.defer_gc(), &environment);
        if agent::has_query_of_client(&environment) {
            writer.refuse_for_now("web-locks/LockManager.query(): is under way");
        }
        for lock in &held {
            let waiting_promise = lock.waiting_promise.raw_for_snapshot().promise();
            let is_waiting = waiting_promise
                .downcast::<Promise>()
                .is_some_and(|promise| promise.state() == PromiseState::Pending);
            if !is_waiting {
                writer.refuse_for_now("web-locks/release the lock: is under way");
            }
        }
        for (_, request) in &requests {
            if request.is_answered_at_once {
                writer.refuse_for_now("web-locks/request a lock: is under way");
            }
            if agent::is_waited_for_by_another_agent(&request.name) {
                writer.refuse("a lock that a page and its worker, or another page, both wait for");
            }
        }
        Self { held, requests }
    }

    fn restore(self, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        for lock in self.held {
            if !agent::hold_again(loader.vm(), lock) {
                return Err(Refusal::new(format!(
                    "the lock \"{}\", which another page has now",
                    lock.name.to_utf8()
                )));
            }
        }
        let is_known_by_its_signal = |request: LockRequestRef| {
            let mut signal = request.signal.into_iter();
            signal.all(|signal| signal.id_of_algorithm_for(request).is_some())
        };
        if !self
            .requests
            .iter()
            .all(|(_, request)| is_known_by_its_signal(*request))
        {
            return Err(Refusal::damaged("a lock request that its signal does not abort"));
        }
        if !self.requests.is_empty() {
            agent::keep_requests_to_make_again(loader.vm(), loader.defer_gc(), self.requests);
            once_loaded(loader, agent::request_again);
        }
        Ok(())
    }
}
