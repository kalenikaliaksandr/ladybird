/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The saved pages of the tabs of a profile, which a later run of the browser can go on with.
//!
//! A page has two files: its own, which a renderer wrote, and a record of what the browser process knows of it. The
//! record is what counts: a page without one is gone at the next start.
//!
//! A shared worker whose pages are all away has two files as well. The page and the worker name each other. A worker
//! that goes on without a page that is closed is the same as ever, but no page comes back without its workers.

mod ffi;
mod record;
mod store;

pub use record::{
    EntryOfFrame, EntryOfPage, MissedEvent, OfSite, PageRecord, ResponseHeader, SessionStorageItem, StoredPort,
    WorkerRecord,
};
pub use store::{Build, OutdatedRecords, Store, Stored, StoredPage, StoredWorker, UnwrittenRecord};

#[cfg(test)]
mod tests;
