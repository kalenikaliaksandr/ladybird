/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use ak::error::ErrorOr;
use libipc_rust::wire::{ByteString, Decode, Encode};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[derive(Clone, Debug, Default, PartialEq, Eq, Encode, Decode)]
pub struct AudioDeviceInfo {
    pub dom_device_id: ByteString,
    pub label: ByteString,
    pub group_id: ByteString,
    pub sample_rate_hz: u32,
    pub channel_count: u32,
    pub is_default: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioDeviceList {
    pub inputs: Vec<AudioDeviceInfo>,
    pub outputs: Vec<AudioDeviceInfo>,
}

pub type DevicesChangedListenerId = u64;
type DevicesChangedListener = Rc<dyn Fn()>;

// The audio devices as their source last reported them, for listeners on the same thread.
#[derive(Default)]
pub struct AudioDevices {
    list: RefCell<Rc<AudioDeviceList>>,
    has_list: Cell<bool>,
    next_listener_id: Cell<DevicesChangedListenerId>,
    listeners: RefCell<Vec<(DevicesChangedListenerId, DevicesChangedListener)>>,
}

impl AudioDevices {
    // Whether the source has reported anything yet, if only that it failed to list the devices.
    pub fn has_list(&self) -> bool {
        self.has_list.get()
    }

    pub fn list(&self) -> Rc<AudioDeviceList> {
        self.list.borrow().clone()
    }

    // The source's latest word, which the listeners then hear of.
    pub fn report_list(&self, list: ErrorOr<AudioDeviceList>) {
        match list {
            Ok(list) => {
                self.list.replace(Rc::new(list));
            }
            // The last list stands until the source manages a new one.
            Err(error) => ak::warnln!("Failed to enumerate audio devices: {error}"),
        }
        self.has_list.set(true);

        let listener_ids: Vec<DevicesChangedListenerId> = self.listeners.borrow().iter().map(|(id, _)| *id).collect();
        for listener_id in listener_ids {
            // An earlier listener may have removed this one.
            if let Some(listener) = self.find_listener(listener_id) {
                listener();
            }
        }
    }

    fn find_listener(&self, listener_id: DevicesChangedListenerId) -> Option<DevicesChangedListener> {
        let listeners = self.listeners.borrow();
        let (_, listener) = listeners.iter().find(|(id, _)| *id == listener_id)?;
        Some(listener.clone())
    }

    pub fn add_devices_changed_listener(&self, listener: impl Fn() + 'static) -> DevicesChangedListenerId {
        let listener_id = self.next_listener_id.get();
        self.next_listener_id.set(listener_id.wrapping_add(1));
        self.listeners.borrow_mut().push((listener_id, Rc::new(listener)));
        listener_id
    }

    pub fn remove_devices_changed_listener(&self, listener_id: DevicesChangedListenerId) {
        self.listeners.borrow_mut().retain(|(id, _)| *id != listener_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libipc_rust::wire::{DecodeError, Decoder, Encoder};

    fn device() -> AudioDeviceInfo {
        AudioDeviceInfo {
            dom_device_id: ByteString(b"pulse:sink:a".to_vec()),
            label: ByteString(b"Speakers \xff".to_vec()),
            group_id: ByteString(Vec::new()),
            sample_rate_hz: 48_000,
            channel_count: 2,
            is_default: true,
        }
    }

    fn expected_bytes() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&12u32.to_ne_bytes());
        bytes.extend_from_slice(b"pulse:sink:a");
        bytes.extend_from_slice(&10u32.to_ne_bytes());
        bytes.extend_from_slice(b"Speakers \xff");
        bytes.extend_from_slice(&0u32.to_ne_bytes());
        bytes.extend_from_slice(&48_000u32.to_ne_bytes());
        bytes.extend_from_slice(&2u32.to_ne_bytes());
        bytes.push(1);
        bytes
    }

    #[test]
    fn devices_go_as_their_fields_in_order() {
        let expected = expected_bytes();
        let mut encoder = Encoder::new();
        encoder.encode(&device()).unwrap();
        let (bytes, attachments) = encoder.finish();
        assert_eq!(bytes, expected);
        assert!(attachments.is_empty());

        let mut decoder = Decoder::new(&expected, []);
        assert_eq!(decoder.decode::<AudioDeviceInfo>(), Ok(device()));
        assert!(decoder.is_at_end());
    }

    #[test]
    fn devices_with_an_invalid_default_flag_are_refused() {
        let mut bytes = expected_bytes();
        *bytes.last_mut().unwrap() = 2;
        assert_eq!(
            Decoder::new(&bytes, []).decode::<AudioDeviceInfo>(),
            Err(DecodeError::InvalidBoolean(2))
        );
    }

    #[test]
    fn devices_whose_strings_run_past_the_message_are_refused() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&1000u32.to_ne_bytes());
        bytes.extend_from_slice(b"pulse");
        assert!(Decoder::new(&bytes, []).decode::<AudioDeviceInfo>().is_err());
    }

    #[test]
    fn devices_missing_fields_are_refused() {
        let bytes = expected_bytes();
        assert_eq!(
            Decoder::new(&bytes[..bytes.len() - 1], []).decode::<AudioDeviceInfo>(),
            Err(DecodeError::UnexpectedEnd)
        );
    }
}
