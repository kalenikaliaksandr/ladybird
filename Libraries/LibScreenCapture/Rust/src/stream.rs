/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A stream of the frames of a display capture session that Hub granted the renderer, which the renderer opens on its
//! connection to its ScreenCaptureServer.
//!
//! A stream opens or fails to, then lends its frames until it closes or ends, and tells its holder all of this on the
//! event loop of the thread that opened it. The server ends a stream once its session ends, and so does losing the
//! connection to the server.

use crate::client::Client;
use crate::event_loop::current_event_loop;
use crate::frame::{Lending, LentFrame, pixels_can_hold_frame};
use crate::ipc_types::{
    ScreenCapture_StreamConfiguration, ScreenCapture_StreamOpenFailure, ScreenCapture_SurfaceKind,
    screen_capture_server,
};
use ak::time::MonotonicTime;
use libmedia_rust::video_frame::VideoFramePixels;
use libmedia_rust::video_frame_metadata::VideoFrameMetadata;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

pub type SurfaceKind = ScreenCapture_SurfaceKind;
pub type StreamConfiguration = ScreenCapture_StreamConfiguration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenFailure {
    /// The session ended before the stream could open, such as when Hub ended it or its source went away.
    SessionEnded,
    /// The session has as many streams as it may have.
    TooManyStreams,
    /// The server could not capture the source.
    Failed,
    /// No server could be reached, or the server went away before it answered.
    ServerGone,
}

