/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Canvas elements and their contexts, and decoded images.

use super::groups::{Group, NOTHING};

pub(super) const GROUP: Group = Group {
    made_again: &[
        "DecodedImageData",
        "LazyLoadResumptionSteps",
        "PreparedImage",
        "SharedResourceRequest",
    ],
    ..NOTHING
};
