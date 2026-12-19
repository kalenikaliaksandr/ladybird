/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use crate::backend::{
    OpenStreamError, SelectionCompletion, SelectionOptions, StreamConfiguration, SurfaceKind, SyntheticSelection,
    TestHooks, UnavailableBackend,
};
use crate::ipc_types::{
    ScreenCapture_ChosenSource, ScreenCapture_SelectionOptions, ScreenCapture_StreamOpenFailure,
    screen_capture_server::messages as renderer_messages, screen_capture_server_control::messages as hub_messages,
};
use crate::synthetic_backend::{
    self, MONITOR_COLOR, MONITOR_SIZE, SyntheticBackend, SyntheticFrameTicker, WINDOW_COLOR, WINDOW_SIZE, Yuv,
};
use ak::time::Duration;
use libcore_rust::test_support::{ManuallyPumpedEventLoop, TimeLimit};
use libipc_rust::wire::Endpoint;
use libmedia_rust::color::coding_independent_code_points::{
    ColorPrimaries, MatrixCoefficients, TransferCharacteristics, VideoFullRangeFlag,
};
use libmedia_rust::gfx::Size;
use libmedia_rust::subsampling::Subsampling;
use libmedia_rust::video_frame::VideoFramePixels;
use libmedia_rust::video_frame_metadata::frame_plane_layout;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::atomic::AtomicBool;

type HubMessage = screen_capture_server_control_client::Message;
type RendererMessage = screen_capture_client::Message;
type HubPeer = Peer<screen_capture_server_control_client::Endpoint, screen_capture_server_control::Endpoint>;
type RendererPeer = Peer<screen_capture_client::Endpoint, screen_capture_server::Endpoint>;

thread_local! {
    static TERMINATION_STATUS: Cell<Option<i32>> = const { Cell::new(None) };
}

// A unit test runs on a thread of the test process, so it records the termination instead of ending the process.
fn record_termination(status: i32) {
    TERMINATION_STATUS.set(Some(status));
}

// Hub's or the renderer's end of a connection, which sends what a test scripts and takes what the server sends.
struct Peer<Local: Endpoint, Remote: Endpoint> {
    transport: Transport,
    arrived: VecDeque<Local::Message>,
    endpoints: PhantomData<fn() -> Remote>,
}

impl<Local: Endpoint, Remote: Endpoint> Peer<Local, Remote> {
    fn new(transport: Transport) -> Self {
        Self {
            transport,
            arrived: VecDeque::new(),
            endpoints: PhantomData,
        }
    }

    fn post<Message: EndpointMessage<Endpoint = Remote>>(&self, message: Message) {
        let (bytes, attachments) = message.encode_message().unwrap();
        self.transport.post_message(bytes, attachments).unwrap();
    }

    // Queues the messages that arrived, and returns the responses to this end's requests among them.
    fn take_incoming(&mut self) -> Vec<Remote::Message> {
        let mut responses = Vec::new();
        for message in self.transport.take_incoming().0 {
            let (bytes, attachments) = message.into_parts();
            let bytes: &[u8] = bytes.as_ref();
            if bytes.starts_with(&Local::MAGIC.to_ne_bytes()) {
                self.arrived.push_back(Local::decode(bytes, attachments).unwrap());
            } else {
                responses.push(Remote::decode(bytes, attachments).unwrap());
            }
        }
        responses
    }

    fn disconnect(&self) {
        self.transport.close();
    }
}

struct ReceivedFrame {
    stream_id: u64,
    frame_id: u64,
    metadata: VideoFrameMetadata,
    pixels: VideoFramePixels,
    captured_at: MonotonicTime,
}

impl ReceivedFrame {
    fn size(&self) -> Size<u32> {
        self.metadata.size.to_type()
    }

    // The first and last samples of each plane, which the whole plane holds for a solid colour.
    fn colors(&self) -> [Yuv; 2] {
        let VideoFramePixels::SharedMemory(buffer) = &self.pixels else {
            panic!("A synthetic frame is in shared memory");
        };
        let mapping = buffer.map_read_only().unwrap();
        let layout = frame_plane_layout(self.metadata.size, 8, Subsampling::yuv420(), false).unwrap();
        let sample_at = |offset: usize| {
            let mut sample = [0u8];
            mapping.copy_to(offset, &mut sample).unwrap();
            sample[0]
        };
        let last_of = |offset: usize, size: usize| sample_at(offset + size - 1);
        [
            Yuv {
                y: sample_at(0),
                u: sample_at(layout.u_offset),
                v: sample_at(layout.v_offset),
            },
            Yuv {
                y: last_of(0, layout.y_size),
                u: last_of(layout.u_offset, layout.u_size),
                v: last_of(layout.v_offset, layout.v_size),
            },
        ]
    }
}

fn hub_message_name(message: &HubMessage) -> &'static str {
    match message {
        HubMessage::SourceSelected(_) => "source_selected",
        HubMessage::SelectionFailed(_) => "selection_failed",
        HubMessage::SessionEnded(_) => "session_ended",
    }
}

fn renderer_message_name(message: &RendererMessage) -> &'static str {
    match message {
        RendererMessage::StreamOpened(_) => "stream_opened",
        RendererMessage::StreamOpenFailed(_) => "stream_open_failed",
        RendererMessage::FrameCaptured(_) => "frame_captured",
        RendererMessage::StreamMutedChanged(_) => "stream_muted_changed",
        RendererMessage::StreamEnded(_) => "stream_ended",
    }
}

fn expect_source_selected(message: HubMessage) -> (u64, SurfaceKind, String) {
    let HubMessage::SourceSelected(message) = message else {
        panic!("Hub heard {} rather than source_selected", hub_message_name(&message));
    };
    let label = message.source.label.into_string().unwrap();
    (message.session_id, message.source.kind, label)
}

fn expect_selection_failed(message: HubMessage) -> (u64, ScreenCapture_SelectionFailure) {
    let HubMessage::SelectionFailed(message) = message else {
        panic!("Hub heard {} rather than selection_failed", hub_message_name(&message));
    };
    (message.session_id, message.failure)
}

fn expect_session_ended(message: HubMessage) -> (u64, SessionEndReason) {
    let HubMessage::SessionEnded(message) = message else {
        panic!("Hub heard {} rather than session_ended", hub_message_name(&message));
    };
    (message.session_id, message.reason)
}

fn expect_stream_opened(message: RendererMessage) -> (u64, SurfaceKind) {
    let RendererMessage::StreamOpened(message) = message else {
        panic!(
            "The renderer heard {} rather than stream_opened",
            renderer_message_name(&message)
        );
    };
    (message.stream_id, message.kind)
}

