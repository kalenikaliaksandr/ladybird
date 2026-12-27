/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::backend::{Backend, CaptureRequest, CaptureStream};
use ak::error::Error;
use ak::time::MonotonicTime;
use libaudio_rust::audio_devices::AudioDevices;
use libaudio_rust::channel_map::ChannelMap;
use libaudio_rust::sample_specification::SampleSpecification;
use libaudio_rust::shared_audio_frame_ring::SharedAudioFrameRingWriter;
use libcore_rust::event_loop_handle::{EventLoopHandle, LoopBoundWeak};
use libipc_rust::wire::ByteString;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};

#[cfg(test)]
mod tests;

pub type CaptureSubscriberId = u64;

// Gets the device's format once it is open, or nothing if it would not open.
pub type CaptureReadyCallback = Box<dyn FnOnce(CaptureSubscriberId, Option<SampleSpecification>)>;

// Shared with the device's thread, which may still be delivering while the device closes.
#[derive(Default)]
struct Fanout {
    rings: Mutex<HashMap<CaptureSubscriberId, SharedAudioFrameRingWriter>>,
}

impl Fanout {
    fn deliver(&self, interleaved_samples: &[f32], captured_at: MonotonicTime) {
        for ring in self.rings.lock().unwrap().values() {
            if !interleaved_samples.len().is_multiple_of(ring.channel_count() as usize) {
                continue;
            }
            // A ring whose reader has fallen behind loses what does not fit.
            ring.try_push_captured(interleaved_samples, captured_at);
        }
    }
}

struct Device {
    fanout: Arc<Fanout>,
    // None while the stream is opening.
    stream: Option<Box<dyn CaptureStream>>,
    subscribers: Vec<CaptureSubscriberId>,
}

struct Subscriber {
    device_id: ByteString,
    on_ready: Option<CaptureReadyCallback>,
}

// One stream per open device, filling the ring of every subscriber recording from it. Control thread only.
pub struct CaptureDevices {
    weak_self: LoopBoundWeak<CaptureDevices>,
    backend: Rc<dyn Backend>,
    audio_devices: Rc<AudioDevices>,
    devices: RefCell<HashMap<ByteString, Device>>,
    subscribers: RefCell<HashMap<CaptureSubscriberId, Subscriber>>,
    next_subscriber_id: Cell<CaptureSubscriberId>,
}

impl CaptureDevices {
    pub fn create(event_loop: EventLoopHandle, backend: Rc<dyn Backend>, audio_devices: Rc<AudioDevices>) -> Rc<Self> {
        Rc::new_cyclic(|weak_self: &Weak<Self>| Self {
            weak_self: LoopBoundWeak::new(event_loop, weak_self.clone()),
            backend,
            audio_devices,
            devices: RefCell::new(HashMap::new()),
            subscribers: RefCell::new(HashMap::new()),
            next_subscriber_id: Cell::new(1),
        })
    }

    // The device's own format as enumeration reports it, so the backend has nothing to convert.
    fn native_specification_for(&self, device_id: &ByteString) -> SampleSpecification {
        let list = self.audio_devices.list();
        let device = list.inputs.iter().find(|candidate| {
            if device_id.0.is_empty() {
                candidate.is_default
            } else {
                candidate.dom_device_id == *device_id
            }
        });
        let sample_rate = device
            .map(|device| device.sample_rate_hz)
            .filter(|sample_rate| *sample_rate != 0)
            .unwrap_or(48000);
        // FIXME: Support channel layouts beyond mono and stereo.
        let channel_map = if device.is_some_and(|device| device.channel_count <= 1) {
            ChannelMap::mono()
        } else {
            ChannelMap::stereo()
        };
        SampleSpecification::new(sample_rate, channel_map)
    }

    // The callback runs at once if the device is open already.
    pub fn subscribe(&self, device_id: &ByteString, on_ready: CaptureReadyCallback) -> CaptureSubscriberId {
        let subscriber_id = self.next_subscriber_id.get();
        self.next_subscriber_id.set(subscriber_id.wrapping_add(1));
        self.subscribers.borrow_mut().insert(
            subscriber_id,
            Subscriber {
                device_id: device_id.clone(),
                on_ready: Some(on_ready),
            },
        );

        let (open_format, fanout_to_open) = {
            let mut devices = self.devices.borrow_mut();
            let device = devices.entry(device_id.clone()).or_insert_with(|| Device {
                fanout: Arc::default(),
                stream: None,
                subscribers: Vec::new(),
            });
            device.subscribers.push(subscriber_id);
            let open_format = device.stream.as_ref().map(|stream| stream.sample_specification());
            let is_first_subscriber = device.subscribers.len() == 1;
            (open_format, is_first_subscriber.then(|| device.fanout.clone()))
        };
        if open_format.is_some() {
            self.report_ready(subscriber_id, open_format);
        } else if let Some(fanout) = fanout_to_open {
            self.open_device(device_id.clone(), fanout);
        }
        subscriber_id
    }

