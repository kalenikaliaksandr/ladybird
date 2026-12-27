/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::capture_devices::{CaptureDevices, CaptureSubscriberId};
use crate::ipc_types::audio_client::{self, messages as client_messages};
use crate::ipc_types::audio_server::{self, messages};
use crate::playback_stream_mixer::{MixerClientId, PlaybackStreamMixer};
use libaudio_rust::audio_devices::{AudioDeviceInfo, AudioDevices, DevicesChangedListenerId};
use libaudio_rust::playback_group_id::PlaybackGroupId;
use libaudio_rust::record_stream_failure::RecordStreamFailure;
use libaudio_rust::sample_specification::SampleSpecification;
use libaudio_rust::shared_audio_frame_ring::{SharedAudioFrameRingReader, SharedAudioFrameRingWriter};
use libcore_rust::event_loop_handle::{EventLoopHandle, LoopBoundWeak};
use libipc_rust::transport::Transport;
use libipc_rust::wire::{ByteString, EndpointMessage, Misbehavior};
use libipc_rust::{Connection, DispatcherSlot, Reply};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Deref;
use std::rc::{Rc, Weak};
use std::sync::Arc;

type ClientConnection = Connection<audio_server::Endpoint, audio_client::Endpoint>;
type ClientDispatcherSlot = DispatcherSlot<audio_server::Endpoint, audio_client::Endpoint>;

// Hears whether the client may capture.
pub type CaptureDecision = Box<dyn FnOnce(bool)>;

pub trait ServerConnectionOwner {
    // Asks the Browser whether the client's tab may capture from the device; the answer comes once, on this thread.
    fn request_capture_permission(&self, device_id: &ByteString, group: PlaybackGroupId, on_decided: CaptureDecision);

    // A capture stream counts from the moment the Browser lets it capture until it is gone, however it goes.
    fn capture_started(&self, group: PlaybackGroupId);
    fn capture_stopped(&self, group: PlaybackGroupId);

    // The client disconnected, and its streams have left the mixer.
    fn client_disconnected(&self);
}

struct StreamState {
    mixer_client_id: MixerClientId,
    session_id: u64,
    creation_reply: Option<Reply<messages::CreateStreamResponse>>,
    has_ring: bool,
    // Requests that the client sent before hearing of the loss are answered as though they were carried out.
    is_lost: bool,
    volume: f32,
}

struct RecordStreamState {
    group: PlaybackGroupId,
    creation_reply: Option<Reply<messages::CreateRecordStreamResponse>>,
    // Tells the stream from an earlier one with the same id, for which the Browser is still being asked.
    generation: u64,
    // None while the Browser is being asked.
    subscriber_id: Option<CaptureSubscriberId>,
}

// The server end of one client process's audio connection; each stream becomes a client of the tab's mixer.
pub struct ServerConnection {
    weak_self: Weak<ServerConnection>,
    connection: Arc<ClientConnection>,
    dispatcher: ClientDispatcherSlot,
    owner: Box<dyn ServerConnectionOwner>,

    mixer: Rc<PlaybackStreamMixer>,
    session_groups: RefCell<HashMap<u64, PlaybackGroupId>>,
    streams: RefCell<HashMap<u64, StreamState>>,

    capture_devices: Rc<CaptureDevices>,
    record_streams: RefCell<HashMap<u64, RecordStreamState>>,
    next_record_stream_generation: Cell<u64>,
    capture_is_permitted: Cell<bool>,

    audio_devices: Rc<AudioDevices>,
    // Set once the client watches the devices.
    devices_changed_listener: Cell<Option<DevicesChangedListenerId>>,
}

