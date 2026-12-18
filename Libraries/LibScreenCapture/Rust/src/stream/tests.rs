/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use crate::connection::scripted_peer::{
    connect_again, connections_made, disconnect_server, fail_to_connect_with, send_from_server, take_posted,
    take_posted_message_ids,
};
use crate::event_loop::testing::{pump, pump_until};
use crate::ipc_types::{screen_capture_client, screen_capture_server::messages};
use crate::test_support::{
    Event, FRAME_SIZE, Recorder, configuration, frame, frame_in_shared_memory_of_size, open_stream,
};
use libipc_rust::wire::EndpointMessage;

fn opened(stream_id: u64, kind: SurfaceKind) -> screen_capture_client::messages::StreamOpened {
    screen_capture_client::messages::StreamOpened { stream_id, kind }
}

fn open_and_wait_until_opened(session_id: u64) -> (Rc<CaptureStream>, Rc<Recorder>) {
    let (stream, recorder) = open_stream(session_id);
    assert_eq!(take_posted_message_ids(), [messages::OpenStream::MESSAGE_ID]);
    send_from_server(opened(stream.id(), SurfaceKind::Monitor));
    assert!(pump_until(|| recorder.event_count() == 1));
    assert_eq!(recorder.take_events(), [Event::Opened(SurfaceKind::Monitor)]);
    (stream, recorder)
}

fn send_frame_and_wait_for_it(recorder: &Recorder, stream_id: u64, frame_id: u64) -> LentFrame {
    send_from_server(frame(stream_id, frame_id));
    assert!(pump_until(|| recorder.event_count() == 1));
    assert_eq!(
        recorder.take_events(),
        [Event::Frame(FRAME_SIZE.width(), FRAME_SIZE.height())]
    );
    recorder.take_frames().pop().unwrap()
}

fn released_frame_ids() -> Vec<u64> {
    take_posted::<messages::ReleaseFrame>()
        .into_iter()
        .map(|release| release.frame_id)
        .collect()
}

// Sends the server a message that it answers, and waits for the answer, so that everything the client sent before has
// been handled when this returns.
fn wait_until_the_client_has_handled_what_arrived(recorder: &Recorder, stream_id: u64) {
    send_from_server(screen_capture_client::messages::StreamMutedChanged { stream_id, muted: true });
    assert!(pump_until(|| recorder.event_count() == 1));
    assert_eq!(recorder.take_events(), [Event::MutedChanged(true)]);
}

#[test]
fn each_stream_has_an_id_greater_than_the_one_before_and_says_how_it_opened() {
    let (first, first_recorder) = open_stream(7);
    let (second, second_recorder) = open_stream(8);
    assert_eq!(connections_made(), 1);

    let opened_streams = take_posted::<messages::OpenStream>();
    let ids: Vec<(u64, u64)> = opened_streams
        .iter()
        .map(|open| (open.stream_id, open.session_id))
        .collect();
    assert_eq!(ids, [(1, 7), (2, 8)]);
    assert_eq!(opened_streams[0].configuration, configuration());
    assert_eq!(first.state(), StreamState::Opening);

    send_from_server(opened(1, SurfaceKind::Window));
    send_from_server(screen_capture_client::messages::StreamOpenFailed {
        stream_id: 2,
        failure: ScreenCapture_StreamOpenFailure::SessionEnded,
    });
    assert!(pump_until(|| second_recorder.event_count() == 1));
    assert_eq!(first_recorder.take_events(), [Event::Opened(SurfaceKind::Window)]);
    assert_eq!(first.state(), StreamState::Open(SurfaceKind::Window));
    assert_eq!(
        second_recorder.take_events(),
        [Event::OpenFailed(OpenFailure::SessionEnded)]
    );
    assert_eq!(second.state(), StreamState::OpenFailed(OpenFailure::SessionEnded));

    // A stream that failed to open has nothing to close.
    second.close();
    first.close();
    let closed: Vec<u64> = take_posted::<messages::CloseStream>()
        .into_iter()
        .map(|close| close.stream_id)
        .collect();
    assert_eq!(closed, [1]);
}

