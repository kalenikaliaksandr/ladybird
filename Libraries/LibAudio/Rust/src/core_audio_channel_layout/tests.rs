/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;

#[cfg(target_os = "macos")]
#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioFormatGetPropertyInfo(
        property_id: u32,
        specifier_size: u32,
        specifier: *const c_void,
        property_data_size: *mut u32,
    ) -> i32;
    fn AudioFormatGetProperty(
        property_id: u32,
        specifier_size: u32,
        specifier: *const c_void,
        property_data_size: *mut u32,
        property_data: *mut c_void,
    ) -> i32;
}

#[cfg(not(target_os = "macos"))]
#[allow(non_snake_case)]
unsafe extern "C" fn AudioFormatGetPropertyInfo(_: u32, _: u32, _: *const c_void, _: *mut u32) -> i32 {
    unreachable!("only a layout with a tag of its own is looked up")
}

#[cfg(not(target_os = "macos"))]
#[allow(non_snake_case)]
unsafe extern "C" fn AudioFormatGetProperty(_: u32, _: u32, _: *const c_void, _: *mut u32, _: *mut c_void) -> i32 {
    unreachable!("only a layout with a tag of its own is looked up")
}

fn channel_map_of(layout: &[u32]) -> ChannelMap {
    // SAFETY: These are AudioToolbox's, or are never called.
    unsafe {
        core_audio_channel_layout_to_channel_map(layout, AudioFormatGetPropertyInfo, AudioFormatGetProperty).unwrap()
    }
}

fn layout_with_descriptions(labels: &[u32]) -> Vec<u32> {
    let mut layout = vec![TAG_USE_CHANNEL_DESCRIPTIONS, 0, labels.len() as u32];
    layout.extend(labels.iter().flat_map(|label| [*label, 0, 0, 0, 0]));
    layout
}

// Core Audio's layouts have room for one description, even those that don't use it.
fn layout_with_bitmap(bitmap: u32) -> [u32; 8] {
    [TAG_USE_CHANNEL_BITMAP, bitmap, 0, 0, 0, 0, 0, 0]
}

fn layout_with_tag(tag: u32) -> [u32; 8] {
    [tag, 0, 0, 0, 0, 0, 0, 0]
}

#[test]
fn layout_with_top_middle_speakers_names_every_channel() {
    assert_eq!(
        channel_map_of(&layout_with_descriptions(&[1, 2, 3, 4, 5, 6, 49, 51])),
        ChannelMap::new([
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::FrontCenter,
            Channel::LowFrequency,
            Channel::BackLeft,
            Channel::BackRight,
            Channel::TopSideLeft,
            Channel::TopSideRight,
        ])
    );
}

#[test]
fn channel_bitmap_with_top_middle_speakers_names_every_channel() {
    assert_eq!(
        channel_map_of(&layout_with_bitmap(1 << 0 | 1 << 1 | 1 << 21 | 1 << 23)),
        ChannelMap::new([
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::TopSideLeft,
            Channel::TopSideRight,
        ])
    );
}

#[test]
fn channel_bitmap_names_its_channels_in_bit_order() {
    assert_eq!(
        channel_map_of(&layout_with_bitmap(1 << 0 | 1 << 1 | 1 << 11 | 1 << 12 | 1 << 15)),
        ChannelMap::new([
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::TopCenter,
            Channel::TopFrontLeft,
            Channel::TopBackLeft,
        ])
    );
}

#[test]
fn channel_bitmap_names_bits_without_a_position_as_unknown_channels() {
    assert_eq!(
        channel_map_of(&layout_with_bitmap(1 << 0 | 1 << 1 | 1 << 27)),
        ChannelMap::new([Channel::FrontLeft, Channel::FrontRight, Channel::Unknown])
    );
}

#[cfg(target_os = "macos")]
#[test]
fn atmos_layout_names_its_top_rear_speakers() {
    const TAG_ATMOS_5_1_4: u32 = (195 << 16) | 10;
    assert_eq!(
        channel_map_of(&layout_with_tag(TAG_ATMOS_5_1_4)),
        ChannelMap::new([
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::FrontCenter,
            Channel::LowFrequency,
            Channel::BackLeft,
            Channel::BackRight,
            Channel::TopFrontLeft,
            Channel::TopFrontRight,
            Channel::TopBackLeft,
            Channel::TopBackRight,
        ])
    );
}

#[test]
fn channel_bitmap_names_its_top_rear_speakers() {
    assert_eq!(
        channel_map_of(&layout_with_bitmap(1 << 0 | 1 << 1 | 1 << 24 | 1 << 25 | 1 << 26)),
        ChannelMap::new([
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::TopBackLeft,
            Channel::TopBackCenter,
            Channel::TopBackRight,
        ])
    );
}

#[test]
fn audio_unit_7_1_layout_puts_its_side_channels_before_its_back_channels() {
    assert_eq!(
        channel_map_of(&layout_with_tag(TAG_AUDIO_UNIT_7_1)),
        ChannelMap::new([
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::FrontCenter,
            Channel::LowFrequency,
            Channel::SideLeft,
            Channel::SideRight,
            Channel::BackLeft,
            Channel::BackRight,
        ])
    );
}
