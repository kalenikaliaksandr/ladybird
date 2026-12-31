/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! How the types of the bindings are written and read as parts of a record.

use ak::Utf16FlyString;
use core::marker::PhantomData;
use core::ops::Deref;
use core::ptr::NonNull;

use ak::Utf16String;
use libgc_api::visitor::EdgeStores;
use libjs_rust::api::snapshot::header;
use libjs_rust::api::{
    CellHeader, DeferGc, Gc, GcRefCell, Object, PromiseCapability, Realm, RecordedCell, Trace, Visitor, Vm,
};
use libweb_rust::dom::node::NodeCell;
use libweb_rust::dom::node_class::{NodeClass, node_classes};
use libweb_rust::dom::node_ref::NodeRef;

use super::parts::EventTargetState;
use super::wrappers::event_target_of_object;
use super::{
    Field, JsLoader, JsWriter, Loader, Refusal, SnapshotField, Stage, Wire, Writer, after_insertion, interfaces,
    is_cpp_cell, nodes, page_loader,
};
use crate::bindings::callback::{CallbackFunction, CallbackTypeData, PromiseCallbackFunction, TypedCallbackFunction};
use crate::bindings::conversions::{
    CppInterface, UsvString, WorldArrays, to_unrestricted_double, window_proxy_from_object,
};
use crate::bindings::cpp_cell::CppCell;
use crate::bindings::environment_settings_object::{CppEnvironmentSettingsObject, settings_object_of_realm};
use crate::bindings::event_target::{CppEventTarget, WeakCppEventTarget};
use crate::bindings::global_object::{CppWindow, window_from_global_object, worker_global_scope_from_global_object};
use crate::bindings::interface::{Interface, Ref, implementation_if_wrapper, wrap};
use crate::bindings::setlike::WorldEntries;
use crate::bindings::world::on_main_thread;
use crate::bindings::world::{StoredPromise, StoredValue, with_call_context};
use crate::bindings::wrapper::wrap_wrappable_in_realm;
use libweb_rust::dom::page_snapshot as dom_snapshot;

/// An enumeration whose values a file has by the names that the standards give them.
macro_rules! named_values {
    ($type:ty { $($value:path => $name:literal),+ $(,)? }) => {
        impl $crate::snapshot::SnapshotField for $type {
            fn wire() -> $crate::snapshot::Wire {
                $crate::snapshot::Wire::Choice(vec![$(
                    $crate::snapshot::Field::new($name, $crate::snapshot::Wire::Record(Vec::new()))
                ),+])
            }

            fn write(&self, writer: &mut $crate::snapshot::Writer<'_>) {
                // NB: There is no other arm, so that a new value does not compile until it has a name.
                let name = match self {
                    $($value => $name,)+
                };
                let names = [$($name),+];
                let index = names.iter().position(|other| *other == name).expect("the name is one of them");
                writer.write_unsigned(index as u64);
            }

            fn read(
                loader: &mut $crate::snapshot::Loader<'_>,
                wire: &$crate::snapshot::Wire,
            ) -> Result<Self, $crate::snapshot::Refusal> {
                match wire.choice(loader.read_index()?)?.0 {
                    $($name => Ok($value),)+
                    name => Err($crate::snapshot::Refusal::unknown_choice(stringify!($type), name)),
                }
            }
        }
    };
}

pub(crate) use named_values;

/// The settings object of a window, as the number of its realm.
impl SnapshotField for CppEnvironmentSettingsObject {
    fn wire() -> Wire {
        Wire::Unsigned
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let number = writer.number_of_realm(self.realm()).unwrap_or(0);
        writer.write_unsigned(u64::from(number));
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let number = loader.read_index()?;
        Ok(settings_object_of_realm(loader.vm(), loader.realm_with_number(number)?))
    }
}

/// A realm as its number, which tells the realms that a window has in several worlds apart. Its settings object is that
/// of the window in all of them.
#[derive(Clone, Copy, Trace)]
pub(crate) struct NumberedRealm(pub(crate) Gc<Realm>);

impl SnapshotField for NumberedRealm {
    fn wire() -> Wire {
        Wire::Unsigned
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let number = writer.number_of_realm(self.0).unwrap_or(0);
        writer.write_unsigned(u64::from(number));
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let number = loader.read_index()?;
        Ok(Self(loader.realm_with_number(number)?))
    }
}

