/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The server that the tests of LibAudio's client, and of what plays through it, connect to.

use super::{FakeBackend, FakeDevice};
use crate::capture_devices::CaptureDevices;
use crate::playback_stream_mixer::{
    AUDIBILITY_SMOOTHING, MixerConfiguration, PlaybackGroupAuthorization, PlaybackStreamMixer,
    SILENCE_BEFORE_RELEASING_DEVICE,
};
use crate::server_connection::{CaptureDecision, ServerConnection, ServerConnectionOwner};
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::audio_devices::AudioDevices;
use libaudio_rust::client_connection::{AudioServerEnd, ClientConnection};
use libaudio_rust::playback_group_id::PlaybackGroupId;
use libaudio_rust::playback_stream::AudioDataRequestCallback;
use libcore_rust::event_loop_handle::{EventLoopHandle, ThreadBound};
use libcore_rust::test_support::ManuallyPumpedEventLoop;
use libipc_rust::TransportHandle;
use libipc_rust::transport::Transport;
use libipc_rust::wire::ByteString;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

// The process has one server connector and one connection to the AudioServer, so the tests that use them run one at a
// time.
static PROCESS_CONNECTION_USERS: Mutex<()> = Mutex::new(());

pub fn use_the_process_connection() -> MutexGuard<'static, ()> {
    PROCESS_CONNECTION_USERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub const PUMP_TIMEOUT: Duration = Duration::from_seconds(5);

#[derive(Clone, Copy, Debug)]
pub struct SourceRequest {
    pub requested_at: MonotonicTime,
    pub buffer_starts_playing_at: MonotonicTime,
    pub frames_supplied_before: u64,
}

// What the data request callback hands out.
pub struct Source {
    pub starved: AtomicBool,
    pub requests: AtomicU64,
    pub frames_supplied: AtomicU64,
    latest_request: Mutex<Option<SourceRequest>>,
    value: Mutex<f32>,
    // Runs on the pump thread inside a starved callback, before it returns empty.
    on_starved_request: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl Source {
    pub fn new() -> Arc<Source> {
        Arc::new(Source {
            starved: AtomicBool::new(false),
            requests: AtomicU64::new(0),
            frames_supplied: AtomicU64::new(0),
            latest_request: Mutex::new(None),
            value: Mutex::new(1.0),
            on_starved_request: Mutex::new(None),
        })
    }

    pub fn set_value(&self, value: f32) {
        *self.value.lock().unwrap() = value;
    }

    pub fn set_on_starved_request(&self, on_starved_request: Box<dyn Fn() + Send>) {
        *self.on_starved_request.lock().unwrap() = Some(on_starved_request);
    }

    pub fn latest(&self) -> SourceRequest {
        self.latest_request.lock().unwrap().unwrap()
    }

    pub fn callback(self: &Arc<Self>) -> AudioDataRequestCallback {
        let source = self.clone();
        Box::new(move |buffer, buffer_starts_playing_at| {
            *source.latest_request.lock().unwrap() = Some(SourceRequest {
                requested_at: MonotonicTime::now(),
                buffer_starts_playing_at,
                frames_supplied_before: source.frames_supplied.load(Ordering::SeqCst),
            });
            source.requests.fetch_add(1, Ordering::SeqCst);
            if source.starved.load(Ordering::SeqCst) {
                if let Some(on_starved_request) = &*source.on_starved_request.lock().unwrap() {
                    on_starved_request();
                }
                return 0;
            }
            buffer.fill(*source.value.lock().unwrap());
            source
                .frames_supplied
                .fetch_add((buffer.len() / FakeDevice::CHANNEL_COUNT) as u64, Ordering::SeqCst);
            buffer.len()
        })
    }
}

struct SinkFixtureState {
    server_fixture: AudioServerFixture,
    servers: Vec<AudioServerConnection>,
    // Servers that have been let go of, which may take a while to go.
    closed_servers: Vec<AudioServerConnection>,
    connections_requested: usize,
    accepting_connections: bool,
    holds_connection_requests: bool,
    held_connection_requests: Vec<AudioServerEnd>,
}

impl SinkFixtureState {
    fn connect(&mut self, client: AudioServerEnd) {
        if !self.accepting_connections {
            return;
        }
        let server = self.server_fixture.connect(client.into());
        self.servers.push(server);
    }
}

// A mixer on a fake device whose server connections are handed out through the process-wide server connector, the
// way a sink in MediaServer reaches the AudioServer. Each request gets a fresh server end on the same mixer. Its event
// loop is that of the calling thread, which the test pumps.
pub struct RemoteSinkFixture {
    state: Arc<ThreadBound<RefCell<SinkFixtureState>>>,
    pub event_loop: Arc<ManuallyPumpedEventLoop>,
    _process_connection: MutexGuard<'static, ()>,
}

impl RemoteSinkFixture {
    pub fn create() -> Self {
        let process_connection = use_the_process_connection();
        let event_loop = ManuallyPumpedEventLoop::create();
        let server_fixture = AudioServerFixture::create(event_loop.handle(), 100);
        let state = Arc::new(ThreadBound::new(RefCell::new(SinkFixtureState {
            server_fixture,
            servers: Vec::new(),
            closed_servers: Vec::new(),
            connections_requested: 0,
            accepting_connections: true,
            holds_connection_requests: false,
            held_connection_requests: Vec::new(),
        })));
        ClientConnection::set_server_connector(
            &event_loop.handle(),
            Some(Box::new({
                let state = state.clone();
                move |client| {
                    let mut state = state.get().borrow_mut();
                    state.connections_requested += 1;
                    if state.holds_connection_requests {
                        state.held_connection_requests.push(client);
                    } else {
                        state.connect(client);
                    }
                }
            })),
        );
        Self {
            state,
            event_loop,
            _process_connection: process_connection,
        }
    }

