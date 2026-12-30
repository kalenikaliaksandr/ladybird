/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Style sheets, and what of styles is made again: fonts and rules.
// FIXME: The page sees `document.fonts` load the fonts of its sheets again.

use libjs_rust::api::Trace;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedSheetOwner};
use libweb_rust::html::link::LinkFlags;

use super::groups::object;
use super::groups::{Group, NOTHING};
use super::interfaces::interface_by_hand;
use super::parts::{NodePart, part};
use super::prelude::*;
use crate::bindings::interface::Ref;
use crate::bindings::world::on_main_thread;
use crate::css::css_style_sheet::CSSStyleSheet;
use crate::css::font_face::FontFace;
use crate::css::link_style::sheet_of;
use crate::dom::adopted_style_sheets::{restore_adopted_style_sheets, saved_adopted_style_sheets};

pub(super) const GROUP: Group = Group {
    kinds: &[interface_by_hand::<
        CSSStyleSheet,
        crate::css::css_style_sheet::StyleSheetKind,
    >()],
    node_parts: &[part::<AdoptedStyleSheets>(), part::<SheetOwnerState>()],
    made_again: &[
        "CSSFontFaceDescriptors",
        "CSSFunctionDescriptors",
        "CSSPageDescriptors",
        "CSSPositionTryDescriptors",
        "CSSRuleList",
        "CSSStyleProperties",
        "CSSStyleRule",
        "CSSStyleSheet",
        "CssConnection",
        "CssImageResources",
        "FontComputer",
        "FontFace",
        "FontFaceSet",
        "FontLoader",
        "MediaList",
        "StyleComputer",
        "StylePropertyMap",
        "StylePropertyMapReadOnly_value_pairs",
        "StyleSheetList",
        "StyleSheetState",
    ],
    what_would_be_lost: &[("FontFace", |cell| {
        let is_of_script = !object::<FontFace>(cell).is_css_connected();
        is_of_script.then(|| "FontFace: one that script made".to_string())
    })],
    ..NOTHING
};

/// https://drafts.csswg.org/cssom/#dom-documentorshadowroot-adoptedstylesheets
#[derive(Snapshot, Trace)]
struct AdoptedStyleSheets {
    #[snapshot("style sheets")]
    sheets: Vec<Ref<CSSStyleSheet>>,
}

impl NodePart for AdoptedStyleSheets {
    const NAME: &'static str = "adopted style sheets";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !node.is_document() && !node.is_shadow_root() {
            return None;
        }
        let sheets = saved_adopted_style_sheets(writer, node.cell());
        (!sheets.is_empty()).then_some(Self { sheets })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::StyleSheets, move |loader| {
            restore_adopted_style_sheets(loader.vm(), loader.realm(), node.cell(), &self.sheets)
        });
        Ok(())
    }
}

/// What a link or style element knows of its style sheet.
#[derive(Snapshot)]
struct SheetOwnerState {
    #[snapshot("flags of the link")]
    link_flags: Option<LinkFlags>,
    #[snapshot("style sheet")]
    sheet: Option<Ref<CSSStyleSheet>>,
}

impl NodePart for SheetOwnerState {
    const NAME: &'static str = "owner of a style sheet";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let cx = on_main_thread(writer.vm());
        match dom_snapshot::saved_sheet_owner(cx, node.cell())? {
            Ok(saved) => Some(Self {
                link_flags: saved.link_flags,
                sheet: saved.has_sheet.then(|| sheet_of(cx, node.cell())).flatten(),
            }),
            Err(what) => {
                writer.refuse(what);
                None
            }
        }
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        // NB: A sheet belongs to the document or shadow root that its element is in.
        after_insertion(loader, Stage::StyleSheets, move |loader| {
            let saved = SavedSheetOwner {
                link_flags: self.link_flags,
                has_sheet: self.sheet.is_some(),
            };
            let sheet = self.sheet.as_ref().map(|sheet| sheet.native());
            dom_snapshot::restore_sheet_owner(on_main_thread(loader.vm()), node.cell(), &saved, sheet);
            Ok(())
        });
        Ok(())
    }
}