/// https://webidl.spec.whatwg.org/#idl-callback-function: the object, and the callback context.
impl SnapshotField for CallbackTypeData {
    fn wire() -> Wire {
        Wire::Record(vec![
            Field::new("object", Wire::Reference),
            Field::new("callback context", CppEnvironmentSettingsObject::wire()),
        ])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.callback_object().write(writer);
        self.callback_context().write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let wires = wire.fields()?;
        let object = Gc::<Object>::read(loader, &wires[0].wire)?;
        Ok(Self::new(
            object,
            &CppEnvironmentSettingsObject::read(loader, &wires[1].wire)?,
        ))
    }
}

impl SnapshotField for CallbackFunction {
    fn wire() -> Wire {
        CallbackTypeData::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.data_for_snapshot().write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let wires = wire.fields()?;
        let object = Gc::<Object>::read(loader, &wires[0].wire)?;
        let context = CppEnvironmentSettingsObject::read(loader, &wires[1].wire)?;
        Ok(Self::create(loader.vm(), object, &context))
    }
}

impl SnapshotField for StoredValue {
    fn wire() -> Wire {
        Wire::Value
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_value(self.raw_for_snapshot());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(Self::from_snapshot(loader.read_value()?))
    }
}

use crate::fetch::request::{ReferrerPolicy, RequestCredentials, RequestPriority};

named_values!(RequestCredentials {
    RequestCredentials::Omit => "omit",
    RequestCredentials::SameOrigin => "same-origin",
    RequestCredentials::Include => "include",
});
named_values!(RequestPriority {
    RequestPriority::High => "high",
    RequestPriority::Low => "low",
    RequestPriority::Auto => "auto",
});
named_values!(ReferrerPolicy {
    ReferrerPolicy::Empty => "",
    ReferrerPolicy::NoReferrer => "no-referrer",
    ReferrerPolicy::NoReferrerWhenDowngrade => "no-referrer-when-downgrade",
    ReferrerPolicy::SameOrigin => "same-origin",
    ReferrerPolicy::Origin => "origin",
    ReferrerPolicy::StrictOrigin => "strict-origin",
    ReferrerPolicy::OriginWhenCrossOrigin => "origin-when-cross-origin",
    ReferrerPolicy::StrictOriginWhenCrossOrigin => "strict-origin-when-cross-origin",
    ReferrerPolicy::UnsafeUrl => "unsafe-url",
});

