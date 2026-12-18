/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the renderer asks of the server. The renderer may be compromised, so it is held to what it could have been
//! granted: naming a session that this server is still selecting a source for or selected none for, or a stream or
//! frame that it was never given, closes its connection. Naming a session that has ended since is a race that the
//! renderer cannot avoid, which it is answered for as for any other failure. So is naming a session that this server
//! never started: as Hub never uses a session id twice, the session was granted on a server that has gone since, which
//! this one replaced before the renderer opened the session.

use super::{
    MAX_STREAMS_PER_SESSION, Service, Session, SessionEndReason, Stream, StreamSinkToService, session_end_reason_for,
    take_stream,
};
use crate::backend::{OpenStreamError, SourceEnd, StreamConfiguration, SurfaceKind};
use crate::ipc_types::{
    ScreenCapture_StreamOpenFailure, screen_capture_client, screen_capture_server, screen_capture_server::messages,
};
use libipc_rust::wire::Misbehavior;
use std::rc::Rc;
use std::sync::Arc;

pub(super) struct RendererMessages(pub(super) Rc<Service>);

enum Opening {
    Opened(SurfaceKind),
    Failed(ScreenCapture_StreamOpenFailure),
    // The renderer ends a session only by closing its last stream, so a failure that leaves the session without any
    // ends it.
    SourceFailed { leaves_session_without_streams: bool },
    SourceEnded(SourceEnd),
}

fn configuration_makes_sense(configuration: &StreamConfiguration) -> bool {
    configuration.max_width != Some(0)
        && configuration.max_height != Some(0)
        && configuration
            .max_frame_rate
            .is_none_or(|frame_rate| frame_rate.is_finite() && frame_rate > 0.0)
}

impl Service {
    fn was_stream_id_used(&self, stream_id: u64) -> bool {
        self.state
            .borrow()
            .newest_stream_id
            .is_some_and(|newest_stream_id| stream_id <= newest_stream_id)
    }

    fn open_stream(
        &self,
        stream_id: u64,
        session_id: u64,
        configuration: &StreamConfiguration,
    ) -> Result<(), Misbehavior> {
        if !configuration_makes_sense(configuration) {
            return Err(Misbehavior("open_stream: the configuration makes no sense"));
        }
        if self.was_stream_id_used(stream_id) {
            return Err(Misbehavior(
                "open_stream: the stream id is not greater than the one before",
            ));
        }

        let opening = {
            let mut state = self.state.borrow_mut();
            let state = &mut *state;
            state.newest_stream_id = Some(stream_id);
            match state.sessions.get_mut(&session_id) {
                Some(Session::Selecting(_) | Session::NotSelected) => {
                    return Err(Misbehavior("open_stream: Hub granted the session to no renderer"));
                }
                None | Some(Session::Ended) => Opening::Failed(ScreenCapture_StreamOpenFailure::SessionEnded),
                Some(Session::Selected(session)) if session.stream_ids.len() >= MAX_STREAMS_PER_SESSION => {
                    Opening::Failed(ScreenCapture_StreamOpenFailure::TooManyStreams)
                }
                Some(Session::Selected(session)) => {
                    let sink = Arc::new(StreamSinkToService {
                        service: self.weak_self.clone(),
                        stream_id,
                        admission: Arc::default(),
                    });
                    match session.source.open_stream(configuration, sink) {
                        Ok(capture) => {
                            session.stream_ids.push(stream_id);
                            state.streams.insert(
                                stream_id,
                                Stream {
                                    session_id,
                                    capture,
                                    muted: false,
                                },
                            );
                            Opening::Opened(session.source.kind())
                        }
                        Err(OpenStreamError::SourceEnded(end)) => Opening::SourceEnded(end),
                        Err(OpenStreamError::Failed(error)) => {
                            ak::warnln!("ScreenCaptureServer: Could not open a stream: {error}");
                            Opening::SourceFailed {
                                leaves_session_without_streams: session.stream_ids.is_empty(),
                            }
                        }
                    }
                }
            }
        };

        match opening {
            Opening::Opened(kind) => {
                self.post_to_renderer(screen_capture_client::messages::StreamOpened { stream_id, kind });
            }
            Opening::Failed(failure) => {
                self.post_to_renderer(screen_capture_client::messages::StreamOpenFailed { stream_id, failure });
            }
            Opening::SourceFailed {
                leaves_session_without_streams,
            } => {
                self.post_to_renderer(screen_capture_client::messages::StreamOpenFailed {
                    stream_id,
                    failure: ScreenCapture_StreamOpenFailure::Failed,
                });
                if leaves_session_without_streams {
                    self.end_selected_session(session_id, SessionEndReason::Failed);
                }
            }
            Opening::SourceEnded(end) => {
                self.post_to_renderer(screen_capture_client::messages::StreamOpenFailed {
                    stream_id,
                    failure: ScreenCapture_StreamOpenFailure::SessionEnded,
                });
                self.end_selected_session(session_id, session_end_reason_for(end));
            }
        }
        Ok(())
    }

