/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The C ABI of the store. The arguments that hold pointers lend what they point to for the call.

use std::ffi::c_void;

use ak::{Utf16String, Utf16View};
use libsnapshot_rust::response_header;

use super::record::Bytes;
use super::store::RecordOfFile;
use super::{
    Build, EntryOfFrame, EntryOfPage, MissedEvent, OfSite, OutdatedRecords, PageRecord, ResponseHeader,
    SessionStorageItem, Store, StoredPage, StoredPort, UnwrittenRecord, WorkerRecord,
};
use crate::ffi_bytes::FfiBytes;
use crate::rust_panic::abort_on_panic;

#[repr(C)]
pub struct FfiResponseHeader {
    name: FfiBytes,
    value: FfiBytes,
}

#[repr(C)]
pub struct FfiSessionStorageItem {
    key: *const Utf16String,
    value: *const Utf16String,
}

#[repr(C)]
pub struct FfiEntryOfPage {
    id: *const Utf16String,
    key: *const Utf16String,
    keys_of_document: *const FfiBytes,
    key_of_document_count: usize,
    classic_history_api_state: FfiBytes,
    navigation_api_state: FfiBytes,
    scroll_restoration_is_manual: bool,
}

#[repr(C)]
pub struct FfiEntryOfFrame {
    id: *const Utf16String,
    creation_url_of_document: *const Utf16String,
    request_referrer: *const Utf16String,
    request_referrer_policy: *const Utf16String,
    /// Null for none, as the URL.
    initiator_origin: *const Utf16String,
    about_base_url: *const Utf16String,
    has_policy_container: bool,
    ever_populated: bool,
}

#[repr(C)]
pub struct FfiOfSite {
    storage_key: FfiBytes,
    name: *const Utf16String,
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_response_header_is_done(name: FfiBytes) -> bool {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| response_header::is_done(unsafe { name.as_slice() }))
}

/// # Safety
/// The pointers must lead to what they say.
unsafe fn to_things_of_sites(things: *const FfiOfSite, count: usize) -> Vec<OfSite> {
    // SAFETY: Guaranteed by the caller.
    let things = unsafe { ak::slice_from_raw_parts(things, count) };
    let to_thing = |thing: &FfiOfSite| OfSite {
        // SAFETY: As above.
        storage_key: Utf16String::from_utf8(&unsafe { thing.storage_key.to_string_lossy() }),
        // SAFETY: As above.
        name: unsafe { (*thing.name).clone() },
    };
    things.iter().map(to_thing).collect()
}

/// The storage keys in the form in which they are lent, in the order of the things.
fn storage_keys_of(things: &[OfSite]) -> Vec<String> {
    things.iter().map(|thing| to_utf8(&thing.storage_key)).collect()
}

fn lend_things(things: &[OfSite], storage_keys: &[String]) -> Vec<FfiOfSite> {
    let lend = |(thing, storage_key): (&OfSite, &String)| FfiOfSite {
        storage_key: FfiBytes::from_slice(storage_key.as_bytes()),
        name: &raw const thing.name,
    };
    things.iter().zip(storage_keys).map(lend).collect()
}

/// A change of local storage, or a message if that is not empty.
#[repr(C)]
pub struct FfiMissedEvent {
    message: FfiBytes,
    storage_key: FfiBytes,
    url: FfiBytes,
    /// Null for none, as the values.
    key: *const Utf16String,
    old_value: *const Utf16String,
    new_value: *const Utf16String,
}

impl FfiMissedEvent {
    /// # Safety
    /// The pointers must lead to what they say.
    unsafe fn to_event(&self) -> MissedEvent {
        // SAFETY: Guaranteed by the caller.
        unsafe {
            let message = self.message.as_slice();
            if !message.is_empty() {
                return MissedEvent::Message {
                    message: Bytes(message.to_vec()),
                };
            }
            let text = |bytes: FfiBytes| Utf16String::from_utf8(&bytes.to_string_lossy());
            MissedEvent::LocalStorageChanged {
                storage_key: text(self.storage_key),
                key: self.key.as_ref().cloned(),
                old_value: self.old_value.as_ref().cloned(),
                new_value: self.new_value.as_ref().cloned(),
                url: text(self.url),
            }
        }
    }