#[test]
fn a_configuration_that_the_server_would_refuse_is_never_sent() {
    let (stream, _recorder) = open_stream(1);
    let refused = [
        StreamConfiguration {
            max_width: Some(0),
            ..configuration()
        },
        StreamConfiguration {
            max_height: Some(0),
            ..configuration()
        },
        StreamConfiguration {
            max_frame_rate: Some(0.0),
            ..configuration()
        },
        StreamConfiguration {
            max_frame_rate: Some(-1.0),
            ..configuration()
        },
        StreamConfiguration {
            max_frame_rate: Some(f64::NAN),
            ..configuration()
        },
        StreamConfiguration {
            max_frame_rate: Some(f64::INFINITY),
            ..configuration()
        },
    ];
    for configuration in &refused {
        assert!(!configuration_is_valid(configuration));
        assert!(CaptureStream::open(1, configuration, Rc::new(Recorder::default())).is_err());
        assert_eq!(stream.reconfigure(configuration), Err(InvalidConfiguration));
    }
    assert_eq!(take_posted_message_ids(), [messages::OpenStream::MESSAGE_ID]);
}

#[test]
fn reconfiguring_asks_the_server_while_the_stream_is_live() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    let smaller = StreamConfiguration {
        max_width: Some(320),
        max_height: Some(180),
        max_frame_rate: Some(5.0),
        show_cursor: false,
    };
    assert_eq!(stream.reconfigure(&smaller), Ok(()));
    let reconfigured = take_posted::<messages::ReconfigureStream>();
    assert_eq!(reconfigured.len(), 1);
    assert_eq!(reconfigured[0].stream_id, 1);
    assert_eq!(reconfigured[0].configuration, smaller);

    send_from_server(screen_capture_client::messages::StreamEnded { stream_id: 1 });
    assert!(pump_until(|| recorder.event_count() == 1));
    assert_eq!(stream.reconfigure(&smaller), Ok(()));
    assert!(take_posted_message_ids().is_empty());
}

#[test]
fn without_a_server_a_stream_fails_to_open_from_the_event_loop() {
    fail_to_connect_with("The Browser did not connect a screen capture server");
    let (stream, recorder) = open_stream(1);
    assert_eq!(stream.state(), StreamState::OpenFailed(OpenFailure::ServerGone));
    assert_eq!(recorder.event_count(), 0);
    pump();
    assert_eq!(recorder.take_events(), [Event::OpenFailed(OpenFailure::ServerGone)]);

    // Hub hands out a connection once a server is there.
    connect_again();
    let (_stream, _recorder) = open_and_wait_until_opened(2);
    assert_eq!(connections_made(), 1);
}

#[test]
fn a_frame_is_lent_until_its_loan_is_dropped_which_gives_it_back_once() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    let frame = send_frame_and_wait_for_it(&recorder, 1, 1);
    assert_eq!(stream.lent_frame_count(), 1);
    assert_eq!(frame.captured_at, MonotonicTime::from_nanoseconds(1_000_000_000));
    assert!(matches!(frame.pixels, VideoFramePixels::SharedMemory(_)));
    assert!(take_posted_message_ids().is_empty());

    drop(frame);
    assert_eq!(stream.lent_frame_count(), 0);
    assert_eq!(released_frame_ids(), [1]);
    assert!(take_posted_message_ids().is_empty());
}

#[test]
fn a_frame_can_be_given_back_from_another_thread() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    let first = send_frame_and_wait_for_it(&recorder, 1, 1);
    let second = send_frame_and_wait_for_it(&recorder, 1, 2);
    assert_eq!(stream.lent_frame_count(), 2);

    std::thread::spawn(move || drop(second)).join().unwrap();
    assert_eq!(stream.lent_frame_count(), 1);
    assert_eq!(released_frame_ids(), [2]);

    drop(first);
    assert_eq!(released_frame_ids(), [1]);
}

