/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What is alive but was not met by the walk. State that nobody wrote an encoder for would otherwise be lost in silence.

use std::collections::BTreeMap;

use core::ffi::c_void;
use core::ptr::NonNull;
use libjs_rust::api::{CellHeader, DeferGc, Gc, PropertyKey};
use libweb_rust::dom::bindings::EventTargetCell;
use libweb_rust::dom::page_snapshot as dom_snapshot;

use libjs_rust::api::snapshot::{Class, ClassId, class_of};

use super::groups::GROUPS;
use super::prelude::*;
use super::{PageWriter, name_of_cell, new_realm_for, nodes, views};
use crate::bindings::world::on_main_thread;
use crate::dom::dom_event_listener::DomEventListener;
use libweb_rust::dom::page_snapshot::SavedEventTarget;

unsafe extern "C" {
    fn web_page_snapshot_for_each_cell(
        context: *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, NonNull<c_void>),
    );
    fn web_page_snapshot_for_each_way_to(
        context: *mut c_void,
        is_target: unsafe extern "C" fn(*mut c_void, NonNull<c_void>) -> bool,
        callback: unsafe extern "C" fn(*mut c_void, NonNull<c_void>, *const u8, usize),
    );
}

thread_local! {
    /// For whoever looks for state that is missing: all classes of cells that the walk did not meet.
    pub(super) static LIST: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// What describe_what_holds_the_refused_cells() said in the workers of the page.
    pub(super) static HELD_IN_WORKERS: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// A cell of each class that the page was refused for.
    static REFUSED: std::cell::RefCell<Vec<(String, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Begins the lines of describe_what_holds_the_refused_cells().
pub(super) const HELD: &str = "held: ";

pub(super) fn forget_the_refused_cells() {
    REFUSED.take();
    HELD_IN_WORKERS.take();
}

/// Says for each class of cells that refuse_what_nobody_decided_about() refused the page for what keeps one of them alive.
/// Garbage must not have been collected since.
pub(super) fn describe_what_holds_the_refused_cells() -> String {
    unsafe extern "C" fn is_target(context: *mut c_void, cell: NonNull<c_void>) -> bool {
        // SAFETY: The context is the state below.
        let (refused, _) = unsafe { &*context.cast::<(Vec<(String, usize)>, String)>() };
        refused.iter().any(|(_, refused)| *refused == cell.as_ptr() as usize)
    }
    unsafe extern "C" fn on_way(context: *mut c_void, _: NonNull<c_void>, way: *const u8, length: usize) {
        // SAFETY: The context is the state below, and the text is lent for the call.
        let ((_, list), way) = unsafe {
            (
                &mut *context.cast::<(Vec<(String, usize)>, String)>(),
                ak::slice_from_raw_parts(way, length),
            )
        };
        *list += &format!("{HELD}{}\n", String::from_utf8_lossy(way));
    }

    let (refused, held_in_workers) = (REFUSED.take(), HELD_IN_WORKERS.take());
    if refused.is_empty() {
        return held_in_workers;
    }
    let mut state = (refused, held_in_workers);
    // SAFETY: The callbacks run only during the call.
    unsafe { web_page_snapshot_for_each_way_to((&raw mut state).cast(), is_target, on_way) };
    state.1
}

pub(super) fn refuse_what_nobody_decided_about(writer: &mut Writer<'_>) {
    let global_object = new_realm_for(writer, writer.realm()).global_object();
    let opener = global_object.get(writer.vm(), &PropertyKey::from_utf8("opener")).ok();
    if opener.is_some_and(|opener| opener.is_object()) {
        writer.refuse("a window with an opener");
    }

    let mut alive: BTreeMap<String, (u32, u32)> = BTreeMap::new();
    let mut examples: BTreeMap<String, usize> = BTreeMap::new();
    let mut nodes_of_user_agent: BTreeMap<String, u32> = BTreeMap::new();
    let mut lost: Vec<String> = Vec::new();
    let mut count = |cell: Gc<CellHeader>| {
        // NB: The language decides about its own cells by their class, and its objects are met or garbage.
        if !super::is_cpp_cell(cell) && nodes::as_node(cell).is_none() && class_of(cell).id != ClassId::EmbedderCell {
            return;
        }
        let name = name_of_cell(cell);
        let is_unmet = writer.met(cell).is_none();
        if is_unmet && let Some(node) = nodes::as_node(cell) {
            if let Some(what) = nodes::what_an_unmet_node_is(writer, node) {
                lost.push(what);
            }
            *nodes_of_user_agent.entry(name.clone()).or_default() += 1;
        }
        if is_unmet && let Some(what) = state_of(writer, cell, &name) {
            lost.push(what);
        }
        if is_unmet {
            examples.insert(name.clone(), cell.as_ptr() as usize);
        }
        let counts = alive.entry(name).or_default();
        counts.0 += 1;
        counts.1 += u32::from(is_unmet);
    };
    for_each_cell(&mut count);
    lost.sort();
    lost.into_iter().for_each(|what| writer.refuse(what));
    let is_made_again = |name: &str| {
        // NB: The rules are written as text.
        views::is_css_rule(name) || GROUPS.iter().any(|group| group.made_again.contains(&name))
    };
    for (name, (_, unmet)) in &alive {
        // NB: Nodes that nothing refers to are of the user agent, which check_nodes() looks at.
        if *unmet != 0 && !is_made_again(name) && !nodes_of_user_agent.contains_key(name) {
            writer.refuse(format!(
                "{name}: {unmet} are alive, and nothing in the page's file would tell"
            ));
            REFUSED.with_borrow_mut(|refused| refused.push((name.clone(), examples[name])));
        }
    }
    if std::env::var_os("LADYBIRD_LIST_UNMET_CELLS").is_some() {
        let list: String = alive
            .iter()
            .filter(|(_, (_, unmet))| *unmet != 0)
            .map(|(name, (count, unmet))| format!("UNMET {unmet} of {count} {name}\n"))
            .collect();
        LIST.set(list);
    }
}

/// What a cell of a class of MADE_AGAIN has that is not made again after all.
fn state_of(writer: &Writer<'_>, cell: Gc<CellHeader>, name: &str) -> Option<String> {
    if name == "RustEventTarget" {
        // SAFETY: The cell is a live event target.
        let target = unsafe { cell.as_non_null().cast::<EventTargetCell>().as_ref() };
        let saved = dom_snapshot::saved_event_target(on_main_thread(writer.vm()), target);
        let is_of_script = |listener| !DomEventListener::of_ref(listener).is_of_engine();
        let has_something =
            |saved: SavedEventTarget| !saved.handlers.is_empty() || saved.listeners.into_iter().any(is_of_script);
        if saved.is_none_or(has_something) {
            let owner = dom_snapshot::owner_of_event_target(on_main_thread(writer.vm()), target);
            // SAFETY: An event target keeps its owner alive.
            let owner = owner.map(|owner| unsafe { Gc::from_non_null(owner.cast()) });
            if owner.is_some_and(|owner| writer.met(owner).is_some()) {
                return None;
            }
            let page = writer
                .js()
                .embedder_state
                .get::<PageWriter<'static>>()
                .expect("a page is being written");
            if page.event_targets_of_windows.contains(&core::ptr::from_ref(target)) {
                return None;
            }
            if owner.is_some_and(super::fetch::hears_nothing_any_more) {
                return None;
            }
            let owner = owner.map(name_of_cell);
            return Some(format!(
                "listeners of a {} that nothing else refers to",
                owner.as_deref().unwrap_or("something")
            ));
        }
    }
    let mut checks = GROUPS.iter().flat_map(|group| group.what_would_be_lost);
    checks
        .find(|(class, _)| *class == name)
        .and_then(|(_, what_would_be_lost)| what_would_be_lost(cell))
}

pub(super) fn for_each_cell<F: FnMut(Gc<CellHeader>)>(callback: &mut F) {
    unsafe extern "C" fn call<F: FnMut(Gc<CellHeader>)>(context: *mut c_void, cell: NonNull<c_void>) {
        // SAFETY: The context is the callback below, and LibGC passes a live cell.
        unsafe { (*context.cast::<F>())(Gc::from_non_null(cell.cast())) };
    }
    // SAFETY: The callback runs only during the call.
    unsafe { web_page_snapshot_for_each_cell(core::ptr::from_mut(callback).cast(), call::<F>) };
}

/// The objects that a standard keeps alive although script has no way to them: observers with something to observe, and
/// media query lists with listeners.
pub(super) fn objects_kept_by_standards(_: &DeferGc<'_>) -> Vec<Gc<CellHeader>> {
    let mut cells = Vec::new();
    for_each_cell(&mut |cell| {
        if class_of_embedder_cell(cell).is_some_and(|class| {
            let mut kept_by_standards = GROUPS.iter().flat_map(|group| group.kept_by_standards);
            kept_by_standards.any(|kept| core::ptr::eq(class, (kept.class)()) && (kept.is_kept)(cell))
        }) {
            cells.push(cell);
        }
    });
    cells
}

pub(super) fn class_of_embedder_cell(cell: Gc<CellHeader>) -> Option<&'static Class> {
    if super::is_cpp_cell(cell) || nodes::as_node(cell).is_some() {
        return None;
    }
    let class = class_of(cell);
    (class.id == ClassId::EmbedderCell).then_some(class)
}
