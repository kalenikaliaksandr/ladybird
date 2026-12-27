/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The server end of a connection, against LibAudio's client on the other end of it.

use super::*;
use crate::playback_stream_mixer::{
    AUDIBILITY_SMOOTHING, MixerConfiguration, PlaybackStreamMixer, SILENCE_BEFORE_RELEASING_DEVICE,
};
use crate::test_support::{FakeBackend, FakeCaptureDevice, FakeDevice};
use ak::error::Error;
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::audio_devices::AudioDeviceList;
use libaudio_rust::client_connection::ClientConnection as Client;
use libaudio_rust::record_stream::{RecordStream, RecordStreamEnd};
use libcore_rust::test_support::{ManuallyPumpedEventLoop, TEST_TIME_LIMIT};
use std::sync::Mutex;

const GROUP: PlaybackGroupId = PlaybackGroupId::new(1);
const OTHER_GROUP: PlaybackGroupId = PlaybackGroupId::new(2);

// Stands in for the Browser: the devices and groups it was asked about, what is counted as capturing, which it shows, and
// its answer. An answer withheld waits for the test to give.
#[derive(Default)]
struct Browser {
    capture_requests: RefCell<Vec<(ByteString, PlaybackGroupId)>>,
    refuses_captures: Cell<bool>,
    withholds_answers: Cell<bool>,
    withheld_answers: RefCell<Vec<CaptureDecision>>,
    capture_starts: RefCell<Vec<PlaybackGroupId>>,
    capture_stops: RefCell<Vec<PlaybackGroupId>>,
    client_disconnected: Cell<bool>,
}

impl ServerConnectionOwner for Rc<Browser> {
    fn request_capture_permission(&self, device_id: &ByteString, group: PlaybackGroupId, on_decided: CaptureDecision) {
        self.capture_requests.borrow_mut().push((device_id.clone(), group));
        if self.withholds_answers.get() {
            self.withheld_answers.borrow_mut().push(on_decided);
        } else {
            on_decided(!self.refuses_captures.get());
        }
    }

    fn capture_started(&self, group: PlaybackGroupId) {
        self.capture_starts.borrow_mut().push(group);
    }

    fn capture_stopped(&self, group: PlaybackGroupId) {
        self.capture_stops.borrow_mut().push(group);
    }

    fn client_disconnected(&self) {
        self.client_disconnected.set(true);
    }
}

// What a stream delivered, of which every sample has the same value.
#[derive(Default)]
struct Delivered {
    frame_count: usize,
    value: Option<f32>,
    first_captured_at: Option<MonotonicTime>,
    sample_specification: Option<SampleSpecification>,
}

type DeviceReports = Mutex<Vec<Option<AudioDeviceList>>>;

struct Recording {
    delivered: Arc<Mutex<Delivered>>,
    end: Arc<Mutex<Option<RecordStreamEnd>>>,
    outcome: Arc<Mutex<Option<Result<RecordStream, RecordStreamFailure>>>>,
}

impl Recording {
    fn frame_count(&self) -> usize {
        self.delivered.lock().unwrap().frame_count
    }

    fn end(&self) -> Option<RecordStreamEnd> {
        *self.end.lock().unwrap()
    }

    fn is_settled(&self) -> bool {
        self.outcome.lock().unwrap().is_some()
    }

    fn failure(&self) -> Option<RecordStreamFailure> {
        self.outcome.lock().unwrap().as_ref()?.as_ref().err().copied()
    }

    fn drop_stream(&self) {
        let outcome = self.outcome.lock().unwrap().take();
        assert!(matches!(outcome, Some(Ok(_))));
    }
}

struct RemoteFixture {
    client: Option<Arc<Client>>,
    server: Option<Rc<ServerConnection>>,
    browser: Rc<Browser>,
    backend: Rc<FakeBackend>,
    capture_devices: Rc<CaptureDevices>,
    audio_devices: Rc<AudioDevices>,
    event_loop: Arc<ManuallyPumpedEventLoop>,
}

