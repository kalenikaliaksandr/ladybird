/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The style sheets that script has constructed. Those of elements are `parts_of_style_sheets`.

use libsnapshot_rust::{Loader, Refusal, Snapshot, SnapshotField, SnapshotInParts, Wire, Writer};
use libweb_rust::dom::page_snapshot::saved_constructed_style_sheet::SavedConstructedStyleSheet;

use super::wrappers::ReferenceToWrapper;
use super::{PageLoader, PageWriter, Stage};
use crate::bindings::world::on_main_thread;
use crate::css::css_style_sheet::CSSStyleSheet;

#[derive(Snapshot)]
struct SavedCSSStyleSheet {
    #[snapshot("sheet")]
    sheet: SavedConstructedStyleSheet,
    #[snapshot("wrappers of its parts")]
    wrappers_of_parts: Vec<ReferenceToWrapper>,
}

impl SnapshotField for CSSStyleSheet {
    fn wire() -> Wire {
        SavedCSSStyleSheet::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let page = PageWriter::of(writer);
        self.refuse_what_files_lack(writer);
        let saved = SavedCSSStyleSheet {
            sheet: SavedConstructedStyleSheet::of(on_main_thread(page.vm), self.native(), page.document.cell(), writer),
            wrappers_of_parts: page.parts_of_style_sheets.wrappers_of(self.object().upcast()),
        };
        saved.write(writer);
    }

    fn read(loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        let page = PageLoader::of(loader);
        let object = page.object_being_read::<Self>();
        let SavedCSSStyleSheet { sheet: saved, .. } = SavedCSSStyleSheet::read(loader)?;
        let sheet = saved.make(on_main_thread(page.vm), page.document.cell())?;
        page.in_stage(Stage::StyleSheets, move |page| {
            saved.restore(on_main_thread(page.vm), object.native(), page.document.cell())
        });
        Ok(Self::of_object_without_value(sheet, object))
    }
}
