/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What forms and their controls have besides attributes and children. TextControlState has what the user types.

use ak::Utf16FlyString;
use libjs_rust::api::Trace;
use libweb_rust::dom::element_core::OptionFlags;
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedDateTimeFields, SelectFlags};

use super::groups::{Group, NOTHING};
use super::parts::{NodePart, fly_to_utf8, part};
use super::prelude::*;
use crate::bindings::world::on_main_thread;

pub(super) const GROUP: Group = Group {
    node_parts: &[
        part::<DateTimeFields>(),
        part::<DisabledSelectedContent>(),
        part::<OptionState>(),
        part::<PastNamesMap>(),
        part::<SelectState>(),
    ],
    ..NOTHING
};

/// https://html.spec.whatwg.org/multipage/form-elements.html#the-option-element
#[derive(Snapshot)]
struct OptionState {
    #[snapshot("flags")]
    flags: OptionFlags,
    /// A greater number means that the option was selected later. It says nothing else.
    #[snapshot("when it was selected last")]
    selectedness_update_index: u64,
}

impl NodePart for OptionState {
    const NAME: &'static str = "option";
    const CLASS: NodeClassId = NodeClassId::HTMLOptionElement;

    fn of(_: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let (flags, selectedness_update_index) = dom_snapshot::saved_option(node);
        Some(Self {
            flags,
            selectedness_update_index,
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Elements, move |loader| {
            let cx = on_main_thread(loader.vm());
            dom_snapshot::restore_option(cx, node.cell(), self.flags, self.selectedness_update_index);
            Ok(())
        });
        Ok(())
    }
}

#[derive(Snapshot)]
struct SelectState {
    #[snapshot("flags")]
    flags: SelectFlags,
}

impl NodePart for SelectState {
    const NAME: &'static str = "select";
    const CLASS: NodeClassId = NodeClassId::HTMLSelectElement;

    fn of(_: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        dom_snapshot::saved_select_flags(node).map(|flags| Self { flags })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        dom_snapshot::restore_select_flags(on_main_thread(loader.vm()), node.cell(), self.flags)
            .then_some(())
            .ok_or_else(|| Refusal::damaged("the state of a select element for another element"))
    }
}

/// https://html.spec.whatwg.org/multipage/forms.html#past-names-map
#[derive(Snapshot, Trace)]
struct PastNamesMap {
    /// Oldest first.
    #[snapshot("entries")]
    entries: Vec<(Utf16FlyString, SavedNodeRef)>,
}

impl NodePart for PastNamesMap {
    const NAME: &'static str = "past names map";
    const CLASS: NodeClassId = NodeClassId::HTMLFormElement;

    fn of(_: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let entries = dom_snapshot::saved_past_names(node);
        let entries: Vec<_> = entries
            .into_iter()
            .map(|(name, element)| (name, SavedNodeRef(element)))
            .collect();
        (!entries.is_empty()).then_some(Self { entries })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let entries: Vec<_> = self
            .entries
            .into_iter()
            .map(|(name, element)| (name, element.0))
            .collect();
        // NB: The elements get their form owners in the stage of the elements.
        after_insertion(loader, Stage::Interaction, move |_| {
            dom_snapshot::restore_past_names(node, &entries)
                .then_some(())
                .ok_or_else(|| Refusal::damaged("a past name of a form is that of an element with another form owner"))
        });
        Ok(())
    }
}

/// What the user is in the middle of typing into a date and time input, which its value does not say.
#[derive(Snapshot)]
struct DateTimeFields {
    /// By the names of the fields.
    #[snapshot("numbers of the fields")]
    numbers: Vec<(Utf16FlyString, i32)>,
    #[snapshot("active field")]
    active_field: usize,
    #[snapshot("digits typed into the active field")]
    typed_digits: u8,
}

const DATE_TIME_FIELDS: [&str; 8] = ["year", "month", "day", "week", "hour", "minute", "second", "day period"];

impl NodePart for DateTimeFields {
    const NAME: &'static str = "date and time fields";
    const CLASS: NodeClassId = NodeClassId::HTMLInputElement;

    fn of(_: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let saved = dom_snapshot::saved_date_time_fields(node)?;
        let numbers = saved.numbers.into_iter();
        Some(Self {
            numbers: numbers
                .map(|(name, number)| (Utf16FlyString::from_utf8(name), number))
                .collect(),
            active_field: saved.active_field,
            typed_digits: saved.typed_digits,
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let mut numbers = Vec::new();
        for (name, number) in self.numbers {
            let name = fly_to_utf8(&name);
            let known = DATE_TIME_FIELDS.iter().find(|known| **known == name);
            let known = known.ok_or_else(|| Refusal::unknown_choice("field of a date and time input", &name))?;
            numbers.push((*known, number));
        }
        let saved = SavedDateTimeFields {
            numbers,
            active_field: self.active_field,
            typed_digits: self.typed_digits,
        };
        // NB: The focus starts at the first field, so this is after the stage of the focus.
        after_insertion(loader, Stage::Listeners, move |loader| {
            // NB: The fields are others where the language or the clock of the system has changed. The user types again.
            let _ = dom_snapshot::restore_date_time_fields(on_main_thread(loader.vm()), node.cell(), &saved);
            Ok(())
        });
        Ok(())
    }
}

/// https://html.spec.whatwg.org/multipage/form-elements.html#selectedcontent-disabled
#[derive(Snapshot)]
struct DisabledSelectedContent {
    #[snapshot("disabled")]
    is_disabled: bool,
}

impl NodePart for DisabledSelectedContent {
    const NAME: &'static str = "selectedcontent";
    const CLASS: NodeClassId = NodeClassId::HTMLSelectedContentElement;

    fn of(_: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        dom_snapshot::is_disabled_selectedcontent(node).then_some(Self { is_disabled: true })
    }

    fn restore(self, _: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if self.is_disabled && !dom_snapshot::disable_selectedcontent(node) {
            return Err(Refusal::damaged(
                "the state of a selectedcontent element for another element",
            ));
        }
        Ok(())
    }
}
