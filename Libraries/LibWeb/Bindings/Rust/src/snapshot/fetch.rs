/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Fetching: requests, responses, streams, blobs, and signals that abort.

use super::groups::{Group, NOTHING};
use super::interfaces::interface;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<crate::dom::abort_controller::AbortController>("AbortController"),
        interface::<crate::dom::abort_signal::AbortSignal>("AbortSignal"),
    ],
    ..NOTHING
};
