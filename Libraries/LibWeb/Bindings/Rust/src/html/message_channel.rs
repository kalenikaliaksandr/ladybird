/*
 * Copyright (c) 2021-2022, Andreas Kling <andreas@ladybird.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! MessageChannel, https://html.spec.whatwg.org/multipage/web-messaging.html#message-channels

use libjs_rust::api::{Gc, Realm, Trace};

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable};
use crate::bindings::world::BrandedCallContext;
use crate::html::message_port::MessagePort;
use crate::snapshot::prelude::*;

// https://html.spec.whatwg.org/multipage/web-messaging.html#messagechannel
#[derive(Trace)]
pub(crate) struct MessageChannel {
    realm: Gc<Realm>,
    // Each MessageChannel object has an associated port 1 and an associated port 2, both MessagePort objects.
    port1: Ref<MessagePort>,
    port2: Ref<MessagePort>,
}

impl Wrappable for MessageChannel {
    fn relevant_realm(&self) -> Option<Gc<Realm>> {
        Some(self.realm)
    }
}

impl MessageChannel {
    // https://html.spec.whatwg.org/multipage/web-messaging.html#dom-messagechannel
    pub(crate) fn construct(cx: &BrandedCallContext<'_>) -> WebIdlResult<Self> {
        let vm = cx.vm();
        let realm = cx.realm();

        // 1. Set this's port 1 to a new MessagePort in this's relevant realm.
        let port1 = MessagePort::create(vm, realm);

        // 2. Set this's port 2 to a new MessagePort in this's relevant realm.
        let port2 = MessagePort::create(vm, realm);

        // 3. Entangle this's port 1 and this's port 2.
        MessagePort::entangle(vm, port1, port2);

        Ok(Self { realm, port1, port2 })
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#dom-messagechannel-port1
    pub(crate) fn port1(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Ref<MessagePort>> {
        // The port1 getter steps are to return this's port 1.
        Ok(self.port1)
    }

    // https://html.spec.whatwg.org/multipage/web-messaging.html#dom-messagechannel-port2
    pub(crate) fn port2(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Ref<MessagePort>> {
        // The port2 getter steps are to return this's port 2.
        Ok(self.port2)
    }
}

/// https://html.spec.whatwg.org/multipage/web-messaging.html#message-channels
#[derive(Snapshot)]
pub(crate) struct SavedMessageChannel {
    #[snapshot("port 1")]
    port1: Ref<MessagePort>,
    #[snapshot("port 2")]
    port2: Ref<MessagePort>,
}

impl SavedInterface for MessageChannel {
    type Saved = SavedMessageChannel;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self {
            realm: made_again!("that of the record"),
            port1,
            port2,
        } = self;
        SavedMessageChannel {
            port1: *port1,
            port2: *port2,
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            realm: loader.realm(),
            port1: saved.port1,
            port2: saved.port2,
        })
    }

    fn after_load(_: crate::bindings::interface::Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: Nothing else knows of a new one.
        Ok(())
    }
}
