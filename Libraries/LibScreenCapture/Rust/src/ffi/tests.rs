/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use crate::connection::scripted_peer::{send_from_server, take_posted, take_posted_message_ids};
use crate::event_loop::testing::pump_until;
use crate::ipc_types::{screen_capture_client, screen_capture_server::messages};
use crate::test_support::{FRAME_SIZE, frame};
use ak::time::{Duration, MonotonicTime};
use libcore_rust::anonymous_buffer::{AnonymousBuffer, SharedMemoryHandle};
use libipc_rust::wire::EndpointMessage;
use libmedia_rust::subsampling::Subsampling;
use libmedia_rust::video_frame_metadata::frame_plane_layout;
use std::cell::RefCell;

struct ReceivedFrame {
    width: i32,
    height: i32,
    duration: Option<Duration>,
    captured_at: MonotonicTime,
    sender_id: u64,
    shared_memory: Option<AnonymousBuffer>,
    has_surface: bool,
    loan: *mut FrameLoan,
}

#[derive(Default)]
struct Received {
    opened: Vec<FfiSurfaceKind>,
    open_failures: Vec<FfiOpenFailure>,
    frames: Vec<ReceivedFrame>,
    muted: Vec<bool>,
    ended: usize,
    destroyed: bool,
}

type SharedReceived = RefCell<Received>;

fn received_of(context: *mut c_void) -> &'static SharedReceived {
    // SAFETY: The context is the one that events_for() leaked, which lives until the end of the test.
    unsafe { &*context.cast::<SharedReceived>() }
}

#[cfg(unix)]
fn adopt_shared_memory(handle: isize) -> SharedMemoryHandle {
    use std::os::fd::FromRawFd;
    // SAFETY: The client hands the descriptor over.
    unsafe { SharedMemoryHandle::from_raw_fd(handle as i32) }
}

#[cfg(windows)]
fn adopt_shared_memory(handle: isize) -> SharedMemoryHandle {
    use std::os::windows::io::FromRawHandle;
    // SAFETY: The client hands the handle over.
    unsafe { SharedMemoryHandle::from_raw_handle(handle as *mut c_void) }
}

unsafe extern "C" fn opened(context: *mut c_void, kind: FfiSurfaceKind) {
    received_of(context).borrow_mut().opened.push(kind);
}

unsafe extern "C" fn open_failed(context: *mut c_void, failure: FfiOpenFailure) {
    received_of(context).borrow_mut().open_failures.push(failure);
}

unsafe extern "C" fn frame_captured(context: *mut c_void, frame: *const FfiLentFrame) {
    // SAFETY: The frame lives for the call.
    let frame = unsafe { &*frame };
    let shared_memory = (frame.shared_memory != -1).then(|| AnonymousBuffer {
        shared_memory: Some((frame.shared_memory_size, adopt_shared_memory(frame.shared_memory))),
    });
    received_of(context).borrow_mut().frames.push(ReceivedFrame {
        width: frame.width,
        height: frame.height,
        duration: Duration::from_shared_memory_representation(frame.duration),
        captured_at: MonotonicTime::from_nanoseconds(frame.captured_at_in_nanoseconds),
        sender_id: frame.sender_id,
        shared_memory,
        has_surface: !frame.surface.is_null(),
        loan: frame.loan,
    });
}

unsafe extern "C" fn muted_changed(context: *mut c_void, muted: bool) {
    received_of(context).borrow_mut().muted.push(muted);
}

unsafe extern "C" fn ended(context: *mut c_void) {
    received_of(context).borrow_mut().ended += 1;
}

unsafe extern "C" fn destroy(context: *mut c_void) {
    received_of(context).borrow_mut().destroyed = true;
}

fn events_for(received: &'static SharedReceived) -> FfiStreamEvents {
    FfiStreamEvents {
        context: (&raw const *received).cast_mut().cast(),
        opened,
        open_failed,
        frame_captured,
        muted_changed,
        ended,
        destroy,
    }
}

fn leak_received() -> &'static SharedReceived {
    Box::leak(Box::new(RefCell::new(Received::default())))
}

fn configuration() -> FfiStreamConfiguration {
    FfiStreamConfiguration {
        has_max_width: true,
        max_width: 640,
        has_max_height: false,
        max_height: 0,
        has_max_frame_rate: true,
        max_frame_rate: 4.0,
        show_cursor: false,
    }
}

// Takes what the stream posted to open.
fn open_and_wait_until_opened(received: &'static SharedReceived) -> (*const CaptureStream, Vec<messages::OpenStream>) {
    let stream = screen_capture_stream_open(3, configuration(), events_for(received));
    assert!(!stream.is_null());
    let opened_streams = take_posted::<messages::OpenStream>();
    send_from_server(screen_capture_client::messages::StreamOpened {
        stream_id: 1,
        kind: SurfaceKind::Window,
    });
    assert!(pump_until(|| !received.borrow().opened.is_empty()));
    assert_eq!(received.borrow().opened, [FfiSurfaceKind::Window]);
    (stream, opened_streams)
}

