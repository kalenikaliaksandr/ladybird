/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What is alive but was not met by the walk. State that nobody wrote an encoder for would otherwise be lost in silence.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use core::ffi::c_void;
use core::ptr::NonNull;
use libjs_rust::api::{CellHeader, EmbedderCell, Gc, Object, Promise, PromiseState, PropertyKey};
use libweb_rust::dom::bindings::EventTargetCell;
use libweb_rust::dom::page_snapshot as dom_snapshot;

use libjs_rust::api::snapshot::{ClassId, class_of};

use super::Obstacle;
use super::groups::{GROUPS, object};
use super::interfaces::interface_of;
use super::prelude::*;
use super::{PageWriter, cells, name_of_cell, new_realm_for, nodes, page_writer, views, wrappers};
use crate::bindings::attr_associated_elements::{ARRAYS_OF_ARIA_ATTRIBUTES, CachedAttrAssociatedElementsObjects};
use crate::bindings::world::on_main_thread;
use crate::css::font_face_set::FontFaceSet;
use crate::dom::dom_event_listener::DomEventListener;
use crate::page::state::PageState;

unsafe extern "C" {
    fn web_page_snapshot_for_each_way_to(
        context: *mut c_void,
        is_target: unsafe extern "C" fn(*mut c_void, NonNull<c_void>) -> bool,
        callback: unsafe extern "C" fn(*mut c_void, NonNull<c_void>, *const u8, usize),
    );
    fn web_page_snapshot_for_each_edge_of(
        cell: NonNull<c_void>,
        context: *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, NonNull<c_void>),
    );
    fn web_page_snapshot_for_each_explicit_root(
        context: *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, NonNull<c_void>, *const u8, usize),
    );
}