    fn open_device(&self, device_id: ByteString, fanout: Arc<Fanout>) {
        let request = CaptureRequest {
            device_id: device_id.0.clone(),
            sample_specification: self.native_specification_for(&device_id),
        };
        let capture_devices = self.weak_self.clone();
        let filled_fanout = fanout.clone();
        self.backend.open_capture_stream(
            request,
            Box::new(move |interleaved_samples, captured_at| filled_fanout.deliver(interleaved_samples, captured_at)),
            Box::new(move |stream| {
                if let Some(capture_devices) = capture_devices.upgrade() {
                    capture_devices.device_opened(&device_id, &fanout, stream);
                }
            }),
        );
    }

    fn device_opened(
        &self,
        device_id: &ByteString,
        opened_for: &Arc<Fanout>,
        stream: Result<Box<dyn CaptureStream>, Error>,
    ) {
        let (sample_specification, subscribers) = {
            let mut devices = self.devices.borrow_mut();
            // An entry that replaced the one this open was for has an open of its own in flight, and there is none if
            // everyone left while the device was opening. The stream goes with this call then.
            let Some(device) = devices
                .get_mut(device_id)
                .filter(|device| Arc::ptr_eq(&device.fanout, opened_for))
            else {
                return;
            };
            match stream {
                Ok(stream) => {
                    let sample_specification = stream.sample_specification();
                    device.stream = Some(stream);
                    (Some(sample_specification), device.subscribers.clone())
                }
                Err(error) => {
                    ak::warnln!("Failed to open an audio input device: {error}");
                    // A device that would not open is forgotten, so the next subscriber tries again.
                    let subscribers = std::mem::take(&mut device.subscribers);
                    devices.remove(device_id);
                    (None, subscribers)
                }
            }
        };
        // Each callback may subscribe or unsubscribe in turn, so nothing of the device is held across them.
        for subscriber_id in subscribers {
            self.report_ready(subscriber_id, sample_specification);
        }
    }

    fn report_ready(&self, subscriber_id: CaptureSubscriberId, sample_specification: Option<SampleSpecification>) {
        let on_ready = self
            .subscribers
            .borrow_mut()
            .get_mut(&subscriber_id)
            .and_then(|subscriber| subscriber.on_ready.take());
        if let Some(on_ready) = on_ready {
            on_ready(subscriber_id, sample_specification);
        }
    }

    // The ring must be in the device format; it receives every frame captured from here on.
    pub fn attach_ring(&self, subscriber_id: CaptureSubscriberId, ring: SharedAudioFrameRingWriter) {
        let subscribers = self.subscribers.borrow();
        let devices = self.devices.borrow();
        let Some(device) = subscribers
            .get(&subscriber_id)
            .and_then(|subscriber| devices.get(&subscriber.device_id))
        else {
            return;
        };
        let Some(stream) = &device.stream else {
            return;
        };
        let sample_specification = stream.sample_specification();
        assert!(ring.sample_rate() == sample_specification.sample_rate());
        assert!(ring.channel_count() == u32::from(sample_specification.channel_count()));
        device.fanout.rings.lock().unwrap().insert(subscriber_id, ring);
    }

    pub fn unsubscribe(&self, subscriber_id: CaptureSubscriberId) {
        let Some(subscriber) = self.subscribers.borrow_mut().remove(&subscriber_id) else {
            return;
        };
        let device_to_close = {
            let mut devices = self.devices.borrow_mut();
            let Some(device) = devices.get_mut(&subscriber.device_id) else {
                return;
            };
            device.fanout.rings.lock().unwrap().remove(&subscriber_id);
            device.subscribers.retain(|id| *id != subscriber_id);
            if !device.subscribers.is_empty() {
                return;
            }
            devices.remove(&subscriber.device_id)
        };
        // The stream stops as it is dropped, after any delivery in flight has returned.
        drop(device_to_close);
    }

    #[cfg(test)]
    pub fn open_device_count(&self) -> usize {
        self.devices.borrow().len()
    }
}
