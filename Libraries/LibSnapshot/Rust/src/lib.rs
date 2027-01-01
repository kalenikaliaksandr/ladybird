/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Pages written to a file object by object, in the terms of the specifications, and loaded again by this build or a
//! later one.
//!
//! - `stream` has the bytes, `wire` the types of fields and the rule for files of other builds.
//! - `kind` says what a type of cell is in a file. `#[derive(Snapshot)]` works it out from the type.
//! - `writer` walks everything a page reaches, `loader` makes the cells and gives them their state.
//! - `context` has what those crates keep in a writer or a loader.
//! - `field` has what a field can hold, `bits` the words of flags.
//! - `container` is the file that a body of such records is in, compressed and sealed.
//! - `response_header` says what a page keeps of the response that it came from.
//!
//! What the cells of a language or of a document are is said in the crates that define them.

extern crate self as libsnapshot_rust;

pub mod bits;
pub mod container;
pub mod context;
pub mod field;
pub mod kind;
pub mod loader;
pub mod numbers;
pub mod response_header;
pub mod stream;
pub mod wire;
pub mod writer;

pub use context::{Context, Kept};
pub use field::{SavedBytes, SnapshotField, SnapshotInParts, StandsFor};
pub use kind::{AnyCell, Kind, Obstacle, Part, Refusal, Rule, Snapshot};
pub use libsnapshot_rust_macros::{Snapshot, SnapshotInParts};
pub use loader::Loader;
pub use wire::{Field, Wire};
pub use writer::Writer;

#[cfg(test)]
mod tests;

/// What the derive expects of a crate whose cells have headers.
#[cfg(test)]
mod snapshot {
    pub(crate) use crate::tests::initialize_header;
}
