/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::audio_client::TaskMemory;
use super::{INPUT_ID_PREFIX, OUTPUT_ID_PREFIX, create_device_enumerator, error_of};
use crate::backend::DeviceListCallback;
use libaudio_rust::audio_devices::{AudioDeviceInfo, AudioDeviceList};
use libcore_rust::event_loop_handle::EventLoopHandle;
use libipc_rust::wire::ByteString;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Devices::FunctionDiscovery::{PKEY_Device_ContainerId, PKEY_Device_FriendlyName};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, PKEY_AudioEngine_DeviceFormat, WAVEFORMATEX, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::STGM_READ;
use windows::Win32::System::Variant::{VT_BLOB, VT_CLSID};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{PCWSTR, implement};

fn endpoint_id_of(device: &IMMDevice) -> Option<String> {
    // SAFETY: The system hands over a string that ends with a null character.
    unsafe {
        let endpoint_id = device.GetId().ok()?;
        let _memory = TaskMemory(endpoint_id.0);
        endpoint_id.to_string().ok()
    }
    .filter(|endpoint_id| !endpoint_id.is_empty())
}

fn string_property(properties: &IPropertyStore, key: &PROPERTYKEY) -> String {
    // SAFETY: The function only reads the key.
    unsafe { properties.GetValue(key) }.map_or_else(|_| String::new(), |value| value.to_string())
}

fn guid_property(properties: &IPropertyStore, key: &PROPERTYKEY) -> String {
    // SAFETY: The type of the value tells which field of it to read, and the value owns what that points at.
    unsafe {
        let Ok(value) = properties.GetValue(key) else {
            return String::new();
        };
        let guid = value.Anonymous.Anonymous.Anonymous.puuid;
        if value.vt() != VT_CLSID || guid.is_null() {
            return String::new();
        }
        format!("{{{:?}}}", *guid)
    }
}

fn sample_rate_and_channel_count_of(properties: &IPropertyStore) -> (u32, u32) {
    // SAFETY: As above.
    unsafe {
        let Ok(value) = properties.GetValue(&PKEY_AudioEngine_DeviceFormat) else {
            return (0, 0);
        };
        let blob = value.Anonymous.Anonymous.Anonymous.blob;
        if value.vt() != VT_BLOB || blob.pBlobData.is_null() || (blob.cbSize as usize) < size_of::<WAVEFORMATEX>() {
            return (0, 0);
        }
        let format = blob.pBlobData.cast::<WAVEFORMATEX>().read_unaligned();
        (format.nSamplesPerSec, u32::from(format.nChannels))
    }
}

fn list_endpoints(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    id_prefix: &str,
) -> windows::core::Result<Vec<AudioDeviceInfo>> {
    // SAFETY: The enumerator, and what it returns, live as long as they are used.
    let (default_id, collection, count) = unsafe {
        let default_id = enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .ok()
            .and_then(|device| endpoint_id_of(&device));
        let collection = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        let count = collection.GetCount()?;
        (default_id, collection, count)
    };
    let describe = |index| {
        // SAFETY: As above.
        let (device, properties) = unsafe {
            let device = collection.Item(index).ok()?;
            let properties = device.OpenPropertyStore(STGM_READ).ok()?;
            (device, properties)
        };
        let endpoint_id = endpoint_id_of(&device)?;
        let label = Some(string_property(&properties, &PKEY_Device_FriendlyName)).filter(|label| !label.is_empty());
        let (sample_rate_hz, channel_count) = sample_rate_and_channel_count_of(&properties);
        Some(AudioDeviceInfo {
            dom_device_id: ByteString(format!("{id_prefix}{endpoint_id}").into_bytes()),
            is_default: default_id.as_ref() == Some(&endpoint_id),
            label: ByteString(label.unwrap_or(endpoint_id).into_bytes()),
            group_id: ByteString(guid_property(&properties, &PKEY_Device_ContainerId).into_bytes()),
            sample_rate_hz,
            channel_count,
        })
    };
    Ok((0..count).filter_map(describe).collect())
}

// Hears of changes on threads of the system, and lists the devices on the event loop.
pub(super) struct DeviceWatch {
    event_loop: EventLoopHandle,
    enumerator: IMMDeviceEnumerator,
    on_device_list: OnceLock<DeviceListCallback>,
    report_is_scheduled: AtomicBool,
}

// SAFETY: Every thread is in the multithreaded apartment, as create_device_enumerator() sees to.
unsafe impl Send for DeviceWatch {}
// SAFETY: As above.
unsafe impl Sync for DeviceWatch {}

impl DeviceWatch {
    // The watch lasts for the rest of the process.
    pub(super) fn subscribe(event_loop: EventLoopHandle) -> windows::core::Result<&'static Self> {
        let watch: &'static Self = Box::leak(Box::new(Self {
            event_loop,
            enumerator: create_device_enumerator()?,
            on_device_list: OnceLock::new(),
            report_is_scheduled: AtomicBool::new(false),
        }));
        let client: IMMNotificationClient = EndpointNotificationClient(watch).into();
        // SAFETY: The client is live, and stays so below for as long as it is registered.
        match unsafe { watch.enumerator.RegisterEndpointNotificationCallback(&client) } {
            // NB: The system calls the client without holding a reference to it.
            Ok(()) => std::mem::forget(client),
            Err(error) => ak::warnln!("Unable to watch audio devices for changes: {error}"),
        }
        Ok(watch)
    }

    pub(super) fn start_reporting(&self, on_device_list: DeviceListCallback) {
        let is_first = self.on_device_list.set(on_device_list).is_ok();
        assert!(is_first);
        self.report();
    }

    fn list_devices(&self) -> windows::core::Result<AudioDeviceList> {
        Ok(AudioDeviceList {
            inputs: list_endpoints(&self.enumerator, eCapture, INPUT_ID_PREFIX)?,
            outputs: list_endpoints(&self.enumerator, eRender, OUTPUT_ID_PREFIX)?,
        })
    }

    fn report(&self) {
        if let Some(on_device_list) = self.on_device_list.get() {
            on_device_list(self.list_devices().map_err(error_of));
        }
    }

    fn schedule_report(&'static self) {
        // Changes from before anyone asks for the devices are part of the first list.
        if self.on_device_list.get().is_none() || self.report_is_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        self.event_loop.deferred_invoke(|| {
            self.report_is_scheduled.store(false, Ordering::SeqCst);
            self.report();
        });
    }
}

#[implement(IMMNotificationClient)]
struct EndpointNotificationClient(&'static DeviceWatch);

impl IMMNotificationClient_Impl for EndpointNotificationClient_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.0.schedule_report();
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.0.schedule_report();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.0.schedule_report();
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, _: EDataFlow, role: ERole, _: &PCWSTR) -> windows::core::Result<()> {
        if role == eConsole {
            self.0.schedule_report();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, key: &PROPERTYKEY) -> windows::core::Result<()> {
        if [PKEY_Device_FriendlyName, PKEY_AudioEngine_DeviceFormat].contains(key) {
            self.0.schedule_report();
        }
        Ok(())
    }
}
