/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::backend::{Backend, create_platform_backend};
use crate::control_connection::ControlConnection;
use crate::null_backend::NullBackend;
use crate::rust_panic::abort_on_panic;
use libcore_rust::core_event_loop::CoreEventLoop;
use libipc_rust::startup_transport::take_over_startup_transport;
use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    static BACKEND: RefCell<Option<Rc<dyn Backend>>> = const { RefCell::new(None) };
    static CONTROL_CONNECTION: RefCell<Option<Rc<ControlConnection>>> = const { RefCell::new(None) };
}

// Makes the backend that opens the devices, for audio_server_initialize() to use. That of a headless server discards what
// it plays and records nothing. Called on the main thread before the sandbox applies, which can keep the backend from
// hearing of changes to the devices.
#[unsafe(no_mangle)]
pub extern "C" fn audio_server_create_backend(is_headless: bool) {
    abort_on_panic(|| {
        BACKEND.set(Some(if is_headless {
            Rc::new(NullBackend)
        } else {
            create_platform_backend(CoreEventLoop::current())
        }));
    });
}

fn initialize(mach_server_name: &str) -> Result<(), String> {
    let control_connection = ControlConnection::create(
        take_over_startup_transport(mach_server_name)?,
        CoreEventLoop::current(),
        BACKEND.take().expect("the backend is created first"),
    );
    CONTROL_CONNECTION.set(Some(control_connection));
    Ok(())
}

// Serves the Browser's control connection, and the clients that it connects, on the Core::EventLoop of the calling
// thread, which the caller runs once this returns 0.
#[unsafe(no_mangle)]
pub extern "C" fn audio_server_initialize(mach_server_name: ak::Span<'_, u8>) -> i32 {
    abort_on_panic(|| {
        let mach_server_name = String::from_utf8_lossy(mach_server_name.as_slice());
        match initialize(&mach_server_name) {
            Ok(()) => 0,
            Err(error) => {
                ak::warnln!("AudioServer: {error}");
                ak::report_main_returned_error(&error);
                1
            }
        }
    })
}