impl ServerConnection {
    // The messages of the connection are dispatched on the event loop, whose thread this must be.
    pub fn create(
        transport: Transport,
        event_loop: EventLoopHandle,
        owner: Box<dyn ServerConnectionOwner>,
        mixer: Rc<PlaybackStreamMixer>,
        capture_devices: Rc<CaptureDevices>,
        audio_devices: Rc<AudioDevices>,
    ) -> Rc<ServerConnection> {
        Rc::new_cyclic(|weak_self: &Weak<ServerConnection>| {
            let arrival_target = LoopBoundWeak::new(event_loop, weak_self.clone());
            let (connection, dispatcher) = ClientDispatcherSlot::connect(transport, move || {
                arrival_target.post(|connection| connection.dispatch());
            });
            ServerConnection {
                weak_self: weak_self.clone(),
                connection,
                dispatcher,
                owner,
                mixer,
                session_groups: RefCell::new(HashMap::new()),
                streams: RefCell::new(HashMap::new()),
                capture_devices,
                record_streams: RefCell::new(HashMap::new()),
                next_record_stream_generation: Cell::new(0),
                capture_is_permitted: Cell::new(false),
                audio_devices,
                devices_changed_listener: Cell::new(None),
            }
        })
    }

    fn dispatch(self: &Rc<Self>) {
        let mut handler = MessageHandler(Rc::clone(self));
        self.dispatcher.dispatch_arrived(&mut handler);
    }

    fn post<Message: EndpointMessage<Endpoint = audio_client::Endpoint>>(&self, message: Message) {
        let _ = self.connection.post(message);
    }

    // Whether the Browser says the client's tab holds the microphone permission. Without it the client learns of the
    // devices by their existence alone, and the capture streams it has are closed.
    pub fn set_capture_permitted(&self, permitted: bool) {
        if self.capture_is_permitted.replace(permitted) == permitted {
            return;
        }
        if !permitted {
            for (stream_id, mut stream) in self.record_streams.take() {
                match stream.creation_reply.take() {
                    Some(reply) => refuse_record_stream(reply, RecordStreamFailure::Refused),
                    None => self.post(client_messages::RecordStreamClosed { stream_id }),
                }
                self.record_stream_gone(&stream);
            }
        }
        if self.devices_changed_listener.get().is_some() {
            self.send_device_list();
        }
    }

    // The mixer lost its device and every stream with it; the client hears so for each of its streams.
    pub fn device_lost(&self) {
        for (stream_id, stream) in &mut *self.streams.borrow_mut() {
            if !std::mem::replace(&mut stream.is_lost, true) {
                stream.has_ring = false;
                self.post(client_messages::StreamLost { stream_id: *stream_id });
            }
        }
    }

    fn remove_everything(&self) {
        if let Some(listener_id) = self.devices_changed_listener.take() {
            self.audio_devices.remove_devices_changed_listener(listener_id);
        }
        for stream in self.streams.take().into_values() {
            if stream.has_ring {
                self.mixer.remove_client(stream.mixer_client_id);
            }
        }
        for stream in self.record_streams.take().into_values() {
            self.record_stream_gone(&stream);
        }
    }

    // The streams of a destroyed session belong to no group, and play into nothing.
    fn move_streams_of_session_to(&self, session_id: u64, group: Option<PlaybackGroupId>) {
        for stream in self.streams.borrow().values() {
            if stream.session_id == session_id && stream.has_ring {
                self.mixer.set_client_group(stream.mixer_client_id, group);
            }
        }
    }

    fn device_ready(&self, stream_id: u64, mixer_client_id: MixerClientId, sample_specification: SampleSpecification) {
        let reply = {
            let mut streams = self.streams.borrow_mut();
            // The client may have given up on the stream while the device was opening.
            let Some(stream) = streams
                .get_mut(&stream_id)
                .filter(|stream| stream.mixer_client_id == mixer_client_id)
            else {
                return;
            };
            stream.creation_reply.take().expect("the client waits for the device")
        };
        reply.send(messages::CreateStreamResponse {
            sample_specification: Some(sample_specification),
            device_latency_ms: self.mixer.device_target_latency_ms(),
        });
    }

    // Returns the mixer's client of the stream, if the stream has a ring.
    fn mixer_client_of(
        &self,
        stream_id: u64,
        unknown_stream: &'static str,
    ) -> Result<Option<MixerClientId>, Misbehavior> {
        let streams = self.streams.borrow();
        let stream = streams.get(&stream_id).ok_or(Misbehavior(unknown_stream))?;
        Ok(stream.has_ring.then_some(stream.mixer_client_id))
    }

