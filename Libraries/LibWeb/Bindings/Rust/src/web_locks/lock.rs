/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use ak::Utf16String;
use libjs_rust::api::{EmbedderCell, EmbedderClass, EmbedderValue, Gc, Realm, Trace, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::environment_settings_object::CppEnvironmentSettingsObject;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::{self, BrandedCallContext, StoredPromise};
use crate::snapshot::prelude::*;
use crate::web_locks::abstract_operations::queue_web_locks_task;
use crate::web_locks::agent::{self, EntryId};
use crate::web_locks::lock_manager::LockMode;

#[derive(Trace)]
pub(crate) struct Lock {
    lock: LockDataRef,
}

impl Wrappable for Lock {}

impl Lock {
    pub(crate) fn create(vm: &Vm, lock: LockDataRef) -> Ref<Self> {
        allocate(vm, |_| Self { lock })
    }

    // https://w3c.github.io/web-locks/#dom-lock-name
    pub(crate) fn name(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        // The name getter’s steps are to return the associated lock’s name.
        Ok(self.lock.name.clone())
    }

    // https://w3c.github.io/web-locks/#dom-lock-mode
    pub(crate) fn mode(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<LockMode> {
        // The mode getter’s steps are to return the associated lock’s mode.
        Ok(self.lock.mode)
    }
}

// https://w3c.github.io/web-locks/#lock
// NB: The lock table has the lock's agent, clientId, manager, name and mode as well, under its id.
#[derive(Trace, Snapshot)]
pub(crate) struct LockData {
    #[gc(untraced)]
    #[snapshot(made_again = "the process numbers its locks", init = agent::next_entry_id())]
    pub(crate) id: EntryId,
    #[snapshot("client")]
    pub(crate) environment: CppEnvironmentSettingsObject,
    /// The realm of the LockManager object that the lock's request came from.
    #[snapshot("realm")]
    pub(crate) realm: Gc<Realm>,
    #[gc(untraced)]
    #[snapshot("name")]
    pub(crate) name: Utf16String,
    #[gc(untraced)]
    #[snapshot("mode")]
    pub(crate) mode: LockMode,
    #[snapshot("released promise")]
    pub(crate) released_promise: StoredPromise,
    #[snapshot("waiting promise")]
    pub(crate) waiting_promise: StoredPromise,
}

pub(crate) static LOCK_DATA_CLASS: EmbedderClass<LockData> = EmbedderClass::new("LockData");

impl EmbedderValue for LockData {
    const CLASS: &'static EmbedderClass<Self> = &LOCK_DATA_CLASS;
}

pub(crate) type LockDataRef = Gc<EmbedderCell<LockData>>;

impl LockData {
    // https://w3c.github.io/web-locks/#release-the-lock
    pub(crate) fn release_lock(this: LockDataRef) {
        agent::release_lock(this);
    }

    // https://w3c.github.io/web-locks/#concept-lock
    pub(crate) fn waiting_promise_settled<'p>(
        cx: &BrandedCallContext<'p>,
        lock: LockDataRef,
        _: world::Value<'p>,
    ) -> WebIdlResult<world::Value<'p>> {
        // When lock lock’s waiting promise settles (fulfills or rejects), enqueue the following steps on the lock task
        // queue:
        queue_web_locks_task(cx.vm(), lock.realm, lock, |_, lock| {
            // Hub acknowledges release in order with any notice that this lock was stolen.
            Self::release_lock(lock);
        });
        Ok(world::Value::UNDEFINED)
    }
}

#[derive(Snapshot)]
pub(crate) struct SavedLock {
    #[snapshot("lock")]
    lock: LockDataRef,
}

impl SavedInterface for Lock {
    type Saved = SavedLock;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self { lock } = self;
        SavedLock { lock: *lock }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        let SavedLock { lock } = saved;
        Ok(Self { lock })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        Ok(())
    }
}