impl RemoteFixture {
    fn create() -> Self {
        let event_loop = ManuallyPumpedEventLoop::create();
        let mixer = PlaybackStreamMixer::create(
            event_loop.handle(),
            MixerConfiguration {
                device_target_latency_ms: 100,
                device_stream_factory: Box::new(|callback, completion| completion(FakeDevice::create(callback))),
                silent_stream_factory: None,
                audibility_smoothing: AUDIBILITY_SMOOTHING,
                silence_before_releasing_device: SILENCE_BEFORE_RELEASING_DEVICE,
                on_group_audibility_changed: Box::new(|_, _| {}),
                on_device_lost: Box::new(|| {}),
            },
        );
        let browser = Rc::new(Browser::default());
        let backend = Rc::new(FakeBackend::default());
        let audio_devices = Rc::new(AudioDevices::default());
        let capture_devices = CaptureDevices::create(event_loop.handle(), backend.clone(), audio_devices.clone());
        let (server_transport, client_handle) = Transport::create_paired().unwrap();
        let server = ServerConnection::create(
            server_transport,
            event_loop.handle(),
            Box::new(browser.clone()),
            mixer,
            capture_devices.clone(),
            audio_devices.clone(),
        );
        server.set_capture_permitted(true);
        let client = Client::construct_on(Transport::from_handle(client_handle).unwrap(), event_loop.handle());
        Self {
            client: Some(client),
            server: Some(server),
            browser,
            backend,
            capture_devices,
            audio_devices,
            event_loop,
        }
    }

    fn server(&self) -> &ServerConnection {
        self.server.as_ref().unwrap()
    }

    fn pump_until(&self, condition: impl FnMut() -> bool) -> bool {
        self.event_loop.pump_until(condition, TEST_TIME_LIMIT)
    }

    fn pump_for(&self, duration: Duration) {
        self.event_loop.pump_until(|| false, duration);
    }

    fn start_recording(&self, device_id: &str, group: PlaybackGroupId) -> Recording {
        let recording = Recording {
            delivered: Arc::default(),
            end: Arc::default(),
            outcome: Arc::default(),
        };
        let delivered = recording.delivered.clone();
        let end = recording.end.clone();
        let outcome = recording.outcome.clone();
        self.client.as_ref().unwrap().create_record_stream(
            ByteString(device_id.into()),
            group,
            Box::new(move |interleaved_samples, sample_specification, captured_at| {
                let mut delivered = delivered.lock().unwrap();
                let value = *delivered.value.get_or_insert(interleaved_samples[0]);
                assert!(interleaved_samples.iter().all(|sample| *sample == value));
                delivered.first_captured_at.get_or_insert(captured_at);
                delivered.sample_specification = Some(sample_specification);
                delivered.frame_count += interleaved_samples.len() / usize::from(sample_specification.channel_count());
            }),
            Box::new(move |reason| *end.lock().unwrap() = Some(reason)),
            Box::new(move |stream| *outcome.lock().unwrap() = Some(stream)),
        );
        recording
    }

    fn record(&self, device_id: &str, group: PlaybackGroupId) -> Recording {
        let recording = self.start_recording(device_id, group);
        assert!(self.pump_until(|| recording.is_settled()));
        recording
    }

    fn opened(&self, index: usize) -> Arc<FakeCaptureDevice> {
        self.backend.capture_devices.borrow()[index].clone()
    }

    fn opened_count(&self) -> usize {
        self.backend.capture_devices.borrow().len()
    }

    // Returns the lists that the client is told of, with nothing for an error.
    fn watch_devices(&self) -> Arc<DeviceReports> {
        let reports: Arc<DeviceReports> = Arc::default();
        self.client.as_ref().unwrap().watch_devices({
            let reports = reports.clone();
            Arc::new(move |list: Result<AudioDeviceList, Error>| reports.lock().unwrap().push(list.ok()))
        });
        reports
    }

    fn wait_for_report(&self, reports: &DeviceReports, index: usize) -> AudioDeviceList {
        assert!(self.pump_until(|| reports.lock().unwrap().len() > index));
        reports.lock().unwrap()[index].clone().unwrap()
    }
}

// The client goes first, whose streams are dropped by then, and the loop runs until both ends are gone for good.
impl Drop for RemoteFixture {
    fn drop(&mut self) {
        let client = Arc::downgrade(&self.client.take().unwrap());
        let client_is_gone = self.pump_until(|| client.strong_count() == 0);
        let server_is_gone = self.server.take().is_none_or(|server| {
            let client_disconnected = self.pump_until(|| self.browser.client_disconnected.get());
            let server = Rc::downgrade(&{ server });
            client_disconnected && self.pump_until(|| server.strong_count() == 0)
        });
        if !std::thread::panicking() {
            assert!(client_is_gone);
            assert!(server_is_gone);
        }
    }
}

fn device_named(name: &str) -> AudioDeviceInfo {
    AudioDeviceInfo {
        dom_device_id: ByteString(format!("test:{name}").into()),
        label: ByteString(name.into()),
        group_id: ByteString(b"test:group".to_vec()),
        sample_rate_hz: 48000,
        channel_count: 1,
        is_default: false,
    }
}

