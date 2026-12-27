/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The properties of the devices that the audio hardware layer knows, and of the system that holds them.

use super::frameworks::*;
use libcore_rust::core_foundation::{CFTypeRef, CfRetained, utf8_of_string};
use std::ffi::{CStr, c_void};
use std::ptr::null;

/// A value that Core Audio writes as plain data of its size.
///
/// # Safety
///
/// Every bit pattern must be a valid value.
pub(super) unsafe trait PropertyValue: Copy + Default {}

// SAFETY: Every bit pattern is a valid value.
unsafe impl PropertyValue for u32 {}
// SAFETY: As above.
unsafe impl PropertyValue for f64 {}
// SAFETY: As above.
unsafe impl PropertyValue for AudioStreamBasicDescription {}

pub(super) fn property_address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        selector,
        scope,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    }
}

pub(super) fn property<T: PropertyValue>(object: AudioObjectID, selector: u32, scope: u32) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    // SAFETY: At most the size of the value is written to it.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &property_address(selector, scope),
            0,
            null(),
            &raw mut size,
            (&raw mut value).cast(),
        )
    };
    (status == NO_ERR).then_some(value)
}

pub(super) fn global_property<T: PropertyValue>(object: AudioObjectID, selector: u32) -> Option<T> {
    property(object, selector, K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL)
}

// The data of a property of variable size, in units that keep it aligned for whatever it holds.
fn variable_size_property(object: AudioObjectID, selector: u32, scope: u32) -> Option<(Vec<u64>, usize)> {
    let address = property_address(selector, scope);
    let mut size = 0;
    // SAFETY: The function writes the size.
    if unsafe { AudioObjectGetPropertyDataSize(object, &raw const address, 0, null(), &raw mut size) } != NO_ERR {
        return None;
    }
    let mut data = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
    // SAFETY: At most the size that the storage has room for is written to it.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &raw const address,
            0,
            null(),
            &raw mut size,
            data.as_mut_ptr().cast(),
        )
    };
    (status == NO_ERR).then_some((data, size as usize))
}

pub(super) fn object_list_property(object: AudioObjectID, selector: u32, scope: u32) -> Option<Vec<AudioObjectID>> {
    let (data, size) = variable_size_property(object, selector, scope)?;
    let object_count = size.checked_div(size_of::<AudioObjectID>()).unwrap();
    let halves = data.iter().flat_map(|pair| {
        let bytes = pair.to_ne_bytes();
        let (first, second) = bytes.split_at(size_of::<u32>());
        [first, second].map(|half| u32::from_ne_bytes(half.try_into().unwrap()))
    });
    Some(halves.take(object_count).collect())
}

pub(super) fn channel_count_of_device(device: AudioObjectID, scope: u32) -> u32 {
    let Some((data, size)) = variable_size_property(device, K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION, scope) else {
        return 0;
    };
    if size < size_of::<u32>() {
        return 0;
    }
    let list = data.as_ptr().cast::<AudioBufferList>();
    // SAFETY: The data is an AudioBufferList with as many buffers as it says, for which it is aligned.
    unsafe {
        let buffers = (&raw const (*list).buffers).cast::<AudioBuffer>();
        (0..(*list).number_buffers as usize)
            .map(|index| (*buffers.add(index)).number_channels)
            .sum()
    }
}

pub(super) fn string_property(object: AudioObjectID, selector: u32) -> Option<Vec<u8>> {
    let mut string: CFTypeRef = null();
    let mut size = size_of::<CFTypeRef>() as u32;
    // SAFETY: The property is a string, of which the caller owns the reference that is written.
    let string = unsafe {
        let status = AudioObjectGetPropertyData(
            object,
            &property_address(selector, K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL),
            0,
            null(),
            &raw mut size,
            (&raw mut string).cast(),
        );
        if status != NO_ERR {
            return None;
        }
        CfRetained::adopt(string)?
    };
    // SAFETY: The string is live.
    unsafe { utf8_of_string(string.as_ptr()) }
}

pub(super) fn default_device(selector: u32) -> Option<AudioObjectID> {
    global_property(K_AUDIO_OBJECT_SYSTEM_OBJECT, selector).filter(|device| *device != K_AUDIO_OBJECT_UNKNOWN)
}

pub(super) fn device_with_uid(uid: &CStr) -> Option<AudioObjectID> {
    let uid = CfRetained::string(uid);
    let uid_reference = uid.as_ptr();
    let mut device: AudioObjectID = K_AUDIO_OBJECT_UNKNOWN;
    let mut size = size_of::<AudioObjectID>() as u32;
    // SAFETY: The qualifier of this property is a reference to a string, and its value is a device.
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &property_address(
                K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_UID_TO_DEVICE,
                K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            ),
            size_of::<CFTypeRef>() as u32,
            (&raw const uid_reference).cast(),
            &raw mut size,
            (&raw mut device).cast(),
        )
    };
    (status == NO_ERR && device != K_AUDIO_OBJECT_UNKNOWN).then_some(device)
}

pub(super) fn add_system_listener(selector: u32, listener: AudioObjectPropertyListenerProc, client_data: *mut c_void) {
    // SAFETY: The caller keeps the client data for the rest of the process, as the listener is never removed.
    let status = unsafe {
        AudioObjectAddPropertyListener(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &property_address(selector, K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL),
            listener,
            client_data,
        )
    };
    if status != NO_ERR {
        ak::warnln!("Unable to watch Core Audio devices for changes");
    }
}