fn expect_stream_open_failed(message: RendererMessage) -> (u64, ScreenCapture_StreamOpenFailure) {
    let RendererMessage::StreamOpenFailed(message) = message else {
        panic!(
            "The renderer heard {} rather than stream_open_failed",
            renderer_message_name(&message)
        );
    };
    (message.stream_id, message.failure)
}

fn expect_frame(message: RendererMessage) -> ReceivedFrame {
    let RendererMessage::FrameCaptured(message) = message else {
        panic!(
            "The renderer heard {} rather than frame_captured",
            renderer_message_name(&message)
        );
    };
    ReceivedFrame {
        stream_id: message.stream_id,
        frame_id: message.frame_id,
        metadata: message.metadata,
        pixels: message.pixels,
        captured_at: message.captured_at,
    }
}

fn expect_stream_muted_changed(message: RendererMessage) -> (u64, bool) {
    let RendererMessage::StreamMutedChanged(message) = message else {
        panic!(
            "The renderer heard {} rather than stream_muted_changed",
            renderer_message_name(&message)
        );
    };
    (message.stream_id, message.muted)
}

fn expect_stream_ended(message: RendererMessage) -> u64 {
    let RendererMessage::StreamEnded(message) = message else {
        panic!(
            "The renderer heard {} rather than stream_ended",
            renderer_message_name(&message)
        );
    };
    message.stream_id
}

fn offering_both() -> ScreenCapture_SelectionOptions {
    ScreenCapture_SelectionOptions {
        offer_monitors: true,
        offer_windows: true,
    }
}

fn chosen(kind: SurfaceKind, label: &str) -> ScreenCapture_ChosenSource {
    ScreenCapture_ChosenSource {
        kind,
        label: label.into(),
        platform_payload: Vec::new(),
    }
}

fn unconstrained() -> StreamConfiguration {
    StreamConfiguration {
        max_width: None,
        max_height: None,
        max_frame_rate: None,
        show_cursor: true,
    }
}

fn at_most(max_width: Option<u32>, max_height: Option<u32>) -> StreamConfiguration {
    StreamConfiguration {
        max_width,
        max_height,
        ..unconstrained()
    }
}

impl Service {
    fn flush_for_testing(&self) {
        self.hub.flush();
        if let Some(renderer) = self.renderer.get() {
            renderer.connection.flush();
        }
    }

    fn lent_frame_count(&self) -> usize {
        self.state.borrow().lent_frames.len()
    }
}

// The server on the event loop of the test's thread, with Hub's end of its control connection and, once it is connected,
// the renderer's end of its other one.
struct Harness {
    event_loop: Arc<ManuallyPumpedEventLoop>,
    service: Rc<Service>,
    hub: HubPeer,
    renderer: Option<RendererPeer>,
    ticker: Option<SyntheticFrameTicker>,
}

impl Harness {
    // With synthetic sources, whose frames the test makes with tick().
    fn new() -> Self {
        let (backend, ticker) = SyntheticBackend::with_manual_frames();
        let mut harness = Self::with_backend(Box::new(backend));
        harness.ticker = Some(ticker);
        harness
    }

    fn with_backend(backend: Box<dyn Backend>) -> Self {
        let event_loop = ManuallyPumpedEventLoop::create();
        let (transport, hub_handle) = Transport::create_paired().unwrap();
        let service = Service::construct(transport, event_loop.handle(), backend, record_termination);
        Self {
            event_loop,
            service,
            hub: Peer::new(Transport::from_handle(hub_handle).unwrap()),
            renderer: None,
            ticker: None,
        }
    }

    fn pump_until(&mut self, what: &str, mut condition: impl FnMut(&mut Self) -> bool) {
        let time_limit = TimeLimit::start();
        while !condition(self) {
            assert!(!time_limit.has_passed(), "Timed out waiting until {what}");
            self.event_loop.pump();
            std::thread::yield_now();
        }
    }

    // Runs what is queued on the event loop, and takes everything the server sent so far.
    fn settle(&mut self) {
        while self.event_loop.pump() > 0 {}
        self.service.flush_for_testing();
        self.hub.transport.wait_until_incoming_is_current();
        let responses = self.hub.take_incoming();
        assert!(responses.is_empty());
        if let Some(renderer) = &mut self.renderer {
            renderer.transport.wait_until_incoming_is_current();
            let responses = renderer.take_incoming();
            assert!(responses.is_empty());
        }
    }

    fn renderer(&mut self) -> &mut RendererPeer {
        self.renderer.as_mut().expect("The renderer is connected")
    }

    fn connect_renderer(&mut self) {
        self.hub.post(hub_messages::ConnectNewClient);
        let mut response = None;
        self.pump_until("the server answers connect_new_client", |harness| {
            response = harness.hub.take_incoming().pop();
            response.is_some()
        });
        let Some(screen_capture_server_control::Message::ConnectNewClientResponse(response)) = response else {
            panic!("Hub was answered with something other than a connection");
        };
        let handle = response.handle.expect("The server connected the renderer");
        self.renderer = Some(Peer::new(Transport::from_handle(handle.0).unwrap()));
    }

    fn next_hub_message(&mut self) -> HubMessage {
        let mut message = None;
        self.pump_until("Hub hears from the server", |harness| {
            assert!(harness.hub.take_incoming().is_empty());
            message = harness.hub.arrived.pop_front();
            message.is_some()
        });
        message.unwrap()
    }

    fn next_renderer_message(&mut self) -> RendererMessage {
        let mut message = None;
        self.pump_until("the renderer hears from the server", |harness| {
            let renderer = harness.renderer();
            assert!(renderer.take_incoming().is_empty());
            message = renderer.arrived.pop_front();
            message.is_some()
        });
        message.unwrap()
    }

    fn assert_hub_heard_nothing_more(&mut self) {
        self.settle();
        if let Some(message) = self.hub.arrived.front() {
            panic!("Hub heard {}", hub_message_name(message));
        }
    }

    fn assert_renderer_heard_nothing_more(&mut self) {
        self.settle();
        if let Some(message) = self.renderer().arrived.front() {
            panic!("The renderer heard {}", renderer_message_name(message));
        }
    }

    fn take_frames(&mut self) -> Vec<ReceivedFrame> {
        self.settle();
        self.renderer().arrived.drain(..).map(expect_frame).collect()
    }