/// The name of a value of an enumeration of another crate, which cannot have named_values!.
pub(crate) fn name_in<T: Copy + PartialEq>(names: &[(T, &'static str)], value: T) -> Utf16String {
    let name = names.iter().find(|(other, _)| *other == value);
    // NB: The loader refuses a file with the empty name.
    Utf16String::from_utf8(name.map_or("", |(_, name)| name))
}

pub(crate) fn value_in<T: Copy>(names: &[(T, &'static str)], name: &Utf16String) -> Result<T, Refusal> {
    let name = super::to_utf8(name);
    let value = names.iter().find(|(_, other)| *other == name);
    value
        .map(|(value, _)| *value)
        .ok_or_else(|| Refusal::unknown_choice(core::any::type_name::<T>(), &name))
}

/// A part of a record that no file can have. It is there so that the types around it can be fields.
macro_rules! refused_field {
    ($type:ty, $what:literal) => {
        impl $crate::snapshot::SnapshotField for $type {
            fn wire() -> $crate::snapshot::Wire {
                $crate::snapshot::Wire::Record(Vec::new())
            }

            fn write(&self, writer: &mut $crate::snapshot::Writer<'_>) {
                writer.refuse($what);
            }

            fn read(
                _: &mut $crate::snapshot::Loader<'_>,
                _: &$crate::snapshot::Wire,
            ) -> Result<Self, $crate::snapshot::Refusal> {
                Err($crate::snapshot::Refusal::damaged(concat!("it has ", $what)))
            }
        }
    };
}

pub(crate) use refused_field;

/// An object of one of some interfaces, as a reference.
macro_rules! object_of_one_of {
    ($type:ident { $($variant:ident($interface:ty)),+ $(,)? }) => {
        impl $crate::snapshot::SnapshotField for $type {
            fn wire() -> $crate::snapshot::Wire {
                $crate::snapshot::Wire::Reference
            }

            fn write(&self, writer: &mut $crate::snapshot::Writer<'_>) {
                match self {
                    $(Self::$variant(object) => writer.write_cell((*object).upcast()),)+
                }
            }

            fn read(
                loader: &mut $crate::snapshot::Loader<'_>,
                _: &$crate::snapshot::Wire,
            ) -> Result<Self, $crate::snapshot::Refusal> {
                let cell = loader.read_cell_with_class()?;
                $(if let Some(object) = cell.downcast::<libjs_rust::api::EmbedderCell<$crate::bindings::interface::Wrapped<$interface>>>() {
                    return Ok(Self::$variant(object));
                })+
                Err($crate::snapshot::Refusal::damaged(concat!("something is no ", stringify!($type))))
            }
        }
    };
}

pub(crate) use object_of_one_of;

/// A field of an implementation, for a record that is made of a copy of it.
pub(crate) trait CopyOfField {
    fn copy_of_field(&self, _: &DeferGc<'_>) -> Self;
}

impl<T: Copy> CopyOfField for core::cell::Cell<T> {
    fn copy_of_field(&self, _: &DeferGc<'_>) -> Self {
        self.clone()
    }
}

impl<T: Copy> CopyOfField for RecordedCell<T> {
    fn copy_of_field(&self, _: &DeferGc<'_>) -> Self {
        Self::new(self.get())
    }
}

impl<T: Clone> CopyOfField for GcRefCell<T> {
    fn copy_of_field(&self, _: &DeferGc<'_>) -> Self {
        Self::new(self.borrow().clone())
    }
}

impl<T: Clone> CopyOfField for core::cell::RefCell<T> {
    fn copy_of_field(&self, _: &DeferGc<'_>) -> Self {
        self.clone()
    }
}

impl CopyOfField for WorldEntries<Object> {
    fn copy_of_field(&self, defer_gc: &DeferGc<'_>) -> Self {
        let objects = self.live_entries_for_snapshot(defer_gc);
        Self::of_snapshot(Vm::of_this_thread(), defer_gc, objects, |object| object.shape().realm())
    }
}

impl CopyOfField for f64 {
    fn copy_of_field(&self, _: &DeferGc<'_>) -> Self {
        *self
    }
}

impl<T: Interface> CopyOfField for Ref<T> {
    fn copy_of_field(&self, _: &DeferGc<'_>) -> Self {
        *self
    }
}

/// A callback function as its CallbackFunction.
impl SnapshotField for PromiseCallbackFunction {
    fn wire() -> Wire {
        CallbackTypeData::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.data_for_snapshot().write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        CallbackFunction::read(loader, wire).map(Self::from_snapshot)
    }
}

impl SnapshotField for TypedCallbackFunction<f64> {
    fn wire() -> Wire {
        CallbackTypeData::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.callback_for_snapshot().write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        CallbackFunction::read(loader, wire).map(|callback| Self::from_snapshot(callback, to_unrestricted_double))
    }
}

/// A URL, as its serialization.
pub(crate) struct SavedUrl(pub(crate) liburl_rust::Url);

impl SnapshotField for SavedUrl {
    fn wire() -> Wire {
        Wire::Bytes
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_bytes(self.0.serialize(liburl_rust::url::ExcludeFragment::No).as_bytes());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let text = String::from_utf8_lossy(loader.read_bytes()?).into_owned();
        liburl_rust::basic_parse(&text, liburl_rust::BasicParseOptions::new())
            .map(Self)
            .ok_or_else(|| Refusal::damaged("a URL is none"))
    }
}

/// The event target that the object of the record owns, by what script added to it. The object has to set itself as the
/// owner of a loaded one in its after_load(). One that belongs to something else is a SavedEventTargetRef.
impl SnapshotField for CppEventTarget {
    fn wire() -> Wire {
        Wire::optional(EventTargetState::wire())
    }

    fn write(&self, writer: &mut Writer<'_>) {
        EventTargetState::of_target(writer, self.cell()).write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let owner = loader
            .cell_of_record()
            .expect("an event target is part of the record of its owner");
        let target = event_target_owned_by(loader, header(owner));
        if let Some(state) = Option::<EventTargetState>::read(loader, wire)? {
            let target = target.clone();
            after_insertion(loader, Stage::Listeners, move |loader| {
                state.restore_to(loader, target.cell())
            });
        }
        Ok(target)
    }
}

impl SnapshotField for StoredPromise {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_cell(self.raw_for_snapshot().upcast());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(Self::from_snapshot(loader.read_gc::<PromiseCapability>()?))
    }
}

/// A number whose readers compute with it as one that is neither infinite nor NaN, as Web IDL gives them for a double.
#[derive(Clone, Copy)]
pub(crate) struct FiniteNumber(pub(crate) f64);

/// A number that may be infinite.
#[derive(Clone, Copy)]
pub(crate) struct NumberButNan(pub(crate) f64);

macro_rules! impl_snapshot_field_for_checked_number {
    ($number:ident, $is_right:expr, $why:literal) => {
        impl SnapshotField for $number {
            fn wire() -> Wire {
                Wire::Double
            }

            fn write(&self, writer: &mut Writer<'_>) {
                let is_right: fn(f64) -> bool = $is_right;
                if !is_right(self.0) {
                    writer.refuse($why);
                }
                writer.write_double(self.0);
            }

            fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
                let is_right: fn(f64) -> bool = $is_right;
                let number = loader.read_double()?;
                is_right(number)
                    .then_some(Self(number))
                    .ok_or_else(|| Refusal::damaged($why))
            }
        }
    };
}

impl_snapshot_field_for_checked_number!(FiniteNumber, f64::is_finite, "a number that has to be finite is not");
impl_snapshot_field_for_checked_number!(NumberButNan, |number| !number.is_nan(), "a number is NaN");

/// A name that many records have, as its number in the table of names.
pub(crate) struct SavedName(pub(crate) Utf16FlyString);

impl SnapshotField for SavedName {
    fn wire() -> Wire {
        Wire::Unsigned
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_name(&self.0);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.read_name().map(Self)
    }
}

/// A cell of any kind, for a field whose reader asks what it is.
pub(crate) struct SavedCell(pub(crate) Gc<CellHeader>);

impl SnapshotField for SavedCell {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_cell(self.0);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.read_cell().map(Self)
    }
}

/// A node that a record refers to.
#[derive(Clone, Copy)]
pub(crate) struct SavedNodeRef(pub(crate) NodeRef);

// SAFETY: Visits the node.
unsafe impl Trace for SavedNodeRef {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        // SAFETY: A record refers to live nodes.
        unsafe { visitor.visit_foreign_cell(NonNull::from(self.0.cell()).cast()) };
    }

    fn edge_stores() -> EdgeStores {
        // SAFETY: Nothing changes the node of a record.
        unsafe { EdgeStores::assume_immutable() }
    }
}

impl SavedNodeRef {
    pub(crate) fn of_node(node: &NodeCell) -> Self {
        Self(nodes::as_node(nodes::cell_of(node)).expect("the cell of a node is that of one"))
    }

    /// # Safety
    ///
    /// The cell must be that of a node.
    pub(crate) unsafe fn of_cell(cell: &CppCell) -> Self {
        // SAFETY: Guaranteed by the caller, and the cell is live.
        Self(nodes::as_node(unsafe { Gc::from_non_null(cell.non_null().cast()) }).expect("the cell is a node"))
    }

    pub(crate) fn to_cell(self) -> CppCell {
        CppCell::of_node(self.0.cell())
    }
}

impl SnapshotField for SavedNodeRef {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        nodes::write_reference(writer, self.0.cell());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        nodes::read_reference(loader).map(Self)
    }
}

