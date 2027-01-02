/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a file has of the style sheets of style elements, whose rules are in the text of the elements until script
//! changes them.

use std::rc::Rc;

use ak::{Utf16String, Utf16StringUnits};
use libsnapshot_rust::{Refusal, Snapshot, Writer};

use crate::css::media_list::MediaList;
use crate::css::rule::NativeRuleList;
use crate::css::style::scope_sheets::{FfiScopeSheets, for_each_sheet};
use crate::css::style::sheet_input;
use crate::css::style_sheet::{NativeStyleSheet, NativeStyleSheetFlag};
use crate::dom::bindings::main_thread_and_node;
use crate::dom::element::as_element;
use crate::dom::node::NodeCell;
use crate::dom::node_class::NodeClassId;
use crate::dom::node_ref::NodeRef;
use crate::dom::page_snapshot::saved_rules::{RulesThatNoFileHas, SavedRules, parse};
use crate::dom::queries::child_text_content;
use crate::dom::strings::StringField;
use crate::html::presentational_hints::attribute;
use crate::html::style_element::{associated_sheet, restore_associated_css_style_sheet};
use crate::stage::{MainThread, OnMainThread};

/// The style sheet of an element, besides what its text and the attributes of the element say of it.
#[derive(Snapshot)]
pub struct SavedStyleSheet {
    /// The title attribute that the element had when it got the sheet.
    #[snapshot("title")]
    pub title: Utf16String,
    #[snapshot("disabled flag")]
    pub is_disabled: bool,
    /// None if the media attribute of the element says it.
    #[snapshot("media")]
    pub(crate) media: Option<Utf16String>,
    /// The text that the rules came from, if that is not the one that the element has.
    #[snapshot("text")]
    pub(super) text: Option<Utf16String>,
    /// None if they are those of the text.
    #[snapshot("rules")]
    pub(crate) rules: Option<SavedRules>,
}

impl SavedStyleSheet {
    pub(super) fn of(main_thread: &MainThread<'_>, element: NodeRef) -> Option<Self> {
        if element.class_id() != NodeClassId::HTMLStyleElement {
            return None;
        }
        let sheet = associated_sheet(element)?;
        let text = child_text_content(main_thread, element);
        let media = media_of(main_thread, element);
        Some(Self::of_sheet(&sheet, element.document(), Some(&text), &media))
    }

    pub(super) fn of_sheet(
        sheet: &NativeStyleSheet,
        document: NodeRef,
        text_of_owner: Option<&Utf16String>,
        media_of_owner: &MediaList,
    ) -> Self {
        let text = sheet.native_rules().source_text().unwrap_or_default();
        let has_media_of_owner = sheet.media().has_the_queries_of(media_of_owner);
        Self {
            title: sheet.title(),
            is_disabled: sheet.flag(NativeStyleSheetFlag::Disabled),
            media: (!has_media_of_owner).then(|| sheet.media().text_for_reparse()),
            // NB: See refuse_style_sheets_that_no_file_has() for the rules that it can't have.
            rules: SavedRules::of(&sheet.native_rules(), &text, document).unwrap_or_default(),
            text: (Some(&text) != text_of_owner).then_some(text),
        }
    }

    pub(super) fn make_rules(
        &self,
        document: NodeRef,
        text_of_owner: &Utf16String,
    ) -> Result<Rc<NativeRuleList>, Refusal> {
        let text = self.text.as_ref().unwrap_or(text_of_owner);
        match &self.rules {
            Some(rules) => rules.make(text, document),
            None => Some(parse(text, document)),
        }
        .ok_or_else(|| Refusal::damaged("rules that no style sheet has"))
    }

    /// For `sheet`, which has got its rules, and its owner node if it has one.
    pub(super) fn put_into(&self, main_thread: &mut MainThread<'_>, sheet: &NativeStyleSheet) {
        sheet.set_title(self.title.clone());
        if let Some(media) = &self.media {
            sheet.media().set_media_text(media.as_units());
            sheet_input::take_in_changed_media(main_thread, sheet, false);
        }
        sheet_input::change_disabled_flag(main_thread, sheet, self.is_disabled);
    }

    /// Gives `element`, which has joined its tree and has all of its text, the sheet. Runs no script.
    pub fn restore(&self, cx: impl OnMainThread, element: &NodeCell) -> Result<(), Refusal> {
        let (mut main_thread, element) = main_thread_and_node(cx, element);
        let can_have_it = element.class_id() == NodeClassId::HTMLStyleElement && element.is_connected();
        if !can_have_it || associated_sheet(element).is_some() {
            return Err(Refusal::damaged("a style sheet of an element that can't have it"));
        }
        let rules = self.make_rules(element.document(), &child_text_content(&main_thread, element))?;
        let sheet = restore_associated_css_style_sheet(&mut main_thread, element, rules);
        self.put_into(&mut main_thread, &sheet);
        Ok(())
    }
}

/// The media that the element says.
pub(super) fn media_of(main_thread: &MainThread<'_>, owner: NodeRef) -> MediaList {
    let media = attribute(as_element(main_thread, owner), ak::fly_string_raw!("media"));
    MediaList::parse(media.map_or(Utf16StringUnits::Ascii(&[]), StringField::units))
}

/// Refuses the page for the style sheets that a file would not make as they are.
pub fn refuse_style_sheets_that_no_file_has(cx: impl OnMainThread, document: &NodeCell, writer: &mut Writer<'_>) {
    let (main_thread, document) = main_thread_and_node(cx, document);
    for_each_sheet(document, FfiScopeSheets::List, &mut |sheet| {
        let has_record = |owner: &NodeRef| {
            matches!(
                owner.class_id(),
                NodeClassId::HTMLStyleElement | NodeClassId::HTMLLinkElement
            )
        };
        let Some(owner) = sheet.engine.owner_node().filter(has_record) else {
            writer.refuse("a style sheet of something else than a style or link element");
            return;
        };
        refuse_rules_and_media_that_no_file_has(sheet, document, &media_of(&main_thread, owner), writer);
    });
}

pub(super) fn refuse_rules_and_media_that_no_file_has(
    sheet: &NativeStyleSheet,
    document: NodeRef,
    media_of_owner: &MediaList,
    writer: &mut Writer<'_>,
) {
    let rules = sheet.native_rules();
    let text = rules.source_text().unwrap_or_default();
    if let Err(RulesThatNoFileHas) = SavedRules::of(&rules, &text, document) {
        writer.refuse("a rule of a style sheet that its text does not make again");
    }
    let media = sheet.media();
    let are_made_again = media.has_the_queries_of(media_of_owner)
        || media.has_the_queries_of(&MediaList::parse(media.text_for_reparse().as_units()));
    if !are_made_again {
        writer.refuse("media of a style sheet that their text does not make again");
    }
}