    fn select(&mut self, session_id: u64, selection: SyntheticSelection) -> (SurfaceKind, String) {
        self.hub.post(hub_messages::SetNextSyntheticSelection { selection });
        self.hub.post(hub_messages::StartSelection {
            session_id,
            options: offering_both(),
        });
        let (selected_session_id, kind, label) = expect_source_selected(self.next_hub_message());
        assert_eq!(selected_session_id, session_id);
        (kind, label)
    }

    fn start_pending_selection(&mut self, session_id: u64) {
        self.hub.post(hub_messages::SetNextSyntheticSelection {
            selection: SyntheticSelection::StaysPending,
        });
        self.hub.post(hub_messages::StartSelection {
            session_id,
            options: offering_both(),
        });
    }

    fn post_open_stream(&mut self, stream_id: u64, session_id: u64, configuration: StreamConfiguration) {
        self.renderer().post(renderer_messages::OpenStream {
            stream_id,
            session_id,
            configuration,
        });
    }

    fn open_stream(&mut self, stream_id: u64, session_id: u64, configuration: StreamConfiguration) -> SurfaceKind {
        self.post_open_stream(stream_id, session_id, configuration);
        let (opened_stream_id, kind) = expect_stream_opened(self.next_renderer_message());
        assert_eq!(opened_stream_id, stream_id);
        kind
    }

    fn tick(&mut self) -> MonotonicTime {
        self.ticker.as_ref().unwrap().tick()
    }

    fn next_frame(&mut self) -> ReceivedFrame {
        expect_frame(self.next_renderer_message())
    }

    fn release(&mut self, frame_id: u64) {
        self.renderer().post(renderer_messages::ReleaseFrame { frame_id });
    }

    fn frames_out(&self) -> usize {
        self.ticker.as_ref().unwrap().frames_out()
    }

    fn wait_until_renderer_is_disconnected(&mut self) {
        self.pump_until("the server disconnects the renderer", |harness| {
            harness.service.renderer_is_gone.get()
        });
        let renderer = self.renderer.take().unwrap();
        renderer.transport.wait_until_readable(None);
        assert!(!renderer.transport.is_open());
    }

    fn wait_until_server_ends(&mut self) {
        self.pump_until("the server ends", |_| TERMINATION_STATUS.get().is_some());
        assert_eq!(TERMINATION_STATUS.take(), Some(0));
    }
}

#[test]
fn a_selection_tells_hub_the_kind_and_label_of_the_source() {
    let mut harness = Harness::new();

    harness.hub.post(hub_messages::StartSelection {
        session_id: 1,
        options: offering_both(),
    });
    assert_eq!(
        expect_source_selected(harness.next_hub_message()),
        (1, SurfaceKind::Monitor, synthetic_backend::MONITOR_LABEL.to_string())
    );

    harness.hub.post(hub_messages::StartSelection {
        session_id: 2,
        options: ScreenCapture_SelectionOptions {
            offer_monitors: false,
            offer_windows: true,
        },
    });
    assert_eq!(
        expect_source_selected(harness.next_hub_message()),
        (2, SurfaceKind::Window, synthetic_backend::WINDOW_LABEL.to_string())
    );

    assert_eq!(
        harness.select(3, SyntheticSelection::Window),
        (SurfaceKind::Window, synthetic_backend::WINDOW_LABEL.to_string())
    );
    assert_eq!(
        harness.select(4, SyntheticSelection::Monitor),
        (SurfaceKind::Monitor, synthetic_backend::MONITOR_LABEL.to_string())
    );
}

#[test]
fn a_selection_that_does_not_succeed_tells_hub_why() {
    let mut harness = Harness::new();

    harness.hub.post(hub_messages::SetNextSyntheticSelection {
        selection: SyntheticSelection::CancelledByUser,
    });
    harness.hub.post(hub_messages::StartSelection {
        session_id: 1,
        options: offering_both(),
    });
    assert_eq!(
        expect_selection_failed(harness.next_hub_message()),
        (1, ScreenCapture_SelectionFailure::CancelledByUser)
    );

    harness.hub.post(hub_messages::SetNextSyntheticSelection {
        selection: SyntheticSelection::Failure,
    });
    harness.hub.post(hub_messages::StartSelection {
        session_id: 2,
        options: offering_both(),
    });
    assert_eq!(
        expect_selection_failed(harness.next_hub_message()),
        (2, ScreenCapture_SelectionFailure::Failed)
    );

    // The user cannot select a kind of source that was not offered.
    harness.hub.post(hub_messages::SetNextSyntheticSelection {
        selection: SyntheticSelection::Window,
    });
    harness.hub.post(hub_messages::StartSelection {
        session_id: 3,
        options: ScreenCapture_SelectionOptions {
            offer_monitors: true,
            offer_windows: false,
        },
    });
    assert_eq!(
        expect_selection_failed(harness.next_hub_message()),
        (3, ScreenCapture_SelectionFailure::Failed)
    );
}

#[test]
fn a_server_without_a_way_to_capture_says_so() {
    let mut harness = Harness::with_backend(Box::new(UnavailableBackend));
    harness.hub.post(hub_messages::StartSelection {
        session_id: 1,
        options: offering_both(),
    });
    assert_eq!(
        expect_selection_failed(harness.next_hub_message()),
        (1, ScreenCapture_SelectionFailure::NotAvailable)
    );
}

#[test]
fn a_source_chosen_elsewhere_is_taken_as_selected_by_its_label() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.hub.post(hub_messages::UseChosenSource {
        session_id: 1,
        source: chosen(SurfaceKind::Window, "Notes"),
        platform_file: None,
    });
    assert_eq!(
        expect_source_selected(harness.next_hub_message()),
        (1, SurfaceKind::Window, "Notes".to_string())
    );
    // The synthetic backend has no use for what names a source of the platform.
    harness.hub.post(hub_messages::UseChosenSource {
        session_id: 2,
        source: ScreenCapture_ChosenSource {
            platform_payload: vec![0x2a; 8],
            ..chosen(SurfaceKind::Monitor, "Screen 1")
        },
        platform_file: None,
    });
    assert_eq!(
        expect_source_selected(harness.next_hub_message()),
        (2, SurfaceKind::Monitor, "Screen 1".to_string())
    );

    // Its streams capture the synthetic source of its kind, until Hub ends it as it ends a selected one.
    assert_eq!(harness.open_stream(1, 1, unconstrained()), SurfaceKind::Window);
    harness.tick();
    let frame = harness.next_frame();
    assert_eq!(frame.size(), WINDOW_SIZE);
    assert_eq!(frame.colors(), [WINDOW_COLOR, WINDOW_COLOR]);
    harness.hub.post(hub_messages::EndSession { session_id: 1 });
    assert_eq!(expect_stream_ended(harness.next_renderer_message()), 1);
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::EndedByHub)
    );
    assert_eq!(harness.open_stream(2, 2, unconstrained()), SurfaceKind::Monitor);
}