    fn send_device_list(&self) {
        let list = self.audio_devices.list();
        // A page without the permission may learn only that devices exist, so that is all its process learns.
        let visible = |devices: &Vec<AudioDeviceInfo>| {
            if self.capture_is_permitted.get() {
                return devices.clone();
            }
            let any_device = devices.first().map(|_| AudioDeviceInfo {
                is_default: true,
                ..AudioDeviceInfo::default()
            });
            any_device.into_iter().collect()
        };
        self.post(client_messages::DevicesChanged {
            inputs: visible(&list.inputs),
            outputs: visible(&list.outputs),
        });
    }

    fn record_stream_gone(&self, stream: &RecordStreamState) {
        if let Some(subscriber_id) = stream.subscriber_id {
            self.capture_devices.unsubscribe(subscriber_id);
            self.owner.capture_stopped(stream.group);
        }
    }

    fn capture_permission_decided(&self, stream_id: u64, generation: u64, device_id: &ByteString, allowed: bool) {
        let group = {
            let mut record_streams = self.record_streams.borrow_mut();
            let Some(stream) = record_streams
                .get_mut(&stream_id)
                .filter(|stream| stream.generation == generation)
            else {
                return;
            };
            if !allowed {
                let reply = stream.creation_reply.take().expect("the client waits for the decision");
                record_streams.remove(&stream_id);
                drop(record_streams);
                refuse_record_stream(reply, RecordStreamFailure::Refused);
                return;
            }
            stream.group
        };
        // The stream counts as capturing from here on, even while the device opens.
        self.owner.capture_started(group);

        let weak_self = self.weak_self.clone();
        let subscriber_id = self.capture_devices.subscribe(
            device_id,
            Box::new(move |subscriber_id, sample_specification| {
                if let Some(connection) = weak_self.upgrade() {
                    connection.capture_device_ready(stream_id, subscriber_id, sample_specification);
                }
            }),
        );
        // The callback may have failed and removed the stream already.
        if let Some(stream) = self.record_streams.borrow_mut().get_mut(&stream_id) {
            stream.subscriber_id = Some(subscriber_id);
        }
    }

    fn capture_device_ready(
        &self,
        stream_id: u64,
        subscriber_id: CaptureSubscriberId,
        sample_specification: Option<SampleSpecification>,
    ) {
        // A quarter of a second of room: the client pops every fragment, so this only ever absorbs scheduling hiccups.
        let ring = sample_specification.and_then(|specification| {
            SharedAudioFrameRingWriter::create(
                specification.sample_rate(),
                u32::from(specification.channel_count()),
                (specification.sample_rate() / 4) as usize,
            )
            .and_then(|writer| Ok((writer.duplicate_ring()?, writer)))
            .ok()
        });

        let mut record_streams = self.record_streams.borrow_mut();
        // The client may have given up on the stream while the device was opening.
        let Some(stream) = record_streams.get_mut(&stream_id) else {
            return;
        };
        let reply = stream.creation_reply.take().expect("the client waits for the device");
        let Some((ring, writer)) = ring else {
            stream.subscriber_id = Some(subscriber_id);
            let stream = record_streams.remove(&stream_id).unwrap();
            drop(record_streams);
            self.record_stream_gone(&stream);
            refuse_record_stream(reply, RecordStreamFailure::DeviceUnavailable);
            return;
        };
        drop(record_streams);
        self.capture_devices.attach_ring(subscriber_id, writer);
        reply.send(messages::CreateRecordStreamResponse {
            ring: Some(ring),
            failure: None,
        });
    }
}

fn refuse_record_stream(reply: Reply<messages::CreateRecordStreamResponse>, failure: RecordStreamFailure) {
    reply.send(messages::CreateRecordStreamResponse {
        ring: None,
        failure: Some(failure),
    });
}

impl Drop for ServerConnection {
    fn drop(&mut self) {
        self.remove_everything();
    }
}

struct MessageHandler(Rc<ServerConnection>);

impl Deref for MessageHandler {
    type Target = ServerConnection;

    fn deref(&self) -> &ServerConnection {
        &self.0
    }
}