/// A node of a class that a record refers to. A file can name any node, and what the record is for does not ask.
pub(crate) struct SavedNodeOf<Class> {
    node: SavedNodeRef,
    class: PhantomData<Class>,
}

pub(crate) type SavedDialogRef = SavedNodeOf<node_classes::HTMLDialogElement>;
pub(crate) type SavedDocumentRef = SavedNodeOf<node_classes::Document>;
pub(crate) type SavedElementRef = SavedNodeOf<node_classes::Element>;
pub(crate) type SavedFormRef = SavedNodeOf<node_classes::HTMLFormElement>;
pub(crate) type SavedHTMLElementRef = SavedNodeOf<node_classes::HTMLElement>;
pub(crate) type SavedMediaElementRef = SavedNodeOf<node_classes::HTMLMediaElement>;
pub(crate) type SavedSourceElementRef = SavedNodeOf<node_classes::HTMLSourceElement>;
pub(crate) type SavedTemplateRef = SavedNodeOf<node_classes::HTMLTemplateElement>;
pub(crate) type SavedTrackElementRef = SavedNodeOf<node_classes::HTMLTrackElement>;

impl<Class> Clone for SavedNodeOf<Class> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Class> Copy for SavedNodeOf<Class> {}

// SAFETY: Visits the node.
unsafe impl<Class> Trace for SavedNodeOf<Class> {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        self.node.trace(visitor);
    }

    fn edge_stores() -> EdgeStores {
        SavedNodeRef::edge_stores()
    }
}