#[test]
fn a_server_whose_platform_selects_in_its_own_picker_refuses_a_chosen_source() {
    let mut harness = Harness::with_backend(Box::new(UnavailableBackend));
    harness.hub.post(hub_messages::UseChosenSource {
        session_id: 1,
        source: chosen(SurfaceKind::Window, "Notes"),
        platform_file: None,
    });
    assert_eq!(
        expect_selection_failed(harness.next_hub_message()),
        (1, ScreenCapture_SelectionFailure::NotAvailable)
    );
}

#[test]
fn chosen_sources_share_the_bound_and_the_ids_of_selected_ones() {
    let mut harness = Harness::new();
    for session_id in 1..=MAX_LIVE_SESSIONS as u64 {
        harness.start_pending_selection(session_id);
    }
    let one_too_many = MAX_LIVE_SESSIONS as u64 + 1;
    harness.hub.post(hub_messages::UseChosenSource {
        session_id: one_too_many,
        source: chosen(SurfaceKind::Monitor, "Screen 1"),
        platform_file: None,
    });
    assert_eq!(
        expect_selection_failed(harness.next_hub_message()),
        (one_too_many, ScreenCapture_SelectionFailure::Failed)
    );

    harness.hub.post(hub_messages::CancelSelection { session_id: 1 });
    expect_selection_failed(harness.next_hub_message());
    harness.hub.post(hub_messages::UseChosenSource {
        session_id: one_too_many + 1,
        source: chosen(SurfaceKind::Monitor, "Screen 1"),
        platform_file: None,
    });
    expect_source_selected(harness.next_hub_message());

    // A session that was answered stays as it is when Hub cancels it.
    harness.hub.post(hub_messages::CancelSelection {
        session_id: one_too_many + 1,
    });
    harness.assert_hub_heard_nothing_more();

    // An id that a selection used is not used again for a chosen source.
    harness.hub.post(hub_messages::UseChosenSource {
        session_id: 2,
        source: chosen(SurfaceKind::Monitor, "Screen 1"),
        platform_file: None,
    });
    harness.wait_until_server_ends();
}

#[test]
fn hub_cancels_a_pending_selection_once() {
    let mut harness = Harness::new();
    harness.start_pending_selection(1);
    harness.hub.post(hub_messages::CancelSelection { session_id: 1 });
    assert_eq!(
        expect_selection_failed(harness.next_hub_message()),
        (1, ScreenCapture_SelectionFailure::CancelledByHub)
    );

    harness.hub.post(hub_messages::CancelSelection { session_id: 1 });
    harness.hub.post(hub_messages::EndSession { session_id: 1 });
    harness.select(2, SyntheticSelection::Monitor);
    harness.assert_hub_heard_nothing_more();
}

#[test]
fn ending_a_pending_selection_cancels_it() {
    let mut harness = Harness::new();
    harness.start_pending_selection(1);
    harness.hub.post(hub_messages::EndSession { session_id: 1 });
    assert_eq!(
        expect_selection_failed(harness.next_hub_message()),
        (1, ScreenCapture_SelectionFailure::CancelledByHub)
    );
    harness.select(2, SyntheticSelection::Monitor);
    harness.assert_hub_heard_nothing_more();
}

#[test]
fn cancelling_a_selection_that_was_answered_leaves_its_session() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Window);
    harness.hub.post(hub_messages::CancelSelection { session_id: 1 });
    assert_eq!(harness.open_stream(1, 1, unconstrained()), SurfaceKind::Window);
    harness.assert_hub_heard_nothing_more();
}

#[test]
fn hub_has_a_bounded_number_of_live_sessions() {
    let mut harness = Harness::new();
    for session_id in 1..=MAX_LIVE_SESSIONS as u64 {
        harness.start_pending_selection(session_id);
    }
    let one_too_many = MAX_LIVE_SESSIONS as u64 + 1;
    harness.hub.post(hub_messages::StartSelection {
        session_id: one_too_many,
        options: offering_both(),
    });
    assert_eq!(
        expect_selection_failed(harness.next_hub_message()),
        (one_too_many, ScreenCapture_SelectionFailure::Failed)
    );

    harness.hub.post(hub_messages::CancelSelection { session_id: 1 });
    expect_selection_failed(harness.next_hub_message());
    harness.select(one_too_many + 1, SyntheticSelection::Monitor);
}

#[test]
fn hub_reusing_a_session_id_ends_the_server() {
    let mut harness = Harness::new();
    harness.select(1, SyntheticSelection::Monitor);
    harness.hub.post(hub_messages::StartSelection {
        session_id: 1,
        options: offering_both(),
    });
    harness.wait_until_server_ends();
}

#[test]
fn hub_offering_no_kind_of_source_ends_the_server() {
    let mut harness = Harness::new();
    harness.hub.post(hub_messages::StartSelection {
        session_id: 1,
        options: ScreenCapture_SelectionOptions {
            offer_monitors: false,
            offer_windows: false,
        },
    });
    harness.wait_until_server_ends();
}

#[test]
fn the_server_ends_once_hub_is_gone() {
    let mut harness = Harness::new();
    harness.hub.disconnect();
    harness.wait_until_server_ends();
}

#[test]
fn the_server_connects_one_renderer() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.hub.post(hub_messages::ConnectNewClient);
    harness.wait_until_server_ends();
}

#[test]
fn test_hooks_are_refused_without_synthetic_sources() {
    let hooks: [fn(&HubPeer); 4] = [
        |hub| {
            hub.post(hub_messages::SetNextSyntheticSelection {
                selection: SyntheticSelection::Window,
            });
        },
        |hub| {
            hub.post(hub_messages::EndSyntheticSource {
                session_id: 1,
                end: SourceEnd::Gone,
            });
        },
        |hub| {
            hub.post(hub_messages::SetSyntheticSourceMuted {
                session_id: 1,
                muted: true,
            });
        },
        |hub| {
            hub.post(hub_messages::ResizeSyntheticSource {
                session_id: 1,
                width: 640,
                height: 480,
            });
        },
    ];
    for post_hook in hooks {
        let mut harness = Harness::with_backend(Box::new(UnavailableBackend));
        post_hook(&harness.hub);
        harness.wait_until_server_ends();
    }
}

