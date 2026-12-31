/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! How each type of field of a cell is written and read.

use libgc_api::Trace;
use libsnapshot_rust::field::AtRest;
use libsnapshot_rust::{Snapshot, SnapshotInParts};

use super::Wire;
use super::{Answers, SnapshotField};
use super::{Loader, Refusal, Writer};
use crate::gc::class::{Extends, GcCell};
use crate::gc::embedder_cell::{EmbedderCell, EmbedderValue};
use crate::gc::gc_ref_cell::GcRefCell;
use crate::gc::weak::GcWeak;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::member::{Member, NullableMember, RecordedCell};
use crate::layout::object::ViewWindow;
use crate::layout::value::Value;
use crate::layout_forward::ForeignCellSlot;
use crate::regexp_flags::{REGEXP_FLAGS_WITH_CHARACTERS, RegExpFlags, flag_for_code_unit};
use crate::runtime::byte_length::ByteLength;
use crate::runtime::object::PropertyKind;
use crate::runtime::property_key::PropertyKey;
use crate::snapshot::{Field, JsLoader, JsWriter};

impl SnapshotField for Value {
    fn wire() -> Wire {
        Wire::Value
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_value(*self);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.read_value()
    }
}

impl SnapshotField for PropertyKey {
    fn wire() -> Wire {
        Wire::PropertyKey
    }

    fn write(&self, writer: &mut Writer<'_>) {
        if self.is_private() {
            return writer.refuse("a private name as a public property key");
        }
        writer.write_property_key(self);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.read_property_key()
    }
}

impl<T: GcCell + Extends<CellHeader>> SnapshotField for Gc<T> {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_cell((*self).upcast());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.read_gc::<T>()
    }
}

impl<T: GcCell + Extends<CellHeader>> SnapshotField for GcWeak<T> {
    fn wire() -> Wire {
        Wire::WeakReference
    }
    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_weak_reference(self.get().map(|cell| cell.as_non_null().cast()));
    }
    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let Some((cell, _)) = loader.read_weak_reference()? else {
            return Ok(Self::null());
        };
        let cell = super::kinds::header(cell);
        super::loader::check_class_of(cell)?;
        let target = cell
            .downcast::<T>()
            .ok_or_else(|| Refusal::damaged("a weak reference has the wrong type"))?;
        Ok(Self::new(loader.vm().heap(), target))
    }
}

/// A weak reference to something that nobody would miss if only the engine still knows of it.
#[derive(Trace)]
pub struct WeakToWhatOthersReferTo<T>(pub GcWeak<T>);

impl<T: GcCell + Extends<CellHeader>> SnapshotField for WeakToWhatOthersReferTo<T> {
    fn wire() -> Wire {
        Wire::WeakReference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_weak_reference_to_what_others_refer_to(self.0.get().map(|cell| cell.as_non_null().cast()));
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        GcWeak::read(loader, wire).map(Self)
    }
}

impl<T: GcCell> SnapshotField for Member<T> {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.get().write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        Ok(Member::new(Gc::read(loader, wire)?))
    }
}

impl<T: GcCell> SnapshotField for NullableMember<T> {
    fn wire() -> Wire {
        Wire::optional(Wire::Reference)
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.get().write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        Ok(NullableMember::new(Option::read(loader, wire)?))
    }
}

impl<T: SnapshotField + Copy> SnapshotField for RecordedCell<T> {
    fn wire() -> Wire {
        T::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.get().write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        Ok(RecordedCell::new(T::read(loader, wire)?))
    }
}

impl<T: SnapshotField> SnapshotField for GcRefCell<T> {
    fn wire() -> Wire {
        T::wire()
    }
    fn write(&self, writer: &mut Writer<'_>) {
        self.borrow().write(writer);
    }
    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        Ok(Self::new(T::read(loader, wire)?))
    }
}

/// [[OriginalFlags]], which is a string.
impl SnapshotField for RegExpFlags {
    fn wire() -> Wire {
        Wire::Bytes
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let flags: Vec<u8> = REGEXP_FLAGS_WITH_CHARACTERS
            .iter()
            .filter(|(flag, _)| self.has(*flag))
            .map(|&(_, character)| character)
            .collect();
        writer.write_bytes(&flags);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let mut flags = RegExpFlags::default();
        for &character in loader.read_bytes()? {
            let flag = flag_for_code_unit(character.into())
                .ok_or_else(|| Refusal::new("this build does not know a flag of a regular expression"))?;
            flags.insert(flag);
        }
        Ok(flags)
    }
}

/// The [[HostDefined]] of a JobCallback Record.
impl SnapshotField for ForeignCellSlot {
    fn wire() -> Wire {
        Wire::optional(Wire::Reference)
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_optional_reference(super::code::cell_kept_for_embedder(self.get()));
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let slot = ForeignCellSlot::empty();
        // SAFETY: The loader has only live cells.
        unsafe { slot.set(loader.read_host_defined(|kinds| kinds.job_callback)?) };
        Refusal::damaged_unless(
            slot.get().is_some() || super::kinds::embedder().is_none(),
            "a JobCallback without what the host needs to call it",
        )?;
        Ok(slot)
    }
}