impl audio_server::Handler for MessageHandler {
    fn declare_session(&mut self, message: messages::DeclareSession) -> Result<(), Misbehavior> {
        let replaced_group = self
            .session_groups
            .borrow_mut()
            .insert(message.session_id, message.group);
        if replaced_group.is_some() {
            return Err(Misbehavior("declare_session: session ID already exists"));
        }
        Ok(())
    }

    fn rebind_session(&mut self, message: messages::RebindSession) -> Result<(), Misbehavior> {
        *self
            .session_groups
            .borrow_mut()
            .get_mut(&message.session_id)
            .ok_or(Misbehavior("rebind_session: unknown session"))? = message.group;
        self.move_streams_of_session_to(message.session_id, Some(message.group));
        Ok(())
    }

    fn destroy_session(&mut self, message: messages::DestroySession) -> Result<(), Misbehavior> {
        self.session_groups
            .borrow_mut()
            .remove(&message.session_id)
            .ok_or(Misbehavior("destroy_session: unknown session"))?;
        self.move_streams_of_session_to(message.session_id, None);
        Ok(())
    }

    fn create_stream(
        &mut self,
        message: messages::CreateStream,
        reply: Reply<messages::CreateStreamResponse>,
    ) -> Result<(), Misbehavior> {
        let messages::CreateStream { stream_id, session_id } = message;
        if self.streams.borrow().contains_key(&stream_id) {
            return Err(Misbehavior("create_stream: stream ID already exists"));
        }
        if !self.session_groups.borrow().contains_key(&session_id) {
            return Err(Misbehavior("create_stream: unknown session"));
        }
        let mixer_client_id = self.mixer.allocate_client_id();
        self.streams.borrow_mut().insert(
            stream_id,
            StreamState {
                mixer_client_id,
                session_id,
                creation_reply: Some(reply),
                has_ring: false,
                is_lost: false,
                volume: 1.0,
            },
        );
        let weak_self = self.weak_self.clone();
        self.mixer.when_device_ready(Box::new(move |sample_specification| {
            if let Some(connection) = weak_self.upgrade() {
                connection.device_ready(stream_id, mixer_client_id, sample_specification);
            }
        }));
        Ok(())
    }

    fn destroy_stream(&mut self, message: messages::DestroyStream) -> Result<(), Misbehavior> {
        let stream = self.streams.borrow_mut().remove(&message.stream_id);
        if let Some(stream) = stream.filter(|stream| stream.has_ring) {
            self.mixer.remove_client(stream.mixer_client_id);
        }
        Ok(())
    }

    fn attach_stream_ring(&mut self, message: messages::AttachStreamRing) -> Result<(), Misbehavior> {
        let mut streams = self.streams.borrow_mut();
        let stream = streams
            .get_mut(&message.stream_id)
            .ok_or(Misbehavior("attach_stream_ring: unknown stream"))?;
        if stream.is_lost {
            return Ok(());
        }
        if stream.has_ring {
            return Err(Misbehavior("attach_stream_ring: stream already has a ring"));
        }
        let matches_device = self.mixer.device_sample_specification().is_some_and(|specification| {
            message.ring.sample_rate() == specification.sample_rate()
                && message.ring.channel_count() == u32::from(specification.channel_count())
        });
        if !matches_device {
            return Err(Misbehavior("attach_stream_ring: ring does not match the device format"));
        }
        let ring = SharedAudioFrameRingReader::map(message.ring)
            .map_err(|_| Misbehavior("attach_stream_ring: ring cannot be mapped"))?;
        stream.has_ring = true;
        let group = self.session_groups.borrow().get(&stream.session_id).copied();
        self.mixer
            .add_client(stream.mixer_client_id, ring, stream.volume, group);
        Ok(())
    }

    fn resume_stream(
        &mut self,
        message: messages::ResumeStream,
        reply: Reply<messages::ResumeStreamResponse>,
    ) -> Result<(), Misbehavior> {
        let is_lost = self
            .streams
            .borrow()
            .get(&message.stream_id)
            .is_some_and(|stream| stream.is_lost);
        let mixer_client_id = self.mixer_client_of(message.stream_id, "resume_stream: unknown stream")?;
        match mixer_client_id {
            Some(mixer_client_id) => self.mixer.resume_client(mixer_client_id),
            None if is_lost => {}
            None => return Err(Misbehavior("resume_stream: stream has no ring")),
        }
        reply.send(messages::ResumeStreamResponse);
        Ok(())
    }