#[test]
fn a_renderer_cannot_open_a_session_that_hub_never_granted() {
    let scripts: [fn(&mut Harness); 2] = [
        |harness| harness.start_pending_selection(1),
        |harness| {
            harness.hub.post(hub_messages::SetNextSyntheticSelection {
                selection: SyntheticSelection::Failure,
            });
            harness.hub.post(hub_messages::StartSelection {
                session_id: 1,
                options: offering_both(),
            });
            expect_selection_failed(harness.next_hub_message());
        },
    ];
    for script in scripts {
        let mut harness = Harness::new();
        // NB: The server handles Hub's messages in order, so it has started the session by the time it answers the
        //     connection of the renderer, while a session it never started is no misbehaviour to name.
        script(&mut harness);
        harness.connect_renderer();
        harness.post_open_stream(1, 1, unconstrained());
        harness.wait_until_renderer_is_disconnected();
        harness.assert_hub_heard_nothing_more();
    }
}

#[test]
fn opening_a_session_that_ended_fails() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.hub.post(hub_messages::EndSession { session_id: 1 });
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::EndedByHub)
    );

    harness.post_open_stream(1, 1, unconstrained());
    assert_eq!(
        expect_stream_open_failed(harness.next_renderer_message()),
        (1, ScreenCapture_StreamOpenFailure::SessionEnded)
    );

    // The renderer was not found out for it.
    harness.select(2, SyntheticSelection::Monitor);
    harness.open_stream(2, 2, unconstrained());
}

#[test]
fn opening_a_session_that_this_server_never_started_fails_as_one_that_ended() {
    // Session 1 was granted on a server that went away, which this one replaced before the renderer opened it.
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(2, SyntheticSelection::Monitor);
    harness.open_stream(1, 2, unconstrained());

    harness.post_open_stream(2, 1, unconstrained());
    assert_eq!(
        expect_stream_open_failed(harness.next_renderer_message()),
        (2, ScreenCapture_StreamOpenFailure::SessionEnded)
    );

    // The renderer was not found out for it, and this server's own session goes on.
    harness.tick();
    assert_eq!(harness.next_frame().stream_id, 1);
    harness.open_stream(3, 2, unconstrained());
    assert!(!harness.service.renderer_is_gone.get());
    harness.assert_hub_heard_nothing_more();
}

#[test]
fn stream_ids_increase() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, unconstrained());
    harness.post_open_stream(1, 1, unconstrained());
    harness.wait_until_renderer_is_disconnected();

    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(5, 1, unconstrained());
    harness.post_open_stream(3, 1, unconstrained());
    harness.wait_until_renderer_is_disconnected();
}

#[test]
fn a_session_has_a_bounded_number_of_streams() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    for stream_id in 1..=MAX_STREAMS_PER_SESSION as u64 {
        harness.open_stream(stream_id, 1, unconstrained());
    }
    let one_too_many = MAX_STREAMS_PER_SESSION as u64 + 1;
    harness.post_open_stream(one_too_many, 1, unconstrained());
    assert_eq!(
        expect_stream_open_failed(harness.next_renderer_message()),
        (one_too_many, ScreenCapture_StreamOpenFailure::TooManyStreams)
    );
}

#[test]
fn naming_a_stream_that_was_never_opened_is_misbehavior() {
    let scripts: [fn(&RendererPeer); 2] = [
        |renderer| renderer.post(renderer_messages::CloseStream { stream_id: 1 }),
        |renderer| {
            renderer.post(renderer_messages::ReconfigureStream {
                stream_id: 1,
                configuration: unconstrained(),
            });
        },
    ];
    for script in scripts {
        let mut harness = Harness::new();
        harness.connect_renderer();
        script(harness.renderer());
        harness.wait_until_renderer_is_disconnected();
    }

    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, unconstrained());
    harness.renderer().post(renderer_messages::CloseStream { stream_id: 2 });
    harness.wait_until_renderer_is_disconnected();
}

#[test]
fn naming_a_stream_that_ended_is_not_misbehavior() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, unconstrained());
    harness.tick();
    let frame = harness.next_frame();
    harness.hub.post(hub_messages::EndSession { session_id: 1 });
    assert_eq!(expect_stream_ended(harness.next_renderer_message()), 1);
    expect_session_ended(harness.next_hub_message());

    harness.renderer().post(renderer_messages::ReconfigureStream {
        stream_id: 1,
        configuration: at_most(Some(64), None),
    });
    harness.renderer().post(renderer_messages::CloseStream { stream_id: 1 });
    harness.release(frame.frame_id);

    harness.select(2, SyntheticSelection::Monitor);
    harness.open_stream(2, 2, unconstrained());
    assert!(!harness.service.renderer_is_gone.get());
}

#[test]
fn frames_carry_their_size_colour_and_capture_time() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.select(2, SyntheticSelection::Window);
    harness.open_stream(1, 1, unconstrained());
    harness.open_stream(2, 2, unconstrained());

    let captured_at = harness.tick();
    let mut frames = harness.take_frames();
    frames.sort_by_key(|frame| frame.stream_id);
    assert_eq!(frames.len(), 2);
    let mut frame_ids: Vec<u64> = frames.iter().map(|frame| frame.frame_id).collect();
    frame_ids.sort_unstable();
    assert_eq!(frame_ids, [1, 2]);

    for (frame, stream_id, size, color) in [
        (&frames[0], 1, MONITOR_SIZE, MONITOR_COLOR),
        (&frames[1], 2, WINDOW_SIZE, WINDOW_COLOR),
    ] {
        assert_eq!(frame.stream_id, stream_id);
        assert_eq!(frame.size(), size);
        assert_eq!(frame.captured_at, captured_at);
        assert_eq!(frame.metadata.bit_depth, 8);
        assert_eq!(frame.metadata.subsampling, Subsampling::yuv420());
        assert!(frame.metadata.alpha_type.is_none());
        let cicp = frame.metadata.color_metadata.cicp;
        assert_eq!(cicp.color_primaries(), ColorPrimaries::BT709);
        assert_eq!(cicp.transfer_characteristics(), TransferCharacteristics::IEC61966);
        assert_eq!(cicp.matrix_coefficients(), MatrixCoefficients::BT601);
        assert_eq!(cicp.video_full_range_flag(), VideoFullRangeFlag::Studio);
        assert!(!frame.metadata.timestamp.is_negative());
        assert_eq!(
            frame.metadata.duration,
            Duration::from_seconds_f64(crate::frame_rate::DEFAULT_FRAME_RATE.recip())
        );
        assert_eq!(frame.colors(), [color, color]);
    }

    let next_captured_at = harness.tick();
    let frames = harness.take_frames();
    assert_eq!(frames.len(), 2);
    for frame in &frames {
        assert!(frame.frame_id > 2);
        assert_eq!(frame.captured_at, next_captured_at);
    }
}

