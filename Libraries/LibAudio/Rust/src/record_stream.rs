/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::capture_pump::CaptureSubscriber;
use crate::client_connection::ClientConnection;
use crate::playback_group_id::PlaybackGroupId;
use crate::record_stream_failure::RecordStreamFailure;
use crate::sample_specification::SampleSpecification;
use ak::time::MonotonicTime;
use libipc_rust::wire::ByteString;
use std::sync::Arc;

// Receives whole interleaved frames in the device's own format, the first of which was captured at the given time.
// It runs on the thread that delivers what every stream of the process records, so it must hand the frames off to
// whichever thread wants to consume them without blocking.
pub type RecordCallback = Box<dyn FnMut(&[f32], SampleSpecification, MonotonicTime) + Send>;

// Why nothing more is delivered to a stream that its owner still has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordStreamEnd {
    // The AudioServer behind the stream is gone for good. The owner opens a new stream to carry on.
    Lost,
    // The permission to capture is gone.
    Revoked,
}

// Called at most once, on the thread of the connection's event loop, and not after the stream was dropped.
pub type RecordStreamEndCallback = Box<dyn FnOnce(RecordStreamEnd) + Send>;

// Called once with the stream or the reason there is none, on the thread that asked for the stream: either before
// create() returns, or later from that thread's event loop.
pub type RecordStreamCreationCompletion = Box<dyn FnOnce(Result<RecordStream, RecordStreamFailure>) + Send>;

// What an input device captures, which lives in the AudioServer. The stream is only used, and dropped, on the thread of
// the event loop that the connection to the AudioServer is dispatched on.
pub struct RecordStream {
    connection: Arc<ClientConnection>,
    subscriber: Arc<CaptureSubscriber>,
}

impl RecordStream {
    // The device id is the dom_device_id of an AudioDeviceInfo, or empty to capture from the default input device. The
    // group names the page the stream captures for.
    pub fn create(
        device_id: ByteString,
        group: PlaybackGroupId,
        callback: RecordCallback,
        on_ended: RecordStreamEndCallback,
        completion: RecordStreamCreationCompletion,
    ) {
        // Only the AudioServer opens devices.
        if !ClientConnection::has_server_connector() {
            completion(Err(RecordStreamFailure::DeviceUnavailable));
            return;
        }
        match ClientConnection::acquire() {
            Ok(connection) => connection.create_record_stream(device_id, group, callback, on_ended, completion),
            Err(_) => completion(Err(RecordStreamFailure::DeviceUnavailable)),
        }
    }

    pub(crate) fn new(connection: Arc<ClientConnection>, subscriber: Arc<CaptureSubscriber>) -> Self {
        Self { connection, subscriber }
    }
}

impl Drop for RecordStream {
    fn drop(&mut self) {
        self.connection.record_stream_dropped(&self.subscriber);
        self.subscriber.forget_end_callback();
    }
}
