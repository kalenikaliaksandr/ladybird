/*
 * Copyright (c) 2022-2025, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::library::*;
use ak::error::{Error, ErrorOr};
use libaudio_rust::channel_map::{Channel, ChannelMap};
use std::ffi::c_int;

const CHANNEL_POSITIONS: [(Channel, c_int); 18] = [
    (Channel::FrontLeft, PA_CHANNEL_POSITION_FRONT_LEFT),
    (Channel::FrontRight, PA_CHANNEL_POSITION_FRONT_RIGHT),
    (Channel::FrontCenter, PA_CHANNEL_POSITION_FRONT_CENTER),
    (Channel::LowFrequency, PA_CHANNEL_POSITION_LFE),
    (Channel::BackLeft, PA_CHANNEL_POSITION_REAR_LEFT),
    (Channel::BackRight, PA_CHANNEL_POSITION_REAR_RIGHT),
    (Channel::FrontLeftOfCenter, PA_CHANNEL_POSITION_FRONT_LEFT_OF_CENTER),
    (Channel::FrontRightOfCenter, PA_CHANNEL_POSITION_FRONT_RIGHT_OF_CENTER),
    (Channel::BackCenter, PA_CHANNEL_POSITION_REAR_CENTER),
    (Channel::SideLeft, PA_CHANNEL_POSITION_SIDE_LEFT),
    (Channel::SideRight, PA_CHANNEL_POSITION_SIDE_RIGHT),
    (Channel::TopCenter, PA_CHANNEL_POSITION_TOP_CENTER),
    (Channel::TopFrontLeft, PA_CHANNEL_POSITION_TOP_FRONT_LEFT),
    (Channel::TopFrontCenter, PA_CHANNEL_POSITION_TOP_FRONT_CENTER),
    (Channel::TopFrontRight, PA_CHANNEL_POSITION_TOP_FRONT_RIGHT),
    (Channel::TopBackLeft, PA_CHANNEL_POSITION_TOP_REAR_LEFT),
    (Channel::TopBackCenter, PA_CHANNEL_POSITION_TOP_REAR_CENTER),
    (Channel::TopBackRight, PA_CHANNEL_POSITION_TOP_REAR_RIGHT),
];

pub(super) fn channel_map_from_pulse_audio(channel_map: &pa_channel_map) -> ErrorOr<ChannelMap> {
    let positions = &channel_map.map[..usize::from(channel_map.channels)];
    if positions.is_empty() {
        return Err(Error::from_string_literal("PulseAudio channel map had no channels"));
    }
    if positions.len() > ChannelMap::capacity() {
        return Err(Error::from_string_literal(
            "PulseAudio channel map had too many channels",
        ));
    }
    let channels: Option<Vec<Channel>> = positions
        .iter()
        .map(|position| {
            let (channel, _) = CHANNEL_POSITIONS.iter().find(|(_, candidate)| candidate == position)?;
            Some(*channel)
        })
        .collect();
    // If any channel position is one we don't enumerate (e.g. PA_CHANNEL_POSITION_AUX*, as seen on Asahi AUX0..3),
    // converting the map back to PulseAudio would produce PA_CHANNEL_POSITION_INVALID and fail.
    // Let PA do the remixing instead in those cases.
    Ok(channels.map_or(ChannelMap::stereo(), |channels| ChannelMap::from_slice(&channels)))
}

pub(super) fn channel_map_to_pulse_audio(channel_map: &ChannelMap) -> pa_channel_map {
    const { assert!(ChannelMap::capacity() <= PA_CHANNELS_MAX) };
    let mut positions = [PA_CHANNEL_POSITION_INVALID; PA_CHANNELS_MAX];
    for (index, position) in (0..channel_map.channel_count()).zip(&mut positions) {
        let channel = channel_map.channel_at(index);
        *position = CHANNEL_POSITIONS
            .iter()
            .find(|(candidate, _)| *candidate == channel)
            .map_or(PA_CHANNEL_POSITION_INVALID, |(_, position)| *position);
    }
    pa_channel_map {
        channels: channel_map.channel_count(),
        map: positions,
    }
}
