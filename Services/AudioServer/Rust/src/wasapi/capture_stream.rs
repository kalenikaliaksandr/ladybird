/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::INPUT_ID_PREFIX;
use super::audio_client::{Event, SharedAudioClient, interleaved_float_format, run_with_pro_audio_priority};
use crate::backend::{CaptureCallback, CaptureRequest, CaptureStream};
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::sample_specification::SampleSpecification;
use std::ptr::null_mut;
use std::sync::Arc;
use std::thread::JoinHandle;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, DEVICE_STATE_ACTIVE, IAudioCaptureClient,
    IAudioClient, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, eCapture, eConsole,
};
use windows::Win32::Media::KernelStreaming::{SPEAKER_FRONT_CENTER, SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::core::{HSTRING, Interface};

fn is_active_capture_endpoint(device: &IMMDevice) -> bool {
    // SAFETY: The device lives as long as it is used.
    unsafe {
        device.GetState() == Ok(DEVICE_STATE_ACTIVE)
            && device.cast::<IMMEndpoint>().and_then(|endpoint| endpoint.GetDataFlow()) == Ok(eCapture)
    }
}

// Unrecognized ids and devices that have since vanished fall through to the default input device.
fn find_input_device(enumerator: &IMMDeviceEnumerator, device_id: &[u8]) -> windows::core::Result<IMMDevice> {
    let requested_device = str::from_utf8(device_id)
        .ok()
        .and_then(|device_id| device_id.strip_prefix(INPUT_ID_PREFIX))
        // SAFETY: The function only reads the ID.
        .and_then(|endpoint_id| unsafe { enumerator.GetDevice(&HSTRING::from(endpoint_id)) }.ok())
        .filter(is_active_capture_endpoint);
    match requested_device {
        Some(device) => Ok(device),
        // SAFETY: The enumerator lives as long as it is used.
        None => unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) },
    }
}

// Captures on a thread of its own, which is all that uses this.
struct Capturer {
    audio_client: SharedAudioClient<IAudioCaptureClient>,
    callback: CaptureCallback,
    stop_event: Arc<Event>,
    sample_rate: u32,
    channel_count: usize,
    silence: Vec<f32>,
}

impl Capturer {
    fn run(mut self) {
        run_with_pro_audio_priority(|| {
            while Event::wait_for_any([&self.stop_event, &self.audio_client.buffer_event]) != 0 {
                if let Err(error) = self.deliver_available_packets() {
                    ak::warnln!("Audio capture stopped: {error}");
                    return;
                }
            }
        });
        // SAFETY: The client is initialized.
        let _ = unsafe { self.audio_client.client.Stop() };
    }

    fn deliver_available_packets(&mut self) -> windows::core::Result<()> {
        let capture_client = &self.audio_client.service;
        // SAFETY: The client is initialized.
        while unsafe { capture_client.GetNextPacketSize() }? > 0 {
            let mut data = null_mut();
            let mut frame_count = 0;
            let mut flags = 0;
            let mut captured_at_in_hundreds_of_nanoseconds = 0;
            // SAFETY: The function writes to the locals.
            unsafe {
                capture_client.GetBuffer(
                    &raw mut data,
                    &raw mut frame_count,
                    &raw mut flags,
                    None,
                    Some(&raw mut captured_at_in_hundreds_of_nanoseconds),
                )?;
            }

            if frame_count > 0 {
                let captured_at = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                    MonotonicTime::now() - Duration::from_time_units(i64::from(frame_count), 1, self.sample_rate)
                } else {
                    // The position is that of the performance counter, which is the monotonic clock.
                    MonotonicTime::from_nanoseconds((captured_at_in_hundreds_of_nanoseconds as i64).saturating_mul(100))
                };
                let sample_count = (frame_count as usize).wrapping_mul(self.channel_count);
                let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    if self.silence.len() < sample_count {
                        self.silence.resize(sample_count, 0.0);
                    }
                    &self.silence[..sample_count]
                } else {
                    // SAFETY: The packet has as many frames in the format of the client, until it is released.
                    unsafe { ak::slice_from_raw_parts(data.cast::<f32>(), sample_count) }
                };
                (self.callback)(samples, captured_at);
            }
            // SAFETY: Nothing uses the packet any more.
            let _ = unsafe { capture_client.ReleaseBuffer(frame_count) };
        }
        Ok(())
    }
}

pub(super) struct WasapiCaptureStream {
    sample_specification: SampleSpecification,
    stop_event: Arc<Event>,
    capture_thread: Option<JoinHandle<()>>,
}

impl WasapiCaptureStream {
    pub(super) fn open(
        enumerator: &IMMDeviceEnumerator,
        request: &CaptureRequest,
        callback: CaptureCallback,
    ) -> windows::core::Result<Self> {
        let device = find_input_device(enumerator, &request.device_id)?;
        // SAFETY: The device lives as long as it is used.
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };

        let sample_specification = request.sample_specification;
        let channel_mask = if sample_specification.channel_count() == 1 {
            SPEAKER_FRONT_CENTER
        } else {
            SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
        };
        let format = interleaved_float_format(
            sample_specification.sample_rate(),
            u16::from(sample_specification.channel_count()),
            channel_mask,
        );
        let audio_client = SharedAudioClient::initialize(client, &format, None)?;
        // SAFETY: The client is initialized.
        unsafe { audio_client.client.Start()? };

        let stop_event = Arc::new(Event::create()?);
        let capturer = Capturer {
            audio_client,
            callback,
            stop_event: stop_event.clone(),
            sample_rate: sample_specification.sample_rate(),
            channel_count: usize::from(sample_specification.channel_count()),
            silence: Vec::new(),
        };
        let capture_thread = std::thread::Builder::new()
            .name("Audio Capture".into())
            .spawn(move || capturer.run())
            .expect("the audio capture thread starts");
        Ok(Self {
            sample_specification,
            stop_event,
            capture_thread: Some(capture_thread),
        })
    }
}

impl Drop for WasapiCaptureStream {
    fn drop(&mut self) {
        self.stop_event.set();
        if let Some(capture_thread) = self.capture_thread.take() {
            let _ = capture_thread.join();
        }
    }
}

impl CaptureStream for WasapiCaptureStream {
    fn sample_specification(&self) -> SampleSpecification {
        self.sample_specification
    }
}
