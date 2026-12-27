/*
 * Copyright (c) 2022-2025, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::channel_map::channel_map_from_pulse_audio;
use super::library::*;
use ak::error::{Error, ErrorOr};
use libaudio_rust::audio_devices::{AudioDeviceInfo, AudioDeviceList};
use libaudio_rust::channel_map::ChannelMap;
use libaudio_rust::sample_specification::SampleSpecification;
use libipc_rust::wire::ByteString;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{NonNull, null, null_mut};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock, Weak};

// Generally, one connection to the daemon is enough for the process. It is let go of along with its last user.
static SHARED_CONTEXT: Mutex<Weak<Context>> = Mutex::new(Weak::new());

struct MainLoop(NonNull<pa_threaded_mainloop>);

impl Drop for MainLoop {
    fn drop(&mut self) {
        // SAFETY: Nothing uses the main loop after this, which is not its thread.
        unsafe {
            pa_threaded_mainloop_stop(self.0.as_ptr());
            pa_threaded_mainloop_free(self.0.as_ptr());
        }
    }
}

// Holds the lock of the main loop, during which none of its callbacks run but in wait().
pub(super) struct MainLoopLock<'a> {
    main_loop: &'a MainLoop,
}

impl MainLoopLock<'_> {
    // Lets the main loop run until a callback calls Context::signal().
    pub(super) fn wait(&self) {
        // SAFETY: The main loop is locked by this thread.
        unsafe { pa_threaded_mainloop_wait(self.main_loop.0.as_ptr()) };
    }
}

impl Drop for MainLoopLock<'_> {
    fn drop(&mut self) {
        // SAFETY: The main loop is locked by this thread.
        unsafe { pa_threaded_mainloop_unlock(self.main_loop.0.as_ptr()) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DeviceEvent {
    // A sink or source appeared or disappeared, or a default of the server changed.
    DevicesChanged,
    // The connection to the daemon is lost, along with the subscription.
    ConnectionLost,
}

// A connection to the daemon, with the thread that its callbacks run on. It must not be dropped on that thread, which none
// of the callbacks here do.
pub(super) struct Context {
    context: NonNull<pa_context>,
    main_loop: MainLoop,
    device_sample_specification: OnceLock<SampleSpecification>,
    device_events: Mutex<Option<Sender<DeviceEvent>>>,
}

// SAFETY: The objects of libpulse are only used while the main loop is locked.
unsafe impl Send for Context {}
// SAFETY: As above.
unsafe impl Sync for Context {}

pub(super) fn describe_error(code: c_int) -> String {
    // SAFETY: The function returns a constant string, or null.
    let description = unsafe { pa_strerror(code) };
    if description.is_null() {
        return "Unknown error code".into();
    }
    // SAFETY: As above.
    unsafe { CStr::from_ptr(description) }.to_string_lossy().into_owned()
}

// What waits for the outcome of an operation, whose callbacks fill it in.
struct Query<'a, T> {
    context: &'a Context,
    result: Mutex<T>,
}

impl<'a, T: Default> Query<'a, T> {
    fn new(context: &'a Context) -> Self {
        Self {
            context,
            result: Mutex::new(T::default()),
        }
    }

    fn user_data(&self) -> *mut c_void {
        (&raw const *self).cast_mut().cast()
    }
}

#[derive(Default)]
struct DefaultDevices {
    sink_name: Option<CString>,
    source_name: Option<CString>,
}

struct PulseAudioDevice {
    name: CString,
    description: Option<CString>,
    sample_rate: u32,
    channel_count: u32,
    channel_map: pa_channel_map,
}

#[derive(Default)]
struct DeviceQuery {
    devices: Vec<PulseAudioDevice>,
    failed: bool,
}

// SAFETY: The string must be null or one that libpulse lends for the call.
unsafe fn copy_string(string: *const c_char) -> Option<CString> {
    if string.is_null() {
        return None;
    }
    // SAFETY: The caller says so.
    Some(unsafe { CStr::from_ptr(string) }.to_owned())
}

unsafe extern "C" fn on_context_state_changed(_: *mut pa_context, user_data: *mut c_void) {
    // SAFETY: The callback is removed before the context is destroyed.
    let context = unsafe { &*user_data.cast::<Context>() };
    context.signal();
    if context.is_connected_or_connecting() {
        return;
    }
    if let Some(device_events) = context.device_events.lock().unwrap().take() {
        let _ = device_events.send(DeviceEvent::ConnectionLost);
    }
}

unsafe extern "C" fn on_subscription_event(_: *mut pa_context, event: c_int, _: u32, user_data: *mut c_void) {
    // SAFETY: The callback is removed before the context is destroyed.
    let context = unsafe { &*user_data.cast::<Context>() };
    // A sink or source "change" is mostly volume; only the server's defaults changing counts.
    let is_of_server = event & PA_SUBSCRIPTION_EVENT_FACILITY_MASK == PA_SUBSCRIPTION_EVENT_SERVER;
    let is_change = event & PA_SUBSCRIPTION_EVENT_TYPE_MASK == PA_SUBSCRIPTION_EVENT_CHANGE;
    if !is_of_server && is_change {
        return;
    }
    if let Some(device_events) = &*context.device_events.lock().unwrap() {
        let _ = device_events.send(DeviceEvent::DevicesChanged);
    }
}

unsafe extern "C" fn on_context_success(_: *mut pa_context, _: c_int, user_data: *mut c_void) {
    // SAFETY: The context outlives the operations that are waited for.
    unsafe { &*user_data.cast::<Context>() }.signal();
}

unsafe extern "C" fn on_server_info(_: *mut pa_context, info: *const pa_server_info, user_data: *mut c_void) {
    // SAFETY: The query outlives its operation.
    let query = unsafe { &*user_data.cast::<Query<'_, DefaultDevices>>() };
    if !info.is_null() {
        // SAFETY: libpulse lends the information for the call.
        *query.result.lock().unwrap() = unsafe {
            DefaultDevices {
                sink_name: copy_string((*info).default_sink_name),
                source_name: copy_string((*info).default_source_name),
            }
        };
    }
    query.context.signal();
}

unsafe extern "C" fn on_device_info(
    _: *mut pa_context,
    info: *const pa_device_info,
    end_of_list: c_int,
    user_data: *mut c_void,
) {
    // SAFETY: The query outlives its operation.
    let query = unsafe { &*user_data.cast::<Query<'_, DeviceQuery>>() };
    let mut result = query.result.lock().unwrap();
    if end_of_list != 0 {
        result.failed |= end_of_list < 0;
        query.context.signal();
        return;
    }
    if info.is_null() {
        return;
    }
    // SAFETY: libpulse lends the information for the call.
    let (info, name, description) = unsafe { (&*info, copy_string((*info).name), copy_string((*info).description)) };
    if let Some(name) = name {
        result.devices.push(PulseAudioDevice {
            name,
            description,
            sample_rate: info.sample_spec.rate,
            channel_count: u32::from(info.sample_spec.channels),
            channel_map: info.channel_map,
        });
    }
}

impl Context {
    // The process's connection. This waits for the daemon if the process has none that works.
    pub(super) fn shared() -> ErrorOr<Arc<Context>> {
        let mut shared_context = SHARED_CONTEXT.lock().unwrap();
        // A daemon that went away leaves the context failed for good, so the next user connects anew.
        if let Some(context) = shared_context.upgrade() {
            let is_connected = {
                let _lock = context.lock();
                context.is_connected_or_connecting()
            };
            if is_connected {
                return Ok(context);
            }
        }
        let context = Self::connect()?;
        *shared_context = Arc::downgrade(&context);
        Ok(context)
    }

    fn connect() -> ErrorOr<Arc<Context>> {
        // SAFETY: The function returns a new main loop, or null.
        let main_loop = NonNull::new(unsafe { pa_threaded_mainloop_new() })
            .map(MainLoop)
            .ok_or(Error::from_string_literal("Failed to create PulseAudio main loop"))?;
        // SAFETY: The main loop was just made, and lends its API for as long as it lives.
        let context = NonNull::new(unsafe {
            pa_context_new(pa_threaded_mainloop_get_api(main_loop.0.as_ptr()), c"Ladybird".as_ptr())
        })
        .ok_or(Error::from_string_literal(
            "Failed to get PulseAudio connection context",
        ))?;
        let context = Arc::new(Context {
            context,
            main_loop,
            device_sample_specification: OnceLock::new(),
            device_events: Mutex::new(None),
        });

        // SAFETY: The main loop does not run yet, and the callback is removed before the context is destroyed.
        let is_connecting = unsafe {
            pa_context_set_state_callback(
                context.context(),
                Some(on_context_state_changed),
                Arc::as_ptr(&context).cast_mut().cast(),
            );
            pa_context_connect(context.context(), null(), 0, null()) >= 0
        };
        if !is_connecting {
            ak::warnln!(
                "Starting PulseAudio context connection failed with error: {}",
                context.describe_last_error()
            );
            return Err(Error::from_string_literal(
                "Error while starting PulseAudio daemon connection",
            ));
        }
        // pa_threaded_mainloop_start() only reports that it failed, and why is not recorded anywhere.
        // SAFETY: The main loop was made above.
        if unsafe { pa_threaded_mainloop_start(context.main_loop.0.as_ptr()) } < 0 {
            return Err(Error::from_string_literal("Failed to start PulseAudio main loop"));
        }

        {
            let lock = context.lock();
            while context.state() != PA_CONTEXT_READY {
                if !context.is_connected_or_connecting() {
                    ak::warnln!(
                        "PulseAudio server connection failed with error: {}",
                        context.describe_last_error()
                    );
                    return Err(Error::from_string_literal("Failed to connect to PulseAudio server"));
                }
                lock.wait();
            }
            // FIXME: We should hook up a callback to update the device sample specification
            //        when it changes and somehow reinitialize any existing streams.
            let sample_specification = context.query_device_sample_specification(&lock)?;
            context.device_sample_specification.set(sample_specification).unwrap();
        }
        Ok(context)
    }

    pub(super) fn context(&self) -> *mut pa_context {
        self.context.as_ptr()
    }

    pub(super) fn lock(&self) -> MainLoopLock<'_> {
        // SAFETY: The main loop lives as long as the context, and its own thread does not get here.
        unsafe { pa_threaded_mainloop_lock(self.main_loop.0.as_ptr()) };
        MainLoopLock {
            main_loop: &self.main_loop,
        }
    }

    // Main loop thread. Wakes whoever waits.
    pub(super) fn signal(&self) {
        // SAFETY: The main loop lives as long as the context.
        unsafe { pa_threaded_mainloop_signal(self.main_loop.0.as_ptr(), 0) };
    }

    fn state(&self) -> c_int {
        // SAFETY: The context lives as long as this.
        unsafe { pa_context_get_state(self.context()) }
    }

    pub(super) fn is_connected_or_connecting(&self) -> bool {
        (PA_CONTEXT_CONNECTING..=PA_CONTEXT_READY).contains(&self.state())
    }

    pub(super) fn describe_last_error(&self) -> String {
        // SAFETY: The context lives as long as this.
        describe_error(unsafe { pa_context_errno(self.context()) })
    }

    // The format of the device that was the default one when the connection was made.
    pub(super) fn device_sample_specification(&self) -> SampleSpecification {
        *self
            .device_sample_specification
            .get()
            .expect("the context is handed out once it is known")
    }

    // Waits for an operation whose callback signals the main loop. Operations on a stream or context that has failed are
    // refused without one. The callback is not called any more once this returns.
    pub(super) fn wait_for_operation(
        &self,
        lock: &MainLoopLock<'_>,
        operation: *mut pa_operation,
        failure: &'static str,
    ) -> ErrorOr<()> {
        let mut is_done = false;
        if let Some(operation) = NonNull::new(operation) {
            // SAFETY: The operation is referenced until the end of the block, and the main loop is locked.
            unsafe {
                while pa_operation_get_state(operation.as_ptr()) == PA_OPERATION_RUNNING
                    && self.is_connected_or_connecting()
                {
                    lock.wait();
                }
                is_done = pa_operation_get_state(operation.as_ptr()) == PA_OPERATION_DONE;
                if !is_done {
                    pa_operation_cancel(operation.as_ptr());
                }
                pa_operation_unref(operation.as_ptr());
            }
        }
        if !is_done || !self.is_connected_or_connecting() {
            ak::warnln!("{failure} with error: {}", self.describe_last_error());
            return Err(Error::from_string_literal(failure));
        }
        Ok(())
    }

    fn query_default_devices(&self, lock: &MainLoopLock<'_>) -> ErrorOr<DefaultDevices> {
        let query = Query::<DefaultDevices>::new(self);
        // SAFETY: The main loop is locked, and the query outlives the operation.
        let operation = unsafe { pa_context_get_server_info(self.context(), on_server_info, query.user_data()) };
        self.wait_for_operation(lock, operation, "Failed to query PulseAudio server information")?;
        Ok(query.result.into_inner().unwrap())
    }

    fn query_devices(
        &self,
        lock: &MainLoopLock<'_>,
        start: impl FnOnce(pa_device_info_cb_t, *mut c_void) -> *mut pa_operation,
        failure: &'static str,
    ) -> ErrorOr<Vec<PulseAudioDevice>> {
        let query = Query::<DeviceQuery>::new(self);
        let operation = start(on_device_info, query.user_data());
        self.wait_for_operation(lock, operation, failure)?;
        let result = query.result.into_inner().unwrap();
        if result.failed {
            return Err(Error::from_string_literal(failure));
        }
        Ok(result.devices)
    }

    fn query_device_sample_specification(&self, lock: &MainLoopLock<'_>) -> ErrorOr<SampleSpecification> {
        let default_specification = SampleSpecification::new(44100, ChannelMap::stereo());
        let Some(sink_name) = self.query_default_devices(lock)?.sink_name else {
            return Ok(default_specification);
        };
        let sinks = self.query_devices(
            lock,
            // SAFETY: The main loop is locked.
            |callback, user_data| unsafe {
                pa_context_get_sink_info_by_name(self.context(), sink_name.as_ptr(), callback, user_data)
            },
            "PulseAudio was unable to find the default sink by name",
        );
        let sinks = sinks.unwrap_or_else(|error| {
            ak::warnln!("{error}");
            Vec::new()
        });
        let Some(sink) = sinks.into_iter().next() else {
            return Ok(default_specification);
        };
        let Ok(channel_map) = channel_map_from_pulse_audio(&sink.channel_map) else {
            ak::warnln!("Failed to convert the PulseAudio's default sink's channel map to ChannelMap.");
            return Ok(default_specification);
        };
        Ok(SampleSpecification::new(sink.sample_rate, channel_map))
    }

    pub(super) fn list_devices(&self) -> ErrorOr<AudioDeviceList> {
        let lock = self.lock();
        let defaults = self.query_default_devices(&lock)?;
        let sources = self.query_devices(
            &lock,
            // SAFETY: The main loop is locked.
            |callback, user_data| unsafe { pa_context_get_source_info_list(self.context(), callback, user_data) },
            "Failed to query PulseAudio source list",
        )?;
        let sinks = self.query_devices(
            &lock,
            // SAFETY: The main loop is locked.
            |callback, user_data| unsafe { pa_context_get_sink_info_list(self.context(), callback, user_data) },
            "Failed to query PulseAudio sink list",
        )?;

        let describe = |devices: Vec<PulseAudioDevice>, id_prefix: &[u8], default_name: Option<CString>| {
            let describe_device = |device: PulseAudioDevice| AudioDeviceInfo {
                dom_device_id: ByteString([id_prefix, device.name.to_bytes()].concat()),
                is_default: default_name.as_ref() == Some(&device.name),
                label: ByteString(device.description.unwrap_or(device.name).into_bytes()),
                group_id: ByteString::default(),
                sample_rate_hz: device.sample_rate,
                channel_count: device.channel_count,
            };
            devices.into_iter().map(describe_device).collect()
        };
        Ok(AudioDeviceList {
            inputs: describe(sources, super::SOURCE_ID_PREFIX, defaults.source_name),
            outputs: describe(sinks, super::SINK_ID_PREFIX, defaults.sink_name),
        })
    }

    pub(super) fn watch_devices(&self, device_events: Sender<DeviceEvent>) -> ErrorOr<()> {
        let lock = self.lock();
        *self.device_events.lock().unwrap() = Some(device_events);
        let user_data = (&raw const *self).cast_mut().cast();
        // SAFETY: The main loop is locked, and the callback is removed before the context is destroyed.
        let operation = unsafe {
            pa_context_set_subscribe_callback(self.context(), Some(on_subscription_event), user_data);
            pa_context_subscribe(
                self.context(),
                PA_SUBSCRIPTION_MASK_SINK | PA_SUBSCRIPTION_MASK_SOURCE | PA_SUBSCRIPTION_MASK_SERVER,
                on_context_success,
                user_data,
            )
        };
        self.wait_for_operation(&lock, operation, "Subscribing to PulseAudio device changes failed")
    }

    // PulseAudio retains the last volume it sets for an application. We want to consistently start at 100% volume
    // instead.
    pub(super) fn reset_volume_of_sink_input(
        &self,
        lock: &MainLoopLock<'_>,
        index: u32,
        channel_count: u8,
    ) -> ErrorOr<()> {
        if index == PA_INVALID_INDEX {
            return Err(Error::from_string_literal(
                "Failed to get PulseAudio stream index while setting volume",
            ));
        }
        let volume = pa_cvolume {
            channels: channel_count,
            values: [PA_VOLUME_NORM; PA_CHANNELS_MAX],
        };
        // SAFETY: The main loop is locked, and the context outlives the operation.
        let operation = unsafe {
            pa_context_set_sink_input_volume(
                self.context(),
                index,
                &raw const volume,
                on_context_success,
                (&raw const *self).cast_mut().cast(),
            )
        };
        self.wait_for_operation(lock, operation, "Failed to set PulseAudio stream volume")
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        let _lock = self.lock();
        // SAFETY: The main loop is locked, and nothing uses the context after this.
        unsafe {
            pa_context_set_state_callback(self.context(), None, null_mut());
            pa_context_set_subscribe_callback(self.context(), None, null_mut());
            pa_context_disconnect(self.context());
            pa_context_unref(self.context());
        }
    }
}
