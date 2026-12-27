/*
 * Copyright (c) 2023, Andrew Kaster <akaster@serenityos.org>
 * Copyright (c) 2023-2025, Tim Flynn <trflynn89@ladybird.org>
 * Copyright (c) 2025, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::audio_object::PropertyValue;
use super::frameworks::*;
use ak::error::{Error, ErrorOr};
use ak::time::MonotonicTime;
use libcore_rust::host_time::monotonic_time_of_host_time;
use std::ptr::null_mut;

pub(super) fn check(status: OSStatus, failure: &'static str) -> ErrorOr<()> {
    if status == NO_ERR {
        return Ok(());
    }
    ak::warnln!("{failure} with status {status}");
    Err(Error::from_string_literal(failure))
}

// An output unit of the system, which stops when it is dropped. Its callbacks are over by then.
pub(super) struct AudioUnit(AudioUnitRef);

// SAFETY: Any thread may use an audio unit, and its owners see to it that it is not started and stopped at once.
unsafe impl Send for AudioUnit {}
// SAFETY: As above.
unsafe impl Sync for AudioUnit {}

impl AudioUnit {
    pub(super) fn create(sub_type: u32) -> ErrorOr<Self> {
        let description = AudioComponentDescription {
            component_type: K_AUDIO_UNIT_TYPE_OUTPUT,
            component_sub_type: sub_type,
            component_manufacturer: K_AUDIO_UNIT_MANUFACTURER_APPLE,
            component_flags: 0,
            component_flags_mask: 0,
        };
        // SAFETY: The function only reads the description.
        let component = unsafe { AudioComponentFindNext(null_mut(), &raw const description) };
        if component.is_null() {
            return Err(Error::from_string_literal("Unable to find the audio output component"));
        }
        let mut unit = null_mut();
        // SAFETY: The component is the system's, and the new instance is this one's to dispose of.
        check(
            unsafe { AudioComponentInstanceNew(component, &raw mut unit) },
            "Creating an audio unit failed",
        )?;
        Ok(Self(unit))
    }

    pub(super) fn as_ptr(&self) -> AudioUnitRef {
        self.0
    }

    pub(super) fn property<T: PropertyValue>(&self, property: u32, scope: u32, element: u32) -> ErrorOr<T> {
        let mut value = T::default();
        let mut size = size_of::<T>() as u32;
        // SAFETY: At most the size of the value is written to it.
        let status =
            unsafe { AudioUnitGetProperty(self.0, property, scope, element, (&raw mut value).cast(), &raw mut size) };
        check(status, "Getting a property of an audio unit failed")?;
        Ok(value)
    }

    // The property must take a value of the type.
    pub(super) fn set_property<T>(&self, property: u32, scope: u32, element: u32, value: &T) -> ErrorOr<()> {
        // SAFETY: The function only reads the value, of which it is told the size.
        let status = unsafe {
            AudioUnitSetProperty(
                self.0,
                property,
                scope,
                element,
                (&raw const *value).cast(),
                size_of::<T>() as u32,
            )
        };
        check(status, "Setting a property of an audio unit failed")
    }

    // The words of a property whose size varies.
    pub(super) fn words_of_property(&self, property: u32, scope: u32, element: u32) -> Option<Vec<u32>> {
        let mut size = 0;
        // SAFETY: The function writes the size.
        let status = unsafe { AudioUnitGetPropertyInfo(self.0, property, scope, element, &raw mut size, null_mut()) };
        if status != NO_ERR {
            return None;
        }
        let mut words = vec![0u32; (size as usize).div_ceil(size_of::<u32>())];
        // SAFETY: At most the size that the words have room for is written to them.
        let status = unsafe {
            AudioUnitGetProperty(
                self.0,
                property,
                scope,
                element,
                words.as_mut_ptr().cast(),
                &raw mut size,
            )
        };
        (status == NO_ERR).then_some(words)
    }

    pub(super) fn initialize(&self) -> ErrorOr<()> {
        // SAFETY: The unit lives as long as this.
        check(
            unsafe { AudioUnitInitialize(self.0) },
            "Initializing an audio unit failed",
        )
    }

    pub(super) fn start(&self) -> ErrorOr<()> {
        // SAFETY: The unit lives as long as this.
        check(unsafe { AudioOutputUnitStart(self.0) }, "Starting an audio unit failed")
    }

    // Waits for a callback in progress.
    pub(super) fn stop(&self) -> ErrorOr<()> {
        // SAFETY: The unit lives as long as this.
        check(unsafe { AudioOutputUnitStop(self.0) }, "Stopping an audio unit failed")
    }
}

impl Drop for AudioUnit {
    fn drop(&mut self) {
        // SAFETY: Nothing uses the unit after this. Stopping it waits for a callback in progress.
        unsafe {
            AudioOutputUnitStop(self.0);
            AudioUnitUninitialize(self.0);
            AudioComponentInstanceDispose(self.0);
        }
    }
}

pub(super) fn interleaved_float_format(sample_rate: f64, channel_count: u32) -> AudioStreamBasicDescription {
    let bytes_per_frame = channel_count.wrapping_mul(size_of::<f32>() as u32);
    AudioStreamBasicDescription {
        sample_rate,
        format_id: K_AUDIO_FORMAT_LINEAR_PCM,
        format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED,
        bytes_per_packet: bytes_per_frame,
        frames_per_packet: 1,
        bytes_per_frame,
        channels_per_frame: channel_count,
        bits_per_channel: 32,
        reserved: 0,
    }
}

pub(super) fn monotonic_time_of(time_stamp: &AudioTimeStamp) -> Option<MonotonicTime> {
    (time_stamp.flags & K_AUDIO_TIME_STAMP_HOST_TIME_VALID != 0)
        .then(|| monotonic_time_of_host_time(time_stamp.host_time))
}
