/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// What the backend uses of the AudioToolbox and CoreAudio frameworks. Only what is called is declared.

use std::ffi::c_void;
use std::mem::offset_of;

pub use libaudio_rust::core_audio_types::*;

#[repr(C)]
pub struct OpaqueAudioComponent {
    opaque: [u8; 0],
}

#[repr(C)]
pub struct OpaqueAudioUnit {
    opaque: [u8; 0],
}

pub type AudioComponentRef = *mut OpaqueAudioComponent;
pub type AudioUnitRef = *mut OpaqueAudioUnit;
pub type AudioObjectID = u32;

// From <AudioToolbox/AUComponent.h>.
pub const K_AUDIO_UNIT_TYPE_OUTPUT: u32 = four_character_code(b"auou");
pub const K_AUDIO_UNIT_SUB_TYPE_DEFAULT_OUTPUT: u32 = four_character_code(b"def ");
pub const K_AUDIO_UNIT_SUB_TYPE_HAL_OUTPUT: u32 = four_character_code(b"ahal");
pub const K_AUDIO_UNIT_MANUFACTURER_APPLE: u32 = four_character_code(b"appl");

// From <AudioToolbox/AudioUnitProperties.h>.
pub const K_AUDIO_UNIT_SCOPE_GLOBAL: u32 = 0;
pub const K_AUDIO_UNIT_SCOPE_INPUT: u32 = 1;
pub const K_AUDIO_UNIT_SCOPE_OUTPUT: u32 = 2;
pub const K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT: u32 = 8;
pub const K_AUDIO_UNIT_PROPERTY_LATENCY: u32 = 12;
pub const K_AUDIO_UNIT_PROPERTY_MAXIMUM_FRAMES_PER_SLICE: u32 = 14;
pub const K_AUDIO_UNIT_PROPERTY_AUDIO_CHANNEL_LAYOUT: u32 = 19;
pub const K_AUDIO_UNIT_PROPERTY_SET_RENDER_CALLBACK: u32 = 23;
pub const K_AUDIO_OUTPUT_UNIT_PROPERTY_CURRENT_DEVICE: u32 = 2000;
pub const K_AUDIO_OUTPUT_UNIT_PROPERTY_ENABLE_IO: u32 = 2003;
pub const K_AUDIO_OUTPUT_UNIT_PROPERTY_SET_INPUT_CALLBACK: u32 = 2005;

// From <CoreAudioTypes/CoreAudioBaseTypes.h>.
pub const K_AUDIO_TIME_STAMP_HOST_TIME_VALID: u32 = 1 << 1;

// From <CoreAudio/AudioHardware.h> and <CoreAudio/AudioHardwareBase.h>.
pub const K_AUDIO_OBJECT_UNKNOWN: AudioObjectID = 0;
pub const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
pub const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = four_character_code(b"glob");
pub const K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT: u32 = four_character_code(b"inpt");
pub const K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT: u32 = four_character_code(b"outp");
pub const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
pub const K_AUDIO_OBJECT_PROPERTY_NAME: u32 = four_character_code(b"lnam");
pub const K_AUDIO_HARDWARE_PROPERTY_DEVICES: u32 = four_character_code(b"dev#");
pub const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE: u32 = four_character_code(b"dIn ");
pub const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: u32 = four_character_code(b"dOut");
pub const K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_UID_TO_DEVICE: u32 = four_character_code(b"uidd");
pub const K_AUDIO_DEVICE_PROPERTY_DEVICE_UID: u32 = four_character_code(b"uid ");
pub const K_AUDIO_DEVICE_PROPERTY_LATENCY: u32 = four_character_code(b"ltnc");
pub const K_AUDIO_DEVICE_PROPERTY_STREAMS: u32 = four_character_code(b"stm#");
pub const K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE: u32 = four_character_code(b"nsrt");
pub const K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION: u32 = four_character_code(b"slay");
pub const K_AUDIO_STREAM_PROPERTY_LATENCY: u32 = K_AUDIO_DEVICE_PROPERTY_LATENCY;

#[repr(C)]
pub struct AudioComponentDescription {
    pub component_type: u32,
    pub component_sub_type: u32,
    pub component_manufacturer: u32,
    pub component_flags: u32,
    pub component_flags_mask: u32,
}