    /// `storage_key` and `url` are those of the event.
    fn lend(event: &MissedEvent, [storage_key, url]: &[String; 2]) -> Self {
        let lend = |text: &Option<Utf16String>| text.as_ref().map_or(core::ptr::null(), |text| &raw const *text);
        let nothing = FfiBytes::from_slice(&[]);
        match event {
            MissedEvent::LocalStorageChanged {
                key,
                old_value,
                new_value,
                ..
            } => Self {
                message: nothing,
                storage_key: FfiBytes::from_slice(storage_key.as_bytes()),
                url: FfiBytes::from_slice(url.as_bytes()),
                key: lend(key),
                old_value: lend(old_value),
                new_value: lend(new_value),
            },
            MissedEvent::Message { message } => Self {
                message: FfiBytes::from_slice(&message.0),
                storage_key: nothing,
                url: nothing,
                key: core::ptr::null(),
                old_value: core::ptr::null(),
                new_value: core::ptr::null(),
            },
        }
    }
}

fn storage_key_and_url_of(event: &MissedEvent) -> [String; 2] {
    match event {
        MissedEvent::LocalStorageChanged { storage_key, url, .. } => [to_utf8(storage_key), to_utf8(url)],
        MissedEvent::Message { .. } => Default::default(),
    }
}

fn to_utf8(text: &Utf16String) -> String {
    Utf16View::from(text.as_units()).to_utf8()
}

#[repr(C)]
pub struct FfiStoredPort {
    number: u64,
    link: u64,
    messages: *const FfiBytes,
    message_count: usize,
}

#[repr(C)]
pub struct FfiWorkerRecord {
    owners: *const FfiBytes,
    owner_count: usize,
    file_size: u64,
    key: FfiBytes,
    open_broadcast_channels: *const FfiOfSite,
    open_broadcast_channel_count: usize,
    open_databases: *const FfiOfSite,
    open_database_count: usize,
    storage_key: FfiBytes,
    url: FfiBytes,
    name: *const Utf16String,
    /// Null if there is none.
    top_level_site: *const Utf16String,
    has_cross_site_ancestor: bool,
    is_module: bool,
    credentials: FfiBytes,
    extended_lifetime: bool,
    is_secure_context: bool,
    had_session_cookies: bool,
    response_url: FfiBytes,
    response_status: u16,
    response_headers: *const FfiResponseHeader,
    response_header_count: usize,
    time_origin: f64,
    ports: *const FfiStoredPort,
    port_count: usize,
}

/// # Safety
/// The bytes must be lent for the call.
unsafe fn text_of(bytes: FfiBytes) -> Utf16String {
    // SAFETY: Guaranteed by the caller.
    Utf16String::from_utf8(&unsafe { bytes.to_string_lossy() })
}

/// # Safety
/// The pointer must lead to that many, whose bytes are lent for the call.
unsafe fn all_bytes_of(bytes: *const FfiBytes, count: usize) -> Vec<Bytes> {
    // SAFETY: Guaranteed by the caller.
    let bytes = unsafe { ak::slice_from_raw_parts(bytes, count) }.iter();
    // SAFETY: Guaranteed by the caller.
    bytes.map(|bytes| Bytes(unsafe { bytes.as_slice() }.to_vec())).collect()
}

/// # Safety
/// As for `all_bytes_of()`.
unsafe fn headers_of(headers: *const FfiResponseHeader, count: usize) -> Vec<ResponseHeader> {
    // SAFETY: Guaranteed by the caller.
    let headers = unsafe { ak::slice_from_raw_parts(headers, count) }.iter();
    headers
        .map(|header| {
            // SAFETY: Guaranteed by the caller.
            let [name, value] = [header.name, header.value].map(|bytes| Bytes(unsafe { bytes.as_slice() }.to_vec()));
            ResponseHeader { name, value }
        })
        .collect()
}

/// # Safety
/// As for `all_bytes_of()`.
unsafe fn ports_of(ports: *const FfiStoredPort, count: usize) -> Vec<StoredPort> {
    // SAFETY: Guaranteed by the caller.
    let ports = unsafe { ak::slice_from_raw_parts(ports, count) }.iter();
    ports
        .map(|port| StoredPort {
            number: port.number,
            link: port.link,
            // SAFETY: Guaranteed by the caller.
            messages: unsafe { all_bytes_of(port.messages, port.message_count) },
        })
        .collect()
}