#[test]
fn frames_need_no_release_once_their_stream_closes() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    let first = send_frame_and_wait_for_it(&recorder, 1, 1);
    let second = send_frame_and_wait_for_it(&recorder, 1, 2);
    let third = send_frame_and_wait_for_it(&recorder, 1, 3);

    // A frame given back before the stream closes is released before the close.
    drop(first);
    stream.close();
    assert_eq!(stream.state(), StreamState::Closed);
    assert_eq!(
        take_posted_message_ids(),
        [messages::ReleaseFrame::MESSAGE_ID, messages::CloseStream::MESSAGE_ID]
    );

    std::thread::spawn(move || drop(second)).join().unwrap();
    drop(third);
    assert_eq!(stream.lent_frame_count(), 0);
    assert!(take_posted_message_ids().is_empty());

    // A frame that the server lent before it heard of the close is taken back by the server too, so the client posts
    // nothing for it before it opens the next stream.
    send_from_server(frame(1, 4));
    let (_other_stream, _other_recorder) = open_and_wait_until_opened(2);
}

#[test]
fn frames_need_no_release_once_their_stream_ends() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    let frame = send_frame_and_wait_for_it(&recorder, 1, 1);

    send_from_server(screen_capture_client::messages::StreamEnded { stream_id: 1 });
    assert!(pump_until(|| recorder.event_count() == 1));
    assert_eq!(recorder.take_events(), [Event::Ended]);
    assert_eq!(stream.state(), StreamState::Ended);

    std::thread::spawn(move || drop(frame)).join().unwrap();
    stream.close();
    assert_eq!(stream.state(), StreamState::Ended);
    assert!(take_posted_message_ids().is_empty());
}

#[test]
fn a_frame_whose_pixels_cannot_hold_it_is_given_back_at_once() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    send_from_server(frame_in_shared_memory_of_size(1, 1, 16));
    wait_until_the_client_has_handled_what_arrived(&recorder, 1);
    assert!(recorder.take_frames().is_empty());
    assert_eq!(stream.lent_frame_count(), 0);
    assert_eq!(released_frame_ids(), [1]);
}

#[test]
fn muting_is_told_while_the_stream_is_live() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    for muted in [true, false] {
        send_from_server(screen_capture_client::messages::StreamMutedChanged { stream_id: 1, muted });
    }
    assert!(pump_until(|| recorder.event_count() == 2));
    assert_eq!(
        recorder.take_events(),
        [Event::MutedChanged(true), Event::MutedChanged(false)]
    );

    stream.close();
    assert_eq!(take_posted_message_ids(), [messages::CloseStream::MESSAGE_ID]);
    send_from_server(screen_capture_client::messages::StreamMutedChanged {
        stream_id: 1,
        muted: true,
    });
    let (_other_stream, _other_recorder) = open_and_wait_until_opened(2);
    assert!(recorder.take_events().is_empty());
    assert_eq!(stream.state(), StreamState::Closed);
}

#[test]
fn losing_the_connection_ends_open_streams_and_fails_opening_ones() {
    let (open, open_recorder) = open_and_wait_until_opened(1);
    let (opening, opening_recorder) = open_stream(2);
    let frame = send_frame_and_wait_for_it(&open_recorder, 1, 1);

    disconnect_server();
    assert!(pump_until(|| open_recorder.event_count() == 1));
    assert_eq!(open_recorder.take_events(), [Event::Ended]);
    assert_eq!(open.state(), StreamState::Ended);
    assert_eq!(
        opening_recorder.take_events(),
        [Event::OpenFailed(OpenFailure::ServerGone)]
    );
    assert_eq!(opening.state(), StreamState::OpenFailed(OpenFailure::ServerGone));
    drop(frame);
    assert_eq!(open.lent_frame_count(), 0);

    // The next stream is on the connection to the server that Hub launched since, whose ids start over.
    let (_next, _next_recorder) = open_stream(3);
    assert_eq!(connections_made(), 2);
    let opened_streams = take_posted::<messages::OpenStream>();
    assert_eq!(opened_streams.len(), 1);
    assert_eq!(opened_streams[0].stream_id, 1);
}

#[test]
fn dropping_a_stream_closes_it() {
    let (stream, recorder) = open_and_wait_until_opened(1);
    let frame = send_frame_and_wait_for_it(&recorder, 1, 1);
    drop(stream);
    assert_eq!(take_posted_message_ids(), [messages::CloseStream::MESSAGE_ID]);
    drop(frame);
    assert!(take_posted_message_ids().is_empty());
}