/// The length of a view, or that it follows its buffer.
impl SnapshotField for ByteLength {
    fn wire() -> Wire {
        Wire::Choice(vec![
            Field::new("auto", Wire::Record(vec![])),
            Field::new("detached", Wire::Record(vec![])),
            Field::new("length", Wire::Record(vec![Field::new("length", Wire::Unsigned)])),
        ])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        match self {
            Self::Auto => writer.write_unsigned(0),
            Self::Detached => writer.write_unsigned(1),
            Self::Length(length) => {
                writer.write_unsigned(2);
                length.write(writer);
            }
        }
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        Ok(match wire.choice(loader.read_index()?)? {
            ("auto", []) => Self::Auto,
            ("detached", []) => Self::Detached,
            ("length", [length]) => Self::Length(usize::read(loader, &length.wire)?),
            (name, _) => return Err(Refusal::unknown_choice("length of a view", name)),
        })
    }
}

impl SnapshotField for ViewWindow {
    fn wire() -> Wire {
        Wire::Record(vec![
            Field::new("[[ByteLength]] or [[ArrayLength]]", ByteLength::wire()),
            Field::new("[[ByteOffset]]", Wire::Unsigned),
        ])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.length().write(writer);
        self.byte_offset.write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let wires = wire.fields()?;
        let length = ByteLength::read(loader, &wires[0].wire)?;
        Ok(ViewWindow::new(length, usize::read(loader, &wires[1].wire)?))
    }
}

impl<T: AtRest + Copy> AtRest for RecordedCell<T> {
    fn is_at_rest(&self) -> bool {
        self.get().is_at_rest()
    }
}

impl<T: AtRest> AtRest for GcRefCell<T> {
    fn is_at_rest(&self) -> bool {
        self.borrow().is_at_rest()
    }
}

impl<T: EmbedderValue + SnapshotInParts> SnapshotInParts for RecordedCell<Option<Gc<EmbedderCell<T>>>> {
    const ANSWERS: Answers = T::ANSWERS;

    fn name_what_is_not_at_rest(&self, names: &mut Vec<&'static str>) {
        if let Some(cell) = self.get() {
            cell.name_what_is_not_at_rest(names);
        }
    }
}

impl libsnapshot_rust::StandsFor<RecordedCell<Value>> for Option<Value> {
    fn of(field: &RecordedCell<Value>, _: &Writer<'_>) -> Self {
        let value = field.get();
        (!value.is_empty()).then_some(value)
    }

    fn into_field(self, _: &mut Loader<'_>) -> Result<RecordedCell<Value>, Refusal> {
        Ok(RecordedCell::new(self.unwrap_or(Value::EMPTY)))
    }
}

/// [[ArrayLikeIterationKind]], [[MapIterationKind]] or [[SetIterationKind]]
#[derive(Snapshot)]
pub enum IterationKind {
    Key,
    Value,
    KeyAndValue,
}

impl libsnapshot_rust::StandsFor<PropertyKind> for IterationKind {
    fn of(field: &PropertyKind, _: &Writer<'_>) -> Self {
        match field {
            PropertyKind::Key => Self::Key,
            PropertyKind::Value => Self::Value,
            PropertyKind::KeyAndValue => Self::KeyAndValue,
        }
    }

    fn into_field(self, _: &mut Loader<'_>) -> Result<PropertyKind, Refusal> {
        Ok(match self {
            Self::Key => PropertyKind::Key,
            Self::Value => PropertyKind::Value,
            Self::KeyAndValue => PropertyKind::KeyAndValue,
        })
    }
}

impl SnapshotField for crate::runtime::object::PrivateElement {
    fn wire() -> Wire {
        Wire::Record(vec![
            Field::new("[[Key]]", crate::runtime::private_environment::PrivateName::wire()),
            Field::new("[[Kind]]", crate::runtime::object::PrivateElementKind::wire()),
            Field::new("[[Value]]", Wire::PropertyValue),
        ])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.key.write(writer);
        self.kind.write(writer);
        writer.write_value_as(self.value, super::ValueType::Property);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        use crate::runtime::object::PrivateElementKind;
        let fields = wire.fields()?;
        let key = SnapshotField::read(loader, &fields[0].wire)?;
        let kind = PrivateElementKind::read(loader, &fields[1].wire)?;
        let value = loader.read_value_as(super::ValueType::Property)?;
        if kind == PrivateElementKind::Field
            || value.is_empty()
            || value.is_accessor() != (kind == PrivateElementKind::Accessor)
        {
            return Err(Refusal::damaged("a private method has the wrong kind of value"));
        }
        Ok(Self { key, kind, value })
    }
}
