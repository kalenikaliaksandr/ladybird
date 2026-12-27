/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use crate::test_support::{FakeBackend, FakeCaptureDevice, FakeDevice};
use libaudio_rust::shared_audio_frame_ring::SharedAudioFrameRingReader;
use libcore_rust::test_support::ManuallyPumpedEventLoop;

type ReadyResult = Rc<Cell<Option<Option<SampleSpecification>>>>;

struct CaptureFixture {
    backend: Rc<FakeBackend>,
    devices: Rc<CaptureDevices>,
    _event_loop: Arc<ManuallyPumpedEventLoop>,
}

impl CaptureFixture {
    fn create() -> Self {
        let event_loop = ManuallyPumpedEventLoop::create();
        let backend = Rc::new(FakeBackend::default());
        Self {
            devices: CaptureDevices::create(event_loop.handle(), backend.clone(), Rc::default()),
            backend,
            _event_loop: event_loop,
        }
    }

    fn subscribe(&self, device_id: &str) -> (CaptureSubscriberId, ReadyResult) {
        let result = ReadyResult::default();
        let subscriber_id = self.devices.subscribe(&ByteString(device_id.into()), {
            let result = result.clone();
            Box::new(move |_, sample_specification| result.set(Some(sample_specification)))
        });
        (subscriber_id, result)
    }

    fn attach_ring(&self, subscriber_id: CaptureSubscriberId, frame_capacity: usize) -> SharedAudioFrameRingReader {
        let writer = SharedAudioFrameRingWriter::create(
            FakeDevice::SAMPLE_RATE,
            FakeDevice::CHANNEL_COUNT as u32,
            frame_capacity,
        )
        .unwrap();
        let reader = SharedAudioFrameRingReader::map(writer.duplicate_ring().unwrap()).unwrap();
        self.devices.attach_ring(subscriber_id, writer);
        reader
    }

    fn opened(&self, index: usize) -> Arc<FakeCaptureDevice> {
        self.backend.capture_devices.borrow()[index].clone()
    }

    fn opened_count(&self) -> usize {
        self.backend.capture_devices.borrow().len()
    }
}

#[test]
fn one_stream_serves_every_subscriber_of_a_device() {
    let fixture = CaptureFixture::create();
    let (first, first_result) = fixture.subscribe("mic");
    let (second, second_result) = fixture.subscribe("mic");

    assert_eq!(fixture.opened_count(), 1);
    assert_eq!(fixture.devices.open_device_count(), 1);
    for result in [first_result, second_result] {
        assert_eq!(result.get().unwrap().unwrap().sample_rate(), FakeDevice::SAMPLE_RATE);
    }

    let first_ring = fixture.attach_ring(first, 4096);
    let second_ring = fixture.attach_ring(second, 4096);
    fixture.opened(0).capture(480, 0.5);
    assert_eq!(first_ring.frames_available(), 480);
    assert_eq!(second_ring.frames_available(), 480);

    let mut popped = [0.0; 480 * FakeDevice::CHANNEL_COUNT];
    assert_eq!(second_ring.try_pop(&mut popped), 480);
    assert!(popped.iter().all(|sample| *sample == 0.5));
}

#[test]
fn different_devices_open_different_streams() {
    let fixture = CaptureFixture::create();
    fixture.subscribe("mic");
    fixture.subscribe("line-in");
    assert_eq!(fixture.opened_count(), 2);
    assert_eq!(fixture.devices.open_device_count(), 2);
}

#[test]
fn the_device_closes_with_its_last_subscriber() {
    let fixture = CaptureFixture::create();
    let (first, _) = fixture.subscribe("mic");
    let (second, _) = fixture.subscribe("mic");

    fixture.devices.unsubscribe(first);
    assert_eq!(fixture.devices.open_device_count(), 1);
    assert!(fixture.opened(0).is_open());

    fixture.devices.unsubscribe(second);
    assert_eq!(fixture.devices.open_device_count(), 0);
    assert!(!fixture.opened(0).is_open());
}

#[test]
fn a_device_that_fails_to_open_reports_so_and_is_retried_by_the_next_subscriber() {
    let fixture = CaptureFixture::create();
    let (subscriber, result) = fixture.subscribe("missing");
    assert_eq!(result.get(), Some(None));
    assert_eq!(fixture.devices.open_device_count(), 0);
    fixture.devices.unsubscribe(subscriber);

    let (_, retry_result) = fixture.subscribe("missing");
    assert_eq!(fixture.backend.capture_open_count.get(), 2);
    assert_eq!(retry_result.get(), Some(None));
}

#[test]
fn an_open_whose_entry_was_replaced_is_ignored() {
    let fixture = CaptureFixture::create();
    let take_pending_open = || fixture.backend.pending_capture_opens.borrow_mut().pop_front().unwrap();
    let (first, _) = fixture.subscribe("slow");
    fixture.devices.unsubscribe(first);
    let (_, second_result) = fixture.subscribe("slow");

    // The first open succeeds for an entry that is gone, so the second subscriber keeps waiting.
    let stale_device = take_pending_open().succeed();
    assert!(!stale_device.is_open());
    assert_eq!(second_result.get(), None);
    assert_eq!(fixture.devices.open_device_count(), 1);

    // What the second subscriber hears is the fate of its own open.
    take_pending_open().fail();
    assert_eq!(second_result.get(), Some(None));
    assert_eq!(fixture.devices.open_device_count(), 0);
}

#[test]
fn a_subscriber_may_leave_from_inside_the_ready_callback() {
    let fixture = CaptureFixture::create();
    for (device_id, opens) in [("missing", false), ("mic", true)] {
        let reported = Rc::new(Cell::new(false));
        fixture.devices.subscribe(&ByteString(device_id.into()), {
            let devices = fixture.devices.clone();
            let reported = reported.clone();
            Box::new(move |subscriber_id, sample_specification| {
                assert_eq!(sample_specification.is_some(), opens);
                devices.unsubscribe(subscriber_id);
                reported.set(true);
            })
        });
        assert!(reported.get());
        assert_eq!(fixture.devices.open_device_count(), 0);
    }
    assert!(!fixture.opened(0).is_open());
}

#[test]
fn frames_that_do_not_fit_a_ring_are_dropped() {
    let fixture = CaptureFixture::create();
    let (subscriber, _) = fixture.subscribe("mic");
    let ring = fixture.attach_ring(subscriber, 256);

    fixture.opened(0).capture(1000, 1.0);
    assert_eq!(ring.frames_available(), 256);

    assert_eq!(ring.discard(256), 256);
    fixture.opened(0).capture(10, 1.0);
    assert_eq!(ring.frames_available(), 10);
}

#[test]
fn a_ring_detaches_with_its_subscriber_while_others_keep_receiving() {
    let fixture = CaptureFixture::create();
    let (first, _) = fixture.subscribe("mic");
    let (second, _) = fixture.subscribe("mic");
    let first_ring = fixture.attach_ring(first, 4096);
    let second_ring = fixture.attach_ring(second, 4096);

    fixture.devices.unsubscribe(first);
    fixture.opened(0).capture(100, 1.0);
    assert_eq!(first_ring.frames_available(), 0);
    assert_eq!(second_ring.frames_available(), 100);
}
