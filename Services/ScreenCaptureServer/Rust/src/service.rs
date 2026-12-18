/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The sessions and streams of the server, which live on the event loop of its main thread.
//!
//! Hub starts each session with a selection of a source, or with a source that the user chose elsewhere, which the
//! session takes as if it were selected. Hub grants the session to the renderer once the selection succeeds. The
//! renderer then opens streams of the session's source, whose frames the server lends it. A session ends once, however
//! it ends, and both Hub and the renderer hear of it.

mod hub;
mod renderer;
#[cfg(test)]
mod tests;

use crate::backend::{
    Backend, CaptureStream, MAX_LENT_FRAMES_PER_STREAM, PendingSelection, SelectedSource, SelectionError,
    SelectionResult, SourceEnd, StreamSink,
};
use crate::ipc_types::{
    ScreenCapture_SelectionFailure, ScreenCapture_SessionEndReason, ScreenCapture_SourceDescription,
    screen_capture_client, screen_capture_server, screen_capture_server_control, screen_capture_server_control_client,
};
use ak::time::MonotonicTime;
use libcore_rust::event_loop_handle::{EventLoopHandle, LoopBoundWeak};
use libipc_rust::transport::Transport;
use libipc_rust::wire::EndpointMessage;
use libipc_rust::{Connection, DispatcherSlot};
use libmedia_rust::video_frame::VideoFrame;
use libmedia_rust::video_frame_metadata::VideoFrameMetadata;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The most sessions that are being selected, or were selected and have not ended.
pub const MAX_LIVE_SESSIONS: usize = 8;

/// The most streams that a session has open.
pub const MAX_STREAMS_PER_SESSION: usize = 4;

/// The longest label that Hub is told, in bytes, as ScreenCapture::SourceDescription allows.
const MAX_LABEL_BYTES: usize = 1024;

type HubConnection =
    Connection<screen_capture_server_control::Endpoint, screen_capture_server_control_client::Endpoint>;
type HubDispatcherSlot =
    DispatcherSlot<screen_capture_server_control::Endpoint, screen_capture_server_control_client::Endpoint>;
type RendererConnection = Connection<screen_capture_server::Endpoint, screen_capture_client::Endpoint>;
type RendererDispatcherSlot = DispatcherSlot<screen_capture_server::Endpoint, screen_capture_client::Endpoint>;

type SessionEndReason = ScreenCapture_SessionEndReason;

enum Session {
    Selecting(Option<Box<dyn PendingSelection>>),
    Selected(SelectedSession),
    // The selection failed or was cancelled, so Hub granted the session to no renderer.
    NotSelected,
    Ended,
}

struct SelectedSession {
    source: Box<dyn SelectedSource>,
    stream_ids: Vec<u64>,
}

struct Stream {
    session_id: u64,
    capture: Box<dyn CaptureStream>,
    muted: bool,
}

// A frame that the renderer holds, whose storage goes back to its stream once this is dropped.
struct LentFrame {
    stream_id: u64,
    _frame: Arc<VideoFrame>,
    _admission: AdmittedFrame,
}

struct State {
    // Every session that Hub started, including those that are over, so that Hub starting one again is found out, and
    // so is the renderer naming one that no source was selected for.
    sessions: HashMap<u64, Session>,
    streams: HashMap<u64, Stream>,
    newest_stream_id: Option<u64>,
    lent_frames: HashMap<u64, LentFrame>,
    next_frame_id: u64,
}

struct RendererLink {
    connection: Arc<RendererConnection>,
    dispatcher: RendererDispatcherSlot,
}

pub struct Service {
    weak_self: LoopBoundWeak<Service>,
    terminate_immediately: fn(status: i32),

    hub: Arc<HubConnection>,
    hub_dispatcher: HubDispatcherSlot,
    renderer: OnceCell<RendererLink>,
    renderer_is_gone: Cell<bool>,

    backend: RefCell<Box<dyn Backend>>,
    state: RefCell<State>,
}

impl Service {
    /// Serves Hub over the transport, on the event loop, whose thread this must be. The process ends through
    /// terminate_immediately() once Hub is gone.
    pub fn construct(
        hub_transport: Transport,
        event_loop: EventLoopHandle,
        backend: Box<dyn Backend>,
        terminate_immediately: fn(status: i32),
    ) -> Rc<Service> {
        Rc::new_cyclic(|weak_self: &Weak<Service>| {
            let weak_self = LoopBoundWeak::new(event_loop, weak_self.clone());
            let dispatching_service = weak_self.clone();
            let (hub, hub_dispatcher) = HubDispatcherSlot::connect(hub_transport, move || {
                dispatching_service.post(|service| service.dispatch_hub());
            });
            Service {
                weak_self,
                terminate_immediately,
                hub,
                hub_dispatcher,
                renderer: OnceCell::new(),
                renderer_is_gone: Cell::new(false),
                backend: RefCell::new(backend),
                state: RefCell::new(State {
                    sessions: HashMap::new(),
                    streams: HashMap::new(),
                    newest_stream_id: None,
                    lent_frames: HashMap::new(),
                    next_frame_id: 1,
                }),
            }
        })
    }

