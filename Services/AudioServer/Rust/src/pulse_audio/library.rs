/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// What the backend uses of libpulse, laid out and named as its headers have it.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_int, c_void};
use std::mem::offset_of;

macro_rules! opaque_types {
    ($($name:ident),* $(,)?) => {
        $(
            #[repr(C)]
            pub struct $name {
                _private: [u8; 0],
            }
        )*
    };
}

opaque_types!(
    pa_threaded_mainloop,
    pa_mainloop_api,
    pa_context,
    pa_operation,
    pa_stream,
);

pub const PA_CONTEXT_CONNECTING: c_int = 1;
pub const PA_CONTEXT_READY: c_int = 4;
pub const PA_STREAM_CREATING: c_int = 1;
pub const PA_STREAM_READY: c_int = 2;
pub const PA_OPERATION_RUNNING: c_int = 0;
pub const PA_OPERATION_DONE: c_int = 1;

pub const PA_STREAM_START_CORKED: c_int = 0x1;
pub const PA_STREAM_INTERPOLATE_TIMING: c_int = 0x2;
pub const PA_STREAM_AUTO_TIMING_UPDATE: c_int = 0x8;
pub const PA_STREAM_ADJUST_LATENCY: c_int = 0x2000;
pub const PA_STREAM_RELATIVE_VOLUME: c_int = 0x40000;

pub const PA_SEEK_RELATIVE: c_int = 0;
pub const PA_INVALID_INDEX: u32 = u32::MAX;
pub const PA_VOLUME_NORM: u32 = 0x10000;

pub const PA_SUBSCRIPTION_MASK_SINK: c_int = 0x1;
pub const PA_SUBSCRIPTION_MASK_SOURCE: c_int = 0x2;
pub const PA_SUBSCRIPTION_MASK_SERVER: c_int = 0x80;
pub const PA_SUBSCRIPTION_EVENT_FACILITY_MASK: c_int = 0xf;
pub const PA_SUBSCRIPTION_EVENT_SERVER: c_int = 0x7;
pub const PA_SUBSCRIPTION_EVENT_TYPE_MASK: c_int = 0x30;
pub const PA_SUBSCRIPTION_EVENT_CHANGE: c_int = 0x10;

pub const PA_SAMPLE_FLOAT32LE: c_int = 5;
pub const PA_CHANNELS_MAX: usize = 32;