impl<Class> Deref for SavedNodeOf<Class> {
    type Target = SavedNodeRef;

    fn deref(&self) -> &SavedNodeRef {
        &self.node
    }
}

impl<Class> From<SavedNodeRef> for SavedNodeOf<Class> {
    fn from(node: SavedNodeRef) -> Self {
        Self {
            node,
            class: PhantomData,
        }
    }
}

impl<Class> From<NodeRef> for SavedNodeOf<Class> {
    fn from(node: NodeRef) -> Self {
        SavedNodeRef(node).into()
    }
}

impl<Class: NodeClass> SnapshotField for SavedNodeOf<Class> {
    fn wire() -> Wire {
        SavedNodeRef::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.node.write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let node = SavedNodeRef::read(loader, wire)?;
        match node.0.class_id().is_a(Class::ID) {
            true => Ok(node.into()),
            false => Err(Refusal::damaged("a field has a node of another class than it can have")),
        }
    }
}

/// A node that an object holds.
impl SnapshotField for CppCell {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        // SAFETY: A CppCell keeps its cell alive.
        match nodes::as_node(unsafe { Gc::from_non_null(self.non_null().cast()) }) {
            Some(node) => SavedNodeRef(node).write(writer),
            None => writer.refuse("a cell of C++ that is no node"),
        }
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        SavedNodeRef::read(loader, wire).map(SavedNodeRef::to_cell)
    }
}

/// The event target of the window or the worker that a realm is of.
fn event_target_of_global_object(realm: Gc<Realm>) -> CppEventTarget {
    let global_object = realm.global_object();
    match window_from_global_object(global_object) {
        Some(window) => window.as_event_target(),
        None => worker_global_scope_from_global_object(global_object)
            .expect("a realm of a page is of a window or a worker")
            .event_target()
            .clone(),
    }
}

/// An event target that a record refers to: a node, a window, an EventTarget of script, or one that an object owns.
#[derive(Trace)]
pub(crate) struct SavedEventTargetRef(pub(crate) CppEventTarget);

impl SnapshotField for SavedEventTargetRef {
    fn wire() -> Wire {
        Wire::optional(Wire::Reference)
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let target = self.0.cell();
        // NB: None is the global object of the realm that the record is of.
        if core::ptr::eq(event_target_of_global_object(writer.realm()).cell(), target) {
            return writer.write_optional_reference(None);
        }
        let mut realms = writer.js().realms.iter().copied();
        if let Some(realm) = realms.find(|realm| core::ptr::eq(event_target_of_global_object(*realm).cell(), target)) {
            return writer.write_optional_reference(Some(realm.upcast()));
        }
        // SAFETY: The target is a live cell.
        let cell: Gc<CellHeader> = unsafe { Gc::from_non_null(NonNull::from(target).cast()) };
        // SAFETY: An event target keeps its owner alive.
        let owner = dom_snapshot::owner_of_event_target(on_main_thread(writer.vm()), target)
            .map(|owner| unsafe { Gc::from_non_null(owner.cast()) });
        let Some(owner) = owner else {
            if nodes::as_node(cell).is_none() && interfaces::interface_of(cell).is_none() {
                return writer.refuse("an event target of a window that the page does not reach");
            }
            return writer.write_optional_reference(Some(cell));
        };
        if interfaces::interface_of(owner).is_some() {
            return writer.write_optional_reference(Some(owner));
        }
        // NB: An object that the window has one of has no record, but the object of script says which one it is.
        // SAFETY: The target is live, and the realm is that of the record.
        let object = unsafe { wrap_wrappable_in_realm(writer.vm(), writer.realm(), NonNull::from(target).cast()) };
        writer.write_optional_reference(Some(object.upcast()));
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let Some(cell) = loader.read_optional_reference()? else {
            return Ok(Self(event_target_of_global_object(loader.realm())));
        };
        if nodes::as_node(cell).is_some() || is_cpp_cell(cell) {
            // SAFETY: A node is an event target, and so is the one kind of C++ cells that interface_of() knows.
            return Ok(Self(unsafe { CppEventTarget::from_raw(cell.as_ptr().cast()) }));
        }
        if let Some(realm) = cell.downcast::<Realm>() {
            return Ok(Self(event_target_of_global_object(realm)));
        }
        if let Some(object) = cell.downcast::<Object>() {
            let target = event_target_of_object(&object)
                .ok_or_else(|| Refusal::damaged("an event target is an object that is none"))?;
            // SAFETY: The object keeps its event target alive.
            return Ok(Self(unsafe { CppEventTarget::from_raw(target.as_ptr().cast()) }));
        }
        Ok(Self(event_target_owned_by(loader, cell)))
    }
}

