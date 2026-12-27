/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::audio_devices::AudioDeviceList;
use crate::audio_thread::spawn_audio_thread;
use crate::capture_pump::{CapturePump, CaptureSubscriber, OpenCaptureSource};
use crate::channel_map::ChannelMap;
use crate::control_loop::run_on_control_loop;
use crate::ipc_types::audio_client::{self, messages as client_messages};
use crate::ipc_types::audio_server::{self, messages};
use crate::limits::MAX_AUDIO_SAMPLE_RATE;
use crate::output_session::OutputSession;
use crate::playback_group_id::PlaybackGroupId;
use crate::playback_stream::{AudioDataRequestCallback, OutputState, PlaybackStreamRequestCompletion};
use crate::record_stream::{
    RecordCallback, RecordStream, RecordStreamCreationCompletion, RecordStreamEnd, RecordStreamEndCallback,
};
use crate::record_stream_failure::RecordStreamFailure;
use crate::remote_playback_stream::RemotePlaybackStream;
use crate::sample_specification::SampleSpecification;
use crate::shared_audio_frame_ring::{SharedAudioFrameRing, SharedAudioFrameRingReader};
use ak::error::{Error, ErrorOr};
use ak::time::Duration;
use libcore_rust::event_loop_handle::EventLoopHandle;
use libipc_rust::transport::Transport;
use libipc_rust::wire::{ByteString, EndpointMessage, Misbehavior};
use libipc_rust::{ChannelEnd, Connection, DispatcherSlot};
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;

// The ring only has to cover the pump's cadence; the device's own buffer spends the rest of a stream's budget.
const MINIMUM_RING_LATENCY_MS: u32 = 30;

type ServerConnection = Connection<audio_client::Endpoint, audio_server::Endpoint>;
type ServerDispatcherSlot = DispatcherSlot<audio_client::Endpoint, audio_server::Endpoint>;

// Gets the server's end of a new channel to the AudioServer, through the Browser. If there is no server to be had, the
// end is dropped, and the connection dies. It is called on the thread of the event loop that it was installed with.
pub type ServerConnector = Box<dyn Fn(AudioServerEnd) + Send + Sync>;
pub type AudioServerEnd = ChannelEnd<{ audio_server::ENDPOINT_MAGIC }>;
// Resolves once the server reports the device format; rejects if it cannot open a device or dies first.
pub type StreamCreationCompletion = Box<dyn FnOnce(ErrorOr<Arc<RemotePlaybackStream>>) + Send>;
// Control thread. on_complete runs here when the server reports the request done or the connection dies, with the
// stream if it is still alive; it holds no reference to the stream.
pub(crate) type RequestCompletion = Box<dyn FnOnce(Option<Arc<RemotePlaybackStream>>) + Send>;
// Control thread. Gets the server's devices, now and on every change, and an error once when the connection dies.
pub type AudioDeviceListCallback = Arc<dyn Fn(ErrorOr<AudioDeviceList>) + Send + Sync>;

struct InstalledServerConnector {
    connector: Arc<ServerConnector>,
    control_loop: EventLoopHandle,
}

struct ProcessState {
    server_connector: Option<InstalledServerConnector>,
    connection: Option<Arc<ClientConnection>>,
}

