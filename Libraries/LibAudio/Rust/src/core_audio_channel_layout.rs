/*
 * Copyright (c) 2025-2026, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::channel_map::{Channel, ChannelMap, WAVE_SPEAKERS};
use ak::error::{Error, ErrorOr};
use std::ffi::c_void;

// `AudioFormatGetPropertyInfo()` and `AudioFormatGetProperty()` of <AudioToolbox/AudioFormat.h>. The caller passes them,
// so that only the crates that convert layouts have to link the framework.
pub type AudioFormatGetPropertyInfoFunction = unsafe extern "C" fn(
    property_id: u32,
    specifier_size: u32,
    specifier: *const c_void,
    property_data_size: *mut u32,
) -> i32;
pub type AudioFormatGetPropertyFunction = unsafe extern "C" fn(
    property_id: u32,
    specifier_size: u32,
    specifier: *const c_void,
    property_data_size: *mut u32,
    property_data: *mut c_void,
) -> i32;

const AUDIO_FORMAT_PROPERTY_CHANNEL_LAYOUT_FOR_TAG: u32 = u32::from_be_bytes(*b"cmpl");

// The channel layout tags of <CoreAudioTypes/CoreAudioBaseTypes.h>.
const TAG_USE_CHANNEL_DESCRIPTIONS: u32 = 0;
const TAG_USE_CHANNEL_BITMAP: u32 = 1 << 16;
pub const TAG_MONO: u32 = (100 << 16) | 1;
pub const TAG_STEREO: u32 = (101 << 16) | 2;
const TAG_STEREO_HEADPHONES: u32 = (102 << 16) | 2;
const TAG_QUADRAPHONIC: u32 = (108 << 16) | 4;
const TAG_AUDIO_UNIT_5_1: u32 = (121 << 16) | 6;
const TAG_AUDIO_UNIT_7_1: u32 = (128 << 16) | 8;

// The words of an AudioChannelLayout: its tag, its bitmap, the number of its descriptions, and the descriptions, each of
// which is its label, its flags and three coordinates.
pub const WORDS_BEFORE_DESCRIPTIONS: usize = 3;
const WORDS_PER_DESCRIPTION: usize = 5;

fn channel_of_label(label: u32) -> Channel {
    match label {
        // The labels from 1 on are the speakers of the channel mask of a WAVEFORMATEXTENSIBLE.
        1..=18 => WAVE_SPEAKERS[(label as usize).wrapping_sub(1)],
        49 => Channel::TopSideLeft,
        51 => Channel::TopSideRight,
        52 => Channel::TopBackLeft,
        53 => Channel::TopBackCenter,
        54 => Channel::TopBackRight,
        _ => Channel::Unknown,
    }
}

fn channel_of_bitmap_bit(bit_index: u32) -> Channel {
    match bit_index {
        0..=17 => channel_of_label(bit_index.wrapping_add(1)),
        21..=26 => channel_of_label(bit_index.wrapping_add(28)),
        _ => Channel::Unknown,
    }
}

fn channel_map_of_descriptions(layout: &[u32]) -> ErrorOr<ChannelMap> {
    let description_count = layout[2] as usize;
    assert!(description_count > 0);
    if description_count > ChannelMap::capacity() {
        return Err(Error::from_string_literal("Channel layout had too many channels"));
    }
    let channels: Vec<Channel> = layout[WORDS_BEFORE_DESCRIPTIONS..]
        .as_chunks::<WORDS_PER_DESCRIPTION>()
        .0
        .iter()
        .take(description_count)
        .map(|description| channel_of_label(description[0]))
        .collect();
    assert!(channels.len() == description_count);
    Ok(ChannelMap::from_slice(&channels))
}

// Reads the speaker positions of an AudioChannelLayout, in the order its channels are interleaved. The layout is as many
// words as Core Audio wrote.
//
// SAFETY: The functions must be those of AudioToolbox.
#[allow(clippy::missing_safety_doc)]
pub unsafe fn core_audio_channel_layout_to_channel_map(
    layout: &[u32],
    get_property_info: AudioFormatGetPropertyInfoFunction,
    get_property: AudioFormatGetPropertyFunction,
) -> ErrorOr<ChannelMap> {
    let tag = layout[0];
    match tag {
        TAG_MONO => Ok(ChannelMap::mono()),
        TAG_STEREO | TAG_STEREO_HEADPHONES => Ok(ChannelMap::stereo()),
        TAG_QUADRAPHONIC => Ok(ChannelMap::quadrophonic()),
        TAG_AUDIO_UNIT_5_1 => Ok(ChannelMap::surround_5_1()),
        // This tag puts its side surround channels before its rear surround channels.
        TAG_AUDIO_UNIT_7_1 => Ok(ChannelMap::new([
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::FrontCenter,
            Channel::LowFrequency,
            Channel::SideLeft,
            Channel::SideRight,
            Channel::BackLeft,
            Channel::BackRight,
        ])),
        TAG_USE_CHANNEL_BITMAP => {
            // The channels come in the order of their bits.
            let bitmap = layout[1];
            if bitmap.count_ones() as usize > ChannelMap::capacity() {
                return Err(Error::from_string_literal(
                    "Device channel layout had too many channels",
                ));
            }
            let channels: Vec<Channel> = (0..u32::BITS)
                .filter(|bit_index| bitmap & (1 << bit_index) != 0)
                .map(channel_of_bitmap_bit)
                .collect();
            Ok(ChannelMap::from_slice(&channels))
        }
        TAG_USE_CHANNEL_DESCRIPTIONS => channel_map_of_descriptions(layout),
        _ => {
            // SAFETY: The caller says that these are AudioToolbox's.
            let layout = unsafe { layout_of_tag(tag, get_property_info, get_property) }?;
            channel_map_of_descriptions(&layout)
        }
    }
}

// SAFETY: The functions must be those of AudioToolbox.
unsafe fn layout_of_tag(
    tag: u32,
    get_property_info: AudioFormatGetPropertyInfoFunction,
    get_property: AudioFormatGetPropertyFunction,
) -> ErrorOr<Vec<u32>> {
    let mut size = 0;
    // SAFETY: The specifier of this property is a tag, and the size is written on success.
    let status = unsafe {
        get_property_info(
            AUDIO_FORMAT_PROPERTY_CHANNEL_LAYOUT_FOR_TAG,
            size_of::<u32>() as u32,
            (&raw const tag).cast(),
            &raw mut size,
        )
    };
    if status != 0 {
        return Err(Error::from_errno(status));
    }
    let mut layout = vec![0u32; (size as usize).div_ceil(size_of::<u32>())];
    // SAFETY: As above, and the storage has room for the size that it is said to have, in words as the layout is.
    let status = unsafe {
        get_property(
            AUDIO_FORMAT_PROPERTY_CHANNEL_LAYOUT_FOR_TAG,
            size_of::<u32>() as u32,
            (&raw const tag).cast(),
            &raw mut size,
            layout.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return Err(Error::from_errno(status));
    }
    layout.truncate((size as usize).div_ceil(size_of::<u32>()));
    Ok(layout)
}

#[cfg(test)]
mod tests;
