/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The entries of the blob URL store in page snapshots, https://w3c.github.io/FileAPI/#BlobURLStore. The store is in C++.

use core::ffi::c_void;

use ak::Utf16String;

use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::file_api::blob::AnyBlob;
use crate::snapshot::prelude::*;

unsafe extern "C" {
    fn web_page_snapshot_for_each_blob_url_entry(
        environment: *mut c_void,
        context: *mut c_void,
        on_entry: unsafe extern "C" fn(*mut c_void, usize, *mut c_void),
    );
    fn web_page_snapshot_bring_back_blob_url_entry(environment: *mut c_void, url: usize, blob: *mut c_void) -> bool;
}

/// https://w3c.github.io/FileAPI/#blob-url-entry
#[derive(Snapshot)]
pub(crate) struct SavedBlobUrlEntry {
    #[snapshot("URL")]
    url: Utf16String,
    #[snapshot("object")]
    object: AnyBlob,
}

pub(crate) fn saved_blob_url_entries(writer: &mut Writer<'_>) -> Vec<SavedBlobUrlEntry> {
    unsafe extern "C" fn on_entry(entries: *mut c_void, url: usize, blob: *mut c_void) {
        // SAFETY: The context is the vector below, LibWeb lends the URL for the call, and the Blob is null or live.
        unsafe {
            let entries = &mut *entries.cast::<Vec<(Utf16String, Option<AnyBlob>)>>();
            let blob = (!blob.is_null()).then(|| AnyBlob::from_abi(blob));
            entries.push((Utf16String::from_raw_borrowed(url), blob));
        }
    }
    let mut entries: Vec<(Utf16String, Option<AnyBlob>)> = Vec::new();
    let environment = settings_object_of_realm(writer.vm(), writer.realm());
    // SAFETY: The settings object is live, and the vector outlives the call.
    unsafe { web_page_snapshot_for_each_blob_url_entry(environment.as_ptr(), (&raw mut entries).cast(), on_entry) };
    let mut saved = Vec::new();
    for (url, object) in entries {
        match object {
            Some(object) => saved.push(SavedBlobUrlEntry { url, object }),
            None => writer.refuse("a blob URL of a MediaSource"),
        }
    }
    saved
}

pub(crate) fn bring_back_blob_url_entries(loader: &Loader<'_>, entries: Vec<SavedBlobUrlEntry>) -> Result<(), Refusal> {
    let environment = settings_object_of_realm(loader.vm(), loader.realm());
    for SavedBlobUrlEntry { url, object } in entries {
        // SAFETY: The settings object and the Blob are live, and the URL is lent for the call.
        let may_have_url = unsafe {
            web_page_snapshot_bring_back_blob_url_entry(
                environment.as_ptr(),
                url.raw_identity(),
                object.cell_into_abi(),
            )
        };
        if !may_have_url {
            return Err(Refusal::new("a blob URL of the page belongs to something else by now"));
        }
    }
    Ok(())
}
