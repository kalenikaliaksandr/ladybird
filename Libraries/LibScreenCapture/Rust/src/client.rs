/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The connection of a thread of the renderer to the ScreenCaptureServer of its process.
//!
//! Hub hands out the connection to a server once, and has none before it launches the server for a first selection.
//! So a thread connects as it opens its first stream, and keeps the connection for as long as the server lives. Once it
//! finds the server gone, its streams end, and it connects again as it opens another stream, to the server that Hub
//! has launched since. A stream of a session that was granted on the server before fails to open there, as the session
//! ended with that server.
//!
//! The server may be compromised, so it is held to what the renderer asked of it: a stream that the renderer never
//! opened, or a frame id that is not greater than the one before, closes the connection.

use crate::connection::{ServerConnection, ServerDispatcherSlot, request_transport};
use crate::event_loop::current_event_loop;
use crate::ipc_types::{screen_capture_client, screen_capture_server};
use crate::stream::CaptureStream;
use libcore_rust::event_loop_handle::{EventLoopHandle, LoopBoundWeak};
use libipc_rust::transport::Transport;
use libipc_rust::wire::{EndpointMessage, Misbehavior};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

// A connection serves the thread that made it. The client of a thread is not destroyed as the thread exits, when what
// its connection needs may be gone.
thread_local! {
    static CLIENT: ManuallyDrop<RefCell<Option<Rc<Client>>>> = const { ManuallyDrop::new(RefCell::new(None)) };
}
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

pub struct Client {
    connection: Arc<ServerConnection>,
    dispatcher: ServerDispatcherSlot,
    has_died: Cell<bool>,
    creation_event_loop: EventLoopHandle,
    generation: u64,
    // The newest id that the client gave a stream, or that the server gave a frame, each greater than the one before.
    // Zero before the first.
    newest_stream_id: Cell<u64>,
    newest_frame_id: Cell<u64>,
    streams: RefCell<HashMap<u64, Weak<CaptureStream>>>,
}

impl Client {
    /// The connection of this thread to its server, made if there is none.
    pub fn acquire() -> Result<Rc<Client>, String> {
        let current_client = CLIENT.with(|client| client.borrow().clone());
        if let Some(client) = current_client {
            if client.is_open() {
                return Ok(client);
            }
            // NB: The server is gone, which the client is yet to hear of. Its streams end as it does.
            client.shutdown_from_event_loop();
            client.forget();
        }

        let client = Client::new(request_transport()?);
        CLIENT.with(|current_client| *current_client.borrow_mut() = Some(Rc::clone(&client)));
        Ok(client)
    }

    fn new(transport: Transport) -> Rc<Self> {
        let creation_event_loop = current_event_loop();
        Rc::new_cyclic(|client: &Weak<Client>| {
            let client = LoopBoundWeak::new(creation_event_loop.clone(), client.clone());
            let (connection, dispatcher) =
                ServerDispatcherSlot::connect(transport, move || client.post(|client| client.dispatch()));
            Self {
                connection,
                dispatcher,
                has_died: Cell::new(false),
                creation_event_loop,
                generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
                newest_stream_id: Cell::new(0),
                newest_frame_id: Cell::new(0),
                streams: RefCell::new(HashMap::new()),
            }
        })
    }

