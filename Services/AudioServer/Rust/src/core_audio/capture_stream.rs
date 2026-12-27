/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::INPUT_ID_PREFIX;
use super::audio_object::{default_device, device_with_uid};
use super::audio_unit::{AudioUnit, check, interleaved_float_format, monotonic_time_of};
use super::frameworks::*;
use crate::backend::{CaptureCallback, CaptureRequest, CaptureStream};
use ak::error::{Error, ErrorOr};
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::channel_map::ChannelMap;
use libaudio_rust::sample_specification::SampleSpecification;
use std::ffi::{CString, c_void};
use std::ptr::null_mut;
use std::sync::Mutex;

// AUHAL units address the input (capture) side as element 1 and the output side as element 0.
const INPUT_ELEMENT: u32 = 1;
const OUTPUT_ELEMENT: u32 = 0;

// Resamples from the device's rate to the requested one.
struct Resampler(AudioConverterRef);

// SAFETY: Any one thread at a time may use a converter.
unsafe impl Send for Resampler {}

// The captured samples that a conversion takes, all at once.
struct ConversionInput<'a> {
    samples: &'a [f32],
    channel_count: u32,
}

// Arbitrary nonzero status ("lbnd") signaling that the pending capture buffer has been
// consumed; AudioConverterFillComplexBuffer() surfaces it after producing whatever
// output it can, distinguishing "out of input for now" from a real conversion error.
const NO_MORE_INPUT_STATUS: OSStatus = i32::from_be_bytes(*b"lbnd");

unsafe extern "C" fn supply_converter_input(
    _: AudioConverterRef,
    packet_count: *mut u32,
    buffers: *mut AudioBufferList,
    _: *mut *mut AudioStreamPacketDescription,
    user_data: *mut c_void,
) -> OSStatus {
    // SAFETY: The converter only calls this during a conversion, whose input this is, and lends the rest for the call.
    unsafe {
        let input = &mut *user_data.cast::<ConversionInput<'_>>();
        let samples = std::mem::take(&mut input.samples);
        *packet_count = (samples.len() as u32).checked_div(input.channel_count).unwrap();
        if samples.is_empty() {
            return NO_MORE_INPUT_STATUS;
        }
        (*buffers).number_buffers = 1;
        (*buffers).buffers[0] = AudioBuffer {
            number_channels: input.channel_count,
            data_byte_size: size_of_val(samples) as u32,
            data: samples.as_ptr().cast_mut().cast(),
        };
    }
    NO_ERR
}

impl Resampler {
    fn create(source: &AudioStreamBasicDescription, destination: &AudioStreamBasicDescription) -> ErrorOr<Self> {
        let mut converter = null_mut();
        // SAFETY: The function only reads the formats, and the new converter is this one's to dispose of.
        check(
            unsafe { AudioConverterNew(source, destination, &raw mut converter) },
            "Creating an audio converter failed",
        )?;
        Ok(Self(converter))
    }

    // Calls back with each run of resampled frames.
    fn resample(
        &self,
        samples: &[f32],
        channel_count: u32,
        resampled_samples: &mut [f32],
        mut callback: impl FnMut(&[f32]),
    ) {
        let mut input = ConversionInput { samples, channel_count };
        let capacity_in_frames = (resampled_samples.len() as u32).checked_div(channel_count).unwrap();
        loop {
            let mut frame_count = capacity_in_frames;
            let mut output = AudioBufferList {
                number_buffers: 1,
                buffers: [AudioBuffer {
                    number_channels: channel_count,
                    data_byte_size: size_of_val(resampled_samples) as u32,
                    data: resampled_samples.as_mut_ptr().cast(),
                }],
            };
            // SAFETY: The output has room for as many frames as it says, and the input lives until the call returns.
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.0,
                    supply_converter_input,
                    (&raw mut input).cast(),
                    &raw mut frame_count,
                    &raw mut output,
                    null_mut(),
                )
            };
            if frame_count > 0 {
                callback(&resampled_samples[..(frame_count as usize).wrapping_mul(channel_count as usize)]);
            }
            if status != NO_ERR || frame_count == 0 {
                break;
            }
        }
    }
}

impl Drop for Resampler {
    fn drop(&mut self) {
        // SAFETY: Nothing uses the converter after this.
        unsafe { AudioConverterDispose(self.0) };
    }
}

