/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The cells of LibWeb with a state of their own: objects of interfaces, and what the standards keep beside them.

use std::collections::HashMap;
use std::sync::LazyLock;

use libjs_rust::api::snapshot::{
    Answers, AnyCell, Class, GcCell, Part, class_of, header, kind_by_hand, kind_of_embedder_cell,
};
use libjs_rust::api::{CellHeader, DeferGc, EmbedderCell, EmbedderValue, Gc, Object, Realm, Value, Vm};
use libweb_rust::dom::page_snapshot::is_loading_a_page;

use super::cells;
use super::groups::GROUPS;
use super::{
    JsLoader, JsWriter, Kind, KindByHand, Loader, Refusal, SnapshotField, Wire, Writer, is_cpp_cell, name_of_cell,
};
use crate::bindings::interface::{Interface, Ref, Wrapped, fill_object_of_snapshot, wrap, wrap_object_without_value};
use crate::bindings::world::{StoredValue, with_call_context};
use crate::bindings::wrapper::wrap_wrappable_in_realm;
use crate::bindings::wrapper_world::wrappers_in_other_worlds;

pub(crate) struct InterfaceKind {
    pub(super) kind: Kind,
    class: CellClass,
    realm_of: RealmOf,
    /// The object that script of a realm knows the cell by, for cells that script can have.
    pub(super) wrap: Option<WrapCell>,
}

pub(super) type RealmOf = fn(Gc<CellHeader>) -> Option<Gc<Realm>>;
type WrapCell = fn(&Vm, Gc<Realm>, Gc<CellHeader>) -> StoredValue;