#[test]
fn frames_made_on_another_thread_reach_the_renderer() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Window);
    harness.open_stream(1, 1, unconstrained());

    let ticker = harness.ticker.take().unwrap();
    let captured_at = std::thread::scope(|scope| scope.spawn(|| ticker.tick()).join().unwrap());
    let frame = harness.next_frame();
    assert_eq!(frame.captured_at, captured_at);
    assert_eq!(frame.colors(), [WINDOW_COLOR, WINDOW_COLOR]);
}

#[test]
fn a_stream_lends_a_bounded_number_of_frames_and_drops_the_rest() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, unconstrained());

    for _ in 0..MAX_LENT_FRAMES_PER_STREAM + 2 {
        harness.tick();
    }
    let frames = harness.take_frames();
    let frame_ids: Vec<u64> = frames.iter().map(|frame| frame.frame_id).collect();
    assert_eq!(frame_ids, [1, 2, 3]);
    assert_eq!(harness.frames_out(), MAX_LENT_FRAMES_PER_STREAM);

    harness.release(1);
    harness.pump_until("the server takes the frame back", |harness| {
        harness.service.lent_frame_count() == MAX_LENT_FRAMES_PER_STREAM - 1
    });
    harness.tick();
    harness.tick();
    let frame_ids: Vec<u64> = harness.take_frames().iter().map(|frame| frame.frame_id).collect();
    assert_eq!(frame_ids, [4]);

    for frame_id in 2..=4 {
        harness.release(frame_id);
    }
    harness.pump_until("the server takes the frames back", |harness| {
        harness.service.lent_frame_count() == 0
    });
    assert_eq!(harness.frames_out(), 0);
    harness.tick();
    assert_eq!(harness.next_frame().frame_id, 5);
}

#[test]
fn releasing_a_frame_that_was_never_lent_is_misbehavior() {
    for frame_id in [0, 1] {
        let mut harness = Harness::new();
        harness.connect_renderer();
        harness.release(frame_id);
        harness.wait_until_renderer_is_disconnected();
    }
}

#[test]
fn closing_a_stream_takes_back_its_frames() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, unconstrained());
    harness.open_stream(2, 1, unconstrained());
    harness.tick();
    harness.tick();
    let frames = harness.take_frames();
    assert_eq!(frames.len(), 4);
    assert_eq!(harness.frames_out(), 4);

    harness.renderer().post(renderer_messages::CloseStream { stream_id: 1 });
    harness.pump_until("the server takes the frames of the stream back", |harness| {
        harness.service.lent_frame_count() == 2
    });
    assert_eq!(harness.frames_out(), 2);

    // The renderer may still release them, and the other stream goes on.
    for frame in frames.iter().filter(|frame| frame.stream_id == 1) {
        harness.release(frame.frame_id);
    }
    harness.tick();
    let stream_ids: Vec<u64> = harness.take_frames().iter().map(|frame| frame.stream_id).collect();
    assert_eq!(stream_ids, [2]);
    harness.assert_hub_heard_nothing_more();
    assert!(!harness.service.renderer_is_gone.get());
}

#[test]
fn a_renderer_that_goes_away_has_its_frames_taken_back_and_its_sessions_ended() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.select(2, SyntheticSelection::Window);
    harness.open_stream(1, 1, unconstrained());
    harness.tick();
    harness.next_frame();
    assert_eq!(harness.frames_out(), 1);

    harness.renderer().disconnect();
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::RendererDisconnected)
    );
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (2, SessionEndReason::RendererDisconnected)
    );
    assert_eq!(harness.service.lent_frame_count(), 0);
    assert_eq!(harness.frames_out(), 0);
    harness.renderer = None;
    harness.assert_hub_heard_nothing_more();
}

#[test]
fn a_misbehaving_renderer_has_its_sessions_ended() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, unconstrained());
    harness.tick();
    harness.next_frame();

    harness.release(100);
    harness.wait_until_renderer_is_disconnected();
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::RendererDisconnected)
    );
    assert_eq!(harness.frames_out(), 0);
}

#[test]
fn frames_are_scaled_to_the_configuration_and_never_up() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, at_most(Some(640), None));
    harness.tick();
    let frame = harness.next_frame();
    assert_eq!(frame.size(), Size::new(640, 360));
    assert_eq!(frame.colors(), [MONITOR_COLOR, MONITOR_COLOR]);
    harness.release(frame.frame_id);

    for (configuration, size) in [
        (at_most(Some(640), Some(100)), Size::new(176, 100)),
        (at_most(Some(4000), Some(4000)), MONITOR_SIZE),
        (unconstrained(), MONITOR_SIZE),
        (at_most(None, Some(333)), Size::new(592, 332)),
    ] {
        harness.renderer().post(renderer_messages::ReconfigureStream {
            stream_id: 1,
            configuration,
        });
        harness.pump_until("the server reconfigures the stream", |harness| {
            harness.tick();
            harness.settle();
            let frames: Vec<ReceivedFrame> = harness.renderer().arrived.drain(..).map(expect_frame).collect();
            for frame in &frames {
                harness.release(frame.frame_id);
            }
            frames.last().is_some_and(|frame| frame.size() == size)
        });
    }
}

#[test]
fn a_frame_rate_sets_how_long_each_frame_lasts() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(
        1,
        1,
        StreamConfiguration {
            max_frame_rate: Some(10.0),
            ..unconstrained()
        },
    );
    harness.tick();
    assert_eq!(harness.next_frame().metadata.duration, Duration::from_milliseconds(100));
}