// Only used on the capture thread.
struct Capture {
    callback: CaptureCallback,
    captured_samples: Vec<f32>,
    resampler: Option<Resampler>,
    resampled_samples: Vec<f32>,
}

// What the input callback uses.
struct CaptureState {
    unit: AudioUnitRef,
    device_sample_rate: u32,
    output_sample_rate: u32,
    channel_count: u32,
    capture: Mutex<Capture>,
}

// SAFETY: The unit renders on the capture thread only, for as long as it calls back.
unsafe impl Send for CaptureState {}

unsafe extern "C" fn on_input_available(
    user_data: *mut c_void,
    action_flags: *mut u32,
    time_stamp: *const AudioTimeStamp,
    element: u32,
    frame_count: u32,
    _: *mut AudioBufferList,
) -> OSStatus {
    // SAFETY: The unit stops before the state is destroyed.
    let state = unsafe { &*user_data.cast::<CaptureState>() };
    let mut capture = state.capture.lock().unwrap();
    let Capture {
        callback,
        captured_samples,
        resampler,
        resampled_samples,
    } = &mut *capture;

    let channel_count = state.channel_count as usize;
    let sample_count = (frame_count as usize).wrapping_mul(channel_count);
    if captured_samples.len() < sample_count {
        captured_samples.resize(sample_count, 0.0);
    }
    let captured_samples = &mut captured_samples[..sample_count];
    let mut buffers = AudioBufferList {
        number_buffers: 1,
        buffers: [AudioBuffer {
            number_channels: state.channel_count,
            data_byte_size: size_of_val(captured_samples) as u32,
            data: captured_samples.as_mut_ptr().cast(),
        }],
    };
    // SAFETY: The buffer has room for the frames in the format that the unit was told, and the rest is what the unit lent
    // for the call.
    let status = unsafe {
        AudioUnitRender(
            state.unit,
            action_flags,
            time_stamp,
            element,
            frame_count,
            &raw mut buffers,
        )
    };
    if status != NO_ERR || frame_count == 0 {
        return status;
    }

    // The time stamp is when the first of the frames was captured.
    // SAFETY: The unit lends the time stamp for the call.
    let mut captured_at = monotonic_time_of(unsafe { &*time_stamp }).unwrap_or_else(|| {
        MonotonicTime::now() - Duration::from_time_units(i64::from(frame_count), 1, state.device_sample_rate)
    });
    let Some(resampler) = resampler else {
        callback(captured_samples, captured_at);
        return NO_ERR;
    };

    let resampled_frame_count = u64::from(frame_count)
        .wrapping_mul(u64::from(state.output_sample_rate))
        .checked_div(u64::from(state.device_sample_rate))
        .unwrap()
        .wrapping_add(32) as usize;
    let resampled_sample_count = resampled_frame_count.wrapping_mul(channel_count);
    if resampled_samples.len() < resampled_sample_count {
        resampled_samples.resize(resampled_sample_count, 0.0);
    }
    resampler.resample(captured_samples, state.channel_count, resampled_samples, |samples| {
        callback(samples, captured_at);
        let frame_count = samples.len().checked_div(channel_count).unwrap();
        captured_at += Duration::from_time_units(frame_count as i64, 1, state.output_sample_rate);
    });
    NO_ERR
}

// Unrecognized ids and devices that have since vanished fall through to the default input device.
fn find_input_device(device_id: &[u8]) -> ErrorOr<AudioObjectID> {
    device_id
        .strip_prefix(INPUT_ID_PREFIX)
        .and_then(|uid| device_with_uid(&CString::new(str::from_utf8(uid).ok()?).ok()?))
        .or_else(|| default_device(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE))
        .ok_or(Error::from_string_literal("No default audio input device is available"))
}

pub(super) struct CoreAudioCaptureStream {
    // Goes first, and with it the callback that uses the state. Stopping the unit waits for a callback in progress.
    unit: AudioUnit,
    _state: Box<CaptureState>,
    sample_specification: SampleSpecification,
}

