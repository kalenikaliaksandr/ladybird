/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a file has of a style sheet that script has constructed.

use ak::Utf16String;
use libsnapshot_rust::{Refusal, Snapshot, SnapshotInParts, Writer};

use crate::css::media_list::MediaList;
use crate::css::style::scope_sheets::ScopeSheet;
use crate::css::style_sheet::{NativeStyleSheet, NativeStyleSheetFlag};
use crate::dom::bindings::main_thread_and_node;
use crate::dom::node::NodeCell;
use crate::dom::page_snapshot::saved_style_element::{SavedStyleSheet, refuse_rules_and_media_that_no_file_has};
use crate::dom::page_snapshot::saved_style_sheet_source::SavedStyleSheetSource;
use crate::stage::OnMainThread;

#[derive(Snapshot)]
pub struct SavedConstructedStyleSheet {
    #[snapshot("sheet")]
    sheet: SavedStyleSheet,
    #[snapshot("source")]
    source: SavedStyleSheetSource,
}

impl SavedConstructedStyleSheet {
    /// Refuses the page for what it leaves out of `sheet`.
    pub fn of(cx: impl OnMainThread, sheet: &NativeStyleSheet, document: &NodeCell, writer: &mut Writer<'_>) -> Self {
        let (_, document) = main_thread_and_node(cx, document);
        if !sheet.flag(NativeStyleSheetFlag::Constructed) {
            writer.refuse("a CSSStyleSheet that its element does not have any more");
        } else if sheet.engine.constructor_document() != Some(document) {
            writer.refuse("a style sheet that script has constructed for another document");
        } else {
            sheet.refuse_what_files_lack(writer);
            refuse_rules_and_media_that_no_file_has(sheet, document, &MediaList::default(), writer);
        }
        Self {
            sheet: SavedStyleSheet::of_sheet(sheet, document, Some(&Utf16String::default()), &MediaList::default()),
            source: SavedStyleSheetSource::of(sheet.source()),
        }
    }

    /// The sheet of `document`, which has no rules before restore().
    pub fn make(&self, cx: impl OnMainThread, document: &NodeCell) -> Result<ScopeSheet, Refusal> {
        let sheet = ScopeSheet::create_constructed(cx, document, MediaList::default(), self.source.make()?);
        sheet.set_flag(NativeStyleSheetFlag::Constructed, true);
        Ok(sheet)
    }

    /// To be called once `document` knows whether it is in quirks mode, and before it adopts `sheet`.
    pub fn restore(&self, cx: impl OnMainThread, sheet: &NativeStyleSheet, document: &NodeCell) -> Result<(), Refusal> {
        let (mut main_thread, document) = main_thread_and_node(cx, document);
        let rules = self.sheet.make_rules(document, &Utf16String::default())?;
        sheet.native_rules().replace(&rules);
        self.sheet.put_into(&mut main_thread, sheet);
        Ok(())
    }
}