    fn with_state<R>(&self, function: impl FnOnce(&mut SinkFixtureState) -> R) -> R {
        function(&mut self.state.get().borrow_mut())
    }

    pub fn with_server_fixture<R>(&self, function: impl FnOnce(&AudioServerFixture) -> R) -> R {
        self.with_state(|state| function(&state.server_fixture))
    }

    pub fn server_count(&self) -> usize {
        self.with_state(|state| state.servers.len())
    }

    pub fn connections_requested(&self) -> usize {
        self.with_state(|state| state.connections_requested)
    }

    pub fn set_accepting_connections(&self, accepting_connections: bool) {
        self.with_state(|state| state.accepting_connections = accepting_connections);
    }

    pub fn set_holds_connection_requests(&self, holds_connection_requests: bool) {
        self.with_state(|state| state.holds_connection_requests = holds_connection_requests);
    }

    // Serves a client that reaches the fixture without its server connector.
    pub fn connect_server(&self, handle: TransportHandle) {
        self.with_state(|state| {
            let server = state.server_fixture.connect(handle);
            state.servers.push(server);
        });
    }

    pub fn answer_held_connection_requests(&self) {
        self.with_state(|state| {
            for client in std::mem::take(&mut state.held_connection_requests) {
                state.connect(client);
            }
        });
    }

    // Lets go of every server end, each of which closes once nothing else holds it.
    pub fn clear_servers(&self) {
        self.with_state(|state| {
            let servers = std::mem::take(&mut state.servers);
            for server in &servers {
                server.close();
            }
            state.closed_servers.extend(servers);
        });
    }

    pub fn pump_until(&self, condition: impl FnMut() -> bool) -> bool {
        self.event_loop.pump_until(condition, PUMP_TIMEOUT)
    }

    pub fn pump_until_with_timeout(&self, condition: impl FnMut() -> bool, timeout: Duration) -> bool {
        self.event_loop.pump_until(condition, timeout)
    }

    pub fn render_until_full_buffer_of(&self, expected: f32) -> bool {
        self.pump_until(|| {
            self.with_server_fixture(|server_fixture| {
                if !server_fixture.device_is_playing() {
                    return false;
                }
                let samples = server_fixture.device().render(480);
                samples.iter().all(|sample| *sample == expected)
            })
        })
    }

    // Closing every server end makes the client connection die. Done with the sink still alive, so that its reopen
    // asks for a connection and is refused: the sign that the client is gone, before the loop is.
    pub fn close_connections_and_wait_for_the_client_to_die(&self) {
        self.set_accepting_connections(false);
        let requests_before = self.connections_requested();
        self.clear_servers();
        assert!(self.pump_until(|| self.connections_requested() > requests_before));
        self.pump_until_with_timeout(|| false, Duration::from_milliseconds(10));
    }
}

// A mixer on a fake device, which plays the authorized group 1, on the given event loop.
pub struct AudioServerFixture {
    event_loop: EventLoopHandle,
    pub(crate) mixer: Rc<PlaybackStreamMixer>,
    // Every device that the mixer has opened.
    devices: Rc<RefCell<Vec<Arc<FakeDevice>>>>,
    servers: Rc<RefCell<Vec<Weak<ServerConnection>>>>,
}

impl AudioServerFixture {
    pub const AUTHORIZED_GROUP: PlaybackGroupId = PlaybackGroupId::new(1);