    fn drain_stream(
        &mut self,
        message: messages::DrainStream,
        reply: Reply<messages::DrainStreamResponse>,
    ) -> Result<(), Misbehavior> {
        match self.mixer_client_of(message.stream_id, "drain_stream: unknown stream")? {
            Some(mixer_client_id) => self.mixer.drain_client(
                mixer_client_id,
                Box::new(move || reply.send(messages::DrainStreamResponse)),
            ),
            None => reply.send(messages::DrainStreamResponse),
        }
        Ok(())
    }

    fn discard_stream(
        &mut self,
        message: messages::DiscardStream,
        reply: Reply<messages::DiscardStreamResponse>,
    ) -> Result<(), Misbehavior> {
        if let Some(mixer_client_id) = self.mixer_client_of(message.stream_id, "discard_stream: unknown stream")? {
            self.mixer.discard_client(mixer_client_id);
        }
        reply.send(messages::DiscardStreamResponse);
        Ok(())
    }

    fn set_stream_volume(&mut self, message: messages::SetStreamVolume) -> Result<(), Misbehavior> {
        let mixer_client_id = self.mixer_client_of(message.stream_id, "set_stream_volume: unknown stream")?;
        if !(0.0..=1.0).contains(&message.volume) {
            return Err(Misbehavior("set_stream_volume: volume is outside [0, 1]"));
        }
        if let Some(stream) = self.streams.borrow_mut().get_mut(&message.stream_id) {
            stream.volume = message.volume;
        }
        if let Some(mixer_client_id) = mixer_client_id {
            self.mixer.set_client_gain(mixer_client_id, message.volume);
        }
        Ok(())
    }

    fn watch_devices(&mut self, _: messages::WatchDevices) -> Result<(), Misbehavior> {
        if self.devices_changed_listener.get().is_none() {
            let weak_self = self.weak_self.clone();
            let listener_id = self.audio_devices.add_devices_changed_listener(move || {
                if let Some(connection) = weak_self.upgrade() {
                    connection.send_device_list();
                }
            });
            self.devices_changed_listener.set(Some(listener_id));
        }
        // A list not yet available follows as soon as the platform reports one.
        if self.audio_devices.has_list() {
            self.send_device_list();
        }
        Ok(())
    }

    fn create_record_stream(
        &mut self,
        message: messages::CreateRecordStream,
        reply: Reply<messages::CreateRecordStreamResponse>,
    ) -> Result<(), Misbehavior> {
        let messages::CreateRecordStream {
            stream_id,
            device_id,
            group,
        } = message;
        if self.record_streams.borrow().contains_key(&stream_id) {
            return Err(Misbehavior("create_record_stream: stream ID already exists"));
        }

        // The Browser rules on every request, so a client once allowed cannot simply start another.
        let generation = self.next_record_stream_generation.get();
        self.next_record_stream_generation.set(generation.wrapping_add(1));
        self.record_streams.borrow_mut().insert(
            stream_id,
            RecordStreamState {
                group,
                creation_reply: Some(reply),
                generation,
                subscriber_id: None,
            },
        );
        let weak_self = self.weak_self.clone();
        let requested_device_id = device_id.clone();
        self.owner.request_capture_permission(
            &device_id,
            group,
            Box::new(move |allowed| {
                if let Some(connection) = weak_self.upgrade() {
                    connection.capture_permission_decided(stream_id, generation, &requested_device_id, allowed);
                }
            }),
        );
        Ok(())
    }

    fn destroy_record_stream(&mut self, message: messages::DestroyRecordStream) -> Result<(), Misbehavior> {
        let stream = self.record_streams.borrow_mut().remove(&message.stream_id);
        if let Some(stream) = stream {
            self.record_stream_gone(&stream);
        }
        Ok(())
    }

    fn peer_disconnected(&mut self) {
        self.remove_everything();
        self.owner.client_disconnected();
    }
}

#[cfg(test)]
mod tests;
