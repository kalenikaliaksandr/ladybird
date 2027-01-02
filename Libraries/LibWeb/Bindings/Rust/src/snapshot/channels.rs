/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The MessagePort and BroadcastChannel objects of the window, and the messages that wait for a port to be started.

use std::collections::VecDeque;

use libjs_rust::api::GcRefCell;
use libsnapshot_rust::field::SavedBytes;
use libsnapshot_rust::{Loader, Refusal, Snapshot, StandsFor, Writer};

use super::{PageLoader, PageWriter, Stage};
use crate::bindings::interface::Ref;
use crate::html::broadcast_channel::BroadcastChannel;
use crate::html::message_port::MessagePort;
use crate::html::structured_serialize::cpp::realm_agent_cluster;
use crate::html::structured_serialize::transfer_record::{TransferRecord, TransferRecordRef};

/// What the agent keeps lists of, which are weak.
#[derive(Snapshot)]
pub(crate) struct SavedChannels {
    #[snapshot("message ports")]
    message_ports: Vec<Ref<MessagePort>>,
    /// In creation order, in which they get messages.
    #[snapshot("broadcast channels")]
    broadcast_channels: Vec<Ref<BroadcastChannel>>,
}

impl SavedChannels {
    pub(super) fn of(page: &PageWriter<'_>) -> Self {
        Self {
            message_ports: MessagePort::live_ports_of_realm(page.vm, page.realm).to_vec(),
            broadcast_channels: BroadcastChannel::live_channels_of_realm_in_creation_order(page.vm, page.realm)
                .to_vec(),
        }
    }

    pub(super) fn restore(self, page: &PageLoader<'_>) {
        // NB: The objects have no values yet when the window gets its record, and a channel has to hear of its listeners.
        page.in_stage(Stage::BeforeInsertion, move |page| {
            for channel in self.broadcast_channels {
                BroadcastChannel::join_channels_of_agent(channel, page.vm);
            }
            self.message_ports
                .into_iter()
                .try_for_each(|port| MessagePort::join_loaded_page(port, page.vm))
        });
    }
}

/// NB: The messages of a port that was started have a task each, which a page is not saved with.
#[derive(Snapshot)]
pub(crate) struct SavedMessages {
    #[snapshot("messages")]
    messages: Vec<SavedBytes>,
}

impl StandsFor<GcRefCell<VecDeque<TransferRecordRef>>> for SavedMessages {
    fn of(queue: &GcRefCell<VecDeque<TransferRecordRef>>, writer: &mut Writer<'_>) -> Self {
        let agent_cluster = realm_agent_cluster(PageWriter::of(writer).realm);
        let mut messages = Vec::new();
        for record in queue.borrow().iter() {
            match record.bytes_of_self_contained_message() {
                Some(bytes) if agent_cluster.is_some_and(|id| contains_number(&bytes, id)) => {
                    writer.refuse("a message that only its agent cluster can read");
                }
                Some(bytes) => messages.push(SavedBytes(bytes)),
                None => writer.refuse("a message that transfers or shares something"),
            }
        }
        Self { messages }
    }

    fn into_field(self, loader: &mut Loader<'_>) -> Result<GcRefCell<VecDeque<TransferRecordRef>>, Refusal> {
        let vm = PageLoader::of(loader).vm;
        let records = self.messages.into_iter();
        let records = records.map(|SavedBytes(bytes)| TransferRecord::of_self_contained_message(vm, bytes));
        Ok(GcRefCell::new(records.collect()))
    }
}

/// NB: The ID of an agent cluster is random, and that of a loaded page is another one. A WebAssembly module and shared
/// memory name theirs.
fn contains_number(message: &[u8], number: u64) -> bool {
    let bytes = number.to_ne_bytes();
    message.windows(bytes.len()).any(|window| window == bytes)
}