fn lend_all(bytes: &[Bytes]) -> Vec<FfiBytes> {
    bytes.iter().map(|bytes| FfiBytes::from_slice(&bytes.0)).collect()
}

fn lend_headers(headers: &[ResponseHeader]) -> Vec<FfiResponseHeader> {
    headers
        .iter()
        .map(|header| FfiResponseHeader {
            name: FfiBytes::from_slice(&header.name.0),
            value: FfiBytes::from_slice(&header.value.0),
        })
        .collect()
}

/// Ports as the other side sees them, which lend their messages from the records.
struct LentPorts {
    ports: Vec<FfiStoredPort>,
    _messages: Vec<Vec<FfiBytes>>,
}

impl LentPorts {
    fn new(ports: &[StoredPort]) -> Self {
        let messages: Vec<_> = ports.iter().map(|port| lend_all(&port.messages)).collect();
        let ports = ports.iter().zip(&messages);
        let ports = ports.map(|(port, messages)| FfiStoredPort {
            number: port.number,
            link: port.link,
            messages: messages.as_ptr(),
            message_count: messages.len(),
        });
        Self {
            ports: ports.collect(),
            _messages: messages,
        }
    }
}

impl FfiWorkerRecord {
    /// # Safety
    /// The pointers must lead to what they say.
    unsafe fn to_record(&self) -> WorkerRecord {
        // SAFETY: Guaranteed by the caller.
        unsafe {
            WorkerRecord {
                owners: all_bytes_of(self.owners, self.owner_count),
                file_size: self.file_size,
                key: Bytes(self.key.as_slice().to_vec()),
                open_broadcast_channels: to_things_of_sites(
                    self.open_broadcast_channels,
                    self.open_broadcast_channel_count,
                ),
                open_databases: to_things_of_sites(self.open_databases, self.open_database_count),
                storage_key: text_of(self.storage_key),
                url: text_of(self.url),
                name: (*self.name).clone(),
                top_level_site: self.top_level_site.as_ref().cloned(),
                has_cross_site_ancestor: self.has_cross_site_ancestor,
                is_module: self.is_module,
                credentials: text_of(self.credentials),
                extended_lifetime: self.extended_lifetime,
                is_secure_context: self.is_secure_context,
                had_session_cookies: self.had_session_cookies,
                response_url: text_of(self.response_url),
                response_status: self.response_status,
                response_headers: headers_of(self.response_headers, self.response_header_count),
                time_origin: self.time_origin,
                ports: ports_of(self.ports, self.port_count),
            }
        }
    }

    fn lend(record: &WorkerRecord, name: &str, context: *mut c_void, take: OnStoredWorker) {
        let owners = lend_all(&record.owners);
        let headers = lend_headers(&record.response_headers);
        let ports = LentPorts::new(&record.ports);
        let keys_of_channels = storage_keys_of(&record.open_broadcast_channels);
        let channels = lend_things(&record.open_broadcast_channels, &keys_of_channels);
        let keys_of_databases = storage_keys_of(&record.open_databases);
        let databases = lend_things(&record.open_databases, &keys_of_databases);
        let texts = [
            &record.storage_key,
            &record.url,
            &record.credentials,
            &record.response_url,
        ]
        .map(to_utf8);
        let [storage_key, url, credentials, response_url] =
            texts.each_ref().map(|text| FfiBytes::from_slice(text.as_bytes()));
        let lent = Self {
            owners: owners.as_ptr(),
            owner_count: owners.len(),
            file_size: record.file_size,
            key: FfiBytes::from_slice(&record.key.0),
            open_broadcast_channels: channels.as_ptr(),
            open_broadcast_channel_count: channels.len(),
            open_databases: databases.as_ptr(),
            open_database_count: databases.len(),
            storage_key,
            url,
            name: &raw const record.name,
            top_level_site: record
                .top_level_site
                .as_ref()
                .map_or(core::ptr::null(), core::ptr::from_ref),
            has_cross_site_ancestor: record.has_cross_site_ancestor,
            is_module: record.is_module,
            credentials,
            extended_lifetime: record.extended_lifetime,
            is_secure_context: record.is_secure_context,
            had_session_cookies: record.had_session_cookies,
            response_url,
            response_status: record.response_status,
            response_headers: headers.as_ptr(),
            response_header_count: headers.len(),
            time_origin: record.time_origin,
            ports: ports.ports.as_ptr(),
            port_count: ports.ports.len(),
        };
        // SAFETY: The caller of saved_pages_open() gave both.
        unsafe { take(context, FfiBytes::from_slice(name.as_bytes()), &lent) };
    }
}

