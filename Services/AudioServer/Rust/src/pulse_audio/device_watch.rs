/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::context::{Context, DeviceEvent};
use crate::backend::DeviceListCallback;
use libcore_rust::event_loop_handle::EventLoopHandle;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};

// The subscription dies with the context, which is otherwise released along with the last stream.
fn subscribe(events: &Sender<DeviceEvent>) -> Option<Arc<Context>> {
    let context = Context::shared().ok()?;
    if let Err(error) = context.watch_devices(events.clone()) {
        ak::warnln!("Unable to watch PulseAudio devices for changes: {error}");
        return None;
    }
    Some(context)
}

// Connecting and listing block on round trips to the daemon, so they happen on a thread that lasts for the rest of the
// process.
pub(super) fn start(event_loop: EventLoopHandle, on_device_list: DeviceListCallback) {
    let watch_thread = move || {
        let report_devices = || {
            let list = Context::shared().and_then(|context| context.list_devices());
            let on_device_list = on_device_list.clone();
            event_loop.deferred_invoke(move || on_device_list(list));
        };
        let (sender, receiver) = mpsc::channel();
        let mut watched_context = subscribe(&sender);
        report_devices();
        while let Ok(event) = receiver.recv() {
            // One report covers every change before it.
            let connection_was_lost = std::iter::once(event)
                .chain(receiver.try_iter())
                .any(|event| event == DeviceEvent::ConnectionLost);
            // The daemon may come back, as it does when it restarts, with devices that may have changed in the meantime.
            if connection_was_lost {
                drop(watched_context.take());
                watched_context = subscribe(&sender);
            }
            report_devices();
        }
    };
    std::thread::Builder::new()
        .name("Audio Devices".into())
        .spawn(watch_thread)
        .expect("the audio device thread starts");
}