    pub fn create(event_loop: EventLoopHandle, device_latency_ms: u32) -> Self {
        let devices: Rc<RefCell<Vec<Arc<FakeDevice>>>> = Rc::default();
        let servers: Rc<RefCell<Vec<Weak<ServerConnection>>>> = Rc::default();
        let mixer = PlaybackStreamMixer::create(
            event_loop.clone(),
            MixerConfiguration {
                device_target_latency_ms: device_latency_ms,
                device_stream_factory: Box::new({
                    let devices = devices.clone();
                    move |callback, completion| {
                        let device = FakeDevice::create(callback);
                        devices.borrow_mut().push(device.clone());
                        completion(device);
                    }
                }),
                silent_stream_factory: None,
                audibility_smoothing: AUDIBILITY_SMOOTHING,
                silence_before_releasing_device: SILENCE_BEFORE_RELEASING_DEVICE,
                on_group_audibility_changed: Box::new(|_, _| {}),
                on_device_lost: Box::new({
                    let servers = servers.clone();
                    move || {
                        let servers = servers.borrow();
                        for server in servers.iter().filter_map(Weak::upgrade) {
                            server.device_lost();
                        }
                    }
                }),
            },
        );
        mixer.set_group_authorization(Self::AUTHORIZED_GROUP, PlaybackGroupAuthorization::Authorized);
        Self {
            event_loop,
            mixer,
            devices,
            servers,
        }
    }

    pub fn set_group_authorization(&self, group: PlaybackGroupId, authorization: PlaybackGroupAuthorization) {
        self.mixer.set_group_authorization(group, authorization);
    }

    pub fn has_clients(&self) -> bool {
        self.mixer.has_clients()
    }

    pub fn active_client_count(&self) -> usize {
        self.mixer.active_client_count()
    }

    pub fn opened_device_count(&self) -> usize {
        self.devices.borrow().len()
    }

    // The device that the mixer opened last. It must have opened one.
    pub fn device(&self) -> Arc<FakeDevice> {
        self.devices.borrow().last().unwrap().clone()
    }

    pub fn device_is_playing(&self) -> bool {
        self.devices.borrow().last().is_some_and(|device| device.is_playing())
    }

    // Serves the client on the other end of the handle with a ServerConnection.
    pub fn connect(&self, handle: TransportHandle) -> AudioServerConnection {
        let client_has_disconnected: Rc<Cell<bool>> = Rc::default();
        let audio_devices = Rc::new(AudioDevices::default());
        let server = ServerConnection::create(
            Transport::from_handle(handle.0).expect("the client has a transport"),
            self.event_loop.clone(),
            Box::new(OwnerThatRefusesCaptures {
                client_has_disconnected: client_has_disconnected.clone(),
            }),
            self.mixer.clone(),
            CaptureDevices::create(
                self.event_loop.clone(),
                Rc::new(FakeBackend::default()),
                audio_devices.clone(),
            ),
            audio_devices,
        );
        let weak_server = Rc::downgrade(&server);
        self.servers.borrow_mut().push(weak_server.clone());
        AudioServerConnection {
            server: RefCell::new(Some(server)),
            weak_server,
            client_has_disconnected,
        }
    }
}

struct OwnerThatRefusesCaptures {
    client_has_disconnected: Rc<Cell<bool>>,
}

impl ServerConnectionOwner for OwnerThatRefusesCaptures {
    fn request_capture_permission(&self, _: &ByteString, _: PlaybackGroupId, on_decided: CaptureDecision) {
        on_decided(false);
    }

    fn capture_started(&self, _: PlaybackGroupId) {}

    fn capture_stopped(&self, _: PlaybackGroupId) {}

    fn client_disconnected(&self) {
        self.client_has_disconnected.set(true);
    }
}

pub struct AudioServerConnection {
    server: RefCell<Option<Rc<ServerConnection>>>,
    weak_server: Weak<ServerConnection>,
    client_has_disconnected: Rc<Cell<bool>>,
}

impl AudioServerConnection {
    pub fn has_died(&self) -> bool {
        self.client_has_disconnected.get()
    }

    // Lets go of the server, which closes the connection once nothing else holds it.
    pub fn close(&self) {
        let server = self.server.take();
        drop(server);
    }

    pub fn is_destroyed(&self) -> bool {
        self.weak_server.strong_count() == 0
    }
}

impl Drop for RemoteSinkFixture {
    fn drop(&mut self) {
        self.set_accepting_connections(false);
        self.answer_held_connection_requests();
        ClientConnection::set_server_connector(&self.event_loop.handle(), None);
        // The servers and the client go before the loop does.
        self.clear_servers();
        let every_server_is_gone = self.pump_until(|| {
            self.with_state(|state| state.closed_servers.iter().all(AudioServerConnection::is_destroyed))
        });
        let the_client_is_gone = self.pump_until(|| ClientConnection::established().is_none());
        self.with_state(|state| state.closed_servers.clear());
        if !std::thread::panicking() {
            assert!(every_server_is_gone);
            assert!(the_client_is_gone);
        }
    }
}