#[repr(C)]
pub struct FfiPageRecord {
    tab: i64,
    history_entry: FfiEntryOfPage,
    page_file_size: u64,
    page_key: FfiBytes,
    response_status: u16,
    response_headers: *const FfiResponseHeader,
    response_header_count: usize,
    environment_id: FfiBytes,
    scope_of_service_worker: *const Utf16String,
    had_session_cookies: bool,
    url: FfiBytes,
    creation_url: FfiBytes,
    storage_key: FfiBytes,
    indexed_db: FfiBytes,
    local_storage: FfiBytes,
    session_storage: *const FfiSessionStorageItem,
    session_storage_count: usize,
    entries_of_frames: *const FfiEntryOfFrame,
    entry_of_frame_count: usize,
    observed_local_storage: *const FfiBytes,
    observed_local_storage_count: usize,
    usable_blob_urls: *const FfiBytes,
    usable_blob_url_count: usize,
    observes_cookies: bool,
    open_broadcast_channels: *const FfiOfSite,
    open_broadcast_channel_count: usize,
    open_broadcast_channels_of_workers: *const FfiOfSite,
    open_broadcast_channel_of_workers_count: usize,
    open_databases: *const FfiOfSite,
    open_database_count: usize,
    missed_events: *const FfiMissedEvent,
    missed_event_count: usize,
    was_visible: bool,
    had_system_focus: bool,
    had_user_edits: bool,
    script_may_close_tab: bool,
    asks_before_it_closes: bool,
    ports: *const FfiStoredPort,
    port_count: usize,
    shared_workers: *const FfiBytes,
    shared_worker_count: usize,
}

impl FfiPageRecord {
    /// # Safety
    /// The pointers must lead to what they say.
    unsafe fn to_record(&self) -> PageRecord {
        // SAFETY: Guaranteed by the caller.
        unsafe {
            let items = ak::slice_from_raw_parts(self.session_storage, self.session_storage_count);
            let entries_of_frames = ak::slice_from_raw_parts(self.entries_of_frames, self.entry_of_frame_count);
            let observed = ak::slice_from_raw_parts(self.observed_local_storage, self.observed_local_storage_count);
            let blob_urls = ak::slice_from_raw_parts(self.usable_blob_urls, self.usable_blob_url_count);
            let entry = &self.history_entry;
            let keys_of_document = ak::slice_from_raw_parts(entry.keys_of_document, entry.key_of_document_count);
            let missed_events = ak::slice_from_raw_parts(self.missed_events, self.missed_event_count);
            PageRecord {
                tab: self.tab,
                history_entry: EntryOfPage {
                    id: (*entry.id).clone(),
                    key: (*entry.key).clone(),
                    keys_of_document: keys_of_document.iter().map(|&key| text_of(key)).collect(),
                    classic_history_api_state: Bytes(entry.classic_history_api_state.as_slice().to_vec()),
                    navigation_api_state: Bytes(entry.navigation_api_state.as_slice().to_vec()),
                    scroll_restoration_is_manual: entry.scroll_restoration_is_manual,
                },
                page_file_size: self.page_file_size,
                page_key: Bytes(self.page_key.as_slice().to_vec()),
                response_status: self.response_status,
                response_headers: headers_of(self.response_headers, self.response_header_count),
                environment_id: text_of(self.environment_id),
                scope_of_service_worker: self.scope_of_service_worker.as_ref().cloned(),
                had_session_cookies: self.had_session_cookies,
                url: text_of(self.url),
                creation_url: text_of(self.creation_url),
                storage_key: text_of(self.storage_key),
                indexed_db: text_of(self.indexed_db),
                local_storage: text_of(self.local_storage),
                session_storage: items
                    .iter()
                    .map(|item| SessionStorageItem {
                        key: (*item.key).clone(),
                        value: (*item.value).clone(),
                    })
                    .collect(),
                entries_of_frames: entries_of_frames
                    .iter()
                    .map(|entry| EntryOfFrame {
                        id: (*entry.id).clone(),
                        creation_url_of_document: (*entry.creation_url_of_document).clone(),
                        request_referrer: (*entry.request_referrer).clone(),
                        request_referrer_policy: (*entry.request_referrer_policy).clone(),
                        initiator_origin: entry.initiator_origin.as_ref().cloned(),
                        about_base_url: entry.about_base_url.as_ref().cloned(),
                        has_policy_container: entry.has_policy_container,
                        ever_populated: entry.ever_populated,
                    })
                    .collect(),
                observed_local_storage: observed.iter().map(|&storage_key| text_of(storage_key)).collect(),
                usable_blob_urls: blob_urls.iter().map(|&url| text_of(url)).collect(),
                observes_cookies: self.observes_cookies,
                open_broadcast_channels: to_things_of_sites(
                    self.open_broadcast_channels,
                    self.open_broadcast_channel_count,
                ),
                open_broadcast_channels_of_workers: to_things_of_sites(
                    self.open_broadcast_channels_of_workers,
                    self.open_broadcast_channel_of_workers_count,
                ),
                open_databases: to_things_of_sites(self.open_databases, self.open_database_count),
                missed_events: missed_events.iter().map(|event| event.to_event()).collect(),
                was_visible: self.was_visible,
                had_system_focus: self.had_system_focus,
                had_user_edits: self.had_user_edits,
                script_may_close_tab: self.script_may_close_tab,
                asks_before_it_closes: self.asks_before_it_closes,
                ports: ports_of(self.ports, self.port_count),
                shared_workers: all_bytes_of(self.shared_workers, self.shared_worker_count),
            }
        }
    }