pub const PA_CHANNEL_POSITION_INVALID: c_int = -1;
pub const PA_CHANNEL_POSITION_FRONT_LEFT: c_int = 1;
pub const PA_CHANNEL_POSITION_FRONT_RIGHT: c_int = 2;
pub const PA_CHANNEL_POSITION_FRONT_CENTER: c_int = 3;
pub const PA_CHANNEL_POSITION_REAR_CENTER: c_int = 4;
pub const PA_CHANNEL_POSITION_REAR_LEFT: c_int = 5;
pub const PA_CHANNEL_POSITION_REAR_RIGHT: c_int = 6;
pub const PA_CHANNEL_POSITION_LFE: c_int = 7;
pub const PA_CHANNEL_POSITION_FRONT_LEFT_OF_CENTER: c_int = 8;
pub const PA_CHANNEL_POSITION_FRONT_RIGHT_OF_CENTER: c_int = 9;
pub const PA_CHANNEL_POSITION_SIDE_LEFT: c_int = 10;
pub const PA_CHANNEL_POSITION_SIDE_RIGHT: c_int = 11;
pub const PA_CHANNEL_POSITION_TOP_CENTER: c_int = 44;
pub const PA_CHANNEL_POSITION_TOP_FRONT_LEFT: c_int = 45;
pub const PA_CHANNEL_POSITION_TOP_FRONT_RIGHT: c_int = 46;
pub const PA_CHANNEL_POSITION_TOP_FRONT_CENTER: c_int = 47;
pub const PA_CHANNEL_POSITION_TOP_REAR_LEFT: c_int = 48;
pub const PA_CHANNEL_POSITION_TOP_REAR_RIGHT: c_int = 49;
pub const PA_CHANNEL_POSITION_TOP_REAR_CENTER: c_int = 50;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct pa_sample_spec {
    pub format: c_int,
    pub rate: u32,
    pub channels: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct pa_channel_map {
    pub channels: u8,
    pub map: [c_int; PA_CHANNELS_MAX],
}

#[repr(C)]
pub struct pa_cvolume {
    pub channels: u8,
    pub values: [u32; PA_CHANNELS_MAX],
}

#[repr(C)]
pub struct pa_buffer_attr {
    pub maxlength: u32,
    pub tlength: u32,
    pub prebuf: u32,
    pub minreq: u32,
    pub fragsize: u32,
}

#[repr(C)]
pub struct pa_server_info {
    pub user_name: *const c_char,
    pub host_name: *const c_char,
    pub server_version: *const c_char,
    pub server_name: *const c_char,
    pub sample_spec: pa_sample_spec,
    pub default_sink_name: *const c_char,
    pub default_source_name: *const c_char,
}

// The fields that a pa_sink_info and a pa_source_info both start with.
#[repr(C)]
pub struct pa_device_info {
    pub name: *const c_char,
    pub index: u32,
    pub description: *const c_char,
    pub sample_spec: pa_sample_spec,
    pub channel_map: pa_channel_map,
}

const _: () = assert!(size_of::<pa_sample_spec>() == 12);
const _: () = assert!(size_of::<pa_channel_map>() == 132);
const _: () = assert!(size_of::<pa_cvolume>() == 132);
const _: () = assert!(size_of::<pa_buffer_attr>() == 20);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(offset_of!(pa_server_info, default_source_name) == 56);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(offset_of!(pa_device_info, channel_map) == 36);

pub type pa_context_notify_cb_t = unsafe extern "C" fn(*mut pa_context, *mut c_void);
pub type pa_context_success_cb_t = unsafe extern "C" fn(*mut pa_context, c_int, *mut c_void);
pub type pa_context_subscribe_cb_t = unsafe extern "C" fn(*mut pa_context, c_int, u32, *mut c_void);
pub type pa_server_info_cb_t = unsafe extern "C" fn(*mut pa_context, *const pa_server_info, *mut c_void);
pub type pa_device_info_cb_t = unsafe extern "C" fn(*mut pa_context, *const pa_device_info, c_int, *mut c_void);
pub type pa_stream_notify_cb_t = unsafe extern "C" fn(*mut pa_stream, *mut c_void);
pub type pa_stream_request_cb_t = unsafe extern "C" fn(*mut pa_stream, usize, *mut c_void);
pub type pa_stream_success_cb_t = unsafe extern "C" fn(*mut pa_stream, c_int, *mut c_void);

#[link(name = "pulse")]
unsafe extern "C" {
    pub fn pa_strerror(error: c_int) -> *const c_char;

    pub fn pa_threaded_mainloop_new() -> *mut pa_threaded_mainloop;
    pub fn pa_threaded_mainloop_free(main_loop: *mut pa_threaded_mainloop);
    pub fn pa_threaded_mainloop_start(main_loop: *mut pa_threaded_mainloop) -> c_int;
    pub fn pa_threaded_mainloop_stop(main_loop: *mut pa_threaded_mainloop);
    pub fn pa_threaded_mainloop_lock(main_loop: *mut pa_threaded_mainloop);
    pub fn pa_threaded_mainloop_unlock(main_loop: *mut pa_threaded_mainloop);
    pub fn pa_threaded_mainloop_wait(main_loop: *mut pa_threaded_mainloop);
    pub fn pa_threaded_mainloop_signal(main_loop: *mut pa_threaded_mainloop, wait_for_accept: c_int);
    pub fn pa_threaded_mainloop_get_api(main_loop: *mut pa_threaded_mainloop) -> *mut pa_mainloop_api;

    pub fn pa_context_new(api: *mut pa_mainloop_api, name: *const c_char) -> *mut pa_context;
    pub fn pa_context_unref(context: *mut pa_context);
    pub fn pa_context_errno(context: *mut pa_context) -> c_int;
    pub fn pa_context_get_state(context: *const pa_context) -> c_int;
    pub fn pa_context_set_state_callback(
        context: *mut pa_context,
        callback: Option<pa_context_notify_cb_t>,
        user_data: *mut c_void,
    );
    pub fn pa_context_connect(
        context: *mut pa_context,
        server: *const c_char,
        flags: c_int,
        spawn_api: *const c_void,
    ) -> c_int;
    pub fn pa_context_disconnect(context: *mut pa_context);
    pub fn pa_context_get_server_info(
        context: *mut pa_context,
        callback: pa_server_info_cb_t,
        user_data: *mut c_void,
    ) -> *mut pa_operation;
    pub fn pa_context_get_sink_info_by_name(
        context: *mut pa_context,
        name: *const c_char,
        callback: pa_device_info_cb_t,
        user_data: *mut c_void,
    ) -> *mut pa_operation;
    pub fn pa_context_get_sink_info_list(
        context: *mut pa_context,
        callback: pa_device_info_cb_t,
        user_data: *mut c_void,
    ) -> *mut pa_operation;
    pub fn pa_context_get_source_info_list(
        context: *mut pa_context,
        callback: pa_device_info_cb_t,
        user_data: *mut c_void,
    ) -> *mut pa_operation;
    pub fn pa_context_set_subscribe_callback(
        context: *mut pa_context,
        callback: Option<pa_context_subscribe_cb_t>,
        user_data: *mut c_void,
    );
    pub fn pa_context_subscribe(
        context: *mut pa_context,
        mask: c_int,
        callback: pa_context_success_cb_t,
        user_data: *mut c_void,
    ) -> *mut pa_operation;
    pub fn pa_context_set_sink_input_volume(
        context: *mut pa_context,
        index: u32,
        volume: *const pa_cvolume,
        callback: pa_context_success_cb_t,
        user_data: *mut c_void,
    ) -> *mut pa_operation;

    pub fn pa_operation_get_state(operation: *const pa_operation) -> c_int;
    pub fn pa_operation_cancel(operation: *mut pa_operation);
    pub fn pa_operation_unref(operation: *mut pa_operation);

    pub fn pa_sample_spec_valid(specification: *const pa_sample_spec) -> c_int;
    pub fn pa_channel_map_valid(channel_map: *const pa_channel_map) -> c_int;

    pub fn pa_stream_new(
        context: *mut pa_context,
        name: *const c_char,
        specification: *const pa_sample_spec,
        channel_map: *const pa_channel_map,
    ) -> *mut pa_stream;
    pub fn pa_stream_unref(stream: *mut pa_stream);
    pub fn pa_stream_get_state(stream: *const pa_stream) -> c_int;
    pub fn pa_stream_get_index(stream: *const pa_stream) -> u32;
    pub fn pa_stream_is_corked(stream: *const pa_stream) -> c_int;
    pub fn pa_stream_set_state_callback(
        stream: *mut pa_stream,
        callback: Option<pa_stream_notify_cb_t>,
        user_data: *mut c_void,
    );
    pub fn pa_stream_set_started_callback(
        stream: *mut pa_stream,
        callback: Option<pa_stream_notify_cb_t>,
        user_data: *mut c_void,
    );
    pub fn pa_stream_set_write_callback(
        stream: *mut pa_stream,
        callback: Option<pa_stream_request_cb_t>,
        user_data: *mut c_void,
    );
    pub fn pa_stream_set_read_callback(
        stream: *mut pa_stream,
        callback: Option<pa_stream_request_cb_t>,
        user_data: *mut c_void,
    );
    pub fn pa_stream_connect_playback(
        stream: *mut pa_stream,
        device: *const c_char,
        buffer_attributes: *const pa_buffer_attr,
        flags: c_int,
        volume: *const pa_cvolume,
        sync_stream: *mut pa_stream,
    ) -> c_int;
    pub fn pa_stream_connect_record(
        stream: *mut pa_stream,
        device: *const c_char,
        buffer_attributes: *const pa_buffer_attr,
        flags: c_int,
    ) -> c_int;
    pub fn pa_stream_disconnect(stream: *mut pa_stream) -> c_int;
    pub fn pa_stream_begin_write(stream: *mut pa_stream, data: *mut *mut c_void, byte_count: *mut usize) -> c_int;
    pub fn pa_stream_write(
        stream: *mut pa_stream,
        data: *const c_void,
        byte_count: usize,
        free_callback: Option<unsafe extern "C" fn(*mut c_void)>,
        offset: i64,
        seek: c_int,
    ) -> c_int;
    pub fn pa_stream_writable_size(stream: *const pa_stream) -> usize;
    pub fn pa_stream_peek(stream: *mut pa_stream, data: *mut *const c_void, byte_count: *mut usize) -> c_int;
    pub fn pa_stream_drop(stream: *mut pa_stream) -> c_int;
    pub fn pa_stream_readable_size(stream: *const pa_stream) -> usize;
    pub fn pa_stream_get_latency(stream: *mut pa_stream, latency: *mut u64, is_negative: *mut c_int) -> c_int;
    pub fn pa_stream_cork(
        stream: *mut pa_stream,
        corked: c_int,
        callback: pa_stream_success_cb_t,
        user_data: *mut c_void,
    ) -> *mut pa_operation;
    pub fn pa_stream_drain(
        stream: *mut pa_stream,
        callback: pa_stream_success_cb_t,
        user_data: *mut c_void,
    ) -> *mut pa_operation;
}