thread_local! {
    /// For whoever looks for state that is missing: all classes of cells that the walk did not meet.
    pub(super) static LIST: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// What describe_what_holds_the_refused_cells() said in the workers of the page.
    pub(super) static HELD_IN_WORKERS: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// A cell of each class that the page was refused for.
    static REFUSED: std::cell::RefCell<Vec<(&'static str, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Begins the lines of describe_what_holds_the_refused_cells().
pub(super) const HELD: &str = "held: ";

pub(super) fn forget_the_refused_cells() {
    REFUSED.take();
    HELD_IN_WORKERS.take();
}

/// Adds what describe_what_holds_the_refused_cells() gave in a worker to what it gives here.
pub(super) fn note_holders_in_worker(holders: &str) {
    let ways = holders.lines().filter_map(|line| line.strip_prefix(HELD));
    HELD_IN_WORKERS.with_borrow_mut(|held| ways.for_each(|way| *held += &format!("{HELD}in a worker: {way}\n")));
}

/// Says for each class of cells that refuse_what_nobody_decided_about() refused the page for what keeps one of them alive.
/// Garbage must not have been collected since.
pub(super) fn describe_what_holds_the_refused_cells() -> String {
    unsafe extern "C" fn is_target(context: *mut c_void, cell: NonNull<c_void>) -> bool {
        // SAFETY: The context is the state below.
        let (refused, _) = unsafe { &*context.cast::<(Vec<(&str, usize)>, String)>() };
        refused.iter().any(|(_, refused)| *refused == cell.as_ptr() as usize)
    }
    unsafe extern "C" fn on_way(context: *mut c_void, _: NonNull<c_void>, way: *const u8, length: usize) {
        // SAFETY: The context is the state below, and the text is lent for the call.
        let ((_, list), way) = unsafe {
            (
                &mut *context.cast::<(Vec<(&str, usize)>, String)>(),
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

/// What is refused as the file has no word of it. Work on another thread, such as compiling code, may hold it for a while.
pub(super) const ARE_ONLY_ALIVE: &str = "are alive, and nothing in the page's file would tell";

fn emulated_coordinates_of_page(writer: &mut Writer<'_>) -> Option<usize> {
    let document = page_writer(writer).windows.first()?.document.clone()?;
    PageState::of_document(&document).address_of_emulated_coordinates()
}

fn is_made_again(name: &str) -> bool {
    // NB: The rules are written as text.
    views::is_css_rule(name) || GROUPS.iter().any(|group| group.made_again.contains(&name))
}

/// Whether the file has a record of the cell. Nodes, and what is met on the way to script's changes of it, are met without
/// one that says what they hold.
fn has_record(writer: &Writer<'_>, cell: Gc<CellHeader>) -> bool {
    writer.met(cell).is_some() && (interface_of(cell).is_some() || !is_made_again(name_of_cell(cell)))
}

fn is_cell_of_language(cell: Gc<CellHeader>) -> bool {
    !super::is_cpp_cell(cell) && nodes::as_node(cell).is_none() && class_of(cell).id != ClassId::EmbedderCell
}

fn for_each_edge_of(cell: Gc<CellHeader>, callback: &mut dyn FnMut(Gc<CellHeader>)) {
    unsafe extern "C" fn on_edge(context: *mut c_void, cell: NonNull<c_void>) {
        // SAFETY: The context is the callback below, and LibGC passes a live cell.
        unsafe { (*context.cast::<&mut dyn FnMut(Gc<CellHeader>)>())(Gc::from_non_null(cell.cast())) };
    }
    let mut callback = callback;
    // SAFETY: The callback runs only during the call.
    unsafe { web_page_snapshot_for_each_edge_of(cell.as_non_null().cast(), (&raw mut callback).cast(), on_edge) };
}

fn for_each_explicit_root(callback: &mut dyn FnMut(Gc<CellHeader>, &str)) {
    unsafe extern "C" fn on_root(context: *mut c_void, cell: NonNull<c_void>, root: *const u8, length: usize) {
        // SAFETY: The context is the callback below, LibGC passes a live cell, and the text is lent for the call.
        let (callback, cell, root) = unsafe {
            (
                &mut *context.cast::<&mut dyn FnMut(Gc<CellHeader>, &str)>(),
                Gc::from_non_null(cell.cast()),
                ak::slice_from_raw_parts(root, length),
            )
        };
        callback(cell, &String::from_utf8_lossy(root));
    }
    let mut callback = callback;
    // SAFETY: The callback runs only during the call.
    unsafe { web_page_snapshot_for_each_explicit_root((&raw mut callback).cast(), on_root) };
}

/// The cells that hold the promises of the pulls that a response body waits for, those promises, and what else is held
/// beside them. The body comes from the network into a stream of the engine, and from there into the one that script has.
/// Only the streams wait for these promises, and the record of a stream says how the connection ended.
fn what_pulls_of_response_bodies_hold(cells_of_embedder: &[Gc<CellHeader>]) -> HashSet<*mut CellHeader> {
    fn hold(cell: Gc<CellHeader>, held: &mut HashSet<*mut CellHeader>) {
        for_each_edge_of(cell, &mut |edge| {
            held.insert(edge.as_ptr());
            if is_cell_of_language(edge) && class_of(edge).id == ClassId::PromiseCapability {
                for_each_edge_of(edge, &mut |edge| {
                    held.insert(edge.as_ptr());
                });
            }
        });
    }

    let mut held = HashSet::new();
    for &cell in cells_of_embedder {
        match name_of_cell(cell) {
            "BodyStreamPullSource" => hold(cell, &mut held),
            "FetchResponseBodyForwarding" => for_each_edge_of(cell, &mut |edge| {
                if !is_cell_of_language(edge) && name_of_cell(edge) == "ReadableStreamDefaultReader" {
                    hold(edge, &mut held);
                }
            }),
            _ => {}
        }
    }
    held
}

/// A promise that something waits for would be pending forever in the loaded page if the file does not have whoever is to
/// settle it. Whoever that is keeps the capability or a resolving function of the promise alive, or the promise itself. A
/// record has what its cell holds, so one of these that is alive and in no record belongs to work that would be lost.
fn refuse_promises_to_settle(writer: &mut Writer<'_>) {
    let mut awaited_promises = HashSet::new();
    let mut lost = HashSet::new();
    let mut unmet_ways_to_settle = Vec::new();
    let mut cells_of_embedder = Vec::new();
    cells::for_each_cell(&mut |cell: Gc<CellHeader>| {
        if !is_cell_of_language(cell) {
            cells_of_embedder.push(cell);
            return;
        }
        let is_unmet = writer.met(cell).is_none();
        if let Some(promise) = cell.downcast::<Promise>() {
            if promise.state() == PromiseState::Pending && (!is_unmet || promise.has_reactions()) {
                awaited_promises.insert(cell.as_ptr());
                if is_unmet {
                    lost.insert(cell.as_ptr());
                }
            }
        } else if is_unmet
            && matches!(
                class_of(cell).id,
                ClassId::PromiseCapability | ClassId::PromiseResolvingFunction
            )
        {
            unmet_ways_to_settle.push(cell);
        }
    });
    if awaited_promises.is_empty() {
        return;
    }
    let of_pulls = what_pulls_of_response_bodies_hold(&cells_of_embedder);
    unmet_ways_to_settle.retain(|way| !of_pulls.contains(&way.as_ptr()));
    awaited_promises.retain(|promise| !of_pulls.contains(promise));
    lost.retain(|promise| !of_pulls.contains(promise));
    for way in unmet_ways_to_settle {
        for_each_edge_of(way, &mut |held| {
            if awaited_promises.contains(&held.as_ptr()) {
                lost.insert(way.as_ptr());
            }
        });
    }

    let is_lost_with_its_holder =
        |held: Gc<CellHeader>| lost.contains(&held.as_ptr()) || awaited_promises.contains(&held.as_ptr());
    let mut holders = BTreeSet::new();
    for cell in cells_of_embedder {
        if has_record(writer, cell) {
            continue;
        }
        let mut holds_any = false;
        for_each_edge_of(cell, &mut |held| holds_any |= is_lost_with_its_holder(held));
        if holds_any {
            holders.insert(name_of_cell(cell).to_string());
        }
    }
    for_each_explicit_root(&mut |cell, root| {
        if is_lost_with_its_holder(cell) {
            holders.insert(root.to_string());
        }
    });
    if holders.is_empty() && !lost.is_empty() {
        holders.insert("something that the engine keeps".to_string());
    }
    for holder in holders {
        writer.refuse_for_now(format!("a promise that is still to be settled: {holder}"));
    }
}

pub(super) fn refuse_what_nobody_decided_about(writer: &mut Writer<'_>) {
    let global_object = new_realm_for(writer, writer.realm()).global_object();
    let opener = global_object.get(writer.vm(), &PropertyKey::from_utf8("opener")).ok();
    if opener.is_some_and(|opener| opener.is_object()) {
        writer.refuse("a window with an opener");
    }

    let mut alive: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
    let mut examples: BTreeMap<&str, usize> = BTreeMap::new();
    let mut nodes_of_user_agent: BTreeMap<&str, u32> = BTreeMap::new();
    let mut lost: Vec<Obstacle> = Vec::new();
    let lists_unmet_cells = std::env::var_os("LADYBIRD_LIST_UNMET_CELLS").is_some();
    let mut stray = Vec::new();
    let emulated_coordinates = emulated_coordinates_of_page(writer);
    let mut count = |cell: Gc<CellHeader>| {
        // NB: The language decides about its own cells by their class, and its objects are met or garbage.
        if !super::is_cpp_cell(cell) && nodes::as_node(cell).is_none() && class_of(cell).id != ClassId::EmbedderCell {
            if lists_unmet_cells && is_unmet_object_of_script(writer, cell) {
                stray.push((name_of_cell(cell), cell.as_ptr() as usize));
            }
            return;
        }
        // The browser process tells every page of the position that is emulated.
        if emulated_coordinates == Some(cell.as_ptr() as usize) && writer.met(cell).is_none() {
            return;
        }
        let name = name_of_cell(cell);
        let is_unmet = writer.met(cell).is_none();
        if is_unmet && let Some(node) = nodes::as_node(cell) {
            if let Some(what) = nodes::what_an_unmet_node_is(writer, node) {
                lost.push(what.into());
            }
            let root = node.root();
            if lists_unmet_cells && !dom_snapshot::is_user_agent_shadow_root(root) {
                stray.push((name, cell.as_ptr() as usize));
            }
            *nodes_of_user_agent.entry(name).or_default() += 1;
        }
        if is_unmet && let Some(what) = state_of(writer, cell, name) {
            lost.push(what);
        }
        if is_unmet {
            examples.insert(name, cell.as_ptr() as usize);
        }
        let counts = alive.entry(name).or_default();
        counts.0 += 1;
        counts.1 += u32::from(is_unmet);
    };
    cells::for_each_cell(&mut count);
    wrappers::refuse_changed_objects_that_were_not_met(writer);
    wrappers::refuse_changed_functions_of_other_origins(writer);
    refuse_promises_to_settle(writer);
    for &cell in writer.js().alive_for_unknown_reasons.iter() {
        REFUSED.with_borrow_mut(|refused| refused.push((name_of_cell(cell), cell.as_ptr() as usize)));
    }
    lost.sort_by(|one, other| one.what.cmp(&other.what));
    lost.into_iter().for_each(|what| writer.refuse(what));
    for (&name, &(_, unmet)) in &alive {
        // NB: Nodes that nothing refers to are of the user agent, which check_nodes() looks at.
        if unmet != 0 && !is_made_again(name) && !nodes_of_user_agent.contains_key(name) {
            writer.refuse_for_now(format!("{name}: {unmet} {ARE_ONLY_ALIVE}"));
            REFUSED.with_borrow_mut(|refused| refused.push((name, examples[name])));
        }
    }
    if lists_unmet_cells {
        REFUSED.with_borrow_mut(|refused| refused.extend(stray));
        let list: String = alive
            .iter()
            .filter(|(_, (_, unmet))| *unmet != 0)
            .map(|(name, (count, unmet))| format!("UNMET {unmet} of {count} {name}\n"))
            .collect();
        LIST.set(list);
    }
}

/// Whether the cell is an object of the language in a realm of the page that has no record and is no built-in one.
fn is_unmet_object_of_script(writer: &mut Writer<'_>, cell: Gc<CellHeader>) -> bool {
    writer.met(cell).is_none()
        && cell.downcast::<Object>().is_some()
        && class_of(cell).id != ClassId::HostObject
        && !writer.is_a_builtin_or_well_known(cell)
        && writer
            .realm_of(cell)
            .is_some_and(|realm| writer.js().realms.contains(&realm))
}

/// What a cell of a class of MADE_AGAIN has that is not made again after all.
fn state_of(writer: &Writer<'_>, cell: Gc<CellHeader>, name: &str) -> Option<Obstacle> {
    if name == "RustEventTarget" {
        // SAFETY: The cell is a live event target.
        let target = unsafe { cell.as_non_null().cast::<EventTargetCell>().as_ref() };
        let saved = dom_snapshot::saved_event_target(on_main_thread(writer.vm()), target);
        let is_of_script = |listener| !DomEventListener::of_ref(listener).is_of_engine();
        if !saved.handlers.is_empty() || saved.listeners.into_iter().any(is_of_script) {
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
            let owner = owner.unwrap_or("something");
            return Some(Obstacle::that_passes(format!(
                "listeners of a {owner} that nothing else refers to"
            )));
        }
    }
    if name == "CachedAttrAssociatedElementsObjects" {
        let objects = cell.downcast::<EmbedderCell<CachedAttrAssociatedElementsObjects>>()?;
        let arrays = objects.arrays_for_snapshot(writer.defer_gc());
        if arrays.into_iter().any(|array| writer.met(array.upcast()).is_some()) {
            note_loss(ARRAYS_OF_ARIA_ATTRIBUTES);
        }
        return None;
    }
    if name == "FontFaceSet" {
        let mut has_iterator = false;
        object::<FontFaceSet>(cell).for_each_set_of_script(writer.vm(), |set| {
            has_iterator |= writer.met(set.upcast()).is_some();
        });
        if has_iterator {
            return Some("FontFaceSet: one that script has an iterator of".into());
        }
    }
    let mut checks = GROUPS.iter().flat_map(|group| group.what_would_be_lost);
    checks
        .find(|(class, _)| *class == name)
        .and_then(|(_, what_would_be_lost)| what_would_be_lost(cell))
}

/// The objects that a standard keeps alive although script has no way to them: observers with something to observe, and
/// media query lists with listeners.
pub(super) fn objects_kept_by_standards(writer: &Writer<'_>) -> Vec<Gc<CellHeader>> {
    let known_cells = cells::known_cells(writer);
    let kept_by_standards = GROUPS.iter().flat_map(|group| group.kept_by_standards);
    kept_by_standards
        .flat_map(|kept| {
            let cells = known_cells.embedder_cells_of_class((kept.class)()).iter().copied();
            cells.filter(|cell| (kept.is_kept)(*cell))
        })
        .collect()
}
