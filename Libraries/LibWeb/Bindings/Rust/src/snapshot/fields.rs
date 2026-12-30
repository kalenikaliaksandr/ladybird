/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! How the types of the bindings are written and read as parts of a record.

use core::ptr::NonNull;
use libgc_api::visitor::EdgeStores;
use libjs_rust::api::snapshot::header;
use libjs_rust::api::{CellHeader, Gc, Object, PromiseCapability, Trace, Visitor};
use libweb_rust::dom::node_ref::NodeRef;

use super::parts::EventTargetState;
use super::{
    Field, JsLoader, JsWriter, Loader, Refusal, SnapshotField, Stage, Wire, Writer, after_insertion, nodes, page_loader,
};
use crate::bindings::callback::{CallbackFunction, CallbackTypeData};
use crate::bindings::cpp_cell::CppCell;
use crate::bindings::environment_settings_object::{CppEnvironmentSettingsObject, settings_object_of_realm};
use crate::bindings::event_target::{CppEventTarget, WeakCppEventTarget};
use crate::bindings::global_object::{CppWindow, window_from_global_object};
use crate::bindings::world::on_main_thread;
use crate::bindings::world::{StoredPromise, StoredValue};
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

/// The event target that an object owns, by what script added to it. The object has to set itself as the owner of a loaded
/// one in its after_load().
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
                state.restore_to(loader, target.cell());
                Ok(())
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

/// A cell of C++ of a kind that snapshots have.
impl SnapshotField for CppCell {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        // SAFETY: A CppCell keeps its cell alive.
        writer.write_cell(unsafe { Gc::from_non_null(self.non_null().cast()) });
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let cell = loader.read_cell()?;
        // SAFETY: The cell is live.
        Ok(unsafe { Self::from_raw(cell.as_ptr().cast()) })
    }
}

/// An event target that a record refers to: a node, the window, or one that an object owns.
pub(crate) struct SavedEventTargetRef(pub(crate) CppEventTarget);

impl SnapshotField for SavedEventTargetRef {
    fn wire() -> Wire {
        Wire::optional(Wire::Reference)
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let target = self.0.cell();
        // SAFETY: The target is a live cell.
        let cell: Gc<CellHeader> = unsafe { Gc::from_non_null(NonNull::from(target).cast()) };
        let window = window_from_global_object(writer.realm().global_object()).expect("the page has a window");
        // NB: None is the window.
        if core::ptr::eq(window.event_target_cell(), target) {
            return writer.write_optional_reference(None);
        }
        if nodes::as_node(cell).is_some() {
            return writer.write_optional_reference(Some(cell));
        }
        match dom_snapshot::owner_of_event_target(on_main_thread(writer.vm()), target) {
            // SAFETY: An event target keeps its owner alive.
            Some(owner) => writer.write_optional_reference(Some(unsafe { Gc::from_non_null(owner.cast()) })),
            None => writer.refuse("an event target of C++ that is no node"),
        }
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let Some(cell) = loader.read_optional_reference()? else {
            let window = window_from_global_object(loader.realm().global_object()).expect("the page has a window");
            return Ok(Self(window.as_event_target()));
        };
        if nodes::as_node(cell).is_some() {
            // SAFETY: A node is an event target.
            return Ok(Self(unsafe { CppEventTarget::from_raw(cell.as_ptr().cast()) }));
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
