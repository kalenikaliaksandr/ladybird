/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Writes the state of a realm to a file, object by object, and loads it into a new realm of another process, which may
//! be of another build.
//!
//! The file holds what the specifications define: objects with their internal slots and properties, environments with
//! their bindings by name, functions as a position in a source text. It holds no shapes, no bytecode, no addresses and
//! no ids of this build. What the loading build makes by itself (built-in objects, compiled code) is referred to by
//! name, and compared where two builds could disagree. A file that this build cannot load exactly is refused, with the
//! name of what is in the way.
//!
//! - LibSnapshot handles the walk, the file and schema comparison. `fields` adds the types of this runtime.
//! - `kinds` lists the kinds of cells there are in a file, and says for each class of cells which kind it is, or why
//!   there is none.
//! - `writer` walks everything the realm reaches, `loader` makes the cells and gives them their state.
//! - `object` has what all objects share, `builtins` the names of built-in objects and what the page changed on them.
//! - `code` has sources, functions and environments, `frames` functions that are paused.

#![allow(dead_code)]

mod builtins;
mod code;
mod description;
mod fields;
mod frames;
pub(crate) mod kinds;
mod loader;
pub(crate) mod object;
mod primitives;
mod validation;
pub use libsnapshot_rust::stream;
mod writer;

pub use crate::gc::class::{Class, GcCell, block_class_pointer_at, class_of};
pub use crate::gc::class_id::ClassId;
use crate::layout::cell::CellHeader;
pub use crate::runtime::error_data::SavedErrorData;
pub use builtins::{
    BuiltinSlots, has_changes, is_changed_function, may_have_changes, read_changes, wire_of_changes, write_changes,
};
pub use code::{CodeLoader, name_of_function, place_of, write_function_code};
pub use description::describe;
pub use fields::{IterationKind, WeakToWhatOthersReferTo};
pub use frames::{GeneratorBrand, HasPausedFunction, empty_registers_that_a_paused_function_never_reads_again};
pub use kinds::{
    Embedder, EmbedderDecision, ExtraState, HiddenObject, InCell, KindByHand, KindsInHostDefined, StateOfEmbedderCell,
    embedder, header, kind_by_hand, kind_of_embedder_cell, kind_of_embedder_cell_with, of as kind_of, set_embedder,
};
pub use libsnapshot_rust::field::{Answers, FieldAnswer};
pub use libsnapshot_rust::writer::MAGIC;
pub use libsnapshot_rust::{
    AnyCell, Context, Field, Kept, Kind, Loader, Obstacle, Part, Refusal, Snapshot as SnapshotState, Snapshot,
    SnapshotField, StandsFor, Wire, Writer,
};
pub use loader::{JsLoader, load_realm, load_realm_with};
pub use writer::{JsWriter, what_keeps_agent_from_a_snapshot, write_realm, write_realm_with};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ValueType {
    Language,
    Property,
    Register,
}

/// # Safety
/// The caller supplies storage of the class being initialized.
pub(crate) unsafe fn initialize_header(this: *mut CellHeader, class: *const core::ffi::c_void) {
    unsafe { this.write(CellHeader::for_class(&*class.cast::<Class>())) };
}

// The js test program has no container or seal. Tests forging records can turn this off on both sides.
fn check_file() -> bool {
    std::env::var_os("LIBJS_STATE_CHECKSUM").is_none_or(|value| value != "0")
}

fn checksum(bytes: &[u8]) -> [u8; 8] {
    use core::hash::{BuildHasher, Hasher};
    let mut hasher = foldhash::fast::FixedState::default().build_hasher();
    hasher.write(bytes);
    hasher.finish().to_le_bytes()
}

fn checked_body(file: &[u8]) -> Result<&[u8], Refusal> {
    if file.len() > 1 << 30 {
        return Err(Refusal::damaged("the snapshot exceeds 1 GiB"));
    }
    if !check_file() {
        return Ok(file);
    }
    let (body, saved) = file.split_last_chunk::<8>().ok_or_else(Refusal::truncated)?;
    if checksum(body) != *saved {
        return Err(Refusal::damaged("the test checksum does not match"));
    }
    Ok(body)
}