#[test]
fn a_record_stream_delivers_the_devices_frames_in_the_devices_format() {
    let fixture = RemoteFixture::create();
    let recording = fixture.record("mic", GROUP);
    assert_eq!(
        *fixture.browser.capture_requests.borrow(),
        [(ByteString(b"mic".to_vec()), GROUP)]
    );
    assert_eq!(fixture.opened_count(), 1);
    let captured_at = MonotonicTime::now() - Duration::from_milliseconds(30);
    fixture.opened(0).capture_at(480, 0.25, captured_at);
    assert!(fixture.pump_until(|| recording.frame_count() >= 480));
    let delivered = recording.delivered.lock().unwrap();
    assert_eq!(delivered.frame_count, 480);
    assert_eq!(delivered.value, Some(0.25));
    assert_eq!(delivered.first_captured_at, Some(captured_at));
    let sample_specification = delivered.sample_specification.unwrap();
    assert_eq!(sample_specification.sample_rate(), FakeDevice::SAMPLE_RATE);
    assert_eq!(
        usize::from(sample_specification.channel_count()),
        FakeDevice::CHANNEL_COUNT
    );
}

#[test]
fn streams_on_one_device_share_the_servers_stream_and_ring() {
    let fixture = RemoteFixture::create();
    let first = fixture.record("mic", GROUP);
    let second = fixture.record("mic", GROUP);
    assert_eq!(fixture.browser.capture_requests.borrow().len(), 1);
    assert_eq!(fixture.opened_count(), 1);

    fixture.opened(0).capture(100, 1.0);
    assert!(fixture.pump_until(|| first.frame_count() >= 100 && second.frame_count() >= 100));

    // The device stays open for the stream that remains, which alone receives what follows.
    first.drop_stream();
    fixture.pump_for(Duration::from_milliseconds(50));
    fixture.opened(0).capture(100, 1.0);
    assert!(fixture.pump_until(|| second.frame_count() >= 200));
    assert_eq!(first.frame_count(), 100);
    assert!(fixture.opened(0).is_open());

    second.drop_stream();
    assert!(fixture.pump_until(|| !fixture.opened(0).is_open()));
    assert_eq!(fixture.capture_devices.open_device_count(), 0);
}

#[test]
fn streams_for_different_pages_get_their_own_server_streams() {
    let fixture = RemoteFixture::create();
    let _first = fixture.record("mic", GROUP);
    let _second = fixture.record("mic", OTHER_GROUP);
    let _third = fixture.record("mic", OTHER_GROUP);
    let requested_groups: Vec<PlaybackGroupId> = {
        let capture_requests = fixture.browser.capture_requests.borrow();
        capture_requests.iter().map(|(_, group)| *group).collect()
    };
    assert_eq!(requested_groups, [GROUP, OTHER_GROUP]);
    // The device itself is opened once, whichever pages capture from it.
    assert_eq!(fixture.opened_count(), 1);
}

#[test]
fn different_devices_get_different_streams() {
    let fixture = RemoteFixture::create();
    let _first = fixture.record("mic", GROUP);
    let _second = fixture.record("line-in", GROUP);
    assert_eq!(fixture.opened_count(), 2);
    assert_eq!(fixture.capture_devices.open_device_count(), 2);
}

#[test]
fn a_device_that_will_not_open_fails_the_stream() {
    let fixture = RemoteFixture::create();
    let recording = fixture.record("missing", GROUP);
    assert_eq!(recording.failure(), Some(RecordStreamFailure::DeviceUnavailable));
    assert!(!fixture.browser.client_disconnected.get());
    assert_eq!(fixture.capture_devices.open_device_count(), 0);
    // It counted from the Browser's yes until the device failed.
    assert_eq!(*fixture.browser.capture_starts.borrow(), [GROUP]);
    assert_eq!(*fixture.browser.capture_stops.borrow(), [GROUP]);
}

#[test]
fn a_stream_counts_as_capturing_from_the_browsers_yes_until_it_is_destroyed() {
    let fixture = RemoteFixture::create();
    let recording = fixture.record("mic", OTHER_GROUP);
    assert_eq!(*fixture.browser.capture_starts.borrow(), [OTHER_GROUP]);
    assert_eq!(*fixture.browser.capture_stops.borrow(), []);

    recording.drop_stream();
    assert!(fixture.pump_until(|| !fixture.browser.capture_stops.borrow().is_empty()));
    assert_eq!(*fixture.browser.capture_stops.borrow(), [OTHER_GROUP]);
}