    fn dispatch_hub(self: Rc<Self>) {
        let mut handler = hub::HubMessages(self.clone());
        self.hub_dispatcher.dispatch_arrived(&mut handler);
    }

    fn dispatch_renderer(self: Rc<Self>) {
        if let Some(renderer) = self.renderer.get() {
            let mut handler = renderer::RendererMessages(self.clone());
            renderer.dispatcher.dispatch_arrived(&mut handler);
        }
    }

    fn post_to_hub<Message: EndpointMessage<Endpoint = screen_capture_server_control_client::Endpoint>>(
        &self,
        message: Message,
    ) {
        let _ = self.hub.post(message);
    }

    fn renderer_connection(&self) -> Option<&Arc<RendererConnection>> {
        if self.renderer_is_gone.get() {
            return None;
        }
        self.renderer.get().map(|renderer| &renderer.connection)
    }

    fn post_to_renderer<Message: EndpointMessage<Endpoint = screen_capture_client::Endpoint>>(&self, message: Message) {
        if let Some(connection) = self.renderer_connection() {
            let _ = connection.post(message);
        }
    }

    fn selection_finished(&self, session_id: u64, result: SelectionResult) {
        let mut state = self.state.borrow_mut();
        let Some(session) = state.sessions.get_mut(&session_id) else {
            return;
        };
        // A selection that was cancelled meanwhile was answered already.
        if !matches!(session, Session::Selecting(_)) {
            return;
        }
        match result {
            Ok(source) => {
                let description = ScreenCapture_SourceDescription {
                    kind: source.kind(),
                    label: label_for_hub(source.label()).as_str().into(),
                };
                *session = Session::Selected(SelectedSession {
                    source,
                    stream_ids: Vec::new(),
                });
                drop(state);
                self.post_to_hub(screen_capture_server_control_client::messages::SourceSelected {
                    session_id,
                    source: description,
                });
            }
            Err(error) => {
                *session = Session::NotSelected;
                drop(state);
                let failure = match error {
                    SelectionError::CancelledByUser => ScreenCapture_SelectionFailure::CancelledByUser,
                    SelectionError::NotAvailable => ScreenCapture_SelectionFailure::NotAvailable,
                    SelectionError::Failed => ScreenCapture_SelectionFailure::Failed,
                };
                self.post_to_hub(screen_capture_server_control_client::messages::SelectionFailed {
                    session_id,
                    failure,
                });
            }
        }
    }

    // Stops the streams of a session whose source was selected, and tells the renderer and Hub that it ended. Does
    // nothing to any other session.
    fn end_selected_session(&self, session_id: u64, reason: SessionEndReason) {
        let mut state = self.state.borrow_mut();
        if !matches!(state.sessions.get(&session_id), Some(Session::Selected(_))) {
            return;
        }
        let Some(Session::Selected(session)) = state.sessions.insert(session_id, Session::Ended) else {
            unreachable!();
        };
        let taken_streams: Vec<_> = session
            .stream_ids
            .iter()
            .filter_map(|stream_id| take_stream(&mut state, *stream_id).map(|taken| (*stream_id, taken)))
            .collect();
        drop(state);

        for (stream_id, (mut stream, lent_frames)) in taken_streams {
            stream.capture.stop();
            drop(lent_frames);
            self.post_to_renderer(screen_capture_client::messages::StreamEnded { stream_id });
        }
        drop(session);
        self.post_to_hub(screen_capture_server_control_client::messages::SessionEnded { session_id, reason });
    }

