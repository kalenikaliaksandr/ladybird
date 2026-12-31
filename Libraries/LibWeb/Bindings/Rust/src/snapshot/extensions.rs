/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The style sheets that browser extensions put into a page, which script does not see.

use core::ffi::c_void;

use ak::Utf16String;
use libweb_rust::dom::page_snapshot as dom_snapshot;

use super::groups::{Group, NOTHING};
use super::prelude::*;
use super::window::{WindowPart, window_of};
use crate::bindings::world::on_main_thread;
use crate::dom::document::CppDocument;

pub(super) const GROUP: Group = Group {
    window_parts: &[WindowPart {
        name: "style sheets of extensions",
        wire: Vec::<StyleSheetOfExtension>::wire,
        write: |writer, _| {
            let document = window_of(writer.realm()).associated_document();
            let sheets = style_sheets_of_extensions(&document);
            let (count, has_imports) =
                dom_snapshot::count_of_injected_sheets(on_main_thread(writer.vm()), document.cell());
            if count != sheets.len() {
                writer.refuse("a style sheet that no extension answers for");
            }
            if has_imports {
                writer.refuse("a style sheet of an extension with @import");
            }
            sheets.write(writer);
        },
        read: |loader, wire| {
            let sheets = Vec::<StyleSheetOfExtension>::read(loader, wire)?;
            after_insertion(loader, Stage::StyleSheets, move |loader| {
                let document = window_of(loader.realm()).associated_document();
                if sheets.iter().all(|sheet| sheet.put_into(&document)) {
                    return Ok(());
                }
                Err(Refusal::new(
                    "a style sheet of an extension that is not there any more, or in another version",
                ))
            });
            Ok(())
        },
    }],
    ..NOTHING
};

/// https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/API/scripting/insertCSS
#[derive(Snapshot)]
struct StyleSheetOfExtension {
    #[snapshot("UUID of the extension")]
    extension_uuid: Utf16String,
    #[snapshot("version of the extension")]
    extension_version: Utf16String,
    #[snapshot("text")]
    text: Utf16String,
    #[snapshot("of the user origin")]
    is_of_user_origin: bool,
    /// The extension cannot take such a sheet out again.
    #[snapshot("of a content script")]
    is_of_content_script: bool,
}

type OnStyleSheet = unsafe extern "C" fn(
    context: *mut c_void,
    extension_uuid: usize,
    extension_version: usize,
    text: usize,
    is_of_user_origin: bool,
    is_of_content_script: bool,
);

unsafe extern "C" {
    fn web_page_snapshot_style_sheets_of_extensions(
        document: *mut c_void,
        context: *mut c_void,
        on_style_sheet: OnStyleSheet,
    );
    fn web_page_snapshot_put_in_style_sheet_of_extension(
        document: *mut c_void,
        extension_uuid: usize,
        extension_version: usize,
        text: usize,
        is_of_user_origin: bool,
        is_of_content_script: bool,
    ) -> bool;
}

fn style_sheets_of_extensions(document: &CppDocument) -> Vec<StyleSheetOfExtension> {
    unsafe extern "C" fn append(
        sheets: *mut c_void,
        extension_uuid: usize,
        extension_version: usize,
        text: usize,
        is_of_user_origin: bool,
        is_of_content_script: bool,
    ) {
        // SAFETY: The context is the list below, and each string comes with a reference for the callee.
        unsafe {
            (*sheets.cast::<Vec<StyleSheetOfExtension>>()).push(StyleSheetOfExtension {
                extension_uuid: Utf16String::from_raw_owned(extension_uuid),
                extension_version: Utf16String::from_raw_owned(extension_version),
                text: Utf16String::from_raw_owned(text),
                is_of_user_origin,
                is_of_content_script,
            });
        }
    }
    let mut sheets = Vec::new();
    // SAFETY: The document is live, and the list is lent for the call.
    unsafe {
        web_page_snapshot_style_sheets_of_extensions(document.as_ptr(), (&raw mut sheets).cast(), append);
    }
    sheets
}

impl StyleSheetOfExtension {
    /// Returns false if the extension is not there any more, or in another version.
    fn put_into(&self, document: &CppDocument) -> bool {
        // SAFETY: The document is live, and the strings are lent for the call.
        unsafe {
            web_page_snapshot_put_in_style_sheet_of_extension(
                document.as_ptr(),
                self.extension_uuid.raw_identity(),
                self.extension_version.raw_identity(),
                self.text.raw_identity(),
                self.is_of_user_origin,
                self.is_of_content_script,
            )
        }
    }
}