#[test]
fn a_request_the_browser_refuses_fails() {
    let fixture = RemoteFixture::create();
    fixture.browser.refuses_captures.set(true);
    let recording = fixture.record("mic", GROUP);
    assert_eq!(recording.failure(), Some(RecordStreamFailure::Refused));
    assert!(!fixture.browser.client_disconnected.get());
    assert_eq!(fixture.browser.capture_requests.borrow().len(), 1);
    assert_eq!(fixture.opened_count(), 0);
    assert_eq!(*fixture.browser.capture_starts.borrow(), []);
}

#[test]
fn losing_the_permission_closes_the_streams() {
    let fixture = RemoteFixture::create();
    let recording = fixture.record("mic", GROUP);

    fixture.server().set_capture_permitted(false);
    assert!(!fixture.opened(0).is_open());
    assert_eq!(fixture.browser.capture_stops.borrow().len(), 1);
    assert!(fixture.pump_until(|| recording.end().is_some()));
    assert_eq!(recording.end(), Some(RecordStreamEnd::Revoked));

    // A new request asks the Browser afresh rather than reuse what was closed.
    fixture.server().set_capture_permitted(true);
    let again = fixture.record("mic", GROUP);
    assert_eq!(again.failure(), None);
    assert_eq!(fixture.browser.capture_requests.borrow().len(), 2);
    assert!(fixture.opened(1).is_open());
}

#[test]
fn losing_the_permission_while_the_browser_is_asked_fails_the_request() {
    let fixture = RemoteFixture::create();
    fixture.browser.withholds_answers.set(true);
    let recording = fixture.start_recording("mic", GROUP);
    assert!(fixture.pump_until(|| fixture.browser.withheld_answers.borrow().len() == 1));

    fixture.server().set_capture_permitted(false);
    assert!(fixture.pump_until(|| recording.is_settled()));
    assert_eq!(recording.failure(), Some(RecordStreamFailure::Refused));

    // The answer that comes late opens nothing.
    let answer = fixture.browser.withheld_answers.borrow_mut().pop().unwrap();
    answer(true);
    fixture.pump_for(Duration::from_milliseconds(10));
    assert_eq!(fixture.opened_count(), 0);
    assert_eq!(fixture.capture_devices.open_device_count(), 0);
}

#[test]
fn losing_the_connection_ends_the_streams() {
    let mut fixture = RemoteFixture::create();
    let recording = fixture.record("mic", GROUP);
    fixture.server = None;
    assert!(!fixture.opened(0).is_open());
    assert!(fixture.pump_until(|| recording.end().is_some()));
    assert_eq!(recording.end(), Some(RecordStreamEnd::Lost));
}

#[test]
fn watching_devices_reports_the_servers_list_at_once_and_on_every_change() {
    let fixture = RemoteFixture::create();
    fixture.audio_devices.report_list(Ok(AudioDeviceList::default()));
    let reports = fixture.watch_devices();
    assert_eq!(fixture.wait_for_report(&reports, 0), AudioDeviceList::default());

    let list = AudioDeviceList {
        inputs: vec![device_named("Microphone")],
        outputs: Vec::new(),
    };
    fixture.audio_devices.report_list(Ok(list.clone()));
    assert_eq!(fixture.wait_for_report(&reports, 1), list);
}

#[test]
fn without_the_permission_a_client_learns_only_that_devices_exist() {
    let fixture = RemoteFixture::create();
    let list = AudioDeviceList {
        inputs: vec![device_named("Microphone")],
        outputs: vec![device_named("Speaker"), device_named("Headphones")],
    };
    fixture.audio_devices.report_list(Ok(list.clone()));
    let nameless = vec![AudioDeviceInfo {
        is_default: true,
        ..AudioDeviceInfo::default()
    }];
    let nameless_list = AudioDeviceList {
        inputs: nameless.clone(),
        outputs: nameless,
    };

    fixture.server().set_capture_permitted(false);
    let reports = fixture.watch_devices();
    assert_eq!(fixture.wait_for_report(&reports, 0), nameless_list);

    // The permission brings the names at once, and losing it takes them away again.
    fixture.server().set_capture_permitted(true);
    assert_eq!(fixture.wait_for_report(&reports, 1), list);
    fixture.server().set_capture_permitted(false);
    assert_eq!(fixture.wait_for_report(&reports, 2), nameless_list);
}

#[test]
fn losing_the_connection_reports_an_error_to_the_watcher() {
    let mut fixture = RemoteFixture::create();
    let reports = fixture.watch_devices();
    fixture.server = None;
    assert!(fixture.pump_until(|| reports.lock().unwrap().contains(&None)));
}
