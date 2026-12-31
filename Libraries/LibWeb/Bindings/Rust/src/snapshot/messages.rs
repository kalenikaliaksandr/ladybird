/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Messages that wait in a queue, in the form that StructuredSerializeForStorage gives them, which outlives a build.
//! Their records in memory have another one, which only the agents of one build share.

use libjs_rust::api::{DeferGc, Deferred, Realm, Vm};

use super::new_realm_for;
use super::prelude::*;
use crate::bindings::world::with_call_context;
use crate::html::structured_serialize::message_record::MessageRecord;
use crate::html::structured_serialize::{
    structured_deserialize_for_storage, structured_deserialize_message, structured_serialize_for_message,
    structured_serialize_for_storage,
};

fn record_of_bytes<'a>(defer_gc: &'a DeferGc<'a>, bytes: Vec<u8>) -> Deferred<'a, MessageRecord> {
    defer_gc.cover(MessageRecord {
        bytes,
        shared_array_buffers: Vec::new(),
        shared_memory: Vec::new(),
        shared_bytes: Vec::new(),
        shared_store_pin: None,
    })
}

/// NB: Such a message is soon delivered as a rule.
pub(super) const MESSAGE_IS_MORE_THAN_BYTES: &str = "a message on its way that transfers or shares something";

/// https://html.spec.whatwg.org/multipage/structured-data.html#structuredserializeforstorage
pub(crate) struct SavedMessage(Vec<u8>);

impl SavedMessage {
    /// The message with the bytes, or None if it is more than bytes, which refuses the page.
    pub(crate) fn of(writer: &mut Writer<'_>, only_bytes: Option<Vec<u8>>) -> Option<Self> {
        let Some(bytes) = only_bytes else {
            writer.refuse_for_now(MESSAGE_IS_MORE_THAN_BYTES);
            return None;
        };
        // NB: The page's realm gets nothing from this.
        let realm = new_realm_for(writer, writer.realm());
        let record = record_of_bytes(writer.defer_gc(), bytes);
        let stored = with_call_context(writer.vm(), realm, |cx| {
            let value = structured_deserialize_message(cx, &record).ok()?;
            structured_serialize_for_storage(cx, value).ok()
        });
        if stored.is_none() {
            writer.refuse("a message on its way that cannot be stored");
        }
        stored.map(Self)
    }

    /// The bytes that the message has in memory.
    pub(crate) fn into_bytes(self, vm: &Vm, realm: Gc<Realm>) -> Result<Vec<u8>, Refusal> {
        let bytes = with_call_context(vm, realm, |cx| {
            let value = structured_deserialize_for_storage(cx, &self.0).ok()?;
            let serialized = structured_serialize_for_message(vm, realm, value).ok()?;
            Some(DeferGc::scope(vm, |defer_gc| {
                core::mem::take(&mut serialized.finish_message_record(defer_gc).bytes)
            }))
        });
        bytes.ok_or_else(|| Refusal::damaged("a message on its way cannot be read"))
    }
}

impl SnapshotField for SavedMessage {
    fn wire() -> Wire {
        Wire::Bytes
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_bytes(&self.0);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(Self(loader.read_bytes()?.to_vec()))
    }
}