    fn lend(page: &StoredPage, context: *mut c_void, take: OnStoredPage) {
        let record = &page.record;
        let headers = lend_headers(&record.response_headers);
        let ports = LentPorts::new(&record.ports);
        let shared_workers = lend_all(&record.shared_workers);
        let items: Vec<_> = record
            .session_storage
            .iter()
            .map(|item| FfiSessionStorageItem {
                key: &raw const item.key,
                value: &raw const item.value,
            })
            .collect();
        let lend = |text: &Option<Utf16String>| text.as_ref().map_or(core::ptr::null(), core::ptr::from_ref);
        let entries_of_frames: Vec<_> = record
            .entries_of_frames
            .iter()
            .map(|entry| FfiEntryOfFrame {
                id: &raw const entry.id,
                creation_url_of_document: &raw const entry.creation_url_of_document,
                request_referrer: &raw const entry.request_referrer,
                request_referrer_policy: &raw const entry.request_referrer_policy,
                initiator_origin: lend(&entry.initiator_origin),
                about_base_url: lend(&entry.about_base_url),
                has_policy_container: entry.has_policy_container,
                ever_populated: entry.ever_populated,
            })
            .collect();
        let texts = [
            &record.environment_id,
            &record.url,
            &record.creation_url,
            &record.storage_key,
            &record.indexed_db,
            &record.local_storage,
        ]
        .map(to_utf8);
        let [
            environment_id,
            url,
            creation_url,
            storage_key,
            indexed_db,
            local_storage,
        ] = texts.each_ref().map(|text| FfiBytes::from_slice(text.as_bytes()));
        let lend_texts = |texts: &[String]| -> Vec<_> {
            let lent = texts.iter().map(|text| FfiBytes::from_slice(text.as_bytes()));
            lent.collect()
        };
        let observed_texts: Vec<_> = record.observed_local_storage.iter().map(to_utf8).collect();
        let observed = lend_texts(&observed_texts);
        let blob_url_texts: Vec<_> = record.usable_blob_urls.iter().map(to_utf8).collect();
        let blob_urls = lend_texts(&blob_url_texts);
        let entry = &record.history_entry;
        let key_texts: Vec<_> = entry.keys_of_document.iter().map(to_utf8).collect();
        let keys_of_document = lend_texts(&key_texts);
        let keys_of_channels = storage_keys_of(&record.open_broadcast_channels);
        let channels = lend_things(&record.open_broadcast_channels, &keys_of_channels);
        let keys_of_channels_of_workers = storage_keys_of(&record.open_broadcast_channels_of_workers);
        let channels_of_workers = lend_things(&record.open_broadcast_channels_of_workers, &keys_of_channels_of_workers);
        let keys_of_databases = storage_keys_of(&record.open_databases);
        let databases = lend_things(&record.open_databases, &keys_of_databases);
        let texts_of_events: Vec<_> = record.missed_events.iter().map(storage_key_and_url_of).collect();
        let events = record.missed_events.iter().zip(&texts_of_events);
        let events: Vec<_> = events
            .map(|(event, texts)| FfiMissedEvent::lend(event, texts))
            .collect();
        let lent = Self {
            tab: record.tab,
            history_entry: FfiEntryOfPage {
                id: &raw const entry.id,
                key: &raw const entry.key,
                keys_of_document: keys_of_document.as_ptr(),
                key_of_document_count: keys_of_document.len(),
                classic_history_api_state: FfiBytes::from_slice(&entry.classic_history_api_state.0),
                navigation_api_state: FfiBytes::from_slice(&entry.navigation_api_state.0),
                scroll_restoration_is_manual: entry.scroll_restoration_is_manual,
            },
            page_file_size: record.page_file_size,
            page_key: FfiBytes::from_slice(&record.page_key.0),
            response_status: record.response_status,
            response_headers: headers.as_ptr(),
            response_header_count: headers.len(),
            environment_id,
            scope_of_service_worker: lend(&record.scope_of_service_worker),
            had_session_cookies: record.had_session_cookies,
            url,
            creation_url,
            storage_key,
            indexed_db,
            local_storage,
            session_storage: items.as_ptr(),
            session_storage_count: items.len(),
            entries_of_frames: entries_of_frames.as_ptr(),
            entry_of_frame_count: entries_of_frames.len(),
            observed_local_storage: observed.as_ptr(),
            observed_local_storage_count: observed.len(),
            usable_blob_urls: blob_urls.as_ptr(),
            usable_blob_url_count: blob_urls.len(),
            observes_cookies: record.observes_cookies,
            open_broadcast_channels: channels.as_ptr(),
            open_broadcast_channel_count: channels.len(),
            open_broadcast_channels_of_workers: channels_of_workers.as_ptr(),
            open_broadcast_channel_of_workers_count: channels_of_workers.len(),
            open_databases: databases.as_ptr(),
            open_database_count: databases.len(),
            missed_events: events.as_ptr(),
            missed_event_count: events.len(),
            was_visible: record.was_visible,
            had_system_focus: record.had_system_focus,
            had_user_edits: record.had_user_edits,
            script_may_close_tab: record.script_may_close_tab,
            asks_before_it_closes: record.asks_before_it_closes,
            ports: ports.ports.as_ptr(),
            port_count: ports.ports.len(),
            shared_workers: shared_workers.as_ptr(),
            shared_worker_count: shared_workers.len(),
        };
        // SAFETY: The caller of saved_pages_open() gave both.
        unsafe {
            take(
                context,
                FfiBytes::from_slice(page.name.as_bytes()),
                page.saved_at,
                &lent,
            );
        };
    }
}

