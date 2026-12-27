/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::backend::{
    Backend, CaptureCallback, CaptureRequest, CaptureStream, CaptureStreamCreationCompletion, DeviceListCallback,
    OutputStream, OutputStreamCreationCompletion, RenderCallback,
};
use libaudio_rust::audio_devices::{AudioDeviceInfo, AudioDeviceList};
use libaudio_rust::null_playback_stream::{NULL_OUTPUT_SAMPLE_SPECIFICATION, NullPlaybackStream};
use libaudio_rust::playback_stream::{OutputState, PlaybackStream, PlaybackStreamRequestCompletion};
use libaudio_rust::sample_specification::SampleSpecification;
use libipc_rust::wire::ByteString;
use std::sync::Arc;

// The devices of a headless server: an output that discards what it plays, and an input that opens like any other and
// delivers nothing.
pub struct NullBackend;

struct NullOutputStream {
    stream: Arc<dyn PlaybackStream>,
}

// Opens an output that takes audio at the pace of a device, and discards it.
pub(crate) fn open_null_output_stream(
    sample_specification: SampleSpecification,
    target_latency_ms: u32,
    callback: RenderCallback,
) -> Arc<dyn OutputStream> {
    let stream = NullPlaybackStream::create_with_sample_specification(
        sample_specification,
        OutputState::Suspended,
        target_latency_ms,
        Box::new(move |buffer, buffer_starts_playing_at| {
            callback(buffer, buffer_starts_playing_at);
            buffer.len()
        }),
    );
    Arc::new(NullOutputStream { stream })
}

impl OutputStream for NullOutputStream {
    fn sample_specification(&self) -> SampleSpecification {
        self.stream.sample_specification()
    }

    fn resume(&self, completion: PlaybackStreamRequestCompletion) {
        self.stream.resume(completion);
    }

    fn drain_and_suspend(&self, completion: PlaybackStreamRequestCompletion) {
        self.stream.drain_buffer_and_suspend(completion);
    }
}

struct NullCaptureStream {
    sample_specification: SampleSpecification,
}

impl CaptureStream for NullCaptureStream {
    fn sample_specification(&self) -> SampleSpecification {
        self.sample_specification
    }
}

impl Backend for NullBackend {
    fn open_output_stream(
        &self,
        target_latency_ms: u32,
        callback: RenderCallback,
        completion: OutputStreamCreationCompletion,
    ) {
        completion(Ok(open_null_output_stream(
            NULL_OUTPUT_SAMPLE_SPECIFICATION,
            target_latency_ms,
            callback,
        )));
    }

    fn open_capture_stream(
        &self,
        request: CaptureRequest,
        _: CaptureCallback,
        completion: CaptureStreamCreationCompletion,
    ) {
        completion(Ok(Box::new(NullCaptureStream {
            sample_specification: request.sample_specification,
        })));
    }

    fn watch_devices(&self, on_device_list: DeviceListCallback) {
        on_device_list(Ok(AudioDeviceList {
            inputs: vec![AudioDeviceInfo {
                dom_device_id: ByteString(b"null:input".to_vec()),
                label: ByteString(b"Null input".to_vec()),
                group_id: ByteString::default(),
                sample_rate_hz: 48000,
                channel_count: 1,
                is_default: true,
            }],
            outputs: Vec::new(),
        }));
    }

    fn plays_on_a_device(&self) -> bool {
        false
    }
}