static PROCESS_STATE: Mutex<ProcessState> = Mutex::new(ProcessState {
    server_connector: None,
    connection: None,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamRequest {
    Resume,
    Drain,
    Discard,
}

struct PendingRecordStream {
    callback: RecordCallback,
    on_ended: RecordStreamEndCallback,
    completion: RecordStreamCreationCompletion,
}

// One per device and page this process records from, under the id of the server-side stream.
struct CaptureSource {
    device_id: ByteString,
    group: PlaybackGroupId,
    pending: Vec<PendingRecordStream>,
    // None until the server hands over the ring.
    open: Option<Arc<OpenCaptureSource>>,
}

struct ControlState {
    next_stream_id: u64,
    capture_sources: BTreeMap<u64, CaptureSource>,
    // Started by the first capture.
    capture_pump: Option<CapturePump>,
    on_device_list: Option<AudioDeviceListCallback>,

    is_dead: bool,
}

impl ControlState {
    fn allocate_stream_id(&mut self) -> u64 {
        let stream_id = self.next_stream_id;
        self.next_stream_id = stream_id.wrapping_add(1);
        stream_id
    }

    fn take_capture_source(&mut self, stream_id: u64) -> Option<CaptureSource> {
        let source = self.capture_sources.remove(&stream_id)?;
        if let (Some(pump), Some(open)) = (&self.capture_pump, &source.open) {
            pump.remove_source(open);
        }
        Some(source)
    }
}

struct QueuedRequest {
    // Weak, so that a request does not keep the pump calling the data callback of a stream that was dropped.
    stream: Weak<RemotePlaybackStream>,
    request: StreamRequest,
    completion: PlaybackStreamRequestCompletion,
}

struct PumpState {
    // Streams register themselves for their lifetime; the pump takes a reference only if one is still alive.
    streams: Vec<(u64, Weak<RemotePlaybackStream>)>,
    requests: Vec<QueuedRequest>,
    pump_should_exit: bool,
    pump_woken: bool,
    pump_period: Duration,
}

struct Pump {
    mutex: Mutex<PumpState>,
    condition: Condvar,
}

// A process's connection to the AudioServer, with the one pump thread that keeps every playback stream's ring filled, and
// the one that delivers what every record stream captures.
pub struct ClientConnection {
    control_loop: EventLoopHandle,
    connection: Arc<ServerConnection>,
    dispatcher: ServerDispatcherSlot,
    control: Mutex<ControlState>,
    pump: Arc<Pump>,
    pump_thread: Option<JoinHandle<()>>,
}

impl ClientConnection {
    // Connections are dispatched on the event loop, whichever thread acquires them.
    pub fn set_server_connector(event_loop: &EventLoopHandle, connector: Option<ServerConnector>) {
        let connector = connector.map(|connector| InstalledServerConnector {
            connector: Arc::new(connector),
            control_loop: event_loop.clone(),
        });
        let replaced_connector = std::mem::replace(&mut PROCESS_STATE.lock().unwrap().server_connector, connector);
        drop(replaced_connector);
    }

    pub fn has_server_connector() -> bool {
        PROCESS_STATE.lock().unwrap().server_connector.is_some()
    }

    // The process's connection, established on first use and replaced after it dies.
    pub fn acquire() -> ErrorOr<Arc<ClientConnection>> {
        let mut process_state = PROCESS_STATE.lock().unwrap();
        if let Some(connection) = &process_state.connection {
            return Ok(connection.clone());
        }
        let Some(server_connector) = &process_state.server_connector else {
            return Err(Error::from_string_literal("No audio server connector is installed"));
        };
        let connector = server_connector.connector.clone();
        let control_loop = server_connector.control_loop.clone();

        let (transport, client) = AudioServerEnd::with_transport_of_peer().map_err(Error::from)?;
        let connection = ClientConnection::construct_on(transport, control_loop.clone());
        process_state.connection = Some(connection.clone());
        drop(process_state);
        run_on_control_loop(&control_loop, move || connector(client));
        Ok(connection)
    }

    // The process's connection, if it has one now.
    pub fn established() -> Option<Arc<ClientConnection>> {
        PROCESS_STATE.lock().unwrap().connection.clone()
    }

    // The connection is dispatched on the event loop.
    pub fn construct_on(transport: Transport, control_loop: EventLoopHandle) -> Arc<ClientConnection> {
        Arc::new_cyclic(|weak_self: &Weak<ClientConnection>| {
            let (connection, dispatcher) = ServerDispatcherSlot::connect(transport, {
                let arrival_target = weak_self.clone();
                let event_loop = control_loop.clone();
                move || {
                    let arrival_target = arrival_target.clone();
                    event_loop.deferred_invoke(move || {
                        if let Some(connection) = arrival_target.upgrade() {
                            connection.dispatch();
                        }
                    });
                }
            });
            let pump = Arc::new(Pump {
                mutex: Mutex::new(PumpState {
                    streams: Vec::new(),
                    requests: Vec::new(),
                    pump_should_exit: false,
                    pump_woken: false,
                    pump_period: Duration::from_milliseconds(25),
                }),
                condition: Condvar::new(),
            });
            let pump_thread = spawn_audio_thread("Audio Pump", {
                let pump = pump.clone();
                let control_loop = control_loop.clone();
                move || pump_thread_main(&pump, &control_loop)
            });
            ClientConnection {
                control_loop,
                connection,
                dispatcher,
                control: Mutex::new(ControlState {
                    next_stream_id: 1,
                    capture_sources: BTreeMap::new(),
                    capture_pump: None,
                    on_device_list: None,

                    is_dead: false,
                }),
                pump,
                pump_thread: Some(pump_thread),
            }
        })
    }

    pub fn event_loop(&self) -> &EventLoopHandle {
        &self.control_loop
    }

    pub fn post<Message: EndpointMessage<Endpoint = audio_server::Endpoint>>(&self, message: Message) {
        let _ = self.connection.post(message);
    }

    fn dispatch(self: &Arc<Self>) {
        let mut handler = self.clone();
        self.dispatcher.dispatch_arrived(&mut handler);
    }

    // Closes the connection and dies at once, as when the server goes away. Must be called on the connection's thread.
    pub fn shutdown(self: &Arc<Self>) {
        assert!(self.control_loop.is_current());
        if self.is_dead() {
            return;
        }
        self.dispatcher.close();
        self.die();
    }

    fn is_dead(&self) -> bool {
        self.control.lock().unwrap().is_dead
    }

    fn die(self: &Arc<Self>) {
        // NB: Forgetting this connection below can drop the last reference to it.
        let _keep_alive_until_death_is_handled = self.clone();
        self.control.lock().unwrap().is_dead = true;
        {
            let mut process_state = PROCESS_STATE.lock().unwrap();
            if process_state
                .connection
                .as_ref()
                .is_some_and(|connection| Arc::ptr_eq(connection, self))
            {
                process_state.connection = None;
            }
        }

        let live_streams: Vec<Arc<RemotePlaybackStream>> = {
            let pump_state = self.pump.mutex.lock().unwrap();
            pump_state
                .streams
                .iter()
                .filter_map(|(_, stream)| stream.upgrade())
                .collect()
        };
        for stream in &live_streams {
            stream.connection_lost();
        }

        let (capture_sources, on_device_list) = {
            let mut control = self.control.lock().unwrap();
            let stream_ids: Vec<u64> = control.capture_sources.keys().copied().collect();
            let capture_sources: Vec<CaptureSource> = stream_ids
                .into_iter()
                .filter_map(|stream_id| control.take_capture_source(stream_id))
                .collect();
            (capture_sources, control.on_device_list.take())
        };
        for mut source in capture_sources {
            source.fail(RecordStreamFailure::DeviceUnavailable);
            source.end(RecordStreamEnd::Lost);
        }
        // Whatever the server knew went with it; the watcher hears so once.
        if let Some(on_device_list) = on_device_list {
            on_device_list(Err(Error::from_string_literal("Audio server connection died")));
        }
    }

    fn find_live_stream(&self, stream_id: u64) -> Option<Arc<RemotePlaybackStream>> {
        let pump_state = self.pump.mutex.lock().unwrap();
        pump_state
            .streams
            .iter()
            .filter(|(id, _)| *id == stream_id)
            .find_map(|(_, stream)| stream.upgrade())
    }

    // Resolves once the server reports the device format; rejects if it cannot open a device or dies first. The stream
    // keeps its session, as does its creation until then.
    pub fn create_stream(
        self: &Arc<Self>,
        initial_state: OutputState,
        target_latency_ms: u32,
        session: Arc<OutputSession>,
        callback: AudioDataRequestCallback,
        completion: StreamCreationCompletion,
    ) {
        if self.is_dead() {
            completion(Err(Error::from_string_literal("Audio server connection has died")));
            return;
        }
        session.declare_on(self);
        let session_id = session.id();
        let stream_id = self.control.lock().unwrap().allocate_stream_id();
        let client = Arc::downgrade(self);
        let result = self
            .connection
            .call(messages::CreateStream { stream_id, session_id }, move |response| {
                let (Some(client), Ok(response)) = (client.upgrade(), response) else {
                    return completion(Err(Error::from_string_literal(
                        "Audio server connection died before the stream was created",
                    )));
                };
                let Some(sample_specification) = response.sample_specification else {
                    return completion(Err(Error::from_string_literal(
                        "Audio server could not open an output device",
                    )));
                };
                let device_latency_ms = response.device_latency_ms;
                if !sample_specification.is_valid() || sample_specification.sample_rate() > MAX_AUDIO_SAMPLE_RATE {
                    client.post(messages::DestroyStream { stream_id });
                    completion(Err(Error::from_string_literal(
                        "Audio server reported an invalid device format",
                    )));
                    return;
                }
                let mut ring_latency_ms = MINIMUM_RING_LATENCY_MS;
                if target_latency_ms > device_latency_ms.wrapping_add(MINIMUM_RING_LATENCY_MS) {
                    ring_latency_ms = target_latency_ms.wrapping_sub(device_latency_ms);
                }
                {
                    let mut pump_state = client.pump.mutex.lock().unwrap();
                    pump_state.pump_period = pump_state
                        .pump_period
                        .min(Duration::from_milliseconds(i64::from((ring_latency_ms / 4).max(1))));
                }
                let stream = RemotePlaybackStream::create(
                    &client,
                    stream_id,
                    session,
                    sample_specification,
                    ring_latency_ms,
                    initial_state,
                    callback,
                );
                completion(Ok(stream));
            });
        if let Err(unsent) = result {
            unsent.fail();
        }
    }

    pub fn watch_devices(&self, on_device_list: AudioDeviceListCallback) {
        if self.is_dead() {
            on_device_list(Err(Error::from_string_literal("Audio server connection has died")));
            return;
        }
        self.control.lock().unwrap().on_device_list = Some(on_device_list);
        self.post(messages::WatchDevices);
    }

    // Has the server report its devices again, as a change.
    pub(crate) fn request_device_list(&self) {
        if !self.is_dead() {
            self.post(messages::WatchDevices);
        }
    }

    // Streams that record from one device for one page share the server's capture stream and one ring.
    pub fn create_record_stream(
        self: &Arc<Self>,
        device_id: ByteString,
        group: PlaybackGroupId,
        callback: RecordCallback,
        on_ended: RecordStreamEndCallback,
        completion: RecordStreamCreationCompletion,
    ) {
        let mut control = self.control.lock().unwrap();
        if control.is_dead {
            drop(control);
            completion(Err(RecordStreamFailure::DeviceUnavailable));
            return;
        }

        let pending = PendingRecordStream {
            callback,
            on_ended,
            completion,
        };
        let shared_source = control
            .capture_sources
            .iter_mut()
            .find(|(_, source)| source.device_id == device_id && source.group == group);
        if let Some((stream_id, source)) = shared_source {
            let Some(open) = &source.open else {
                source.pending.push(pending);
                return;
            };
            let (stream_id, open) = (*stream_id, open.clone());
            drop(control);
            pending.start_recording(self, stream_id, &open)();
            return;
        }

        let stream_id = control.allocate_stream_id();
        control.capture_sources.insert(
            stream_id,
            CaptureSource {
                device_id: device_id.clone(),
                group,
                pending: vec![pending],
                open: None,
            },
        );
        drop(control);

        let client = Arc::downgrade(self);
        let request = messages::CreateRecordStream {
            stream_id,
            device_id,
            group,
        };
        let result = self.connection.call(request, move |response| {
            // A connection that is gone has failed its captures already.
            let Some(client) = client.upgrade() else {
                return;
            };
            match response {
                Ok(messages::CreateRecordStreamResponse { ring: Some(ring), .. }) => {
                    client.open_capture_source(stream_id, ring);
                }
                Ok(messages::CreateRecordStreamResponse { failure, .. }) => {
                    client.fail_capture_source(stream_id, failure.unwrap_or(RecordStreamFailure::DeviceUnavailable));
                }
                Err(_) => client.fail_capture_source(stream_id, RecordStreamFailure::DeviceUnavailable),
            }
        });
        if let Err(unsent) = result {
            unsent.fail();
        }
    }

    fn open_capture_source(self: &Arc<Self>, stream_id: u64, ring: SharedAudioFrameRing) {
        // FIXME: Support channel layouts beyond mono and stereo.
        let channel_map = match ring.channel_count() {
            1 => Some(ChannelMap::mono()),
            2 => Some(ChannelMap::stereo()),
            _ => None,
        };
        let sample_rate = ring.sample_rate();
        let (Some(channel_map), Ok(ring)) = (channel_map, SharedAudioFrameRingReader::map(ring)) else {
            self.post(messages::DestroyRecordStream { stream_id });
            self.fail_capture_source(stream_id, RecordStreamFailure::DeviceUnavailable);
            return;
        };

        let open = Arc::new(OpenCaptureSource {
            sample_specification: SampleSpecification::new(sample_rate, channel_map),
            ring,
            subscribers: Mutex::new(Vec::new()),
        });
        let pending = {
            let mut control = self.control.lock().unwrap();
            let Some(source) = control.capture_sources.get_mut(&stream_id) else {
                self.post(messages::DestroyRecordStream { stream_id });
                return;
            };
            source.open = Some(open.clone());
            std::mem::take(&mut source.pending)
        };
        let completions: Vec<_> = pending
            .into_iter()
            .map(|pending| pending.start_recording(self, stream_id, &open))
            .collect();
        self.control
            .lock()
            .unwrap()
            .capture_pump
            .get_or_insert_with(CapturePump::start)
            .add_source(open);
        for complete in completions {
            complete();
        }
    }

    fn fail_capture_source(&self, stream_id: u64, failure: RecordStreamFailure) {
        let source = self.control.lock().unwrap().take_capture_source(stream_id);
        if let Some(mut source) = source {
            source.fail(failure);
        }
    }

    pub(crate) fn record_stream_dropped(&self, subscriber: &Arc<CaptureSubscriber>) {
        let stream_id = subscriber.stream_id();
        let mut control = self.control.lock().unwrap();
        let Some(CaptureSource {
            open: Some(open),
            pending,
            ..
        }) = control.capture_sources.get(&stream_id)
        else {
            return;
        };
        let mut subscribers = open.subscribers.lock().unwrap();
        subscribers.retain(|candidate| !Arc::ptr_eq(candidate, subscriber));
        if !subscribers.is_empty() || !pending.is_empty() {
            return;
        }
        drop(subscribers);
        control.take_capture_source(stream_id);
        drop(control);
        self.post(messages::DestroyRecordStream { stream_id });
    }

    // Whether a capture waits on the server for its device, which another capture of the same device would join.
    pub fn capture_is_pending_for_testing(&self) -> bool {
        let control = self.control.lock().unwrap();
        control.capture_sources.values().any(|source| source.open.is_none())
    }

    pub fn capture_stream_count_for_testing(&self) -> usize {
        let control = self.control.lock().unwrap();
        let open_sources = control
            .capture_sources
            .values()
            .filter_map(|source| source.open.as_ref());
        open_sources.map(|open| open.subscribers.lock().unwrap().len()).sum()
    }

    pub(crate) fn session_rebound(&self, session_id: u64, group: PlaybackGroupId) {
        if self.is_dead() {
            return;
        }
        self.post(messages::RebindSession { session_id, group });
    }

    pub(crate) fn session_destroyed(&self, session_id: u64) {
        if self.is_dead() {
            return;
        }
        self.post(messages::DestroySession { session_id });
    }

    pub(crate) fn send_request(&self, stream_id: u64, request: StreamRequest, on_complete: RequestCompletion) {
        let stream = self
            .find_live_stream(stream_id)
            .as_ref()
            .map(Arc::downgrade)
            .unwrap_or_default();
        let finish = move || on_complete(stream.upgrade());
        let result = match request {
            StreamRequest::Resume => self
                .connection
                .call(messages::ResumeStream { stream_id }, move |_| finish()),
            StreamRequest::Drain => self
                .connection
                .call(messages::DrainStream { stream_id }, move |_| finish()),
            StreamRequest::Discard => self
                .connection
                .call(messages::DiscardStream { stream_id }, move |_| finish()),
        };
        if let Err(unsent) = result {
            unsent.fail();
        }
    }

    pub(crate) fn stream_destroyed(&self, stream_id: u64) {
        if self.is_dead() {
            return;
        }
        self.post(messages::DestroyStream { stream_id });
    }

    pub(crate) fn register_stream(&self, stream_id: u64, stream: Weak<RemotePlaybackStream>) {
        let mut pump_state = self.pump.mutex.lock().unwrap();
        pump_state.streams.push((stream_id, stream));
        pump_state.pump_woken = true;
        self.pump.condition.notify_one();
    }

    pub(crate) fn unregister_stream(&self, stream: *const RemotePlaybackStream) {
        let mut pump_state = self.pump.mutex.lock().unwrap();
        if let Some(index) = pump_state
            .streams
            .iter()
            .position(|(_, candidate)| std::ptr::eq(candidate.as_ptr(), stream))
        {
            pump_state.streams.remove(index);
        }
    }

    // Any thread. The pump applies the requests in order, while no data callback is running.
    pub(crate) fn queue_request(
        &self,
        stream: Weak<RemotePlaybackStream>,
        request: StreamRequest,
        completion: PlaybackStreamRequestCompletion,
    ) {
        let mut pump_state = self.pump.mutex.lock().unwrap();
        pump_state.requests.push(QueuedRequest {
            stream,
            request,
            completion,
        });
        pump_state.pump_woken = true;
        self.pump.condition.notify_one();
    }

    // Any thread.
    pub(crate) fn wake_pump(&self) {
        let mut pump_state = self.pump.mutex.lock().unwrap();
        pump_state.pump_woken = true;
        self.pump.condition.notify_one();
    }
}

impl PendingRecordStream {
    // Returns what tells the owner of its stream, which may ask for further streams or drop this one.
    fn start_recording(
        self,
        connection: &Arc<ClientConnection>,
        stream_id: u64,
        source: &OpenCaptureSource,
    ) -> impl FnOnce() + use<> {
        let subscriber = CaptureSubscriber::new(stream_id, source.sample_specification, self.callback, self.on_ended);
        source.subscribers.lock().unwrap().push(subscriber.clone());
        let stream = RecordStream::new(connection.clone(), subscriber);
        move || (self.completion)(Ok(stream))
    }
}

impl CaptureSource {
    fn fail(&mut self, failure: RecordStreamFailure) {
        for pending in self.pending.drain(..) {
            (pending.completion)(Err(failure));
        }
    }

    // Tells every stream that nothing more is delivered to it.
    fn end(&self, end: RecordStreamEnd) {
        let Some(open) = &self.open else {
            return;
        };
        let subscribers = std::mem::take(&mut *open.subscribers.lock().unwrap());
        for subscriber in subscribers {
            subscriber.end(end);
        }
    }
}

impl Drop for ClientConnection {
    fn drop(&mut self) {
        {
            let mut pump_state = self.pump.mutex.lock().unwrap();
            pump_state.pump_should_exit = true;
            self.pump.condition.notify_all();
        }
        if let Some(pump_thread) = self.pump_thread.take()
            && pump_thread.thread().id() != std::thread::current().id()
        {
            let _ = pump_thread.join();
        }
    }
}

impl audio_client::Handler for Arc<ClientConnection> {
    fn stream_lost(&mut self, message: client_messages::StreamLost) -> Result<(), Misbehavior> {
        if let Some(stream) = self.find_live_stream(message.stream_id) {
            stream.connection_lost();
        }
        Ok(())
    }

    fn devices_changed(&mut self, message: client_messages::DevicesChanged) -> Result<(), Misbehavior> {
        let on_device_list = self.control.lock().unwrap().on_device_list.clone();
        if let Some(on_device_list) = on_device_list {
            on_device_list(Ok(AudioDeviceList {
                inputs: message.inputs,
                outputs: message.outputs,
            }));
        }
        Ok(())
    }

    fn record_stream_closed(&mut self, message: client_messages::RecordStreamClosed) -> Result<(), Misbehavior> {
        // The source is forgotten first, so that a stream asked for from inside a callback asks the server afresh.
        let source = self.control.lock().unwrap().take_capture_source(message.stream_id);
        if let Some(source) = source {
            source.end(RecordStreamEnd::Revoked);
        }
        Ok(())
    }

    fn peer_disconnected(&mut self) {
        self.die();
    }
}

// Must not be called while a data callback is running.
fn apply_queued_requests(pump: &Pump, control_loop: &EventLoopHandle) {
    let requests = std::mem::take(&mut pump.mutex.lock().unwrap().requests);
    for queued in requests {
        if let Some(stream) = queued.stream.upgrade() {
            stream.apply_request(queued.request, queued.completion);
        } else {
            control_loop.deferred_invoke(move || (queued.completion)(Ok(())));
        }
    }
}

fn pump_thread_main(pump: &Pump, control_loop: &EventLoopHandle) {
    let mut scratch = Vec::new();
    let mut streams: Vec<Arc<RemotePlaybackStream>> = Vec::new();
    let mut locker = pump.mutex.lock().unwrap();
    while !locker.pump_should_exit {
        streams.extend(locker.streams.iter().filter_map(|(_, stream)| stream.upgrade()));
        locker.pump_woken = false;

        if streams.is_empty() && locker.requests.is_empty() {
            locker = pump.condition.wait(locker).unwrap();
            continue;
        }

        let period = locker.pump_period;
        drop(locker);
        apply_queued_requests(pump, control_loop);
        for stream in &streams {
            stream.fill(&mut scratch);
            // A request that came during the callback applies before the next stream is asked for data.
            apply_queued_requests(pump, control_loop);
        }
        // Drop the references before sleeping, so a stream's last reference does not idle here.
        streams.clear();
        locker = pump.mutex.lock().unwrap();

        if !locker.pump_woken && !locker.pump_should_exit {
            locker = pump.condition.wait_timeout(locker, period.to_std_duration()).unwrap().0;
        }
    }
    drop(locker);
    // The requests that are left are for streams that are gone, and still have to complete.
    apply_queued_requests(pump, control_loop);
}

#[cfg(all(test, unix))]
mod tests;
