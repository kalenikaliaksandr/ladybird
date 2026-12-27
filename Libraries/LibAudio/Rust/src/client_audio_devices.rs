/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::audio_devices::{AudioDeviceList, AudioDevices};
use crate::client_connection::ClientConnection;
use ak::error::ErrorOr;
use std::cell::Cell;
use std::sync::Arc;

// The process's view of the devices of the AudioServer, kept current by watching them from first use on.
struct ClientAudioDevices {
    devices: AudioDevices,
    is_watching: Cell<bool>,
    awaits_fresh_list: Cell<bool>,
}

thread_local! {
    // Only the thread of the connection's event loop uses it.
    static CLIENT_AUDIO_DEVICES: ClientAudioDevices = ClientAudioDevices {
        devices: AudioDevices::default(),
        is_watching: Cell::new(false),
        awaits_fresh_list: Cell::new(false),
    };
}

impl ClientAudioDevices {
    fn report_list(&self, list: ErrorOr<AudioDeviceList>) {
        self.awaits_fresh_list.set(false);
        self.devices.report_list(list);
    }

    fn server_reported(&self, list: ErrorOr<AudioDeviceList>) {
        if list.is_ok() {
            self.report_list(list);
            return;
        }
        // The last list outlives the server it came from, but whoever waits for one has to hear that none will come.
        // Listeners hear so first, since they may well come back here looking for the list.
        if !self.devices.has_list() || self.awaits_fresh_list.get() {
            self.report_list(list);
        }
        self.is_watching.set(false);
    }

    fn ensure_watching(&self) {
        // The AudioServer reports its own devices; a process with no server to reach has none.
        if self.is_watching.get() || !ClientConnection::has_server_connector() {
            return;
        }
        self.is_watching.set(true);
        match ClientConnection::acquire() {
            Ok(connection) => connection.watch_devices(Arc::new(|list| {
                CLIENT_AUDIO_DEVICES.with(|devices| devices.server_reported(list));
            })),
            Err(error) => self.server_reported(Err(error)),
        }
    }
}

pub fn with_client_audio_devices<R>(callback: impl FnOnce(&AudioDevices) -> R) -> R {
    CLIENT_AUDIO_DEVICES.with(|devices| {
        devices.ensure_watching();
        callback(&devices.devices)
    })
}

// Has the server report its list again. False when there is no server to ask, so no report will come.
pub fn request_fresh_client_audio_device_list() -> bool {
    CLIENT_AUDIO_DEVICES.with(|devices| {
        devices.ensure_watching();
        if !devices.is_watching.get() {
            return false;
        }
        let Ok(connection) = ClientConnection::acquire() else {
            return false;
        };
        connection.request_device_list();
        devices.awaits_fresh_list.set(true);
        true
    })
}