impl CoreAudioCaptureStream {
    pub(super) fn open(request: &CaptureRequest, callback: CaptureCallback) -> ErrorOr<Self> {
        let device = find_input_device(&request.device_id)?;
        let unit = AudioUnit::create(K_AUDIO_UNIT_SUB_TYPE_HAL_OUTPUT)?;

        // Capture only: enable IO on the input element and disable the output element.
        unit.set_property(
            K_AUDIO_OUTPUT_UNIT_PROPERTY_ENABLE_IO,
            K_AUDIO_UNIT_SCOPE_INPUT,
            INPUT_ELEMENT,
            &1u32,
        )?;
        unit.set_property(
            K_AUDIO_OUTPUT_UNIT_PROPERTY_ENABLE_IO,
            K_AUDIO_UNIT_SCOPE_OUTPUT,
            OUTPUT_ELEMENT,
            &0u32,
        )?;
        unit.set_property(
            K_AUDIO_OUTPUT_UNIT_PROPERTY_CURRENT_DEVICE,
            K_AUDIO_UNIT_SCOPE_GLOBAL,
            OUTPUT_ELEMENT,
            &device,
        )?;

        let device_format: AudioStreamBasicDescription = unit.property(
            K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT,
            K_AUDIO_UNIT_SCOPE_INPUT,
            INPUT_ELEMENT,
        )?;
        let device_sample_rate = device_format.sample_rate as u32;
        if device_sample_rate == 0 {
            return Err(Error::from_string_literal(
                "Audio input device reports an invalid sample rate",
            ));
        }

        // Requesting more channels than the device provides would only pad with silence;
        // deliver the smaller layout and let consumers up-mix as they see fit.
        // FIXME: Support channel layouts beyond mono and stereo.
        let requested_channel_count = u32::from(request.sample_specification.channel_count()).max(1);
        let channel_count = requested_channel_count.min(device_format.channels_per_frame.clamp(1, 2));
        let channel_map = if channel_count == 1 {
            ChannelMap::mono()
        } else {
            ChannelMap::stereo()
        };
        let output_sample_rate = request.sample_specification.sample_rate();

        // The AUHAL converts channel count and sample format between the device format and
        // this client format, but not the sample rate, so capture happens at the device rate
        // and the resampler converts to the requested rate.
        let client_format = interleaved_float_format(device_format.sample_rate, channel_count);
        unit.set_property(
            K_AUDIO_UNIT_PROPERTY_STREAM_FORMAT,
            K_AUDIO_UNIT_SCOPE_OUTPUT,
            INPUT_ELEMENT,
            &client_format,
        )?;
        let resampler = if device_sample_rate == output_sample_rate {
            None
        } else {
            let output_format = interleaved_float_format(f64::from(output_sample_rate), channel_count);
            Some(Resampler::create(&client_format, &output_format)?)
        };

        let state = Box::new(CaptureState {
            unit: unit.as_ptr(),
            device_sample_rate,
            output_sample_rate,
            channel_count,
            capture: Mutex::new(Capture {
                callback,
                captured_samples: Vec::new(),
                resampler,
                resampled_samples: Vec::new(),
            }),
        });
        unit.set_property(
            K_AUDIO_OUTPUT_UNIT_PROPERTY_SET_INPUT_CALLBACK,
            K_AUDIO_UNIT_SCOPE_GLOBAL,
            OUTPUT_ELEMENT,
            &AURenderCallbackStruct {
                input_proc: on_input_available,
                input_proc_ref_con: (&raw const *state).cast_mut().cast(),
            },
        )?;
        unit.initialize()?;

        // Pre-size the capture buffer so the input callback normally never allocates.
        let maximum_frames_per_slice: u32 = unit.property(
            K_AUDIO_UNIT_PROPERTY_MAXIMUM_FRAMES_PER_SLICE,
            K_AUDIO_UNIT_SCOPE_GLOBAL,
            OUTPUT_ELEMENT,
        )?;
        state.capture.lock().unwrap().captured_samples =
            vec![0.0; (maximum_frames_per_slice as usize).wrapping_mul(channel_count as usize)];

        // NB: A unit that fails to start may call back even so, and the stream stops it before it drops the state.
        let stream = Self {
            unit,
            _state: state,
            sample_specification: SampleSpecification::new(output_sample_rate, channel_map),
        };
        stream.unit.start()?;
        Ok(stream)
    }
}

impl CaptureStream for CoreAudioCaptureStream {
    fn sample_specification(&self) -> SampleSpecification {
        self.sample_specification
    }
}
