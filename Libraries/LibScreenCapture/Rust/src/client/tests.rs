/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use crate::connection::scripted_peer::{connections_made, fail_to_connect_with, send_from_server};
use crate::event_loop::testing::pump_until;
use crate::stream::{OpenFailure, StreamState, SurfaceKind};
use crate::test_support::{Event, Recorder, frame, open_stream};

fn open_and_wait_until_opened(session_id: u64) -> (Rc<CaptureStream>, Rc<Recorder>) {
    let (stream, recorder) = open_stream(session_id);
    send_from_server(screen_capture_client::messages::StreamOpened {
        stream_id: stream.id(),
        kind: SurfaceKind::Monitor,
    });
    assert!(pump_until(|| recorder.event_count() == 1));
    assert_eq!(recorder.take_events(), [Event::Opened(SurfaceKind::Monitor)]);
    (stream, recorder)
}

#[test]
fn a_thread_keeps_its_connection_for_as_long_as_the_server_lives() {
    let first = Client::acquire().unwrap();
    assert!(Rc::ptr_eq(&first, &Client::acquire().unwrap()));
    let (_stream, _recorder) = open_and_wait_until_opened(1);
    assert_eq!(connections_made(), 1);
    assert!(first.is_open());
}

#[test]
fn acquiring_fails_with_the_reason_of_the_transport_factory() {
    fail_to_connect_with("The Browser did not connect a screen capture server");
    assert_eq!(
        Client::acquire().err().as_deref(),
        Some("The Browser did not connect a screen capture server")
    );
    assert!(Client::current_client_of_this_thread().is_none());
}

#[test]
fn a_server_that_names_a_stream_that_was_never_opened_is_hung_up_on() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    send_from_server(screen_capture_client::messages::StreamOpened {
        stream_id: 2,
        kind: SurfaceKind::Window,
    });
    assert!(pump_until(|| recorder.event_count() == 1));
    assert_eq!(recorder.take_events(), [Event::Ended]);
    assert_eq!(stream.state(), StreamState::Ended);
    assert!(Client::current_client_of_this_thread().is_none());
}

#[test]
fn a_server_that_lends_a_frame_id_again_is_hung_up_on() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    let (opening, opening_recorder) = open_stream(2);
    send_from_server(frame(1, 5));
    send_from_server(frame(1, 5));
    assert!(pump_until(|| opening_recorder.event_count() == 1));
    assert_eq!(
        opening_recorder.take_events(),
        [Event::OpenFailed(OpenFailure::ServerGone)]
    );
    assert_eq!(opening.state(), StreamState::OpenFailed(OpenFailure::ServerGone));
    assert_eq!(stream.state(), StreamState::Ended);
    // The first frame was lent before the server misbehaved, and the stream ended after it.
    let events = recorder.take_events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1], Event::Ended);
    drop(recorder.take_frames());
    assert_eq!(stream.lent_frame_count(), 0);
}