/// Takes a page that an earlier run left, lent for the call. It was saved at a time in seconds since the Unix epoch.
pub type OnStoredPage =
    unsafe extern "C" fn(context: *mut c_void, name: FfiBytes, saved_at: u64, record: &FfiPageRecord);
/// The same for a shared worker. All pages come before the first one, as its owners are among them.
pub type OnStoredWorker = unsafe extern "C" fn(context: *mut c_void, name: FfiBytes, record: &FfiWorkerRecord);

/// Opens the store, or gives null and says why on the log.
///
/// # Safety
/// The bytes must be lent for the call, and `on_page` and `on_worker` must accept `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_open(
    directory: FfiBytes,
    secret: FfiBytes,
    release: FfiBytes,
    commit: FfiBytes,
    committed_at: u64,
    context: *mut c_void,
    on_page: OnStoredPage,
    on_worker: OnStoredWorker,
) -> *mut Store {
    abort_on_panic(|| {
        // SAFETY: Guaranteed by the caller.
        let (directory, secret, release, commit) = unsafe {
            (
                directory.to_path(),
                secret.to_path(),
                release.to_string_lossy(),
                commit.to_string_lossy(),
            )
        };
        let build = Build {
            release,
            commit,
            committed_at,
        };
        match Store::open(&directory, &secret, build) {
            Ok((store, pages, workers)) => {
                for page in &pages {
                    FfiPageRecord::lend(page, context, on_page);
                }
                for worker in &workers {
                    FfiWorkerRecord::lend(&worker.record, &worker.name, context, on_worker);
                }
                Box::into_raw(Box::new(store))
            }
            Err(error) => {
                ak::dbgln!("Unable to open the store of saved pages: {error}");
                core::ptr::null_mut()
            }
        }
    })
}