    /// Tells this connection apart from every other of the process, including those to earlier servers.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_open(&self) -> bool {
        !self.has_died.get() && self.connection.is_open()
    }

    /// Closes the connection, and ends the streams on it at once, as when the server goes away.
    pub fn shutdown(self: &Rc<Self>) {
        assert!(self.creation_event_loop.is_current());
        if self.has_died.replace(true) {
            return;
        }
        self.dispatcher.close();
        self.die();
    }

    fn shutdown_from_event_loop(self: &Rc<Self>) {
        let client = Rc::downgrade(self);
        self.creation_event_loop.deferred_invoke_local(move || {
            if let Some(client) = client.upgrade() {
                client.shutdown();
            }
        });
    }

    fn forget(self: &Rc<Self>) {
        let forgotten_client = CLIENT.with(|client| {
            let mut client = client.borrow_mut();
            if client.as_ref().is_some_and(|client| Rc::ptr_eq(client, self)) {
                return client.take();
            }
            None
        });
        drop(forgotten_client);
    }

    fn die(self: &Rc<Self>) {
        // NB: Forgetting this client, or telling its streams, can drop the last reference to it.
        let _keep_client_alive_until_death_is_handled = Rc::clone(self);
        self.forget();
        let streams = std::mem::take(&mut *self.streams.borrow_mut());
        let mut streams: Vec<(u64, Rc<CaptureStream>)> = streams
            .into_iter()
            .filter_map(|(stream_id, stream)| stream.upgrade().map(|stream| (stream_id, stream)))
            .collect();
        streams.sort_unstable_by_key(|(stream_id, _)| *stream_id);
        for (_, stream) in streams {
            stream.connection_lost();
        }
    }

    fn dispatch(self: &Rc<Self>) {
        let mut handler = MessagesFromServer {
            client: Rc::clone(self),
        };
        self.dispatcher.dispatch_arrived(&mut handler);
    }

    pub(crate) fn connection(&self) -> &Arc<ServerConnection> {
        &self.connection
    }

    pub(crate) fn post<M: EndpointMessage<Endpoint = screen_capture_server::Endpoint>>(&self, message: M) {
        let _ = self.connection.post(message);
    }

    pub(crate) fn allocate_stream_id(&self) -> u64 {
        let stream_id = self.newest_stream_id.get().wrapping_add(1);
        self.newest_stream_id.set(stream_id);
        stream_id
    }

    pub(crate) fn register_stream(&self, stream: &Rc<CaptureStream>) {
        self.streams.borrow_mut().insert(stream.id(), Rc::downgrade(stream));
    }

    pub(crate) fn unregister_stream(&self, stream_id: u64) {
        let stream = self.streams.borrow_mut().remove(&stream_id);
        drop(stream);
    }

    // The stream that the server names, if it is still open or opening. A stream that the client never opened is
    // misbehaviour, while one that it closed or that ended is a race that the server cannot avoid.
    fn stream_named_by_server(&self, stream_id: u64) -> Result<Option<Rc<CaptureStream>>, Misbehavior> {
        if stream_id == 0 || stream_id > self.newest_stream_id.get() {
            return Err(Misbehavior("The server named a stream that the renderer never opened"));
        }
        Ok(self.streams.borrow().get(&stream_id).and_then(Weak::upgrade))
    }

    fn take_frame_id(&self, frame_id: u64) -> Result<(), Misbehavior> {
        if frame_id <= self.newest_frame_id.get() {
            return Err(Misbehavior(
                "The server lent a frame whose id is not greater than the one before",
            ));
        }
        self.newest_frame_id.set(frame_id);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn current_client_of_this_thread() -> Option<Rc<Client>> {
        CLIENT.with(|client| client.borrow().clone())
    }

    #[cfg(test)]
    pub(crate) fn flush_for_testing(&self) {
        self.connection.flush();
    }
}

// What the server sends the client.
struct MessagesFromServer {
    client: Rc<Client>,
}

impl screen_capture_client::Handler for MessagesFromServer {
    fn stream_opened(&mut self, message: screen_capture_client::messages::StreamOpened) -> Result<(), Misbehavior> {
        if let Some(stream) = self.client.stream_named_by_server(message.stream_id)? {
            stream.server_opened(message.kind);
        }
        Ok(())
    }

    fn stream_open_failed(
        &mut self,
        message: screen_capture_client::messages::StreamOpenFailed,
    ) -> Result<(), Misbehavior> {
        if let Some(stream) = self.client.stream_named_by_server(message.stream_id)? {
            stream.server_failed_to_open(message.failure.into());
        }
        Ok(())
    }

    fn frame_captured(&mut self, message: screen_capture_client::messages::FrameCaptured) -> Result<(), Misbehavior> {
        let stream = self.client.stream_named_by_server(message.stream_id)?;
        self.client.take_frame_id(message.frame_id)?;
        // NB: The server takes back the frames of a stream that closed or ended, so this one needs no release.
        if let Some(stream) = stream {
            stream.server_lent_frame(
                message.frame_id,
                message.metadata,
                message.pixels,
                message.captured_at,
                self.client.generation,
            );
        }
        Ok(())
    }

    fn stream_muted_changed(
        &mut self,
        message: screen_capture_client::messages::StreamMutedChanged,
    ) -> Result<(), Misbehavior> {
        if let Some(stream) = self.client.stream_named_by_server(message.stream_id)? {
            stream.server_muted_changed(message.muted);
        }
        Ok(())
    }

    fn stream_ended(&mut self, message: screen_capture_client::messages::StreamEnded) -> Result<(), Misbehavior> {
        if let Some(stream) = self.client.stream_named_by_server(message.stream_id)? {
            stream.server_ended();
        }
        Ok(())
    }

    fn peer_disconnected(&mut self) {
        if let Some(misbehavior) = self.client.connection.peer_misbehavior() {
            ak::warnln!("ScreenCapture: The screen capture server misbehaved: {misbehavior}");
        }
        self.client.shutdown_from_event_loop();
    }
}

#[cfg(test)]
mod tests;
