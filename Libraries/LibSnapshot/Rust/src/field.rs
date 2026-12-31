/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! How each type of field of a cell is written and read.

use core::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use ak::{Utf16FlyString, Utf16String};

use crate::bits::Bit;
use crate::kind::Refusal;
use crate::loader::Loader;
use crate::wire::{Field, Wire};
use crate::writer::Writer;

/// What a field says that a page snapshot does with it, see the derives of Snapshot and SnapshotInParts.
#[derive(Clone, Copy)]
pub enum FieldAnswer {
    /// The name that the field has in a file, and the answers of the type that is written.
    Written(&'static str, fn() -> Answers),
    MadeAgain(&'static str),
    Quiet(&'static str),
    InPart(&'static str),
    Refused(&'static str),
    Lost(&'static str),
    Unanswered(&'static str),
    /// Each flag of the word has an answer of its own.
    Flags(&'static [Bit]),
    /// Each flag of the one of these words that the class of the object has.
    FlagsByClass(&'static [(&'static str, &'static [Bit])]),
    /// Each field of the type of the field has.
    InParts(fn() -> Answers),
}

/// The answers of the fields of a type, by the names that the fields have in the type.
pub type Answers = &'static [(&'static str, FieldAnswer)];

/// A part of the state of a cell. `wire()` names its form in the file, which the file repeats, so that another build can
/// tell whether it reads the same thing.
#[diagnostic::on_unimplemented(
    message = "a page snapshot cannot write a `{Self}`",
    label = "this field holds one",
    note = "derive Snapshot for the type, or say #[snapshot(made_again = \"...\")] if loading makes the field again"
)]
pub trait SnapshotField: Sized {
    /// Those of the fields, if the type is a record, or those of what it holds.
    const ANSWERS: Answers = &[];

    fn wire() -> Wire;
    fn write(&self, writer: &mut Writer<'_>);
    /// `wire` is the type that the file gives the field, which plan_for() compared with this one.
    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal>;
}

/// What the fields of a type that derives Snapshot are written as, for the lint flags_in_no_record.
#[cfg(ladybird_gc_lints)]
pub trait WrittenTypes {}

/// A type that goes into a record in the place of a field, for state that the field keeps in a form of its own, as the
/// entries of a hash table.
pub trait StandsFor<F>: SnapshotField {
    fn of(field: &F, writer: &Writer<'_>) -> Self;
    fn into_field(self, loader: &mut Loader<'_>) -> Result<F, Refusal>;
}

/// State that a page at rest does not have, for fields that are `quiet`.
pub trait AtRest {
    fn is_at_rest(&self) -> bool;
}

/// A type that no record has as a whole. Its derive asks each field what becomes of it.
pub trait SnapshotInParts {
    const ANSWERS: Answers;

    /// Adds the names of what refuses a page, because a field is not as it is in a page at rest.
    fn name_what_is_not_at_rest(&self, names: &mut Vec<&'static str>);
}

impl<T: SnapshotInParts> SnapshotInParts for OnceCell<Box<T>> {
    const ANSWERS: Answers = T::ANSWERS;

    fn name_what_is_not_at_rest(&self, names: &mut Vec<&'static str>) {
        if let Some(value) = self.get() {
            value.name_what_is_not_at_rest(names);
        }
    }
}

macro_rules! integer_fields {
    ($($type:ty => $wire:ident $write:ident $read:ident $wide:ty),* $(,)?) => {
        $(
            impl SnapshotField for $type {
                fn wire() -> Wire {
                    Wire::$wire
                }

                fn write(&self, writer: &mut Writer<'_>) {
                    writer.$write(*self as $wide);
                }

                fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
                    Self::try_from(loader.input.$read()?).map_err(|_| Refusal::damaged("a number is too large"))
                }
            }

            impl AtRest for $type {
                fn is_at_rest(&self) -> bool {
                    *self == 0
                }
            }
        )*
    };
}

integer_fields! {
    u8 => Unsigned write_unsigned unsigned u64,
    u16 => Unsigned write_unsigned unsigned u64,
    u32 => Unsigned write_unsigned unsigned u64,
    u64 => Unsigned write_unsigned unsigned u64,
    usize => Unsigned write_unsigned unsigned u64,
    i16 => Signed write_signed signed i64,
    i32 => Signed write_signed signed i64,
    i64 => Signed write_signed signed i64,
}

impl SnapshotField for f64 {
    fn wire() -> Wire {
        Wire::Double
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_double(*self);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.input.double()
    }
}

impl SnapshotField for f32 {
    fn wire() -> Wire {
        Wire::Double
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_double(f64::from(*self));
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(loader.read_double()? as f32)
    }
}

impl SnapshotField for bool {
    fn wire() -> Wire {
        Wire::Boolean
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_boolean(*self);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.read_boolean()
    }
}

impl AtRest for bool {
    fn is_at_rest(&self) -> bool {
        !self
    }
}

impl SnapshotField for Utf16String {
    fn wire() -> Wire {
        Wire::Text
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_text(self.as_units());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.input.text()
    }
}

impl SnapshotField for Utf16FlyString {
    fn wire() -> Wire {
        Wire::Text
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_text(self.as_units());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(Self::from_utf16_string(&loader.input.text()?))
    }
}

/// Bytes that are no list of numbers to a reader.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedBytes(pub Vec<u8>);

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

impl<T: SnapshotField> SnapshotField for Option<T> {
    const ANSWERS: Answers = T::ANSWERS;

    fn wire() -> Wire {
        Wire::Optional(Box::new(T::wire()))
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_boolean(self.is_some());
        if let Some(value) = self {
            value.write(writer);
        }
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let wire = wire.element()?;
        loader.read_boolean()?.then(|| T::read(loader, wire)).transpose()
    }
}

impl<K, V> AtRest for HashMap<K, V> {
    fn is_at_rest(&self) -> bool {
        self.is_empty()
    }
}

impl<T: AtRest> AtRest for Rc<T> {
    fn is_at_rest(&self) -> bool {
        (**self).is_at_rest()
    }
}

impl<T> AtRest for *const T {
    fn is_at_rest(&self) -> bool {
        self.is_null()
    }
}

impl<T> AtRest for Option<T> {
    fn is_at_rest(&self) -> bool {
        self.is_none()
    }
}

macro_rules! list_fields {
    ($($list:ident),*) => {
        $(
            impl<T: SnapshotField> SnapshotField for $list<T> {
                const ANSWERS: Answers = T::ANSWERS;

                fn wire() -> Wire {
                    Wire::List(Box::new(T::wire()))
                }

                fn write(&self, writer: &mut Writer<'_>) {
                    writer.write_unsigned(self.len() as u64);
                    for element in self {
                        element.write(writer);
                    }
                }

                fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
                    let wire = wire.element()?;
                    (0..loader.input.count()?).map(|_| T::read(loader, wire)).collect()
                }
            }

            impl<T> AtRest for $list<T> {
                fn is_at_rest(&self) -> bool {
                    self.is_empty()
                }
            }
        )*
    };
}

list_fields!(Vec, VecDeque);

impl<T: SnapshotField> SnapshotField for Box<[T]> {
    const ANSWERS: Answers = T::ANSWERS;

    fn wire() -> Wire {
        Vec::<T>::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_unsigned(self.len() as u64);
        self.iter().for_each(|element| element.write(writer));
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        Vec::read(loader, wire).map(Vec::into_boxed_slice)
    }
}

/// Fields that hold a value of another type and add nothing that a file has.
macro_rules! holders {
    ($($holder:ident<$type:ident $(: $bound:ident)?>: $get:expr, $make:expr;)*) => {
        $(
            impl<$type: SnapshotField $(+ $bound)?> SnapshotField for $holder<$type> {
                const ANSWERS: Answers = $type::ANSWERS;

                fn wire() -> Wire {
                    $type::wire()
                }

                fn write(&self, writer: &mut Writer<'_>) {
                    let get: fn(&Self, &mut dyn FnMut(&$type)) = $get;
                    get(self, &mut |value| value.write(writer));
                }

                fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
                    $type::read(loader, wire).map($make)
                }
            }

            impl<$type: AtRest $(+ $bound)?> AtRest for $holder<$type> {
                fn is_at_rest(&self) -> bool {
                    let get: fn(&Self, &mut dyn FnMut(&$type)) = $get;
                    let mut is_at_rest = false;
                    get(self, &mut |value| is_at_rest = value.is_at_rest());
                    is_at_rest
                }
            }
        )*
    };
}

holders! {
    Cell<T: Copy>: |cell, with| with(&cell.get()), Self::new;
    RefCell<T>: |cell, with| with(&cell.borrow()), Self::new;
    Box<T>: |boxed, with| with(boxed), Self::new;
}

impl<T: SnapshotField> SnapshotField for OnceCell<T> {
    const ANSWERS: Answers = T::ANSWERS;

    fn wire() -> Wire {
        Wire::Optional(Box::new(T::wire()))
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_boolean(self.get().is_some());
        if let Some(value) = self.get() {
            value.write(writer);
        }
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        Ok(Option::<T>::read(loader, wire)?.map(Self::from).unwrap_or_default())
    }
}

impl<A: SnapshotField, B: SnapshotField> SnapshotField for (A, B) {
    const ANSWERS: Answers = &[
        ("0", FieldAnswer::Written("0", || A::ANSWERS)),
        ("1", FieldAnswer::Written("1", || B::ANSWERS)),
    ];

    fn wire() -> Wire {
        Wire::Record(vec![Field::new("0", A::wire()), Field::new("1", B::wire())])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        self.0.write(writer);
        self.1.write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let [first, second] = wire.fields()? else {
            return Err(Refusal::damaged("a pair does not have two parts"));
        };
        Ok((A::read(loader, &first.wire)?, B::read(loader, &second.wire)?))
    }
}
impl SnapshotField for () {
    fn wire() -> Wire {
        Wire::Record(Vec::new())
    }

    fn write(&self, _: &mut Writer<'_>) {}

    fn read(_: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(())
    }
}

/// What becomes of a field that a writer takes no value of. These stand for `_` in the pattern that takes a type apart, and
/// say the same as the answers of `SnapshotInParts`. check_state_bits.py lets no writer have a field with `_`.
#[macro_export]
macro_rules! made_again {
    ($why:literal) => {
        _
    };
}

/// For a field that is written by its value or by another function, as `"Record: field"`.
#[macro_export]
macro_rules! in_part {
    ($field:literal) => {
        _
    };
}

/// For a field that something else refuses the page with, by the text of the refusal.
#[macro_export]
macro_rules! refused {
    ($refusal:literal) => {
        _
    };
}

/// For what a loaded page goes on without.
#[macro_export]
macro_rules! lost {
    ($what:literal) => {
        _
    };
}