    fn frame_captured(
        &self,
        stream_id: u64,
        frame: Arc<VideoFrame>,
        captured_at: MonotonicTime,
        admission: AdmittedFrame,
    ) {
        let Some(connection) = self.renderer_connection() else {
            return;
        };
        let mut state = self.state.borrow_mut();
        // A stream that closed meanwhile gets its frame back as it is dropped here.
        if !state.streams.contains_key(&stream_id) {
            return;
        }
        let pixels = match frame.storage().pixels().duplicate() {
            Ok(pixels) => pixels,
            Err(error) => {
                ak::warnln!("ScreenCaptureServer: Could not send a frame: {error}");
                return;
            }
        };
        let metadata = VideoFrameMetadata::for_frame(&frame);
        let frame_id = state.next_frame_id;
        state.next_frame_id = frame_id.wrapping_add(1);
        state.lent_frames.insert(
            frame_id,
            LentFrame {
                stream_id,
                _frame: frame,
                _admission: admission,
            },
        );
        drop(state);

        let sent = connection.post(screen_capture_client::messages::FrameCaptured {
            stream_id,
            frame_id,
            metadata,
            pixels,
            captured_at,
        });
        if sent.is_err() {
            let frame = self.state.borrow_mut().lent_frames.remove(&frame_id);
            drop(frame);
        }
    }

    fn stream_muted_changed(&self, stream_id: u64, muted: bool) {
        let mut state = self.state.borrow_mut();
        let Some(stream) = state.streams.get_mut(&stream_id) else {
            return;
        };
        if stream.muted == muted {
            return;
        }
        stream.muted = muted;
        drop(state);
        self.post_to_renderer(screen_capture_client::messages::StreamMutedChanged { stream_id, muted });
    }

    fn stream_source_ended(&self, stream_id: u64, end: SourceEnd) {
        let session_id = match self.state.borrow().streams.get(&stream_id) {
            Some(stream) => stream.session_id,
            None => return,
        };
        self.end_selected_session(session_id, session_end_reason_for(end));
    }
}

fn session_end_reason_for(end: SourceEnd) -> SessionEndReason {
    match end {
        SourceEnd::Gone => SessionEndReason::SourceEnded,
        SourceEnd::StoppedBySystem => SessionEndReason::StoppedBySystem,
        SourceEnd::Failed => SessionEndReason::Failed,
    }
}

fn label_for_hub(mut label: String) -> String {
    if label.len() > MAX_LABEL_BYTES {
        label.truncate(label.floor_char_boundary(MAX_LABEL_BYTES));
    }
    label
}

// Takes a stream out of the state along with the frames that it lent, which go back to it once they are dropped.
fn take_stream(state: &mut State, stream_id: u64) -> Option<(Stream, Vec<LentFrame>)> {
    let stream = state.streams.remove(&stream_id)?;
    let lent_frame_ids: Vec<u64> = state
        .lent_frames
        .iter()
        .filter(|(_, frame)| frame.stream_id == stream_id)
        .map(|(frame_id, _)| *frame_id)
        .collect();
    let lent_frames = lent_frame_ids
        .iter()
        .filter_map(|frame_id| state.lent_frames.remove(frame_id))
        .collect();
    Some((stream, lent_frames))
}

// Counts the frames that a stream has lent, from when its backend hands one over until the service lets go of it, so
// that a frame past the bound is dropped on the backend's thread before it is queued.
#[derive(Default)]
struct FrameAdmission {
    frame_count: AtomicUsize,
}

struct AdmittedFrame(Arc<FrameAdmission>);

impl FrameAdmission {
    fn admit(self: &Arc<Self>) -> Option<AdmittedFrame> {
        self.frame_count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |frame_count| {
                (frame_count < MAX_LENT_FRAMES_PER_STREAM).then(|| frame_count.wrapping_add(1))
            })
            .ok()?;
        Some(AdmittedFrame(self.clone()))
    }
}

impl Drop for AdmittedFrame {
    fn drop(&mut self) {
        self.0.frame_count.fetch_sub(1, Ordering::AcqRel);
    }
}

// Hands what a stream's backend says, on whatever thread it says it, to the service on its event loop.
struct StreamSinkToService {
    service: LoopBoundWeak<Service>,
    stream_id: u64,
    admission: Arc<FrameAdmission>,
}

impl StreamSink for StreamSinkToService {
    fn frame_captured(&self, frame: Arc<VideoFrame>, captured_at: MonotonicTime) {
        let Some(admission) = self.admission.admit() else {
            return;
        };
        let stream_id = self.stream_id;
        self.service
            .post(move |service| service.frame_captured(stream_id, frame, captured_at, admission));
    }

    fn muted_changed(&self, muted: bool) {
        let stream_id = self.stream_id;
        self.service
            .post(move |service| service.stream_muted_changed(stream_id, muted));
    }

    fn ended(&self, end: SourceEnd) {
        let stream_id = self.stream_id;
        self.service
            .post(move |service| service.stream_source_ended(stream_id, end));
    }
}
