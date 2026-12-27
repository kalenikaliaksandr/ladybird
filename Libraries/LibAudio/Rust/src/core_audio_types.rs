/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The types of <CoreAudioTypes/CoreAudioBaseTypes.h> and <AudioToolbox/AudioConverter.h> that more than one crate hands to
// Core Audio. Each crate declares the functions that it calls, and so links their frameworks, itself.

pub use libcore_rust::io_surface::four_character_code;
use std::ffi::c_void;
use std::mem::offset_of;

pub type OSStatus = i32;
pub type AudioFormatID = u32;
pub type AudioFormatFlags = u32;

#[repr(C)]
pub struct OpaqueAudioConverter {
    opaque: [u8; 0],
}

pub type AudioConverterRef = *mut OpaqueAudioConverter;

pub const NO_ERR: OSStatus = 0;

pub const K_AUDIO_FORMAT_LINEAR_PCM: AudioFormatID = four_character_code(b"lpcm");
pub const K_AUDIO_FORMAT_FLAG_IS_FLOAT: AudioFormatFlags = 1 << 0;
pub const K_AUDIO_FORMAT_FLAG_IS_PACKED: AudioFormatFlags = 1 << 3;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioStreamBasicDescription {
    pub sample_rate: f64,
    pub format_id: AudioFormatID,
    pub format_flags: AudioFormatFlags,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioStreamPacketDescription {
    pub start_offset: i64,
    pub variable_frames_in_packet: u32,
    pub data_byte_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AudioBuffer {
    pub number_channels: u32,
    pub data_byte_size: u32,
    pub data: *mut c_void,
}

impl Default for AudioBuffer {
    fn default() -> Self {
        Self {
            number_channels: 0,
            data_byte_size: 0,
            data: std::ptr::null_mut(),
        }
    }
}

// Ends in a single-element array that callers are expected to allocate past.
#[repr(C)]
pub struct AudioBufferList {
    pub number_buffers: u32,
    pub buffers: [AudioBuffer; 1],
}

const _: () = assert!(size_of::<AudioStreamBasicDescription>() == 40);
const _: () = assert!(size_of::<AudioStreamPacketDescription>() == 16);
const _: () = assert!(size_of::<AudioBuffer>() == 16);
const _: () = assert!(offset_of!(AudioBufferList, buffers) == 8);

pub type AudioConverterComplexInputDataProc = unsafe extern "C" fn(
    audio_converter: AudioConverterRef,
    number_data_packets: *mut u32,
    data: *mut AudioBufferList,
    data_packet_description: *mut *mut AudioStreamPacketDescription,
    user_data: *mut c_void,
) -> OSStatus;
