/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::audio_object::{
    add_system_listener, channel_count_of_device, default_device, global_property, object_list_property,
    string_property,
};
use super::frameworks::*;
use super::{INPUT_ID_PREFIX, OUTPUT_ID_PREFIX};
use crate::backend::DeviceListCallback;
use ak::error::{Error, ErrorOr};
use libaudio_rust::audio_devices::{AudioDeviceInfo, AudioDeviceList};
use libcore_rust::event_loop_handle::EventLoopHandle;
use libipc_rust::wire::ByteString;
use std::ffi::c_void;

fn list_devices() -> ErrorOr<AudioDeviceList> {
    let devices = object_list_property(
        K_AUDIO_OBJECT_SYSTEM_OBJECT,
        K_AUDIO_HARDWARE_PROPERTY_DEVICES,
        K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
    )
    .filter(|devices| !devices.is_empty())
    .ok_or(Error::from_string_literal("Unable to list Core Audio devices"))?;
    let default_input = default_device(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE);
    let default_output = default_device(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE);

    let mut list = AudioDeviceList::default();
    for device in devices {
        let Some(uid) = string_property(device, K_AUDIO_DEVICE_PROPERTY_DEVICE_UID).filter(|uid| !uid.is_empty())
        else {
            continue;
        };
        let label = string_property(device, K_AUDIO_OBJECT_PROPERTY_NAME)
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| uid.clone());
        let sample_rate = global_property::<f64>(device, K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE).unwrap_or(0.0);
        let describe = |id_prefix: &[u8], scope: u32, default_device: Option<AudioObjectID>| {
            let channel_count = channel_count_of_device(device, scope);
            (channel_count > 0).then(|| AudioDeviceInfo {
                dom_device_id: ByteString([id_prefix, &uid].concat()),
                label: ByteString(label.clone()),
                group_id: ByteString::default(),
                sample_rate_hz: sample_rate as u32,
                channel_count,
                is_default: default_device == Some(device),
            })
        };
        list.inputs.extend(describe(
            INPUT_ID_PREFIX,
            K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT,
            default_input,
        ));
        list.outputs.extend(describe(
            OUTPUT_ID_PREFIX,
            K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
            default_output,
        ));
    }
    Ok(list)
}

struct DeviceWatch {
    event_loop: EventLoopHandle,
    on_device_list: DeviceListCallback,
}

// Core Audio runs listeners on a thread of its own, so the listing hops back to the loop that asked.
unsafe extern "C" fn on_devices_changed(
    _: AudioObjectID,
    _: u32,
    _: *const AudioObjectPropertyAddress,
    client_data: *mut c_void,
) -> OSStatus {
    // SAFETY: The watch lasts for the rest of the process.
    let watch = unsafe { &*client_data.cast::<DeviceWatch>() };
    let on_device_list = watch.on_device_list.clone();
    watch.event_loop.deferred_invoke(move || on_device_list(list_devices()));
    NO_ERR
}

pub(super) fn start(event_loop: EventLoopHandle, on_device_list: DeviceListCallback) {
    let watch: &'static DeviceWatch = Box::leak(Box::new(DeviceWatch {
        event_loop,
        on_device_list,
    }));
    for selector in [
        K_AUDIO_HARDWARE_PROPERTY_DEVICES,
        K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE,
        K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
    ] {
        add_system_listener(selector, on_devices_changed, (&raw const *watch).cast_mut().cast());
    }
    (watch.on_device_list)(list_devices());
}