/// The event target of an object, which is made when the first record of the two is read that needs it: that of the
/// object, or one that refers to its event target.
fn event_target_owned_by(loader: &mut Loader<'_>, owner: Gc<CellHeader>) -> CppEventTarget {
    let targets = &mut page_loader(loader).event_targets;
    targets.entry(owner).or_insert_with(CppEventTarget::new).clone()
}

/// NB: The target is written as if this kept it alive. Whoever has such a field leaves out what it has for targets that
///     died.
impl SnapshotField for WeakCppEventTarget {
    fn wire() -> Wire {
        SavedEventTargetRef::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        match self.get() {
            Some(target) => SavedEventTargetRef(target).write(writer),
            None => writer.refuse("a weak reference to an event target that is gone"),
        }
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let target = SavedEventTargetRef::read(loader, wire)?;
        Ok(Self::new(loader.vm(), &target.0))
    }
}

/// The window, as the number of its realm.
impl SnapshotField for CppWindow {
    fn wire() -> Wire {
        CppEnvironmentSettingsObject::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.relevant_settings_object().write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let realm = CppEnvironmentSettingsObject::read(loader, wire)?.realm();
        window_from_global_object(realm.global_object())
            .ok_or_else(|| Refusal::damaged("a realm is not that of a window"))
    }
}

/// Bytes that are no list of numbers to a reader.
#[derive(Clone)]
pub(crate) struct SavedBytes(pub(crate) Vec<u8>);

impl SnapshotField for SavedBytes {
    fn wire() -> Wire {
        Wire::Bytes
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_bytes(&self.0);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(Self(loader.read_bytes()?.to_vec()))
    }
}

impl SnapshotField for UsvString {
    fn wire() -> Wire {
        Wire::Text
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_text(self.units());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(Self::from_utf16_string(&loader.read_text()?))
    }
}

/// A window as an event has it, by the object that script knows it by.
impl SnapshotField for CppInterface {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        if window_proxy_from_object(self.wrapper()).is_none() {
            writer.refuse("an object of an interface of C++ that is no window");
        }
        self.wrapper().write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let object = Gc::<Object>::read(loader, wire)?;
        window_proxy_from_object(object).ok_or_else(|| Refusal::damaged("an object in place of a window"))
    }
}

/// The frozen arrays that an attribute gives, https://webidl.spec.whatwg.org/#idl-frozen-array, one in each world whose
/// script asked for it. The realm of an array says which world that is.
impl SnapshotField for WorldArrays {
    fn wire() -> Wire {
        Vec::<Gc<Object>>::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.arrays_for_snapshot(writer.defer_gc()).write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let arrays = Vec::<Gc<Object>>::read(loader, wire)?;
        Ok(Self::of_snapshot(loader.vm(), loader.defer_gc(), arrays))
    }
}

/// As above, for an attribute that makes its array again when nothing holds it.
impl SnapshotField for WorldEntries<Object> {
    fn wire() -> Wire {
        Vec::<Gc<Object>>::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.live_entries_for_snapshot(writer.defer_gc()).write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let arrays = Vec::<Gc<Object>>::read(loader, wire)?;
        Ok(Self::of_snapshot(loader.vm(), loader.defer_gc(), arrays, |array| {
            array.shape().realm()
        }))
    }
}

/// An object of an interface by the object that script knows it by, for those that the window has one of. They have no
/// record of their own, but the object says by which attribute they are found.
pub(crate) struct ObjectOfWindow<T: Interface>(pub(crate) Ref<T>);

impl<T: Interface> SnapshotField for ObjectOfWindow<T> {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        with_call_context(writer.vm(), writer.realm(), |cx| wrap(cx, self.0)).write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let object = Gc::<Object>::read(loader, wire)?;
        let object = implementation_if_wrapper(object).map(Self);
        object.ok_or_else(|| Refusal::damaged("an object of another interface"))
    }
}
