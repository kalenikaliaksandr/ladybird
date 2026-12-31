/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The saved pages of the tabs of a profile, which a later run of the browser can go on with.
//!
//! A page has two files: its own, which a renderer wrote, and a record of what the browser process knows of it. The
//! record is what counts: a page without one is gone at the next start.

mod ffi;
mod record;
mod store;

pub use record::{EntryOfFrame, MissedEvent, OfSite, PageRecord, ResponseHeader, SessionStorageItem};
pub use store::{Build, Store, StoredPage, UnwrittenRecord};

#[cfg(test)]
mod tests;
