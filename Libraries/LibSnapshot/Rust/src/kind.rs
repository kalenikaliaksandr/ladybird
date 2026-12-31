/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::ffi::c_void;
use core::fmt::{self, Display, Formatter};
use core::ptr::NonNull;

use crate::field::Answers;
use crate::loader::Loader;
use crate::wire::{Field, Wire};
use crate::writer::Writer;

/// A cell of the heap, of any type.
pub type AnyCell = NonNull<c_void>;

/// Why there is no snapshot of a page, or why this build does not load one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// What is in the way, by name.
    pub what: String,
    /// Where: how the page leads to the first such cell, or which field of which kind it is.
    pub path: String,
    /// How often it is in the way.
    pub times: u32,
}

impl Refusal {
    pub fn new(what: impl Into<String>) -> Self {
        Self::at(what, "")
    }

    pub fn at(what: impl Into<String>, path: &str) -> Self {
        Self {
            what: what.into(),
            path: path.into(),
            times: 1,
        }
    }

    #[cold]
    pub fn damaged(what: &str) -> Self {
        Self::new(format!("the file is damaged: {what}"))
    }

    /// For what the readers of a record take for granted.
    pub fn damaged_unless(is_so: bool, what: &str) -> Result<(), Self> {
        if is_so { Ok(()) } else { Err(Self::damaged(what)) }
    }

    #[cold]
    pub fn unknown_choice(of: &str, name: &str) -> Self {
        Self::new(format!("this build has no {of} \"{name}\", or one with other fields"))
    }

    pub fn truncated() -> Self {
        Self::damaged("it ends too early")
    }
}

impl Display for Refusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.what)?;
        if self.times != 1 {
            write!(formatter, " ×{}", self.times)?;
        }
        if !self.path.is_empty() {
            write!(formatter, " (at {})", self.path)?;
        }
        Ok(())
    }
}

