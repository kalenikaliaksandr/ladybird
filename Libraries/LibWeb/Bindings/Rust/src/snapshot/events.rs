/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Events, and small objects of the DOM that script holds.

use super::groups::{Group, NOTHING};

pub(super) const GROUP: Group = Group { ..NOTHING };
