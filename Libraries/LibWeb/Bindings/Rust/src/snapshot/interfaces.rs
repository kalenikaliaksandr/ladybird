/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The cells of LibWeb with a state of their own: objects of interfaces, and what the standards keep beside them.

use libjs_rust::api::snapshot::{Class, GcCell, Part, class_of, header, kind_by_hand, kind_of_embedder_cell};
use libjs_rust::api::{CellHeader, EmbedderCell, EmbedderValue, Gc, Object, Realm, Value, Vm};
use libweb_rust::dom::page_snapshot::is_loading_a_page;

use super::groups::GROUPS;
use super::{JsLoader, JsWriter, Kind, KindByHand, Loader, Refusal, SnapshotField, Wire, Writer};
use crate::bindings::interface::{Interface, Ref, Wrapped, fill_object_of_snapshot, wrap, wrap_object_without_value};
use crate::bindings::world::{StoredValue, with_call_context};

pub(crate) struct InterfaceKind {
    pub(super) kind: Kind,
    class: fn() -> &'static Class,
    realm_of: fn(Gc<CellHeader>) -> Option<Gc<Realm>>,
    /// The object that script of a realm knows the cell by, for cells that script can have.
    pub(super) wrap: Option<WrapCell>,
}

type WrapCell = fn(&Vm, Gc<Realm>, Gc<CellHeader>) -> StoredValue;

/// A cell that script cannot have.
pub(crate) const fn internal<T: EmbedderValue + SnapshotField>(name: &'static str) -> InterfaceKind {
    InterfaceKind {
        kind: kind_of_embedder_cell::<T>(name, |_, _| Ok(())),
        class: || <EmbedderCell<T> as GcCell>::CLASS,
        realm_of: |_| None,
        wrap: None,
    }
}

/// An interface whose objects are in snapshots, by the state that its standard gives them.
pub(crate) trait SavedInterface: Interface {
    type Saved: SnapshotField;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved;

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal>;

    /// Does what the constructor does once the object exists and Wrappable::created(), which ran before this, does not do:
    /// joins the lists of its document, asks for what comes after the insertion of the nodes. There is no default, as an
    /// object that forgets this is deaf, and nothing says so.
    fn after_load(this: Ref<Self>, loader: &mut Loader<'_>) -> Result<(), Refusal>;
}

impl<T: SavedInterface> SnapshotField for Wrapped<T> {
    fn wire() -> Wire {
        T::Saved::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        T::to_saved(self, writer).write(writer);
        // NB: Script may have the object only by way of others that return it, and still have given it something to keep.
        if let Some(object) = self.main_world_wrapper() {
            writer.enter_field("object of script");
            writer.reference(object.upcast());
        }
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let saved = T::Saved::read(loader, wire)?;
        Ok(Self::of_snapshot(T::from_saved(saved, loader)?))
    }
}

pub(super) const fn interface<T: SavedInterface>(name: &'static str) -> InterfaceKind {
    InterfaceKind {
        kind: Kind {
            parts: const {
                let part = kind_of_embedder_cell::<Wrapped<T>>("", |_, _| Ok(())).parts[0];
                &[Part {
                    read_field: |cell, index, loader, wire| {
                        let part = const { kind_of_embedder_cell::<Wrapped<T>>("", |_, _| Ok(())).parts[0] };
                        // SAFETY: The kind has cells of the class only, and the caller reads each field once.
                        fill_object_of_snapshot::<T, _>(unsafe { header(cell).cast_unchecked() }, || unsafe {
                            (part.read_field)(cell, index, loader, wire)
                        })
                    },
                    ..part
                }]
            },
            ..kind_of_embedder_cell::<Wrapped<T>>(name, |cell, loader| {
                // SAFETY: The kind has cells of the class only.
                let this: Ref<T> = unsafe { header(cell).cast_unchecked() };
                T::created(this, loader.vm());
                T::after_load(this, loader)
            })
        },
        class: || <EmbedderCell<Wrapped<T>> as GcCell>::CLASS,
        // SAFETY: The kind has cells of the class only.
        realm_of: |cell| unsafe { cell.cast_unchecked::<EmbedderCell<Wrapped<T>>>() }.relevant_realm(),
        wrap: Some(|vm, realm, cell| {
            // SAFETY: As above.
            let object: Ref<T> = unsafe { cell.cast_unchecked() };
            if is_loading_a_page() {
                // NB: Objects are made before the first of them has its state.
                return Value::from_object(wrap_object_without_value(vm, realm, object)).into();
            }
            Value::from_object(with_call_context(vm, realm, |cx| wrap(cx, object))).into()
        }),
    }
}

/// An interface whose one object in a window the loading process has made already.
pub(super) const fn interface_by_hand<T: Interface, K: KindByHand>() -> InterfaceKind {
    InterfaceKind {
        kind: kind_by_hand::<K>(),
        class: || <EmbedderCell<Wrapped<T>> as GcCell>::CLASS,
        // SAFETY: The kind has cells of the class only.
        realm_of: |cell| unsafe { cell.cast_unchecked::<EmbedderCell<Wrapped<T>>>() }.relevant_realm(),
        wrap: Some(|vm, realm, cell| {
            // SAFETY: The kind has cells of the class only.
            let object: Ref<T> = unsafe { cell.cast_unchecked() };
            Value::from_object(with_call_context(vm, realm, |cx| wrap(cx, object))).into()
        }),
    }
}

/// All interfaces of the groups, one after the other.
pub(super) fn interfaces() -> impl Iterator<Item = &'static InterfaceKind> {
    GROUPS.iter().flat_map(|group| group.kinds)
}

pub(super) fn interface_of(cell: Gc<CellHeader>) -> Option<&'static InterfaceKind> {
    let class = class_of(cell);
    interfaces().find(|interface| core::ptr::eq((interface.class)(), class))
}

/// The realm that an object is of, if it knows.
pub(super) fn realm_of(cell: Gc<CellHeader>) -> Option<Gc<Realm>> {
    let class = class_of(cell);
    let mut realms = GROUPS.iter().flat_map(|group| group.realms);
    if let Some(realm) = realms.find(|realm| core::ptr::eq((realm.class)(), class)) {
        return (realm.realm_of)(cell);
    }
    (interface_of(cell)?.realm_of)(cell)
}

/// The object that script of a realm knows a cell of an interface by.
pub(super) fn wrap_cell(vm: &Vm, realm: Gc<Realm>, cell: Gc<CellHeader>) -> Option<Gc<Object>> {
    interface_of(cell)?
        .wrap
        .map(|wrap| wrap(vm, realm, cell).raw_for_snapshot().as_object())
}

pub(crate) fn is_of_interface<T: Interface>(cell: Gc<CellHeader>) -> bool {
    core::ptr::eq(<EmbedderCell<Wrapped<T>> as GcCell>::CLASS, class_of(cell))
}