/// What becomes of the cells of a type in a snapshot.
#[derive(Clone, Copy)]
pub enum Rule {
    /// They have records.
    Written(&'static Kind),
    /// The cell that owns them has what they hold in its record.
    PartOf(&'static str),
    /// Loading makes them again, from what is named here.
    MadeAgain(&'static str),
    /// They are only there while something is under way, which the writer waits for.
    WaitedFor(&'static str),
    /// A page that has one is not written.
    Refused(&'static str),
}

/// A Rust type that holds state of the cells of a kind.
///
/// NB: Part::of() is the way to make one. State in C++ has one whose functions are written by hand.
#[derive(Clone, Copy)]
pub struct Part {
    pub answers: Answers,
    pub fields: fn(&mut Vec<Field>),
    pub count: usize,
    pub write: fn(AnyCell, &mut Writer<'_>),
    /// # Safety
    ///
    /// As for Snapshot::read_field().
    pub read_field: unsafe fn(AnyCell, usize, &mut Loader<'_>, &Wire) -> Result<(), Refusal>,
    /// # Safety
    ///
    /// As for Snapshot::set_initial().
    pub set_initial: unsafe fn(AnyCell, usize, &mut Loader<'_>),
}

/// One kind of cell in a file. The name and the names of the fields are the format: they outlive this build.
pub struct Kind {
    pub name: &'static str,
    /// Goes up when a field goes on to mean something else under its old name.
    pub meaning: u32,
    /// What make() reads, which Writer::write_head() wrote. See no_head() for a kind that makes its cells from nothing.
    pub head: fn() -> Wire,
    /// Fields that files of older builds may still have, and why nothing is lost without them.
    pub retired: &'static [(&'static str, &'static str)],
    pub parts: &'static [Part],
    /// Makes the next cell of the kind, whose address others can hold from then on.
    pub make: fn(&mut Loader<'_>) -> Result<AnyCell, Refusal>,
    /// Runs once every cell of the file has its state.
    pub after_load: fn(AnyCell, &mut Loader<'_>) -> Result<(), Refusal>,
}

/// For a kind whose cells are made from nothing but their type.
pub fn no_head() -> Wire {
    Wire::NOTHING
}

/// The state of a type, which `#[derive(Snapshot)]` implements from the names it gives the fields.
///
/// # Safety
///
/// initialize() and read_field() or set_initial() for all fields together have to give every field a value.
#[diagnostic::on_unimplemented(
    message = "nothing says what a page snapshot does with a `{Self}`",
    label = "a page can hold one of these",
    note = "derive Snapshot and say of each field what it is, or give the type an answer such as \
            #[snapshot(refused = \"NotWrittenYet\")]"
)]
pub unsafe trait Snapshot: Sized {
    const KIND: &'static str;
    const MEANING: u32 = 1;
    const RETIRED: &'static [(&'static str, &'static str)] = &[];
    const FIELD_COUNT: usize = 0;
    /// Those of its own fields, without the ones of the type that it extends.
    const ANSWERS: Answers = &[];
    /// The answer for a type that has no records.
    const WITHOUT_RECORDS: Option<Rule> = None;

    fn fields(_fields: &mut Vec<Field>) {}

    fn write_state(&self, _writer: &mut Writer<'_>) {}

    /// Gives a new cell what it has before any other cell of the file has its state. `class` is what the crate that
    /// defines the cell knows its type by.
    ///
    /// # Safety
    ///
    /// `this` must point to storage of the type, zeroed, that nothing else reads before every field has a value.
    unsafe fn initialize(_this: *mut Self, _class: *const c_void, _loader: &mut Loader<'_>) {}

    /// Reads the field at `index`, which the file has as `wire`.
    ///
    /// # Safety
    ///
    /// `this` must point to a value whose other fields nothing reads meanwhile, and what the field holds owns nothing.
    unsafe fn read_field(
        _this: *mut Self,
        _index: usize,
        _loader: &mut Loader<'_>,
        _wire: &Wire,
    ) -> Result<(), Refusal> {
        Ok(())
    }

    /// Gives the field at `index`, which the file does not have, what it starts out with.
    ///
    /// # Safety
    ///
    /// As for read_field().
    unsafe fn set_initial(_this: *mut Self, _index: usize) {}

    fn after_load(&self, _loader: &mut Loader<'_>) -> Result<(), Refusal> {
        Ok(())
    }
}

/// Where the state of type T is, for the cells of a kind.
pub trait PlaceOf<T> {
    /// The address of the T, which is there as long as the cell is, or None if the cell has none so far.
    fn place(cell: AnyCell) -> Option<*mut T>;

    /// The address of the T, which the cell gets if it has none.
    fn ensure(cell: AnyCell, _loader: &mut Loader<'_>) -> *mut T {
        Self::place(cell).expect("the cell always has the part")
    }
}

impl Part {
    pub const fn of<T: Snapshot, P: PlaceOf<T>>() -> Self {
        Self {
            answers: T::ANSWERS,
            fields: T::fields,
            count: T::FIELD_COUNT,
            write: |cell, writer| {
                let place = P::place(cell).expect("the cell always has the part");
                // SAFETY: The place is that of a live T.
                unsafe { &*place }.write_state(writer);
            },
            read_field: |cell, index, loader, wire| {
                let place = P::ensure(cell, loader);
                // SAFETY: Guaranteed by the caller.
                unsafe { T::read_field(place, index, loader, wire) }
            },
            set_initial: |cell, index, loader| {
                let place = P::ensure(cell, loader);
                // SAFETY: Guaranteed by the caller.
                unsafe { T::set_initial(place, index) };
            },
        }
    }

    /// A part that many cells have none of, which is as good as one that nothing changed.
    pub const fn of_optional<T: Snapshot + Default, P: PlaceOf<T>>() -> Self {
        Self {
            write: |cell, writer| match P::place(cell) {
                // SAFETY: The place is that of a live T.
                Some(place) => unsafe { &*place }.write_state(writer),
                None => T::default().write_state(writer),
            },
            ..Self::of::<T, P>()
        }
    }

    /// For the kinds that are records about cells which something else makes, as those of elements, of which the file
    /// has the names and the tree in one place: which cell the record is about.
    /// The head of such a kind is `|| Wire::Reference`.
    pub const ABOUT: Self = Self {
        answers: &[],
        fields: |_| {},
        count: 0,
        write: |cell, writer| writer.write_head(|writer| writer.write_reference(cell)),
        read_field: |_, _, _, _| Ok(()),
        set_initial: |_, _, _| {},
    };
}

impl PartialEq for Kind {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self, other)
    }
}
impl Eq for Kind {}
impl core::hash::Hash for Kind {
    #[inline]
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        core::ptr::from_ref(self).hash(state);
    }
}

impl Kind {
    pub fn fields(&self) -> Vec<Field> {
        let mut fields = Vec::new();
        for part in self.parts {
            (part.fields)(&mut fields);
        }
        fields
    }

    pub fn write(&self, cell: AnyCell, writer: &mut Writer<'_>) {
        for part in self.parts {
            (part.write)(cell, writer);
        }
    }

    pub(crate) fn part_with_field(&self, mut index: usize) -> (&Part, usize) {
        for part in self.parts {
            if index < part.count {
                return (part, index);
            }
            index -= part.count;
        }
        unreachable!("the kind has the field")
    }

    /// # Safety
    ///
    /// As for Snapshot::read_field(). The cell must be one that make() made.
    pub unsafe fn read_field(
        &self,
        cell: AnyCell,
        index: usize,
        loader: &mut Loader<'_>,
        wire: &Wire,
    ) -> Result<(), Refusal> {
        let (part, index) = self.part_with_field(index);
        // SAFETY: Guaranteed by the caller.
        unsafe { (part.read_field)(cell, index, loader, wire) }
    }

    /// # Safety
    ///
    /// As for read_field().
    pub unsafe fn set_initial(&self, cell: AnyCell, index: usize, loader: &mut Loader<'_>) {
        let (part, index) = self.part_with_field(index);
        // SAFETY: Guaranteed by the caller.
        unsafe { (part.set_initial)(cell, index, loader) }
    }
}

/// The form in which Meta/page-snapshot-kinds.txt has every kind.
impl Display for Kind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.name)?;
        if self.meaning != 1 {
            write!(formatter, ", meaning {}", self.meaning)?;
        }
        formatter.write_str("\n")?;
        let head = (self.head)();
        if !head.is_nothing() {
            writeln!(formatter, "    made from: {head}")?;
        }
        for field in self.fields() {
            write!(formatter, "    {}: {}", field.name, field.wire)?;
            match field.absent_before {
                Some(why) => writeln!(formatter, "  # absent before: {why}")?,
                None => formatter.write_str("\n")?,
            }
        }
        for (name, why) in self.retired {
            writeln!(formatter, "    retired {name}  # {why}")?;
        }
        Ok(())
    }
}
