/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Message channels and ports, broadcast channels, workers and service workers.

use super::groups::{Group, NOTHING};
use super::interfaces::interface;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<crate::html::message_channel::MessageChannel>("MessageChannel"),
        interface::<crate::html::message_port::MessagePort>("MessagePort"),
    ],
    made_again: &[
        // The state of session history entries, which Hub has. The one of the current entry is made again from history.state.
        "SerializedTransferRecord",
    ],
    ..NOTHING
};
