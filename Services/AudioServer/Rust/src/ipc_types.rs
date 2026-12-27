/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#![allow(non_camel_case_types)]

pub use libaudio_rust::audibility::Audibility as Audio_Audibility;
pub use libaudio_rust::ipc_types::*;

include!(concat!(env!("OUT_DIR"), "/AudioServerControlEndpoint.rs"));
include!(concat!(env!("OUT_DIR"), "/AudioServerControlClientEndpoint.rs"));