impl From<ScreenCapture_StreamOpenFailure> for OpenFailure {
    fn from(failure: ScreenCapture_StreamOpenFailure) -> Self {
        match failure {
            ScreenCapture_StreamOpenFailure::SessionEnded => Self::SessionEnded,
            ScreenCapture_StreamOpenFailure::TooManyStreams => Self::TooManyStreams,
            ScreenCapture_StreamOpenFailure::Failed => Self::Failed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamState {
    Opening,
    Open(SurfaceKind),
    OpenFailed(OpenFailure),
    /// The session ended, or the connection to the server was lost.
    Ended,
    Closed,
}

impl StreamState {
    fn is_live(self) -> bool {
        matches!(self, Self::Opening | Self::Open(_))
    }
}

/// What a stream tells its holder, on the event loop of the thread that opened it. The stream says nothing more once
/// it has failed to open, has ended, or was closed.
pub trait StreamEvents {
    fn opened(&self, kind: SurfaceKind);
    fn open_failed(&self, failure: OpenFailure);
    fn frame_captured(&self, frame: LentFrame);
    /// A muted source shows nothing for now, such as a window that is minimized, and the stream has no frames until
    /// the source is unmuted.
    fn muted_changed(&self, muted: bool);
    fn ended(&self);
}

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidConfiguration;

/// Whether the server takes the configuration, as it closes the connection of a renderer that sends any other: no
/// maximum size is zero, and a maximum frame rate is finite and positive.
pub fn configuration_is_valid(configuration: &StreamConfiguration) -> bool {
    configuration.max_width != Some(0)
        && configuration.max_height != Some(0)
        && configuration
            .max_frame_rate
            .is_none_or(|frame_rate| frame_rate.is_finite() && frame_rate > 0.0)
}

pub struct CaptureStream {
    id: u64,
    // Let go of once the stream is over.
    client: RefCell<Option<Rc<Client>>>,
    state: Cell<StreamState>,
    lending: Arc<Lending>,
    events: RefCell<Option<Rc<dyn StreamEvents>>>,
}

impl CaptureStream {
    /// Opens a stream of the session on the connection of this thread to its server, which is made if there is none.
    pub fn open(
        session_id: u64,
        configuration: &StreamConfiguration,
        events: Rc<dyn StreamEvents>,
    ) -> Result<Rc<Self>, InvalidConfiguration> {
        if !configuration_is_valid(configuration) {
            return Err(InvalidConfiguration);
        }
        let client = match Client::acquire() {
            Ok(client) => client,
            Err(error) => {
                ak::dbgln!("ScreenCapture: Not opening a stream: {error}");
                let stream = Rc::new(Self {
                    id: 0,
                    client: RefCell::new(None),
                    state: Cell::new(StreamState::OpenFailed(OpenFailure::ServerGone)),
                    lending: Lending::new(None),
                    events: RefCell::new(Some(events)),
                });
                stream.tell_open_failed_later(OpenFailure::ServerGone);
                return Ok(stream);
            }
        };
        let id = client.allocate_stream_id();
        let stream = Rc::new(Self {
            id,
            client: RefCell::new(Some(Rc::clone(&client))),
            state: Cell::new(StreamState::Opening),
            lending: Lending::new(Some(Arc::clone(client.connection()))),
            events: RefCell::new(Some(events)),
        });
        client.register_stream(&stream);
        client.post(screen_capture_server::messages::OpenStream {
            stream_id: id,
            session_id,
            configuration: configuration.clone(),
        });
        Ok(stream)
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub fn state(&self) -> StreamState {
        self.state.get()
    }

    /// The frames that the stream lent whose loans are not dropped yet.
    pub fn lent_frame_count(&self) -> usize {
        self.lending.lent_frame_count()
    }

    /// The frames that are already on their way keep the configuration they were made with.
    pub fn reconfigure(&self, configuration: &StreamConfiguration) -> Result<(), InvalidConfiguration> {
        if !configuration_is_valid(configuration) {
            return Err(InvalidConfiguration);
        }
        if self.state.get().is_live()
            && let Some(client) = self.client()
        {
            client.post(screen_capture_server::messages::ReconfigureStream {
                stream_id: self.id,
                configuration: configuration.clone(),
            });
        }
        Ok(())
    }

    /// The stream tells its holder nothing more, and the frames that it lent need not be given back. Closing the last
    /// stream of a session ends the session.
    pub fn close(&self) {
        let events = self.events.borrow_mut().take();
        drop(events);
        if !self.state.get().is_live() {
            return;
        }
        self.state.set(StreamState::Closed);
        let client = self.client.borrow_mut().take();
        let Some(client) = client else {
            return;
        };
        self.lending.stop(|| {
            client.post(screen_capture_server::messages::CloseStream { stream_id: self.id });
        });
        client.unregister_stream(self.id);
    }

    fn client(&self) -> Option<Rc<Client>> {
        self.client.borrow().clone()
    }

    fn events(&self) -> Option<Rc<dyn StreamEvents>> {
        self.events.borrow().clone()
    }

    fn tell_open_failed_later(self: &Rc<Self>, failure: OpenFailure) {
        let stream = Rc::downgrade(self);
        current_event_loop().deferred_invoke_local(move || {
            let events = stream.upgrade().and_then(|stream| stream.events.borrow_mut().take());
            if let Some(events) = events {
                events.open_failed(failure);
            }
        });
    }

    // The stream lends nothing more and is let go of by its client, as it is over.
    fn finish(&self, state: StreamState) {
        self.state.set(state);
        self.lending.stop(|| {});
        let client = self.client.borrow_mut().take();
        if let Some(client) = client {
            client.unregister_stream(self.id);
        }
    }

    pub(crate) fn server_opened(&self, kind: SurfaceKind) {
        if self.state.get() != StreamState::Opening {
            return;
        }
        self.state.set(StreamState::Open(kind));
        if let Some(events) = self.events() {
            events.opened(kind);
        }
    }

    pub(crate) fn server_failed_to_open(&self, failure: OpenFailure) {
        if self.state.get() != StreamState::Opening {
            return;
        }
        self.finish(StreamState::OpenFailed(failure));
        let events = self.events.borrow_mut().take();
        if let Some(events) = events {
            events.open_failed(failure);
        }
    }

    pub(crate) fn server_lent_frame(
        &self,
        frame_id: u64,
        metadata: VideoFrameMetadata,
        pixels: VideoFramePixels,
        captured_at: MonotonicTime,
        sender_id: u64,
    ) {
        // NB: A stream that the client still knows of is live, and gives back what it cannot use.
        let loan = self.lending.lend(frame_id);
        if !pixels_can_hold_frame(&metadata, &pixels) {
            ak::dbgln!("ScreenCapture: Giving back a frame whose pixels cannot hold it");
            return;
        }
        if let Some(events) = self.events() {
            events.frame_captured(LentFrame {
                metadata,
                pixels,
                captured_at,
                sender_id,
                loan,
            });
        }
    }

    pub(crate) fn server_muted_changed(&self, muted: bool) {
        if !self.state.get().is_live() {
            return;
        }
        if let Some(events) = self.events() {
            events.muted_changed(muted);
        }
    }

    pub(crate) fn server_ended(&self) {
        if !self.state.get().is_live() {
            return;
        }
        self.finish(StreamState::Ended);
        let events = self.events.borrow_mut().take();
        if let Some(events) = events {
            events.ended();
        }
    }

    pub(crate) fn connection_lost(&self) {
        match self.state.get() {
            StreamState::Opening => self.server_failed_to_open(OpenFailure::ServerGone),
            StreamState::Open(_) => self.server_ended(),
            StreamState::OpenFailed(_) | StreamState::Ended | StreamState::Closed => {}
        }
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests;
