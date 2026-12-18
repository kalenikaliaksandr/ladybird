/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The frames that the server lends a stream, which it fills again once the renderer gives them back.
//!
//! The renderer gives a frame back by dropping its loan, on whichever thread is done with the pixels last. A stream
//! lends its frames until it closes or ends, as the server then takes them all back by itself, so a loan that is
//! dropped after that tells the server nothing.

use crate::connection::ServerConnection;
use crate::ipc_types::screen_capture_server;
use ak::time::MonotonicTime;
use libmedia_rust::video_frame::VideoFramePixels;
use libmedia_rust::video_frame_metadata::{VideoFrameMetadata, frame_plane_layout};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// A frame of a stream, whose pixels the server writes again once the loan is dropped.
pub struct LentFrame {
    pub metadata: VideoFrameMetadata,
    pub pixels: VideoFramePixels,
    /// When the frame was captured, by the monotonic clock that the processes of the system share.
    pub captured_at: MonotonicTime,
    /// Tells the frames of one server apart from those of another, as VideoFrameStorage::sender_id() does.
    pub sender_id: u64,
    pub loan: FrameLoan,
}

/// Gives a frame back to the server as it is dropped, on any thread, unless its stream has closed or ended since.
pub struct FrameLoan {
    lending: Arc<Lending>,
    frame_id: u64,
}

impl Drop for FrameLoan {
    fn drop(&mut self) {
        let mut state = self.lending.lock();
        state.lent_frame_count = state.lent_frame_count.saturating_sub(1);
        if state.lends
            && let Some(connection) = &self.lending.connection
        {
            // NB: The lock is held while the release is posted, so that it goes out before the stream's close.
            let _ = connection.post(screen_capture_server::messages::ReleaseFrame {
                frame_id: self.frame_id,
            });
        }
    }
}

struct LendingState {
    lends: bool,
    lent_frame_count: usize,
}

/// What a stream and the loans of its frames share, which any thread may reach.
pub(crate) struct Lending {
    connection: Option<Arc<ServerConnection>>,
    state: Mutex<LendingState>,
}

impl Lending {
    /// A stream without a connection lends nothing.
    pub(crate) fn new(connection: Option<Arc<ServerConnection>>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(LendingState {
                lends: connection.is_some(),
                lent_frame_count: 0,
            }),
            connection,
        })
    }

    fn lock(&self) -> MutexGuard<'_, LendingState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn lend(self: &Arc<Self>, frame_id: u64) -> FrameLoan {
        let mut state = self.lock();
        state.lent_frame_count = state.lent_frame_count.saturating_add(1);
        FrameLoan {
            lending: Arc::clone(self),
            frame_id,
        }
    }

    /// No loan gives its frame back after this. `and_then` runs before any loan can try to, such as to close the
    /// stream before a release that would come after it.
    pub(crate) fn stop(&self, and_then: impl FnOnce()) {
        let mut state = self.lock();
        state.lends = false;
        and_then();
    }

    /// The frames that the stream lent whose loans are not dropped yet, whether or not they still need giving back.
    pub(crate) fn lent_frame_count(&self) -> usize {
        self.lock().lent_frame_count
    }
}

/// Whether the pixels could hold a frame that the metadata describes. The server lends no attached alpha.
pub(crate) fn pixels_can_hold_frame(metadata: &VideoFrameMetadata, pixels: &VideoFramePixels) -> bool {
    if metadata.attached_alpha_bit_depth.is_some() {
        return false;
    }
    match pixels {
        VideoFramePixels::SharedMemory(buffer) => {
            if buffer.shared_memory.is_none() {
                return false;
            }
            frame_plane_layout(
                metadata.size,
                metadata.bit_depth,
                metadata.subsampling,
                metadata.alpha_type.is_some(),
            )
            .is_ok_and(|layout| u64::try_from(layout.total_byte_count).is_ok_and(|size| size <= buffer.size()))
        }
        VideoFramePixels::Surface(surface) => {
            let surface_size = surface.size();
            metadata.subsampling == surface.subsampling()
                && metadata.alpha_type.is_some() == surface.has_alpha()
                && metadata.size.width() <= surface_size.width()
                && metadata.size.height() <= surface_size.height()
        }
    }
}