    fn reconfigure_stream(&self, stream_id: u64, configuration: &StreamConfiguration) -> Result<(), Misbehavior> {
        if !configuration_makes_sense(configuration) {
            return Err(Misbehavior("reconfigure_stream: the configuration makes no sense"));
        }
        if !self.was_stream_id_used(stream_id) {
            return Err(Misbehavior("reconfigure_stream: the stream was never opened"));
        }
        if let Some(stream) = self.state.borrow_mut().streams.get_mut(&stream_id) {
            stream.capture.reconfigure(configuration);
        }
        Ok(())
    }

    fn close_stream(&self, stream_id: u64) -> Result<(), Misbehavior> {
        if !self.was_stream_id_used(stream_id) {
            return Err(Misbehavior("close_stream: the stream was never opened"));
        }
        let mut state = self.state.borrow_mut();
        let Some((mut stream, lent_frames)) = take_stream(&mut state, stream_id) else {
            return Ok(());
        };
        let session_id = stream.session_id;
        let session_has_no_streams = match state.sessions.get_mut(&session_id) {
            Some(Session::Selected(session)) => {
                session
                    .stream_ids
                    .retain(|session_stream_id| *session_stream_id != stream_id);
                session.stream_ids.is_empty()
            }
            _ => false,
        };
        drop(state);

        stream.capture.stop();
        drop(lent_frames);
        if session_has_no_streams {
            self.end_selected_session(session_id, SessionEndReason::LastStreamClosed);
        }
        Ok(())
    }

    fn release_frame(&self, frame_id: u64) -> Result<(), Misbehavior> {
        let mut state = self.state.borrow_mut();
        if frame_id == 0 || frame_id >= state.next_frame_id {
            return Err(Misbehavior("release_frame: the frame was never lent"));
        }
        // A frame of a stream that closed or ended was taken back already.
        let lent_frame = state.lent_frames.remove(&frame_id);
        drop(state);
        drop(lent_frame);
        Ok(())
    }

    fn renderer_disconnected(&self) {
        self.renderer_is_gone.set(true);
        if let Some(misbehavior) = self
            .renderer
            .get()
            .and_then(|renderer| renderer.connection.peer_misbehavior())
        {
            ak::warnln!("ScreenCaptureServer: The renderer misbehaved: {misbehavior}");
        }
        let mut selected_session_ids: Vec<u64> = self
            .state
            .borrow()
            .sessions
            .iter()
            .filter(|(_, session)| matches!(session, Session::Selected(_)))
            .map(|(session_id, _)| *session_id)
            .collect();
        selected_session_ids.sort_unstable();
        for session_id in selected_session_ids {
            self.end_selected_session(session_id, SessionEndReason::RendererDisconnected);
        }
    }
}

impl screen_capture_server::Handler for RendererMessages {
    fn open_stream(&mut self, message: messages::OpenStream) -> Result<(), Misbehavior> {
        self.0
            .open_stream(message.stream_id, message.session_id, &message.configuration)
    }

    fn reconfigure_stream(&mut self, message: messages::ReconfigureStream) -> Result<(), Misbehavior> {
        self.0.reconfigure_stream(message.stream_id, &message.configuration)
    }

    fn close_stream(&mut self, message: messages::CloseStream) -> Result<(), Misbehavior> {
        self.0.close_stream(message.stream_id)
    }

    fn release_frame(&mut self, message: messages::ReleaseFrame) -> Result<(), Misbehavior> {
        self.0.release_frame(message.frame_id)
    }

    fn peer_disconnected(&mut self) {
        self.0.renderer_disconnected();
    }
}
