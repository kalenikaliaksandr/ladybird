/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the browser process has to know of a saved page, or of a shared worker of such pages, to have it come back.
//!
//! The fields go by their names in the file, and a later build compares them with its own before it reads any of them, as
//! it does with those of the page itself. A field that comes or goes needs a reason, or older records are refused.

use core::ffi::c_void;
use core::ptr::NonNull;

use ak::Utf16String;
use libgc_api::DefersCollections;
use libsnapshot_rust::kind::{PlaceOf, no_head};
use libsnapshot_rust::writer::Cells;
use libsnapshot_rust::{AnyCell, Kind, Loader, Part, Refusal, Rule, Snapshot, SnapshotField, Wire, Writer};

/// Bytes that are not text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

impl SnapshotField for Bytes {
    fn wire() -> Wire {
        Wire::Bytes
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_bytes(&self.0);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.read_bytes().map(|bytes| Self(bytes.to_vec()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Snapshot)]
pub struct ResponseHeader {
    #[snapshot("name")]
    pub name: Bytes,
    #[snapshot("value")]
    pub value: Bytes,
}

#[derive(Clone, Debug, PartialEq, Eq, Snapshot)]
pub struct SessionStorageItem {
    #[snapshot("key")]
    pub key: Utf16String,
    #[snapshot("value")]
    pub value: Utf16String,
}

/// The entry of the session history that a page was at, by which the browser finds it and goes back to it.
#[derive(Clone, Debug, PartialEq, Eq, Snapshot)]
pub struct EntryOfPage {
    #[snapshot("navigation API ID")]
    pub id: Utf16String,
    #[snapshot("navigation API key")]
    pub key: Utf16String,
    /// Those of all entries that its document had. They tell which document it was.
    #[snapshot("navigation API keys of the document")]
    pub keys_of_document: Vec<Utf16String>,
    /// What history.state is made from, and the state of the entry in the navigation API.
    #[snapshot("classic history API state")]
    pub classic_history_api_state: Bytes,
    #[snapshot("navigation API state")]
    pub navigation_api_state: Bytes,
    #[snapshot("scroll restoration is manual")]
    pub scroll_restoration_is_manual: bool,
}

/// What the history entry of a frame has from the navigation to its document.
#[derive(Clone, Debug, PartialEq, Eq, Snapshot)]
pub struct EntryOfFrame {
    /// The navigation API ID of the entry.
    #[snapshot("ID")]
    pub id: Utf16String,
    #[snapshot("creation URL of the document")]
    pub creation_url_of_document: Utf16String,
    /// As the referrer attribute of a request has it.
    #[snapshot("request referrer")]
    pub request_referrer: Utf16String,
    #[snapshot("request referrer policy")]
    pub request_referrer_policy: Utf16String,
    #[snapshot("initiator origin")]
    pub initiator_origin: Option<Utf16String>,
    #[snapshot("about base URL")]
    pub about_base_url: Option<Utf16String>,
    #[snapshot("has a policy container")]
    pub has_policy_container: bool,
    #[snapshot("was ever populated")]
    pub ever_populated: bool,
}

/// Something of a site that has a name.
#[derive(Clone, Debug, PartialEq, Eq, Snapshot)]
pub struct OfSite {
    #[snapshot("storage key")]
    pub storage_key: Utf16String,
    #[snapshot("name")]
    pub name: Utf16String,
}

/// What happened while the page was in its file alone, which it has yet to hear.
#[derive(Clone, Debug, PartialEq, Eq, Snapshot)]
pub enum MissedEvent {
    #[snapshot("local storage changed")]
    LocalStorageChanged {
        #[snapshot("storage key")]
        storage_key: Utf16String,
        #[snapshot("key")]
        key: Option<Utf16String>,
        #[snapshot("old value")]
        old_value: Option<Utf16String>,
        #[snapshot("new value")]
        new_value: Option<Utf16String>,
        /// The document that wrote it.
        #[snapshot("URL")]
        url: Utf16String,
    },
    /// Of any other kind, in the form that goes between the processes of one build. No other build can read it.
    #[snapshot("message")]
    Message {
        #[snapshot("message")]
        message: Bytes,
    },
}

/// A port whose other end is away as well.
#[derive(Clone, Debug, PartialEq, Eq, Snapshot)]
pub struct StoredPort {
    /// What the file of the page or the worker calls it.
    #[snapshot("number")]
    pub number: u64,
    /// What it has in common with the port at the other end, or 0 if that is gone.
    #[snapshot("link")]
    pub link: u64,
    #[snapshot("waiting messages")]
    pub messages: Vec<Bytes>,
}

#[derive(Clone, Debug, PartialEq, Eq, Snapshot)]
#[snapshot(kind = "saved page of a tab")]
pub struct PageRecord {
    /// The tab, by its number in the session.
    #[snapshot("tab")]
    pub tab: i64,
    #[snapshot("history entry")]
    pub history_entry: EntryOfPage,
    #[snapshot("size of the page file")]
    pub page_file_size: u64,
    #[snapshot("key of the page file")]
    pub page_key: Bytes,
    #[snapshot("response status")]
    pub response_status: u16,
    #[snapshot("response headers")]
    pub response_headers: Vec<ResponseHeader>,
    /// The ID of the environment of its window.
    #[snapshot("environment")]
    pub environment_id: Utf16String,
    /// The scope URL of the registration whose service worker controls the page.
    #[snapshot("scope of its service worker")]
    pub scope_of_service_worker: Option<Utf16String>,
    #[snapshot("had session cookies")]
    pub had_session_cookies: bool,
    #[snapshot("URL")]
    pub url: Utf16String,
    /// What the document was loaded from. Script may have changed the other one since.
    #[snapshot("creation URL")]
    pub creation_url: Utf16String,
    #[snapshot("storage key")]
    pub storage_key: Utf16String,
    #[snapshot("state of IndexedDB")]
    pub indexed_db: Utf16String,
    #[snapshot("digest of local storage")]
    pub local_storage: Utf16String,
    #[snapshot("session storage")]
    pub session_storage: Vec<SessionStorageItem>,
    #[snapshot("history entries of frames")]
    pub entries_of_frames: Vec<EntryOfFrame>,
    /// The storage keys of the local storage areas whose changes the page listens to.
    #[snapshot("observed local storage")]
    pub observed_local_storage: Vec<Utf16String>,
    /// Those that nobody has revoked since the page was saved.
    #[snapshot("usable blob URLs")]
    pub usable_blob_urls: Vec<Utf16String>,
    #[snapshot("observes cookies")]
    pub observes_cookies: bool,
    #[snapshot("open broadcast channels")]
    pub open_broadcast_channels: Vec<OfSite>,
    #[snapshot("open broadcast channels of its workers")]
    pub open_broadcast_channels_of_workers: Vec<OfSite>,
    #[snapshot("open databases")]
    pub open_databases: Vec<OfSite>,
    #[snapshot("missed events")]
    pub missed_events: Vec<MissedEvent>,
    #[snapshot("tab was visible")]
    pub was_visible: bool,
    #[snapshot("window had focus")]
    pub had_system_focus: bool,
    #[snapshot("had user edits")]
    pub had_user_edits: bool,
    #[snapshot("script may close the tab")]
    pub script_may_close_tab: bool,
    /// Whether the user would have been asked before the tab closes with what they typed.
    #[snapshot("asks before it closes")]
    pub asks_before_it_closes: bool,
    #[snapshot("ports that lead out")]
    pub ports: Vec<StoredPort>,
    /// The names of the shared workers that the page can't come back without.
    #[snapshot("shared workers")]
    pub shared_workers: Vec<Bytes>,
}

/// A shared worker that is away as all of its owners are.
#[derive(Clone, Debug, PartialEq, Snapshot)]
#[snapshot(kind = "saved shared worker")]
pub struct WorkerRecord {
    /// The names of the pages.
    #[snapshot("owners")]
    pub owners: Vec<Bytes>,
    #[snapshot("size of the worker file")]
    pub file_size: u64,
    #[snapshot("key of the worker file")]
    pub key: Bytes,
    #[snapshot("open broadcast channels")]
    pub open_broadcast_channels: Vec<OfSite>,
    #[snapshot("open databases")]
    pub open_databases: Vec<OfSite>,
    #[snapshot("storage key")]
    pub storage_key: Utf16String,
    #[snapshot("constructor URL")]
    pub url: Utf16String,
    #[snapshot("name")]
    pub name: Utf16String,
    #[snapshot("top-level site")]
    pub top_level_site: Option<Utf16String>,
    #[snapshot("has cross-site ancestor")]
    pub has_cross_site_ancestor: bool,
    #[snapshot("is module")]
    pub is_module: bool,
    #[snapshot("credentials")]
    pub credentials: Utf16String,
    #[snapshot("extended lifetime")]
    pub extended_lifetime: bool,
    #[snapshot("is secure context")]
    pub is_secure_context: bool,
    #[snapshot("had session cookies")]
    pub had_session_cookies: bool,
    #[snapshot("response URL")]
    pub response_url: Utf16String,
    #[snapshot("response status")]
    pub response_status: u16,
    #[snapshot("response headers")]
    pub response_headers: Vec<ResponseHeader>,
    /// In milliseconds since the Unix epoch.
    #[snapshot("time origin")]
    pub time_origin: f64,
    #[snapshot("ports that lead out")]
    pub ports: Vec<StoredPort>,
}

struct Whole;

impl<T> PlaceOf<T> for Whole {
    fn place(cell: AnyCell) -> Option<*mut T> {
        Some(cell.cast().as_ptr())
    }
}

/// What a file of the store with such a record is about.
pub trait Record: Sized + 'static {
    const RECORD: &'static Kind;

    fn to_body(&self) -> Result<Vec<u8>, String> {
        let record = OnlyTheRecord(Self::RECORD);
        Writer::new(&record, &record, &[])
            .write(&[NonNull::from(self).cast()])
            .map_err(|refusals| list_of(&refusals))
    }

    fn from_body(body: &[u8]) -> Result<Self, String> {
        let find_kind = |name: &str| (name == Self::RECORD.name).then_some(Self::RECORD);
        let record = OnlyTheRecord(Self::RECORD);
        let mut loader =
            Loader::new(&record, core::ptr::null(), body, &find_kind).map_err(|refusals| list_of(&refusals))?;
        // SAFETY: A record refers to nothing, and nobody sees one that is refused.
        unsafe { loader.load() }.map_err(|refusal| refusal.to_string())?;
        let &[record] = loader.cells_of(Self::RECORD) else {
            return Err("it is not one record".to_string());
        };
        // SAFETY: Its kind boxed it, and every field has its value.
        Ok(*unsafe { Box::from_raw(record.cast::<Self>().as_ptr()) })
    }
}

macro_rules! records {
    ($($type:ty),*) => {$(
        impl Record for $type {
            const RECORD: &'static Kind = {
                static RECORD: Kind = Kind {
                    name: <$type>::KIND,
                    meaning: <$type>::MEANING,
                    retired: <$type>::RETIRED,
                    parts: const { &[Part::of::<$type, Whole>()] },
                    head: no_head,
                    make: |loader| {
                        // NB: from_body() takes it back. A record that is refused halfway leaves it, since not every field
                        //     has a value.
                        let place = NonNull::from(Box::leak(Box::<$type>::new_zeroed())).cast::<$type>();
                        // SAFETY: The storage is new and zeroed.
                        unsafe { <$type>::initialize(place.as_ptr(), core::ptr::null(), loader) };
                        Ok(place.cast())
                    },
                    after_load: |_, _| Ok(()),
                };
                &RECORD
            };
        }
    )*};
}

records!(PageRecord, WorkerRecord);

/// A record is written and read as the one cell of a snapshot.
struct OnlyTheRecord(&'static Kind);

// SAFETY: The browser process has no heap that is collected.
unsafe impl DefersCollections for OnlyTheRecord {}

impl Cells for OnlyTheRecord {
    fn rule_of(&self, _: AnyCell) -> Rule {
        Rule::Written(self.0)
    }

    fn vm(&self) -> *const c_void {
        core::ptr::null()
    }
}

fn list_of(refusals: &[Refusal]) -> String {
    let refusals: Vec<_> = refusals.iter().map(ToString::to_string).collect();
    refusals.join(", ")
}
