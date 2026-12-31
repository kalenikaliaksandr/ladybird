/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Style sheets, and what of styles is made again: fonts and rules.
// FIXME: The page sees `document.fonts` load the fonts of its sheets again.

use ak::Utf16String;
use libjs_rust::api::snapshot::GcCell;
use libjs_rust::api::{EmbedderCell, Trace};
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedInlineStyle, SavedOverride, SavedSheetOwner};
use libweb_rust::html::link::LinkFlags;

use super::as_document;
use super::groups::{Group, KeptByStandard, NOTHING, object};
use super::interfaces::{interface, interface_by_hand};
use super::parts::{NodePart, part};
use super::prelude::*;
use crate::bindings::dom_node::DomNode;
use crate::bindings::interface::{Ref, Wrapped};
use crate::bindings::world::{on_main_thread, with_call_context};
use crate::css::css_style_sheet::CSSStyleSheet;
use crate::css::font_face::FontFace;
use crate::css::font_face_set::FontFaceSet;
use crate::css::link_style::sheet_of;
use crate::dom::adopted_style_sheets::{restore_adopted_style_sheets, saved_adopted_style_sheets};
use crate::html::html_or_svg_or_math_ml_element::style;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface_by_hand::<CSSStyleSheet, crate::css::css_style_sheet::StyleSheetKind>(),
        interface::<FontFace>("FontFace"),
    ],
    node_parts: &[
        part::<AdoptedStyleSheets>(),
        part::<FontsAddedByScript>(),
        part::<InlineStyle>(),
        part::<SheetOwnerState>(),
    ],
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
        "StylePropertyMapReadOnly value pairs",
        "StyleSheetList",
    ],
    kept_by_standards: &[KeptByStandard {
        class: || <EmbedderCell<Wrapped<FontFace>> as GcCell>::CLASS,
        is_kept: |cell| object::<FontFace>(cell).is_kept_by_its_rule_for_script(),
    }],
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
    const CLASS: NodeClassId = NodeClassId::ParentNode;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !node.is_document() && !node.is_shadow_root() {
            return None;
        }
        let sheets = saved_adopted_style_sheets(writer, node.cell());
        (!sheets.is_empty()).then_some(Self { sheets })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if !node.is_document() && !node.is_shadow_root() {
            return Err(Refusal::damaged(
                "something that is no DocumentOrShadowRoot adopted style sheets",
            ));
        }
        after_insertion(loader, Stage::StyleSheets, move |loader| {
            restore_adopted_style_sheets(loader.vm(), loader.realm(), node.cell(), &self.sheets)
        });
        Ok(())
    }
}

/// https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-add
#[derive(Snapshot, Trace)]
struct FontsAddedByScript {
    #[snapshot("set entries")]
    faces: Vec<Ref<FontFace>>,
}

fn fonts_of_document(document: NodeRef) -> Ref<FontFaceSet> {
    as_document(document).font_computer().fonts()
}

impl NodePart for FontsAddedByScript {
    const NAME: &'static str = "fonts that script added";
    const CLASS: NodeClassId = NodeClassId::Document;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let faces = fonts_of_document(node).faces_added_by_script(writer.defer_gc());
        (!faces.is_empty()).then_some(Self { faces })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::StyleSheets, move |loader| {
            let fonts = fonts_of_document(node);
            for face in self.faces {
                fonts.add_font(loader.vm(), face);
            }
            Ok(())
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
    const CLASS: NodeClassId = NodeClassId::Element;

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
        Refusal::damaged_unless(
            dom_snapshot::can_own_a_sheet(node),
            "a style sheet of an element that can have none",
        )?;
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

/// https://drafts.csswg.org/cssom/#dom-elementcssinlinestyle-style, if the style attribute does not say all of it.
#[derive(Snapshot)]
struct InlineStyle {
    #[snapshot("declarations")]
    text: Utf16String,
    #[snapshot("declarations in place of a part of a shorthand")]
    overrides: Vec<Override>,
}

#[derive(Snapshot)]
struct Override {
    #[snapshot("property")]
    property: Utf16String,
    #[snapshot("value")]
    value: Utf16String,
    #[snapshot("important flag")]
    is_important: bool,
}

impl NodePart for InlineStyle {
    const NAME: &'static str = "inline style";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let saved = dom_snapshot::inline_style_beyond_attribute(on_main_thread(writer.vm()), node.cell());
        let saved = saved.unwrap_or_else(|what| {
            writer.refuse(what);
            None
        });
        let SavedInlineStyle { text, overrides } = saved?;
        let overrides = overrides.into_iter().map(|declaration| Override {
            property: declaration.property,
            value: declaration.value,
            is_important: declaration.is_important,
        });
        Some(Self {
            text,
            overrides: overrides.collect(),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Elements, move |loader| {
            let overrides = self.overrides.into_iter().map(|declaration| SavedOverride {
                property: declaration.property,
                value: declaration.value,
                is_important: declaration.is_important,
            });
            let saved = SavedInlineStyle {
                text: self.text,
                overrides: overrides.collect(),
            };
            let style =
                with_call_context(loader.vm(), loader.realm(), |cx| style(&DomNode::from(node.cell()), cx)).ok();
            let in_quirks_mode = dom_snapshot::is_in_quirks_mode(on_main_thread(loader.vm()), node.cell());
            // NB: The attribute stays as it is.
            style
                .and_then(|style| {
                    style
                        .declaration
                        .declared()
                        .map(|style| saved.put_into(style.block(), in_quirks_mode))
                })
                .filter(|is_known| *is_known)
                .map(drop)
                .ok_or_else(|| Refusal::new("this build reads an inline style otherwise"))
        });
        Ok(())
    }
}