enum CellClass {
    Rust(fn() -> &'static Class),
    /// By the name that the class has in C++.
    Cpp(&'static str),
}

/// A cell that script cannot have.
pub(crate) const fn internal<T: EmbedderValue + SnapshotField>(name: &'static str) -> InterfaceKind {
    InterfaceKind {
        kind: kind_of_embedder_cell::<T>(name, |_, _| Ok(())),
        class: CellClass::Rust(|| <EmbedderCell<T> as GcCell>::CLASS),
        realm_of: |_| None,
        wrap: None,
    }
}

/// As internal(), for a cell whose operations rely on what `is_not_set_up` looks for once everything in the file has its
/// state.
pub(crate) const fn internal_and_set_up<T: SetUpBySteps>(name: &'static str) -> InterfaceKind {
    InterfaceKind {
        kind: kind_of_embedder_cell::<T>(name, |cell, _| {
            // SAFETY: The kind has cells of the class only.
            let cell = unsafe { header(cell).cast_unchecked::<EmbedderCell<T>>() };
            cell.is_not_set_up().map_or(Ok(()), |what| Err(Refusal::damaged(what)))
        }),
        ..internal::<T>(name)
    }
}

pub(crate) trait SetUpBySteps: EmbedderValue + SnapshotField {
    /// What is missing that the steps which set the cell up always leave there.
    fn is_not_set_up(&self) -> Option<&'static str>;
}

/// A cell that is the host data of an object of script, although it is of no interface, such as an iterator.
pub(crate) trait HostDataOfObject: EmbedderValue + SnapshotField {
    /// A new object for the cell. The cell does not know its object, so there must not be one yet.
    fn make_object(vm: &Vm, realm: Gc<Realm>, cell: Gc<EmbedderCell<Self>>) -> Gc<Object>;

    /// Checks what the operations on the cell rely on, once everything in the file has its state.
    fn after_load(&self) -> Result<(), Refusal>;
}

pub(crate) const fn host_data<T: HostDataOfObject>(name: &'static str) -> InterfaceKind {
    InterfaceKind {
        kind: kind_of_embedder_cell::<T>(name, |cell, _| {
            // SAFETY: The kind has cells of the class only.
            unsafe { header(cell).cast_unchecked::<EmbedderCell<T>>() }.after_load()
        }),
        wrap: Some(|vm, realm, cell| {
            // SAFETY: As above.
            let object = T::make_object(vm, realm, unsafe { cell.cast_unchecked() });
            Value::from_object(object).into()
        }),
        ..internal::<T>(name)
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

/// Says that the fields of the implementation of an interface are its state, each by the name of the standard. What is
/// `refused if` is not written, and not taken from a file either.
macro_rules! saved_by_its_fields {
    (@refusal) => {
        |_| None
    };
    (@refusal $refusal:expr) => {
        $refusal
    };
    (
        $(#[$attribute:meta])*
        $interface:ident as $saved:ident {
            $($(#[$attribute_of_field:meta])* $field:ident: $type:ty = $name:tt),+ $(,)?
        }
        $(refused if $refusal:expr)?
    ) => {
        #[derive($crate::snapshot::Snapshot)]
        $(#[$attribute])*
        pub(crate) struct $saved {
            $($(#[$attribute_of_field])*
            #[snapshot($name)]
            $field: $type,)+
        }

        impl $crate::snapshot::interfaces::SavedInterface for $interface {
            type Saved = $saved;

            fn to_saved(&self, writer: &mut $crate::snapshot::Writer<'_>) -> Self::Saved {
                let refusal: fn(&Self) -> Option<&'static str> =
                    $crate::snapshot::interfaces::saved_by_its_fields!(@refusal $($refusal)?);
                if let Some(what) = refusal(self) {
                    writer.refuse(what);
                }
                let Self { $($field),+ } = self;
                $saved {
                    $($field: $crate::snapshot::fields::CopyOfField::copy_of_field($field, writer.defer_gc()),)+
                }
            }

            fn from_saved(
                saved: Self::Saved,
                _: &mut $crate::snapshot::Loader<'_>,
            ) -> Result<Self, $crate::snapshot::Refusal> {
                let $saved { $($field),+ } = saved;
                Ok(Self { $($field),+ })
            }

            // NB: Nothing else knows of a new one.
            fn after_load(
                this: $crate::bindings::interface::Ref<Self>,
                _: &mut $crate::snapshot::Loader<'_>,
            ) -> Result<(), $crate::snapshot::Refusal> {
                let refusal: fn(&Self) -> Option<&'static str> =
                    $crate::snapshot::interfaces::saved_by_its_fields!(@refusal $($refusal)?);
                refusal(&this).map_or(Ok(()), |what| Err($crate::snapshot::Refusal::damaged(what)))
            }
        }
    };
}

pub(crate) use saved_by_its_fields;

impl<T: SavedInterface> SnapshotField for Wrapped<T> {
    const ANSWERS: Answers = T::Saved::ANSWERS;

    fn wire() -> Wire {
        T::Saved::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        T::to_saved(self, writer).write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let saved = T::Saved::read(loader, wire)?;
        Ok(Self::of_snapshot(T::from_saved(saved, loader)?))
    }
}

/// For links between two objects that have to be the same from both ends.
pub(crate) fn is_same_object<T: Interface>(object: &T, other: &T) -> bool {
    core::ptr::eq(object, other)
}

/// Has the walk go on to the objects that the scripts of each world know an object of an interface by, as they may have
/// properties of their own although nothing else refers to them. Their records say what they are about.
pub(crate) fn refer_to_wrappers<T: Interface>(object: Ref<T>, writer: &mut Writer<'_>) {
    for wrapper in wrappers_in_every_world(writer.vm(), writer.defer_gc(), object) {
        writer.enter_field("object of script");
        writer.reference(wrapper.upcast());
    }
}

/// The objects that the scripts of each world know an object of an interface by.
pub(super) fn wrappers_in_every_world<T: Interface>(
    vm: &Vm,
    defer_gc: &DeferGc<'_>,
    object: Ref<T>,
) -> Vec<Gc<Object>> {
    let mut wrappers = wrappers_in_other_worlds(vm, defer_gc, object.upcast());
    wrappers.extend(object.main_world_wrapper());
    wrappers
}

type AfterLoad = fn(AnyCell, &mut Loader<'_>) -> Result<(), Refusal>;

const fn objects_of<T: Interface>(after_load: AfterLoad) -> InterfaceKind
where
    Wrapped<T>: SnapshotField,
{
    InterfaceKind {
        kind: Kind {
            parts: const {
                let part = kind_of_embedder_cell::<Wrapped<T>>("", |_, _| Ok(())).parts[0];
                &[Part {
                    write: |cell, writer| {
                        let part = const { kind_of_embedder_cell::<Wrapped<T>>("", |_, _| Ok(())).parts[0] };
                        (part.write)(cell, writer);
                        // SAFETY: The kind has cells of the class only.
                        refer_to_wrappers::<T>(unsafe { header(cell).cast_unchecked() }, writer);
                    },
                    read_field: |cell, index, loader, wire| {
                        let part = const { kind_of_embedder_cell::<Wrapped<T>>("", |_, _| Ok(())).parts[0] };
                        let (vm, defer_gc) = (loader.vm(), loader.defer_gc());
                        // SAFETY: The kind has cells of the class only, and the caller reads each field once.
                        fill_object_of_snapshot::<T, _>(
                            vm,
                            defer_gc,
                            unsafe { header(cell).cast_unchecked() },
                            || unsafe { (part.read_field)(cell, index, loader, wire) },
                        )
                    },
                    ..part
                }]
            },
            ..kind_of_embedder_cell::<Wrapped<T>>(T::NAME, after_load)
        },
        class: CellClass::Rust(|| <EmbedderCell<Wrapped<T>> as GcCell>::CLASS),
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

fn created<T: Interface>(cell: AnyCell, loader: &Loader<'_>) -> Ref<T> {
    // SAFETY: Only kinds that have cells of the class call this.
    let this: Ref<T> = unsafe { header(cell).cast_unchecked() };
    T::created(this, loader.vm());
    this
}

pub(super) const fn interface<T: SavedInterface>() -> InterfaceKind {
    objects_of::<T>(|cell, loader| T::after_load(created(cell, loader), loader))
}

/// An interface whose objects are written field by field, and that nothing has to be told of.
pub(super) const fn interface_by_fields<T: Interface>() -> InterfaceKind
where
    Wrapped<T>: SnapshotField,
{
    objects_of::<T>(|cell, loader| {
        created::<T>(cell, loader);
        Ok(())
    })
}

/// An interface whose one object in a window the loading process has made already.
pub(super) const fn interface_by_hand<T: Interface, K: KindByHand>() -> InterfaceKind {
    InterfaceKind {
        kind: kind_by_hand::<K>(),
        class: CellClass::Rust(|| <EmbedderCell<Wrapped<T>> as GcCell>::CLASS),
        // SAFETY: The kind has cells of the class only.
        realm_of: |cell| unsafe { cell.cast_unchecked::<EmbedderCell<Wrapped<T>>>() }.relevant_realm(),
        wrap: Some(|vm, realm, cell| {
            // SAFETY: The kind has cells of the class only.
            let object: Ref<T> = unsafe { cell.cast_unchecked() };
            Value::from_object(with_call_context(vm, realm, |cx| wrap(cx, object))).into()
        }),
    }
}

/// An interface that C++ implements, by the name of its class.
pub(super) const fn cpp_interface<K: KindByHand>() -> InterfaceKind {
    InterfaceKind {
        kind: kind_by_hand::<K>(),
        class: CellClass::Cpp(K::NAME),
        realm_of: |_| None,
        // SAFETY: The kind has cells of the class only, which the writer and the loader keep alive.
        wrap: Some(|vm, realm, cell| {
            Value::from_object(unsafe { wrap_wrappable_in_realm(vm, realm, cell.as_non_null().cast()) }).into()
        }),
    }
}

/// All interfaces of the groups, one after the other.
pub(super) fn interfaces() -> impl Iterator<Item = &'static InterfaceKind> {
    GROUPS.iter().flat_map(|group| group.kinds)
}

/// What the groups say about each class. The first entry about a class counts.
#[derive(Default)]
struct EntriesByClass {
    interfaces_in_rust: HashMap<AddressOfClass, &'static InterfaceKind>,
    interfaces_in_cpp: HashMap<&'static str, &'static InterfaceKind>,
    realms: HashMap<AddressOfClass, RealmOf>,
}

type AddressOfClass = usize;

fn address_of(class: &'static Class) -> AddressOfClass {
    core::ptr::from_ref(class).addr()
}

static ENTRIES_BY_CLASS: LazyLock<EntriesByClass> = LazyLock::new(|| {
    let mut entries = EntriesByClass::default();
    for objects in GROUPS.iter().flat_map(|group| group.realms) {
        let class = address_of((objects.class)());
        entries.realms.entry(class).or_insert(objects.realm_of);
    }
    for interface in interfaces() {
        match interface.class {
            CellClass::Rust(class) => {
                let class = address_of(class());
                entries.interfaces_in_rust.entry(class).or_insert(interface);
                entries.realms.entry(class).or_insert(interface.realm_of);
            }
            CellClass::Cpp(name) => {
                entries.interfaces_in_cpp.entry(name).or_insert(interface);
            }
        }
    }
    entries
});

pub(super) fn interface_of(cell: Gc<CellHeader>) -> Option<&'static InterfaceKind> {
    let interface = if is_cpp_cell(cell) {
        ENTRIES_BY_CLASS.interfaces_in_cpp.get(name_of_cell(cell))
    } else {
        ENTRIES_BY_CLASS.interfaces_in_rust.get(&address_of(class_of(cell)))
    };
    interface.copied()
}

/// The realm that an object is of, if it knows.
pub(super) fn realm_of(cell: Gc<CellHeader>) -> Option<Gc<Realm>> {
    let realm_of = ENTRIES_BY_CLASS.realms.get(&address_of(class_of(cell)))?;
    realm_of(cell)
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

/// Runs the callback for each live cell of a class.
pub(crate) fn for_each_embedder_cell<'a, T: EmbedderValue>(
    writer: &mut Writer<'a>,
    mut callback: impl FnMut(&mut Writer<'a>, Gc<EmbedderCell<T>>),
) {
    for cell in cells::known_cells(writer).embedder_cells_of_class(<EmbedderCell<T> as GcCell>::CLASS) {
        // SAFETY: The cell is of the class.
        callback(writer, unsafe { cell.cast_unchecked() });
    }
}

/// Runs the callback for each live object of an interface.
pub(crate) fn for_each_object<'a, T: Interface>(
    writer: &mut Writer<'a>,
    callback: impl FnMut(&mut Writer<'a>, Ref<T>),
) {
    for_each_embedder_cell::<Wrapped<T>>(writer, callback);
}
