/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The frames of the encoders go to another thread than the one that the client belongs to, on a connection of their own.

use libipc_rust::transport::Transport;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

static READER: OnceLock<fn(Transport)> = OnceLock::new();

/// Sets what reads the frames of all encoders of this process, which is handed the reading end of the feed of each
/// media server that has any. It must be set before the first encoder is created.
pub fn set_encoded_frame_feed_reader(reader: fn(Transport)) {
    let _ = READER.set(reader);
}

pub(crate) fn read_encoded_frame_feed(feed: Transport) {
    let reader = READER.get().expect("something reads the frames of the encoders");
    reader(feed);
}

/// An ID for an encoder that no other encoder of the process gets, whichever media server it is in. An encoder that is
/// created again in a new media server keeps its ID.
pub fn allocate_encoder_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}