#[test]
fn a_configuration_that_makes_no_sense_is_misbehavior() {
    let configurations = [
        at_most(Some(0), None),
        at_most(None, Some(0)),
        StreamConfiguration {
            max_frame_rate: Some(0.0),
            ..unconstrained()
        },
        StreamConfiguration {
            max_frame_rate: Some(-30.0),
            ..unconstrained()
        },
        StreamConfiguration {
            max_frame_rate: Some(f64::NAN),
            ..unconstrained()
        },
        StreamConfiguration {
            max_frame_rate: Some(f64::INFINITY),
            ..unconstrained()
        },
    ];
    for configuration in configurations {
        let mut harness = Harness::new();
        harness.connect_renderer();
        harness.select(1, SyntheticSelection::Monitor);
        harness.post_open_stream(1, 1, configuration.clone());
        harness.wait_until_renderer_is_disconnected();

        let mut harness = Harness::new();
        harness.connect_renderer();
        harness.select(1, SyntheticSelection::Monitor);
        harness.open_stream(1, 1, unconstrained());
        harness.renderer().post(renderer_messages::ReconfigureStream {
            stream_id: 1,
            configuration,
        });
        harness.wait_until_renderer_is_disconnected();
    }
}

#[test]
fn a_muted_source_sends_no_frames_until_it_is_unmuted() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Window);
    harness.open_stream(1, 1, unconstrained());

    harness.hub.post(hub_messages::SetSyntheticSourceMuted {
        session_id: 1,
        muted: true,
    });
    assert_eq!(expect_stream_muted_changed(harness.next_renderer_message()), (1, true));
    harness.tick();
    harness.assert_renderer_heard_nothing_more();

    // A stream that opens while its source is muted starts muted.
    harness.open_stream(2, 1, unconstrained());
    assert_eq!(expect_stream_muted_changed(harness.next_renderer_message()), (2, true));

    harness.hub.post(hub_messages::SetSyntheticSourceMuted {
        session_id: 1,
        muted: false,
    });
    let mut unmuted_stream_ids = [
        expect_stream_muted_changed(harness.next_renderer_message()),
        expect_stream_muted_changed(harness.next_renderer_message()),
    ];
    unmuted_stream_ids.sort_unstable();
    assert_eq!(unmuted_stream_ids, [(1, false), (2, false)]);
    harness.tick();
    assert_eq!(harness.take_frames().len(), 2);
}

#[test]
fn a_resized_source_sends_frames_of_its_new_size() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Window);
    harness.open_stream(1, 1, unconstrained());
    harness.open_stream(2, 1, at_most(Some(320), None));

    harness.hub.post(hub_messages::ResizeSyntheticSource {
        session_id: 1,
        width: 1000,
        height: 400,
    });
    harness.pump_until("the source is resized", |harness| {
        harness.tick();
        let frames = harness.take_frames();
        for frame in &frames {
            harness.release(frame.frame_id);
        }
        frames.iter().any(|frame| frame.size() == Size::new(1000, 400))
    });
    harness.tick();
    let mut frames = harness.take_frames();
    frames.sort_by_key(|frame| frame.stream_id);
    let sizes: Vec<Size<u32>> = frames.iter().map(ReceivedFrame::size).collect();
    assert_eq!(sizes, [Size::new(1000, 400), Size::new(320, 128)]);
}

#[test]
fn resizing_a_source_to_a_size_no_frame_can_have_ends_the_server() {
    for (width, height) in [(0, 400), (400, 0), (40000, 400)] {
        let mut harness = Harness::new();
        harness.select(1, SyntheticSelection::Window);
        harness.hub.post(hub_messages::ResizeSyntheticSource {
            session_id: 1,
            width,
            height,
        });
        harness.wait_until_server_ends();
    }
}

#[test]
fn a_source_that_ends_ends_its_session_on_both_sides() {
    for (end, reason) in [
        (SourceEnd::Gone, SessionEndReason::SourceEnded),
        (SourceEnd::StoppedBySystem, SessionEndReason::StoppedBySystem),
        (SourceEnd::Failed, SessionEndReason::Failed),
    ] {
        let mut harness = Harness::new();
        harness.connect_renderer();
        harness.select(1, SyntheticSelection::Monitor);
        harness.open_stream(1, 1, unconstrained());
        harness.open_stream(2, 1, unconstrained());
        harness.tick();
        assert_eq!(harness.take_frames().len(), 2);

        harness
            .hub
            .post(hub_messages::EndSyntheticSource { session_id: 1, end });
        assert_eq!(expect_session_ended(harness.next_hub_message()), (1, reason));
        let mut ended_stream_ids = [
            expect_stream_ended(harness.next_renderer_message()),
            expect_stream_ended(harness.next_renderer_message()),
        ];
        ended_stream_ids.sort_unstable();
        assert_eq!(ended_stream_ids, [1, 2]);
        assert_eq!(harness.service.lent_frame_count(), 0);
        assert_eq!(harness.frames_out(), 0);
        harness.tick();
        harness.assert_renderer_heard_nothing_more();
        harness.assert_hub_heard_nothing_more();
    }
}

#[test]
fn a_source_that_ends_before_a_stream_opens_ends_its_session_as_one_opens() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Window);
    harness.hub.post(hub_messages::EndSyntheticSource {
        session_id: 1,
        end: SourceEnd::Gone,
    });
    harness.post_open_stream(1, 1, unconstrained());
    assert_eq!(
        expect_stream_open_failed(harness.next_renderer_message()),
        (1, ScreenCapture_StreamOpenFailure::SessionEnded)
    );
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::SourceEnded)
    );
}

#[test]
fn a_stream_that_fails_to_open_ends_a_session_that_has_no_other_stream() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    assert_eq!(
        harness.select(1, SyntheticSelection::WindowWhoseStreamsFailToOpen),
        (SurfaceKind::Window, synthetic_backend::WINDOW_LABEL.to_string())
    );
    // The window has no streams for the hooks of a test to act on.
    harness.hub.post(hub_messages::SetSyntheticSourceMuted {
        session_id: 1,
        muted: true,
    });
    harness.hub.post(hub_messages::EndSyntheticSource {
        session_id: 1,
        end: SourceEnd::Gone,
    });

    harness.post_open_stream(1, 1, unconstrained());
    assert_eq!(
        expect_stream_open_failed(harness.next_renderer_message()),
        (1, ScreenCapture_StreamOpenFailure::Failed)
    );
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::Failed)
    );
    harness.assert_renderer_heard_nothing_more();

    // The renderer was not found out for it, and the session stays ended.
    harness.post_open_stream(2, 1, unconstrained());
    assert_eq!(
        expect_stream_open_failed(harness.next_renderer_message()),
        (2, ScreenCapture_StreamOpenFailure::SessionEnded)
    );
    harness.assert_hub_heard_nothing_more();
    assert!(!harness.service.renderer_is_gone.get());
}

// Synthetic sources whose streams fail to open while the test has them fail.
struct BackendWhoseStreamsFailToOpenWhenTold {
    backend: SyntheticBackend,
    streams_fail_to_open: Arc<AtomicBool>,
}

