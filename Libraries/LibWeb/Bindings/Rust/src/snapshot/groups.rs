/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What kinds of cells there are, by groups that have a file each.

use libjs_rust::api::snapshot::{Class, GcCell};
use libjs_rust::api::{CellHeader, EmbedderCell, Gc, Realm};

use super::interfaces::InterfaceKind;
use super::parts::Part;
use super::window::WindowPart;
use super::{
    animations, browser, canvas, channels, databases, elements, events, extensions, fetch, forms, images, interaction,
    locks, media, observers,
};
use super::{performance, restrictions, small_objects, styles, web_assembly, web_fonts};
use crate::bindings::interface::{Interface, Ref, Wrapped};

/// All lists are in alphabetical order, with one entry in a line.
pub(super) struct Group {
    /// Cells with a state of their own.
    pub(super) kinds: &'static [InterfaceKind],
    /// State of nodes that is not in their attributes and children.
    pub(super) node_parts: &'static [Part],
    /// State of the window that is in none of its properties.
    pub(super) window_parts: &'static [WindowPart],
    /// The realms of objects whose Wrappable::relevant_realm() does not say it. Without either, an object is of the realm
    /// that leads to it.
    pub(super) realms: &'static [RealmOfObjects],
    /// What is alive although script has no way to it.
    pub(super) kept_by_standards: &'static [KeptByStandard],
    /// Classes of cells that no file has to have: nothing that the page or the user can tell is lost with them. A cell of
    /// another class that is alive and was not met is refused.
    pub(super) made_again: &'static [&'static str],
    /// What an unmet cell of such a class has after all that is not made again.
    pub(super) what_would_be_lost: &'static [(&'static str, WhatWouldBeLost)],
}

type WhatWouldBeLost = fn(Gc<CellHeader>) -> Option<String>;

pub(super) const NOTHING: Group = Group {
    kinds: &[],
    node_parts: &[],
    window_parts: &[],
    realms: &[],
    kept_by_standards: &[],
    made_again: &[],
    what_would_be_lost: &[],
};

// NB: A static, as the address of a kind says which one it is.
pub(super) static GROUPS: [Group; 23] = [
    animations::GROUP,
    browser::GROUP,
    canvas::GROUP,
    channels::GROUP,
    databases::GROUP,
    elements::GROUP,
    events::EVENTS,
    events::GROUP,
    events::SMALL_OBJECTS,
    extensions::GROUP,
    fetch::GROUP,
    forms::GROUP,
    images::GROUP,
    interaction::GROUP,
    locks::GROUP,
    media::GROUP,
    observers::GROUP,
    performance::GROUP,
    restrictions::GROUP,
    small_objects::GROUP,
    styles::GROUP,
    web_assembly::GROUP,
    web_fonts::GROUP,
];

pub(super) struct RealmOfObjects {
    pub(super) class: fn() -> &'static Class,
    pub(super) realm_of: fn(Gc<CellHeader>) -> Option<Gc<Realm>>,
}

pub(super) struct KeptByStandard {
    pub(super) class: fn() -> &'static Class,
    pub(super) is_kept: fn(Gc<CellHeader>) -> bool,
}

/// All objects of the interface.
pub(super) const fn all_of<T: Interface>() -> KeptByStandard {
    KeptByStandard {
        class: || <EmbedderCell<Wrapped<T>> as GcCell>::CLASS,
        is_kept: |_| true,
    }
}

/// The object of the interface that an unmet cell is, whose name is that of the class.
pub(super) fn object<T: Interface>(cell: Gc<CellHeader>) -> Ref<T> {
    // SAFETY: The caller looked at the name of the class.
    unsafe { cell.cast_unchecked() }
}
