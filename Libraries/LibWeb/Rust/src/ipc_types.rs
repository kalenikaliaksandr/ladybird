/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The endpoints that this crate speaks to directly. The generated code names the types that an .ipc file declares by
//! the path of this module.

#![allow(clippy::all, dead_code, non_camel_case_types, unused_imports)]

pub use libipc_rust::TransportHandle as IPC_TransportHandle;

include!(concat!(env!("OUT_DIR"), "/EncodedFrameFeedClientEndpoint.rs"));
include!(concat!(env!("OUT_DIR"), "/EncodedFrameFeedServerEndpoint.rs"));
include!(concat!(env!("OUT_DIR"), "/WebRTCClientServerEndpoint.rs"));
include!(concat!(env!("OUT_DIR"), "/WebRTCMediaClientEndpoint.rs"));
include!(concat!(env!("OUT_DIR"), "/WebRTCMediaServerEndpoint.rs"));
