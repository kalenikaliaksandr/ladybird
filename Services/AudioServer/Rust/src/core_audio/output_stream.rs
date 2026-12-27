/*
 * Copyright (c) 2023, Andrew Kaster <akaster@serenityos.org>
 * Copyright (c) 2023-2025, Tim Flynn <trflynn89@ladybird.org>
 * Copyright (c) 2025, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::audio_object::{global_property, object_list_property, property};
use super::audio_unit::{AudioUnit, interleaved_float_format, monotonic_time_of};
use super::frameworks::*;
use crate::backend::{OutputStream, RenderCallback};
use ak::error::{Error, ErrorOr};
use ak::time::{Duration, MonotonicTime};
use ladybird_objc::DispatchQueue;
use libaudio_rust::channel_map::{Channel, ChannelMap};
use libaudio_rust::core_audio_channel_layout::{TAG_MONO, TAG_STEREO, core_audio_channel_layout_to_channel_map};
use libaudio_rust::playback_stream::PlaybackStreamRequestCompletion;
use libaudio_rust::sample_specification::SampleSpecification;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

const OUTPUT_ELEMENT: u32 = 0;

// What the render callback uses.
struct RenderState {
    callback: RenderCallback,
    channel_count: usize,
    // The time between the host time of a render and the moment the rendered audio is heard.
    hardware_latency_in_nanoseconds: AtomicI64,
    is_paused: AtomicBool,
}

unsafe extern "C" fn on_audio_requested(
    user_data: *mut c_void,
    _: *mut u32,
    time_stamp: *const AudioTimeStamp,
    element: u32,
    frame_count: u32,
    buffers: *mut AudioBufferList,
) -> OSStatus {
    assert!(element == OUTPUT_ELEMENT);
    // SAFETY: The unit stops before the state is destroyed, and lends the rest for the call. Its buffer is of the format
    // that it was told.
    let (state, time_stamp, samples) = unsafe {
        let state = &*user_data.cast::<RenderState>();
        assert!((*buffers).number_buffers == 1);
        let buffer = (*buffers).buffers[0];
        let sample_count = (frame_count as usize)
            .wrapping_mul(state.channel_count)
            .min((buffer.data_byte_size as usize).checked_div(size_of::<f32>()).unwrap());
        let samples = ak::slice_from_raw_parts_mut(buffer.data.cast::<f32>(), sample_count);
        (state, &*time_stamp, samples)
    };
    if state.is_paused.load(Ordering::SeqCst) {
        samples.fill(0.0);
        return NO_ERR;
    }

    // The buffer rendered here reaches the output device at the host time stamp.
    let now = MonotonicTime::now();
    let reaches_device_at = monotonic_time_of(time_stamp).map_or(now, |host_time| host_time.max(now));
    let hardware_latency = Duration::from_nanoseconds(state.hardware_latency_in_nanoseconds.load(Ordering::Relaxed));
    (state.callback)(samples, reaches_device_at + hardware_latency);
    NO_ERR
}

fn hardware_latency_of_output(unit: &AudioUnit, device: AudioObjectID, sample_rate: u32) -> Duration {
    let unit_latency_in_seconds = unit
        .property::<f64>(K_AUDIO_UNIT_PROPERTY_LATENCY, K_AUDIO_UNIT_SCOPE_GLOBAL, OUTPUT_ELEMENT)
        .unwrap_or(0.0);
    let device_latency_in_frames = property::<u32>(
        device,
        K_AUDIO_DEVICE_PROPERTY_LATENCY,
        K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
    )
    .unwrap_or(0);
    // A device can have several streams with different latencies. We can only account for one, so we take the first.
    let stream_latency_in_frames = object_list_property(
        device,
        K_AUDIO_DEVICE_PROPERTY_STREAMS,
        K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
    )
    .and_then(|streams| global_property::<u32>(*streams.first()?, K_AUDIO_STREAM_PROPERTY_LATENCY))
    .unwrap_or(0);

    // The device counts its frames at its own sample rate, which may not be the one we render at.
    let device_sample_rate = global_property::<f64>(device, K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE)
        .filter(|sample_rate| (1.0..=f64::from(u32::MAX)).contains(sample_rate))
        .map_or(sample_rate, |sample_rate| sample_rate as u32);

    let mut latency = Duration::zero();
    if unit_latency_in_seconds > 0.0 {
        latency += Duration::from_seconds_f64(unit_latency_in_seconds);
    }
    if device_sample_rate > 0 {
        let frame_count = i64::from(device_latency_in_frames).saturating_add(i64::from(stream_latency_in_frames));
        latency += Duration::from_time_units(frame_count, 1, device_sample_rate);
    }
    latency
}

fn channel_map_of_device_layout_if_every_channel_is_named(
    unit: &AudioUnit,
    device_channel_count: u32,
) -> Option<ChannelMap> {
    let layout = unit.words_of_property(
        K_AUDIO_UNIT_PROPERTY_AUDIO_CHANNEL_LAYOUT,
        K_AUDIO_UNIT_SCOPE_OUTPUT,
        OUTPUT_ELEMENT,
    )?;
    // SAFETY: The functions are AudioToolbox's.
    let channel_map = unsafe {
        core_audio_channel_layout_to_channel_map(&layout, AudioFormatGetPropertyInfo, AudioFormatGetProperty)
    }
    .ok()?;
    let every_channel_is_named =
        (0..channel_map.channel_count()).all(|index| channel_map.channel_at(index) != Channel::Unknown);
    (u32::from(channel_map.channel_count()) == device_channel_count && every_channel_is_named).then_some(channel_map)
}

struct OutputUnit {
    // Goes first, and with it the callback that uses the state.
    unit: AudioUnit,
    state: Box<RenderState>,
    sample_specification: SampleSpecification,
    // Only used on the control queue.
    is_running: AtomicBool,
}

impl OutputUnit {
    fn open(callback: RenderCallback) -> ErrorOr<Self> {
        let unit = AudioUnit::create(K_AUDIO_UNIT_SUB_TYPE_DEFAULT_OUTPUT)?;
        // Failing here without an output device lets the caller play into a stream whose clock keeps running instead.
        Self::output_device_of(&unit)?;

        let device_format: AudioStreamBasicDescription = unit.property(
            K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT,
            K_AUDIO_UNIT_SCOPE_OUTPUT,
            OUTPUT_ELEMENT,
        )?;
        let device_channel_count = device_format.channels_per_frame;
        let device_channel_map = channel_map_of_device_layout_if_every_channel_is_named(&unit, device_channel_count);
        // Audio can't be converted into a layout we can't name every channel of, so we render mono or stereo instead and
        // let the audio unit place it on the device's speakers.
        let (channel_map, layout_tag) = match device_channel_map {
            Some(channel_map) => (channel_map, None),
            None if device_channel_count == 1 => (ChannelMap::mono(), Some(TAG_MONO)),
            None => (ChannelMap::stereo(), Some(TAG_STEREO)),
        };
        unit.set_property(
            K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT,
            K_AUDIO_UNIT_SCOPE_INPUT,
            OUTPUT_ELEMENT,
            &interleaved_float_format(device_format.sample_rate, u32::from(channel_map.channel_count())),
        )?;
        if let Some(layout_tag) = layout_tag {
            // An AudioChannelLayout with room for one description, as Core Audio wants it even for a tag.
            let layout: [u32; 8] = [layout_tag, 0, 0, 0, 0, 0, 0, 0];
            // An audio unit that doesn't take the layout places the channels on the device's speakers in order.
            let _ = unit.set_property(
                K_AUDIO_UNIT_PROPERTY_AUDIO_CHANNEL_LAYOUT,
                K_AUDIO_UNIT_SCOPE_INPUT,
                OUTPUT_ELEMENT,
                &layout,
            );
        }

        let state = Box::new(RenderState {
            callback,
            channel_count: usize::from(channel_map.channel_count()),
            hardware_latency_in_nanoseconds: AtomicI64::new(0),
            is_paused: AtomicBool::new(true),
        });
        unit.set_property(
            K_AUDIO_UNIT_PROPERTY_SET_RENDER_CALLBACK,
            K_AUDIO_UNIT_SCOPE_GLOBAL,
            OUTPUT_ELEMENT,
            &AURenderCallbackStruct {
                input_proc: on_audio_requested,
                input_proc_ref_con: (&raw const *state).cast_mut().cast(),
            },
        )?;
        unit.initialize()?;
        Ok(Self {
            unit,
            state,
            sample_specification: SampleSpecification::new(device_format.sample_rate as u32, channel_map),
            is_running: AtomicBool::new(false),
        })
    }

    // Without an output device the audio unit still starts but never asks for audio, which would leave the clocks of what
    // plays into this stream stopped.
    fn output_device_of(unit: &AudioUnit) -> ErrorOr<AudioObjectID> {
        let device = unit.property(
            K_AUDIO_OUTPUT_UNIT_PROPERTY_CURRENT_DEVICE,
            K_AUDIO_UNIT_SCOPE_GLOBAL,
            OUTPUT_ELEMENT,
        )?;
        if device == K_AUDIO_OBJECT_UNKNOWN {
            return Err(Error::from_string_literal("No audio output device"));
        }
        Ok(device)
    }

    // NB: A running output unit keeps the output device running even while we only render silence into it. So we stop
    //     the unit while the stream is suspended, which also stops its render callbacks.
    fn start(&self) -> ErrorOr<()> {
        if self.is_running.load(Ordering::Relaxed) {
            self.state.is_paused.store(false, Ordering::SeqCst);
            return Ok(());
        }
        // The output device can change while the unit is stopped.
        let device = Self::output_device_of(&self.unit)?;
        // FIXME: Update the latency when the output device changes while the unit is running.
        let hardware_latency = hardware_latency_of_output(&self.unit, device, self.sample_specification.sample_rate());
        self.state
            .hardware_latency_in_nanoseconds
            .store(hardware_latency.to_nanoseconds(), Ordering::Relaxed);
        self.state.is_paused.store(false, Ordering::SeqCst);
        let result = self.unit.start();
        self.state.is_paused.store(result.is_err(), Ordering::SeqCst);
        self.is_running.store(result.is_ok(), Ordering::Relaxed);
        result
    }

    fn stop(&self) -> ErrorOr<()> {
        if self.is_running.load(Ordering::Relaxed) {
            // Stopping waits for a render in progress, which is not silenced so that all it took is played.
            let result = self.unit.stop();
            self.state.is_paused.store(true, Ordering::SeqCst);
            result?;
            self.is_running.store(false, Ordering::Relaxed);
        }
        Ok(())
    }
}

pub(super) struct CoreAudioOutputStream {
    unit: Arc<OutputUnit>,
    // Starting and stopping the audio unit can block for a long time, and they must not run at the same time. So they run
    // in order on this queue.
    control_queue: DispatchQueue,
}

impl CoreAudioOutputStream {
    // FIXME: Open the stream off this thread. It sets up the audio output synchronously, which can take up to 50ms under
    //        normal circumstances.
    pub(super) fn open(callback: RenderCallback) -> ErrorOr<Self> {
        Ok(Self {
            unit: Arc::new(OutputUnit::open(callback)?),
            control_queue: DispatchQueue::new_serial(c"org.ladybird.AudioServer.CoreAudioOutputStream"),
        })
    }

    fn run_on_control_queue(
        &self,
        operation: fn(&OutputUnit) -> ErrorOr<()>,
        completion: PlaybackStreamRequestCompletion,
    ) {
        let unit = self.unit.clone();
        self.control_queue.run_async(move || completion(operation(&unit)));
    }
}

impl OutputStream for CoreAudioOutputStream {
    fn sample_specification(&self) -> SampleSpecification {
        self.unit.sample_specification
    }

    fn resume(&self, completion: PlaybackStreamRequestCompletion) {
        self.run_on_control_queue(OutputUnit::start, completion);
    }

    fn drain_and_suspend(&self, completion: PlaybackStreamRequestCompletion) {
        self.run_on_control_queue(OutputUnit::stop, completion);
    }
}