#[test]
fn a_stream_is_opened_with_the_configuration_that_cpp_gives() {
    let received = leak_received();
    let (stream, opened_streams) = open_and_wait_until_opened(received);
    assert_eq!(opened_streams.len(), 1);
    assert_eq!(opened_streams[0].session_id, 3);
    assert_eq!(
        opened_streams[0].configuration,
        StreamConfiguration {
            max_width: Some(640),
            max_height: None,
            max_frame_rate: Some(4.0),
            show_cursor: false,
        }
    );

    // SAFETY: The stream is the one opened above, which this gives up.
    unsafe { screen_capture_stream_release(stream) };
    assert!(received.borrow().destroyed);
    assert_eq!(take_posted_message_ids(), [messages::CloseStream::MESSAGE_ID]);
}

#[test]
fn a_configuration_that_the_server_would_refuse_opens_no_stream() {
    let received = leak_received();
    let refused = FfiStreamConfiguration {
        has_max_height: true,
        max_height: 0,
        ..configuration()
    };
    assert!(screen_capture_stream_open(1, refused, events_for(received)).is_null());
    assert!(received.borrow().destroyed);
}

#[test]
fn cpp_takes_over_the_shared_memory_and_the_loan_of_a_frame() {
    let received = leak_received();
    let (stream, _) = open_and_wait_until_opened(received);
    send_from_server(frame(1, 1));
    assert!(pump_until(|| !received.borrow().frames.is_empty()));

    let frame = received.borrow_mut().frames.pop().unwrap();
    assert_eq!((frame.width, frame.height), (FRAME_SIZE.width(), FRAME_SIZE.height()));
    assert_eq!(frame.duration, Some(Duration::from_milliseconds(250)));
    assert_eq!(frame.captured_at, MonotonicTime::from_nanoseconds(1_000_000_000));
    assert!(frame.sender_id > 0);
    assert!(!frame.has_surface);
    let layout = frame_plane_layout(FRAME_SIZE, 8, Subsampling::yuv420(), false).unwrap();
    let mapping = frame.shared_memory.as_ref().unwrap().map_read_only().unwrap();
    assert_eq!(mapping.len(), layout.total_byte_count);
    // SAFETY: The stream is a live one.
    assert_eq!(unsafe { &*stream }.lent_frame_count(), 1);
    assert!(take_posted_message_ids().is_empty());

    // SAFETY: The loan is the one that C++ took over, which it gives back once.
    unsafe { screen_capture_frame_loan_release(frame.loan) };
    let released: Vec<u64> = take_posted::<messages::ReleaseFrame>()
        .into_iter()
        .map(|release| release.frame_id)
        .collect();
    assert_eq!(released, [1]);

    // SAFETY: The stream is the one opened above, which this gives up.
    unsafe { screen_capture_stream_release(stream) };
}

#[test]
fn the_stream_says_muting_and_its_end_to_cpp_then_lets_go_of_the_context() {
    let received = leak_received();
    let (stream, _) = open_and_wait_until_opened(received);
    send_from_server(screen_capture_client::messages::StreamMutedChanged {
        stream_id: 1,
        muted: true,
    });
    send_from_server(screen_capture_client::messages::StreamEnded { stream_id: 1 });
    assert!(pump_until(|| received.borrow().ended == 1));
    assert_eq!(received.borrow().muted, [true]);
    assert!(received.borrow().destroyed);

    // SAFETY: The stream is the one opened above, which this gives up.
    unsafe { screen_capture_stream_release(stream) };
    assert!(take_posted_message_ids().is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn a_frame_in_a_surface_lends_cpp_the_surface_for_the_call() {
    use libmedia_rust::test_support::io_surface::create_test_io_surface;
    use libmedia_rust::video_frame::VideoFramePixels;
    use libmedia_rust::video_surface::VideoSurface;
    use std::sync::Arc;

    let Some(io_surface) = create_test_io_surface(64, 36, b"420v") else {
        return;
    };
    let received = leak_received();
    let (stream, _) = open_and_wait_until_opened(received);
    let mut message = frame(1, 1);
    message.pixels = VideoFramePixels::Surface(Arc::new(VideoSurface::create(io_surface).unwrap()));
    send_from_server(message);
    assert!(pump_until(|| !received.borrow().frames.is_empty()));

    let frame = received.borrow_mut().frames.pop().unwrap();
    assert!(frame.has_surface);
    assert!(frame.shared_memory.is_none());
    // SAFETY: The loan is the one that C++ took over, which it gives back once.
    unsafe { screen_capture_frame_loan_release(frame.loan) };
    assert_eq!(take_posted::<messages::ReleaseFrame>().len(), 1);

    // SAFETY: The stream is the one opened above, which this gives up.
    unsafe { screen_capture_stream_release(stream) };
}
