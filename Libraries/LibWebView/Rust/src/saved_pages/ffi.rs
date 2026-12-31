/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The C ABI of the store. The arguments that hold pointers lend what they point to for the call.

use std::ffi::c_void;

use ak::{Utf16String, Utf16View};

use super::record::Bytes;
use super::{Build, EntryOfFrame, PageRecord, ResponseHeader, SessionStorageItem, Store, StoredPage, UnwrittenRecord};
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
pub struct FfiEntryOfFrame {
    id: *const Utf16String,
    request_referrer: *const Utf16String,
    request_referrer_policy: *const Utf16String,
    /// Null for none, as the URL.
    initiator_origin: *const Utf16String,
    about_base_url: *const Utf16String,
    has_policy_container: bool,
    ever_populated: bool,
}

#[repr(C)]
pub struct FfiPageRecord {
    tab: i64,
    history_entry: *const Utf16String,
    page_file_size: u64,
    page_key: FfiBytes,
    response_status: u16,
    response_headers: *const FfiResponseHeader,
    response_header_count: usize,
    had_session_cookies: bool,
    storage_key: FfiBytes,
    indexed_db: FfiBytes,
    local_storage: FfiBytes,
    session_storage: *const FfiSessionStorageItem,
    session_storage_count: usize,
    entries_of_frames: *const FfiEntryOfFrame,
    entry_of_frame_count: usize,
    was_visible: bool,
    had_system_focus: bool,
    had_user_edits: bool,
}

impl FfiPageRecord {
    /// # Safety
    /// The pointers must lead to what they say.
    unsafe fn to_record(&self) -> PageRecord {
        // SAFETY: Guaranteed by the caller.
        unsafe {
            let text = |bytes: FfiBytes| Utf16String::from_utf8(&bytes.to_string_lossy());
            let headers = ak::slice_from_raw_parts(self.response_headers, self.response_header_count);
            let items = ak::slice_from_raw_parts(self.session_storage, self.session_storage_count);
            let entries_of_frames = ak::slice_from_raw_parts(self.entries_of_frames, self.entry_of_frame_count);
            PageRecord {
                tab: self.tab,
                history_entry: (*self.history_entry).clone(),
                page_file_size: self.page_file_size,
                page_key: Bytes(self.page_key.as_slice().to_vec()),
                response_status: self.response_status,
                response_headers: headers
                    .iter()
                    .map(|header| ResponseHeader {
                        name: Bytes(header.name.as_slice().to_vec()),
                        value: Bytes(header.value.as_slice().to_vec()),
                    })
                    .collect(),
                had_session_cookies: self.had_session_cookies,
                storage_key: text(self.storage_key),
                indexed_db: text(self.indexed_db),
                local_storage: text(self.local_storage),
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
                        request_referrer: (*entry.request_referrer).clone(),
                        request_referrer_policy: (*entry.request_referrer_policy).clone(),
                        initiator_origin: entry.initiator_origin.as_ref().cloned(),
                        about_base_url: entry.about_base_url.as_ref().cloned(),
                        has_policy_container: entry.has_policy_container,
                        ever_populated: entry.ever_populated,
                    })
                    .collect(),
                was_visible: self.was_visible,
                had_system_focus: self.had_system_focus,
                had_user_edits: self.had_user_edits,
            }
        }
    }

    fn lend(page: &StoredPage, context: *mut c_void, take: OnStoredPage) {
        let record = &page.record;
        let headers: Vec<_> = record
            .response_headers
            .iter()
            .map(|header| FfiResponseHeader {
                name: FfiBytes::from_slice(&header.name.0),
                value: FfiBytes::from_slice(&header.value.0),
            })
            .collect();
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
                request_referrer: &raw const entry.request_referrer,
                request_referrer_policy: &raw const entry.request_referrer_policy,
                initiator_origin: lend(&entry.initiator_origin),
                about_base_url: lend(&entry.about_base_url),
                has_policy_container: entry.has_policy_container,
                ever_populated: entry.ever_populated,
            })
            .collect();
        let texts = [&record.storage_key, &record.indexed_db, &record.local_storage]
            .map(|text| Utf16View::from(text.as_units()).to_utf8());
        let [storage_key, indexed_db, local_storage] =
            texts.each_ref().map(|text| FfiBytes::from_slice(text.as_bytes()));
        let lent = Self {
            tab: record.tab,
            history_entry: &raw const record.history_entry,
            page_file_size: record.page_file_size,
            page_key: FfiBytes::from_slice(&record.page_key.0),
            response_status: record.response_status,
            response_headers: headers.as_ptr(),
            response_header_count: headers.len(),
            had_session_cookies: record.had_session_cookies,
            storage_key,
            indexed_db,
            local_storage,
            session_storage: items.as_ptr(),
            session_storage_count: items.len(),
            entries_of_frames: entries_of_frames.as_ptr(),
            entry_of_frame_count: entries_of_frames.len(),
            was_visible: record.was_visible,
            had_system_focus: record.had_system_focus,
            had_user_edits: record.had_user_edits,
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

/// Opens the store, or gives null and says why on the log.
///
/// # Safety
/// The bytes must be lent for the call, and `on_page` must accept `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_open(
    directory: FfiBytes,
    secret: FfiBytes,
    release: FfiBytes,
    commit: FfiBytes,
    committed_at: u64,
    context: *mut c_void,
    on_page: OnStoredPage,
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
            Ok((store, pages)) => {
                for page in &pages {
                    FfiPageRecord::lend(page, context, on_page);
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
        match store.record_of(&name, &record) {
            Ok(record) => Box::into_raw(Box::new(record)),
            Err(error) => {
                ak::dbgln!("Unable to make the record of a saved page: {error}");
                core::ptr::null_mut()
            }
        }
    })
}

/// Writes the record and frees it, on any thread. Returns false if that failed.
///
/// # Safety
/// `record` must come from `saved_pages_record_of()`, and not be used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_write_record(record: *mut UnwrittenRecord) -> bool {
    abort_on_panic(|| {
        // SAFETY: Guaranteed by the caller.
        let record = unsafe { Box::from_raw(record) };
        record
            .write()
            .inspect_err(|error| ak::dbgln!("Unable to keep a saved page beyond this run: {error}"))
            .is_ok()
    })
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_did_write_record(store: &mut Store, name: FfiBytes) {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| store.did_write_record(&unsafe { name.to_string_lossy() }));
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_did_start_to_return(store: &Store, name: FfiBytes) -> bool {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| store.did_start_to_return(&unsafe { name.to_string_lossy() }).is_ok())
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_did_return(store: &Store, name: FfiBytes) -> bool {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| store.did_return(&unsafe { name.to_string_lossy() }).is_ok())
}

/// # Safety
/// The bytes must be lent for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn saved_pages_remove(store: &mut Store, name: FfiBytes) {
    // SAFETY: Guaranteed by the caller.
    abort_on_panic(|| store.remove(&unsafe { name.to_string_lossy() }));
}