struct SourceWhoseStreamsFailToOpenWhenTold {
    source: Box<dyn SelectedSource>,
    streams_fail_to_open: Arc<AtomicBool>,
}

impl Backend for BackendWhoseStreamsFailToOpenWhenTold {
    fn select_source(
        &mut self,
        options: &SelectionOptions,
        completion: SelectionCompletion,
    ) -> Box<dyn PendingSelection> {
        let streams_fail_to_open = self.streams_fail_to_open.clone();
        self.backend.select_source(
            options,
            Box::new(move |result| {
                completion(result.map(|source| -> Box<dyn SelectedSource> {
                    Box::new(SourceWhoseStreamsFailToOpenWhenTold {
                        source,
                        streams_fail_to_open,
                    })
                }));
            }),
        )
    }

    fn test_hooks(&mut self) -> Option<&mut dyn TestHooks> {
        self.backend.test_hooks()
    }
}

impl SelectedSource for SourceWhoseStreamsFailToOpenWhenTold {
    fn kind(&self) -> SurfaceKind {
        self.source.kind()
    }

    fn label(&self) -> String {
        self.source.label()
    }

    fn open_stream(
        &mut self,
        configuration: &StreamConfiguration,
        sink: Arc<dyn StreamSink>,
    ) -> Result<Box<dyn CaptureStream>, OpenStreamError> {
        if self.streams_fail_to_open.load(Ordering::Relaxed) {
            return Err(OpenStreamError::Failed("The test has streams fail to open".to_string()));
        }
        self.source.open_stream(configuration, sink)
    }
}

#[test]
fn a_stream_that_fails_to_open_leaves_a_session_that_has_another_stream() {
    let (backend, ticker) = SyntheticBackend::with_manual_frames();
    let streams_fail_to_open = Arc::new(AtomicBool::new(false));
    let mut harness = Harness::with_backend(Box::new(BackendWhoseStreamsFailToOpenWhenTold {
        backend,
        streams_fail_to_open: streams_fail_to_open.clone(),
    }));
    harness.ticker = Some(ticker);
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, unconstrained());

    streams_fail_to_open.store(true, Ordering::Relaxed);
    harness.post_open_stream(2, 1, unconstrained());
    assert_eq!(
        expect_stream_open_failed(harness.next_renderer_message()),
        (2, ScreenCapture_StreamOpenFailure::Failed)
    );
    harness.assert_hub_heard_nothing_more();

    // The stream that opened goes on, and the session ends once that stream closes.
    harness.tick();
    assert_eq!(harness.next_frame().stream_id, 1);
    harness.renderer().post(renderer_messages::CloseStream { stream_id: 1 });
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::LastStreamClosed)
    );
}

#[test]
fn hub_ending_a_session_ends_its_streams_once() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, unconstrained());
    harness.open_stream(2, 1, unconstrained());
    harness.tick();
    assert_eq!(harness.take_frames().len(), 2);

    harness.hub.post(hub_messages::EndSession { session_id: 1 });
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::EndedByHub)
    );
    let mut ended_stream_ids = [
        expect_stream_ended(harness.next_renderer_message()),
        expect_stream_ended(harness.next_renderer_message()),
    ];
    ended_stream_ids.sort_unstable();
    assert_eq!(ended_stream_ids, [1, 2]);
    assert_eq!(harness.frames_out(), 0);

    harness.hub.post(hub_messages::EndSession { session_id: 1 });
    harness.select(2, SyntheticSelection::Monitor);
    harness.assert_hub_heard_nothing_more();
    harness.assert_renderer_heard_nothing_more();
}

#[test]
fn closing_the_last_stream_of_a_session_ends_it() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(1, 1, unconstrained());
    harness.open_stream(2, 1, unconstrained());

    harness.renderer().post(renderer_messages::CloseStream { stream_id: 1 });
    harness.renderer().post(renderer_messages::CloseStream { stream_id: 2 });
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::LastStreamClosed)
    );
    harness.assert_renderer_heard_nothing_more();

    // Sharing again takes a new selection.
    harness.post_open_stream(3, 1, unconstrained());
    assert_eq!(
        expect_stream_open_failed(harness.next_renderer_message()),
        (3, ScreenCapture_StreamOpenFailure::SessionEnded)
    );
    harness.assert_hub_heard_nothing_more();
}

#[test]
fn a_session_without_streams_lasts_until_hub_ends_it() {
    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.post_open_stream(1, 1, at_most(Some(0), None));
    harness.wait_until_renderer_is_disconnected();
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::RendererDisconnected)
    );

    let mut harness = Harness::new();
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.assert_hub_heard_nothing_more();
    harness.hub.post(hub_messages::EndSession { session_id: 1 });
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::EndedByHub)
    );
    harness.assert_renderer_heard_nothing_more();
}

#[test]
fn labels_are_cut_to_what_hub_takes() {
    assert_eq!(label_for_hub("A window".to_string()), "A window");
    let long_label = "é".repeat(MAX_LABEL_BYTES);
    let label = label_for_hub(long_label);
    assert_eq!(label.len(), MAX_LABEL_BYTES);
    assert!(label.chars().all(|character| character == 'é'));
    let odd_label = format!("x{}", "é".repeat(MAX_LABEL_BYTES));
    assert_eq!(label_for_hub(odd_label).len(), MAX_LABEL_BYTES - 1);
}

#[test]
fn a_headless_server_makes_frames_on_a_clock() {
    let mut harness = Harness::with_backend(Box::new(SyntheticBackend::new()));
    harness.connect_renderer();
    harness.select(1, SyntheticSelection::Monitor);
    harness.open_stream(
        1,
        1,
        StreamConfiguration {
            max_frame_rate: Some(60.0),
            ..unconstrained()
        },
    );
    let first_frame = harness.next_frame();
    harness.release(first_frame.frame_id);
    let second_frame = harness.next_frame();
    assert_eq!(first_frame.frame_id, 1);
    assert_eq!(second_frame.frame_id, 2);
    assert!(second_frame.captured_at > first_frame.captured_at);
    assert!(second_frame.metadata.timestamp > first_frame.metadata.timestamp);
    assert_eq!(second_frame.colors(), [MONITOR_COLOR, MONITOR_COLOR]);

    harness.renderer().post(renderer_messages::CloseStream { stream_id: 1 });
    assert_eq!(
        expect_session_ended(harness.next_hub_message()),
        (1, SessionEndReason::LastStreamClosed)
    );
}