/// # Safety
/// `store` must come from `saved_pages_open()`, and not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_close(store: *mut Store) {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| drop(unsafe { Box::from_raw(store) }));
}

/// Makes the record of the page, for `saved_pages_write_record()`. Returns null if that failed.
///
/// # Safety
/// The bytes and the record must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_record_of(
    store: &Store,
    name: FfiBytes,
    record: &FfiPageRecord,
) -> *mut UnwrittenRecord {
    abort_on_panic(|| {
        // SAFETY: Guaranteed by the caller.
        let (name, record) = unsafe { (name.to_string_lossy(), record.to_record()) };
        record_of(store, &name, &record)
    })
}

/// The same for a shared worker.
///
/// # Safety
/// The bytes and the record must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_record_of_shared_worker(
    store: &Store,
    name: FfiBytes,
    record: &FfiWorkerRecord,
) -> *mut UnwrittenRecord {
    abort_on_panic(|| {
        // SAFETY: Guaranteed by the caller.
        let (name, record) = unsafe { (name.to_string_lossy(), record.to_record()) };
        record_of(store, &name, &record)
    })
}

fn record_of<T: RecordOfFile>(store: &Store, name: &str, record: &T) -> *mut UnwrittenRecord {
    match store.record_of(name, record) {
        Ok(record) => Box::into_raw(Box::new(record)),
        Err(error) => {
            ak::dbgln!("Unable to make the record of a saved page: {error}");
            core::ptr::null_mut()
        }
    }
}

/// Writes the record and frees it, on any thread. Returns false if that failed.
///
/// # Safety
/// `record` must come from one of these two, and not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_write_record(record: *mut UnwrittenRecord, waits_for_disk: bool) -> bool {
    abort_on_panic(|| {
        // SAFETY: Guaranteed by the caller.
        let record = unsafe { Box::from_raw(record) };
        record
            .write(waits_for_disk)
            .inspect_err(|error| ak::dbgln!("Unable to keep a saved page beyond this run: {error}"))
            .is_ok()
    })
}

/// Lends the records that are outdated to another thread, for `saved_pages_invalidate_and_remove()`. Null if there are
/// none, or if a thread is at it already, which takes the new ones too.
#[unsafe(no_mangle)]
pub extern "C" fn saved_pages_outdated_records_for_thread(store: &Store) -> *mut OutdatedRecords {
    abort_on_panic(|| {
        store
            .outdated_records_for_thread()
            .map_or(core::ptr::null_mut(), |records| Box::into_raw(Box::new(records)))
    })
}

/// Has no later run believe the records, also after a power failure, and frees them, on any thread.
///
/// # Safety
/// `records` must come from `saved_pages_outdated_records_for_thread()`, and not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_invalidate_and_remove(records: *mut OutdatedRecords) {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| unsafe { Box::from_raw(records) }.invalidate_and_remove());
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_did_write_record(store: &mut Store, name: FfiBytes) {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| {
        if let Err(error) = store.did_write_record(&unsafe { name.to_string_lossy() }) {
            ak::dbgln!("Unable to keep the record of a saved page: {error}");
        }
    });
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_did_start_to_return(store: &mut Store, name: FfiBytes) -> bool {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| store.did_start_to_return(&unsafe { name.to_string_lossy() }).is_ok())
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_did_return(store: &mut Store, name: FfiBytes) -> bool {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| store.did_return(&unsafe { name.to_string_lossy() }).is_ok())
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_outdate(store: &mut Store, name: FfiBytes) {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| store.outdate(&unsafe { name.to_string_lossy() }));
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_remove(store: &mut Store, name: FfiBytes) {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| store.remove(&unsafe { name.to_string_lossy() }));
}