#[repr(C)]
pub struct AudioTimeStamp {
    pub sample_time: f64,
    pub host_time: u64,
    pub rate_scalar: f64,
    pub word_clock_time: u64,
    pub smpte_time: [u32; 6],
    pub flags: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioObjectPropertyAddress {
    pub selector: u32,
    pub scope: u32,
    pub element: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AURenderCallbackStruct {
    pub input_proc: AURenderCallback,
    pub input_proc_ref_con: *mut c_void,
}

const _: () = assert!(size_of::<AudioTimeStamp>() == 64);
const _: () = assert!(offset_of!(AudioTimeStamp, flags) == 56);

pub type AURenderCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    action_flags: *mut u32,
    time_stamp: *const AudioTimeStamp,
    element: u32,
    frame_count: u32,
    buffers: *mut AudioBufferList,
) -> OSStatus;

pub type AudioObjectPropertyListenerProc = unsafe extern "C" fn(
    object: AudioObjectID,
    address_count: u32,
    addresses: *const AudioObjectPropertyAddress,
    client_data: *mut c_void,
) -> OSStatus;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    pub fn AudioComponentFindNext(
        component: AudioComponentRef,
        description: *const AudioComponentDescription,
    ) -> AudioComponentRef;
    pub fn AudioComponentInstanceNew(component: AudioComponentRef, instance: *mut AudioUnitRef) -> OSStatus;
    pub fn AudioComponentInstanceDispose(instance: AudioUnitRef) -> OSStatus;

    pub fn AudioUnitInitialize(unit: AudioUnitRef) -> OSStatus;
    pub fn AudioUnitUninitialize(unit: AudioUnitRef) -> OSStatus;
    pub fn AudioUnitGetPropertyInfo(
        unit: AudioUnitRef,
        property: u32,
        scope: u32,
        element: u32,
        data_size: *mut u32,
        writable: *mut u8,
    ) -> OSStatus;
    pub fn AudioUnitGetProperty(
        unit: AudioUnitRef,
        property: u32,
        scope: u32,
        element: u32,
        data: *mut c_void,
        data_size: *mut u32,
    ) -> OSStatus;
    pub fn AudioUnitSetProperty(
        unit: AudioUnitRef,
        property: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        data_size: u32,
    ) -> OSStatus;
    pub fn AudioUnitRender(
        unit: AudioUnitRef,
        action_flags: *mut u32,
        time_stamp: *const AudioTimeStamp,
        element: u32,
        frame_count: u32,
        buffers: *mut AudioBufferList,
    ) -> OSStatus;
    pub fn AudioOutputUnitStart(unit: AudioUnitRef) -> OSStatus;
    pub fn AudioOutputUnitStop(unit: AudioUnitRef) -> OSStatus;

    pub fn AudioConverterNew(
        source_format: *const AudioStreamBasicDescription,
        destination_format: *const AudioStreamBasicDescription,
        audio_converter: *mut AudioConverterRef,
    ) -> OSStatus;
    pub fn AudioConverterDispose(audio_converter: AudioConverterRef) -> OSStatus;
    pub fn AudioConverterFillComplexBuffer(
        audio_converter: AudioConverterRef,
        input_data_proc: AudioConverterComplexInputDataProc,
        input_data_proc_user_data: *mut c_void,
        output_data_packet_size: *mut u32,
        output_data: *mut AudioBufferList,
        packet_description: *mut AudioStreamPacketDescription,
    ) -> OSStatus;

    pub fn AudioFormatGetPropertyInfo(
        property_id: u32,
        specifier_size: u32,
        specifier: *const c_void,
        property_data_size: *mut u32,
    ) -> OSStatus;
    pub fn AudioFormatGetProperty(
        property_id: u32,
        specifier_size: u32,
        specifier: *const c_void,
        property_data_size: *mut u32,
        property_data: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    pub fn AudioObjectGetPropertyDataSize(
        object: AudioObjectID,
        address: *const AudioObjectPropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        data_size: *mut u32,
    ) -> OSStatus;
    pub fn AudioObjectGetPropertyData(
        object: AudioObjectID,
        address: *const AudioObjectPropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        data_size: *mut u32,
        data: *mut c_void,
    ) -> OSStatus;
    pub fn AudioObjectAddPropertyListener(
        object: AudioObjectID,
        address: *const AudioObjectPropertyAddress,
        listener: AudioObjectPropertyListenerProc,
        client_data: *mut c_void,
    ) -> OSStatus;
}
