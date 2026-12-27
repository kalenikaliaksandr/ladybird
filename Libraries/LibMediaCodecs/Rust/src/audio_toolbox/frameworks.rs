/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The C functions and constants of AudioToolbox that the decoder calls. Only what is called is declared.

use std::ffi::c_void;

pub use libaudio_rust::core_audio_types::*;

pub type AudioFormatPropertyID = u32;
pub type AudioConverterPropertyID = u32;

pub const K_AUDIO_FORMAT_MPEG4_AAC: AudioFormatID = four_character_code(b"aac ");
pub const K_AUDIO_FORMAT_MPEG4_AAC_HE: AudioFormatID = four_character_code(b"aach");
pub const K_AUDIO_FORMAT_MPEG4_AAC_LD: AudioFormatID = four_character_code(b"aacl");
pub const K_AUDIO_FORMAT_MPEG4_AAC_ELD: AudioFormatID = four_character_code(b"aace");
pub const K_AUDIO_FORMAT_MPEG4_AAC_HE_V2: AudioFormatID = four_character_code(b"aacp");

pub const K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: AudioFormatFlags = 1 << 5;
pub const K_AUDIO_FORMAT_FLAGS_NATIVE_FLOAT_PACKED: AudioFormatFlags =
    K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED;

pub const K_AUDIO_FORMAT_PROPERTY_FORMAT_INFO: AudioFormatPropertyID = four_character_code(b"fmti");
pub const K_AUDIO_FORMAT_PROPERTY_FORMAT_LIST: AudioFormatPropertyID = four_character_code(b"flst");
pub const K_AUDIO_FORMAT_PROPERTY_DECODERS: AudioFormatPropertyID = four_character_code(b"avde");

pub const K_AUDIO_CONVERTER_DECOMPRESSION_MAGIC_COOKIE: AudioConverterPropertyID = four_character_code(b"dmgc");
pub const K_AUDIO_CONVERTER_OUTPUT_CHANNEL_LAYOUT: AudioConverterPropertyID = four_character_code(b"ocl ");
pub const K_AUDIO_CONVERTER_CURRENT_OUTPUT_STREAM_DESCRIPTION: AudioConverterPropertyID = four_character_code(b"acod");
pub const K_AUDIO_CONVERTER_CURRENT_INPUT_STREAM_DESCRIPTION: AudioConverterPropertyID = four_character_code(b"acid");

#[repr(C)]
pub struct AudioFormatInfo {
    pub asbd: AudioStreamBasicDescription,
    pub magic_cookie: *const c_void,
    pub magic_cookie_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioFormatListItem {
    pub asbd: AudioStreamBasicDescription,
    pub channel_layout_tag: u32,
}

const _: () = assert!(size_of::<AudioFormatInfo>() == 56);
const _: () = assert!(size_of::<AudioFormatListItem>() == 48);

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    pub fn AudioConverterNew(
        source_format: *const AudioStreamBasicDescription,
        destination_format: *const AudioStreamBasicDescription,
        audio_converter: *mut AudioConverterRef,
    ) -> OSStatus;
    pub fn AudioConverterDispose(audio_converter: AudioConverterRef) -> OSStatus;
    pub fn AudioConverterReset(audio_converter: AudioConverterRef) -> OSStatus;
    pub fn AudioConverterGetPropertyInfo(
        audio_converter: AudioConverterRef,
        property_id: AudioConverterPropertyID,
        size: *mut u32,
        writable: *mut u8,
    ) -> OSStatus;
    pub fn AudioConverterGetProperty(
        audio_converter: AudioConverterRef,
        property_id: AudioConverterPropertyID,
        property_data_size: *mut u32,
        property_data: *mut c_void,
    ) -> OSStatus;
    pub fn AudioConverterSetProperty(
        audio_converter: AudioConverterRef,
        property_id: AudioConverterPropertyID,
        property_data_size: u32,
        property_data: *const c_void,
    ) -> OSStatus;
    pub fn AudioConverterFillComplexBuffer(
        audio_converter: AudioConverterRef,
        input_data_proc: AudioConverterComplexInputDataProc,
        input_data_proc_user_data: *mut c_void,
        output_data_packet_size: *mut u32,
        output_data: *mut AudioBufferList,
        packet_description: *mut AudioStreamPacketDescription,
    ) -> OSStatus;

    pub fn AudioFormatGetPropertyInfo(
        property_id: AudioFormatPropertyID,
        specifier_size: u32,
        specifier: *const c_void,
        property_data_size: *mut u32,
    ) -> OSStatus;
    pub fn AudioFormatGetProperty(
        property_id: AudioFormatPropertyID,
        specifier_size: u32,
        specifier: *const c_void,
        property_data_size: *mut u32,
        property_data: *mut c_void,
    ) -> OSStatus;
}
