/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The live cells that the windows of a page look for while they are written. A page may have many windows and a large
//! heap, so all of them share one walk over the heap.

use std::collections::HashMap;
use std::rc::Rc;

use core::ffi::c_void;
use core::ptr::NonNull;
use libjs_rust::api::snapshot::{Class, ClassId, class_of};
use libjs_rust::api::{CellHeader, DeferGc, Gc, Object, Realm, host_class_of};

use super::{JsWriter, PageWriter, Writer, is_cpp_cell, name_of_cell, nodes};

unsafe extern "C" {
    fn web_page_snapshot_for_each_cell(
        context: *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, NonNull<c_void>),
    );
}

pub(super) struct KnownCells<'a> {
    _defer_gc: &'a DeferGc<'a>,
    embedder_cells: HashMap<*const Class, Vec<Gc<CellHeader>>>,
    event_targets: Vec<Gc<CellHeader>>,
    /// By the realm of the object.
    host_objects: HashMap<*const CellHeader, Vec<Gc<CellHeader>>>,
}

pub(super) fn for_each_cell<F: FnMut(Gc<CellHeader>)>(callback: &mut F) {
    unsafe extern "C" fn call<F: FnMut(Gc<CellHeader>)>(context: *mut c_void, cell: NonNull<c_void>) {
        // SAFETY: The context is the callback below, and LibGC passes a live cell.
        unsafe { (*context.cast::<F>())(Gc::from_non_null(cell.cast())) };
    }
    // SAFETY: The callback runs only during the call.
    unsafe { web_page_snapshot_for_each_cell(core::ptr::from_mut(callback).cast(), call::<F>) };
}

/// Calls back with the cells that `downcast()` may look at: those of C++ have no class in Rust.
pub(super) fn for_each_cell_with_a_class_in_rust<F: FnMut(Gc<CellHeader>)>(callback: &mut F) {
    for_each_cell(&mut |cell| {
        if nodes::as_node(cell).is_none() && !is_cpp_cell(cell) {
            callback(cell);
        }
    });
}

/// What the first use of this found, as nothing makes cells that belong to the page while it is written.
pub(super) fn known_cells<'a>(writer: &Writer<'a>) -> Rc<KnownCells<'a>> {
    let page = writer
        .js()
        .embedder_state
        .get::<PageWriter<'static>>()
        .expect("a page is being written");
    let walk = || Rc::new(KnownCells::walk_over_the_heap(writer.defer_gc()));
    Rc::clone(page.known_cells.get_or_init(walk))
}

impl<'a> KnownCells<'a> {
    pub(super) fn walk_over_the_heap(defer_gc: &'a DeferGc<'a>) -> Self {
        let mut known = Self {
            _defer_gc: defer_gc,
            embedder_cells: HashMap::new(),
            event_targets: Vec::new(),
            host_objects: HashMap::new(),
        };
        for_each_cell(&mut |cell| {
            if nodes::as_node(cell).is_some() {
                return;
            }
            if is_cpp_cell(cell) {
                if name_of_cell(cell) == "RustEventTarget" {
                    known.event_targets.push(cell);
                }
                return;
            }
            let class = class_of(cell);
            if class.id == ClassId::EmbedderCell {
                known.embedder_cells.entry(class).or_default().push(cell);
            } else if let Some(object) = cell
                .downcast::<Object>()
                .filter(|object| host_class_of(object).is_some())
            {
                let realm: Gc<CellHeader> = object.shape().realm().upcast();
                known.host_objects.entry(realm.as_ptr()).or_default().push(cell);
            }
        });
        known
    }

    /// The cells of a class of an embedder.
    pub(super) fn embedder_cells_of_class(&self, class: &'static Class) -> &[Gc<CellHeader>] {
        let cells = self.embedder_cells.get(&core::ptr::from_ref(class));
        cells.map_or(&[], Vec::as_slice)
    }

    /// The cells of the C++ class RustEventTarget.
    pub(super) fn event_targets(&self) -> &[Gc<CellHeader>] {
        &self.event_targets
    }

    /// The objects of the realm with a class of the host.
    pub(super) fn host_objects_of(&self, realm: Gc<Realm>) -> impl Iterator<Item = Gc<Object>> {
        let realm: Gc<CellHeader> = realm.upcast();
        let cells = self.host_objects.get(&realm.as_ptr().cast_const());
        cells.into_iter().flatten().filter_map(|cell| cell.downcast())
    }
}
