/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Makes the cells of a file, and then gives them their state.
//!
//! What this build could disagree about with the one that wrote the file is compared first. Then every cell is made, so
//! that each has an address before the first reference to it is read, and only then the records are read. No script
//! runs, and nothing collects garbage until all of it is done.

use ak::Utf16String;
use core::ffi::c_void;
use std::rc::Rc;

use libgc_api::DefersCollections;

use crate::context::Kept;
use crate::kind::{AnyCell, Kind, Refusal};
use crate::numbers::Reference;
use crate::stream::ByteReader;
use crate::wire::{Plan, Skip, Table, Wire, plan_for, plan_for_wire, read_fields, skip};
use crate::writer::{MAGIC, MOST_REFUSALS};

/// Objects without any state have records without bytes. A damaged file must not get memory for any number of them.
const MOST_CELLS_WITHOUT_BYTES: usize = 1 << 16;

struct Section<'a> {
    kind: &'static Kind,
    /// How this build reads the heads.
    head: Rc<Wire>,
    plan: Plan,
    count: usize,
    /// Where the cells of each context end, and the number of the context, see Cells::context_of().
    contexts: Vec<(usize, u32)>,
    heads: ByteReader<'a>,
    records: ByteReader<'a>,
    cells: Vec<AnyCell>,
}

/// NB: Nothing is collected while a loader lives, so what it is lent to may hold cells in any way.
pub struct Loader<'a> {
    _deferral: &'a dyn DefersCollections,
    /// Tables owned by the crate that knows the cells.
    pub context: Kept<'a>,
    index_of_record: usize,
    cell_of_record: Option<AnyCell>,
    context_of_record: u32,
    /// Makes the context with the number the one of the cell that is made or read next.
    pub enter_context: fn(&mut Loader<'a>, u32) -> Result<(), Refusal>,
    /// The VM that the cells are made in, for the crates that know its type.
    pub vm: *const c_void,
    pub input: ByteReader<'a>,
    sections: Vec<Section<'a>>,
    short_references: Vec<Option<usize>>,
    weak_targets: Vec<Option<Reference>>,
    /// What the file has besides records, until take_table().
    tables: Vec<Table<'a>>,
    head: Rc<Wire>,
    /// Whether refuse_unreadable() found nothing.
    is_readable: bool,
    /// Goes past a value of one of the types that only the crate of the language knows.
    pub skip_language_type: fn(&Loader<'a>, &mut ByteReader<'a>, &Wire) -> Result<(), Refusal>,
}

// SAFETY: A loader cannot outlive the deferral that it is made with.
unsafe impl DefersCollections for Loader<'_> {}

/// The name of a table of this build, and the type of its entries.
pub type OwnTable = (&'static str, fn() -> Wire);

impl<'a> Loader<'a> {
    /// Compares the kinds of a file with those of this build, and makes nothing. `find_kind` knows every kind by its name.
    pub fn new(
        deferral: &'a dyn DefersCollections,
        vm: *const c_void,
        file: &'a [u8],
        find_kind: &dyn Fn(&str) -> Option<&'static Kind>,
    ) -> Result<Self, Vec<Refusal>> {
        let mut input = ByteReader::new(file);
        if input.raw(MAGIC.len()).ok() != Some(&MAGIC[..]) {
            return Err(vec![Refusal::new("this is not a page of this format")]);
        }
        let loader = Self::from_input(deferral, vm, input, find_kind, &[])?;
        if !loader.input.is_at_end() {
            return Err(vec![Refusal::damaged("it has more bytes than a page")]);
        }
        Ok(loader)
    }

    pub fn from_input(
        deferral: &'a dyn DefersCollections,
        vm: *const c_void,
        input: ByteReader<'a>,
        find_kind: &dyn Fn(&str) -> Option<&'static Kind>,
        own_tables: &[OwnTable],
    ) -> Result<Self, Vec<Refusal>> {
        let mut refusals = Vec::new();
        match Self::compare(deferral, vm, input, find_kind, own_tables, &mut refusals) {
            Ok(loader) if refusals.is_empty() => Ok(loader),
            Err(error) if refusals.len() < MOST_REFUSALS => {
                refusals.push(error);
                Err(refusals)
            }
            _ => Err(refusals),
        }
    }

    fn compare(
        deferral: &'a dyn DefersCollections,
        vm: *const c_void,
        mut input: ByteReader<'a>,
        find_kind: &dyn Fn(&str) -> Option<&'static Kind>,
        own_tables: &[OwnTable],
        refusals: &mut Vec<Refusal>,
    ) -> Result<Self, Refusal> {
        let mut sections: Vec<Section<'a>> = Vec::new();
        let section_count = input.count()?;
        if section_count > usize::from(u16::MAX) + 1 {
            return Err(Refusal::damaged("too many kinds"));
        }
        for _ in 0..section_count {
            if refusals.len() == MOST_REFUSALS {
                return Err(Refusal::damaged("too many differences"));
            }
            let name = input.name()?;
            let meaning = input.index()?;
            let head = Wire::read(&mut input, 0)?;
            let fields = read_fields(&mut input, 0)?;
            let count = input.index()? as usize;
            let mut contexts = Vec::new();
            let mut end = 0;
            for _ in 0..input.count()? {
                let (length, context) = (input.index()? as usize, input.index()?);
                if length == 0 || length > count - end {
                    return Err(Refusal::damaged("a kind has cells of more contexts than it has cells"));
                }
                end += length;
                contexts.push((end, context));
            }
            if end != count {
                return Err(Refusal::damaged("a cell has no context"));
            }
            let heads = ByteReader::new(input.length_and_bytes()?);
            let records = ByteReader::new(input.length_and_bytes()?);
            if count > (heads.remaining() + records.remaining()).max(MOST_CELLS_WITHOUT_BYTES) {
                return Err(Refusal::damaged("a kind has more cells than bytes"));
            }
            let Some(kind) = find_kind(name) else {
                refusals.push(Refusal::at("this build does not have the kind", name));
                continue;
            };
            if sections.iter().any(|section| core::ptr::eq(section.kind, kind)) {
                return Err(Refusal::damaged("it has a kind twice"));
            }
            match plan_for(kind, meaning, &head, &fields) {
                Ok(plan) => sections.push(Section {
                    kind,
                    head: Rc::new(plan.head.clone()),
                    plan,
                    count,
                    contexts,
                    heads,
                    records,
                    cells: Vec::new(),
                }),
                Err(differences) => refusals.extend(differences.into_iter().take(MOST_REFUSALS - refusals.len())),
            }
        }
        let mut weak_targets = Vec::new();
        for _ in 0..input.count()? {
            weak_targets.push(match input.index()?.checked_sub(1) {
                None => None,
                Some(kind) => Some(Reference {
                    kind: u16::try_from(kind).map_err(|_| Refusal::damaged("a kind is out of bounds"))?,
                    index: input.index()?,
                }),
            });
        }
        let mut tables = Vec::new();
        for _ in 0..input.count()? {
            let mut table = Table::read(&mut input)?;
            let own = own_tables.iter().find(|(name, _)| *name == table.name);
            let plan = own.map(|(name, wire)| (plan_for_wire(name, &table.wire, &wire()), wire));
            match plan {
                Some((Ok(plan), _)) => table.wire = plan,
                // NB: What the entries would be does not matter if there are none.
                Some((Err(_), wire)) if table.count == 0 => table.wire = wire(),
                Some((Err(differences), _)) => refusals.extend(differences),
                None if table.count == 0 => {}
                None => refusals.push(Refusal::at("this build does not have the table", table.name)),
            }
            if tables.iter().any(|other: &Table<'_>| other.name == table.name) {
                return Err(Refusal::damaged("it has a table twice"));
            }
            tables.push(table);
        }
        for (name, _) in own_tables {
            if !tables.iter().any(|table| table.name == *name) {
                refusals.push(Refusal::at("the file does not have the table", name));
            }
        }
        Ok(Self {
            _deferral: deferral,
            context: Kept::nothing(deferral),
            index_of_record: 0,
            cell_of_record: None,
            context_of_record: 0,
            enter_context: |_, _| Ok(()),
            vm,
            input,
            sections,
            short_references: Vec::new(),
            weak_targets,
            tables,
            head: Rc::new(Wire::NOTHING),
            is_readable: false,
            skip_language_type: |_, _, _| Err(Refusal::new("a field of this type cannot be retired")),
        })
    }

    // What fields are made of.

    #[inline]
    pub fn read_byte(&mut self) -> Result<u8, Refusal> {
        self.input.byte()
    }

    #[inline]
    pub fn read_unsigned(&mut self) -> Result<u64, Refusal> {
        self.input.unsigned()
    }

    #[inline]
    pub fn read_index(&mut self) -> Result<u32, Refusal> {
        self.input.index()
    }

    #[inline]
    pub fn read_count(&mut self) -> Result<usize, Refusal> {
        self.input.count()
    }

    #[inline]
    pub fn read_signed(&mut self) -> Result<i64, Refusal> {
        self.input.signed()
    }

    #[inline]
    pub fn read_double(&mut self) -> Result<f64, Refusal> {
        self.input.double()
    }

    pub fn read_text(&mut self) -> Result<Utf16String, Refusal> {
        self.input.text()
    }

    pub fn read_bytes(&mut self) -> Result<&'a [u8], Refusal> {
        self.input.length_and_bytes()
    }

    #[inline]
    pub fn read_boolean(&mut self) -> Result<bool, Refusal> {
        match self.input.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Refusal::damaged("a flag is neither true nor false")),
        }
    }

    /// A cell and its kind. It has an address and the type of its kind, and may have no state yet: a caller looks at its
    /// type and nothing else.
    #[inline]
    pub fn read_reference(&mut self) -> Result<(AnyCell, &'static Kind), Refusal> {
        let kind = self.input.index()?;
        let index = self.input.index()?;
        self.cell_at(kind as usize, index)
    }

    /// A cell that a field holds which can only say by name what it has room for.
    pub fn read_reference_to(&mut self, kind: &str) -> Result<AnyCell, Refusal> {
        let (cell, found) = self.read_reference()?;
        if found.name != kind {
            return Err(Refusal::damaged(&format!(
                "a field has a {} in place of a {kind}",
                found.name
            )));
        }
        Ok(cell)
    }

    pub fn read_weak_reference(&mut self) -> Result<Option<(AnyCell, &'static Kind)>, Refusal> {
        let index = self.input.index()?;
        let target = self
            .weak_targets
            .get(index as usize)
            .ok_or_else(|| Refusal::damaged("a weak reference is out of bounds"))?;
        target
            .map(|target| self.cell_at(usize::from(target.kind), target.index))
            .transpose()
    }

    #[inline]
    pub fn cell_at(&self, kind: usize, index: u32) -> Result<(AnyCell, &'static Kind), Refusal> {
        self.sections
            .get(kind)
            .and_then(|section| Some((*section.cells.get(index as usize)?, section.kind)))
            .ok_or_else(|| Refusal::damaged("a reference is out of bounds"))
    }

    /// Tables for frequently used reference kinds whose value tags already imply the kind.
    pub fn set_short_references(&mut self, kinds: &[&Kind]) {
        self.short_references = kinds.iter().map(|kind| self.section_number(kind)).collect();
    }

    #[inline]
    pub fn read_short_reference(&mut self, tag: usize) -> Result<AnyCell, Refusal> {
        let section = self
            .short_references
            .get(tag)
            .copied()
            .flatten()
            .ok_or_else(|| Refusal::damaged("a short reference names a missing kind"))?;
        let index = self.input.index()?;
        Ok(self.cell_at(section, index)?.0)
    }

    /// Goes past a field that this build no longer has.
    pub fn skip(&mut self, wire: &Wire) -> Result<(), Refusal> {
        let mut input = self.input;
        let mut with = Skip {
            language_type: &mut |input, wire| (self.skip_language_type)(self, input, wire),
            // NB: What a retired field has nobody reads.
            unreadable: &mut |_| {},
        };
        skip(&mut input, wire, &mut with)?;
        self.input = input;
        Ok(())
    }

    /// Goes through the file to see whether any record has something that this build does not read, so that the page is
    /// refused before the first of its cells is made, and so that no reader has to ask. Only a file of another build can
    /// have such a thing at all. Nothing is made or read before this ran.
    pub fn refuse_unreadable(
        &mut self,
        skip_language_type: &mut dyn FnMut(&mut ByteReader<'a>, &Wire) -> Result<(), Refusal>,
    ) -> Result<(), Vec<Refusal>> {
        let mut refusals: Vec<Refusal> = Vec::new();
        let mut go_through = |name: &str, count: usize, input: ByteReader<'a>, wires: &[&Wire]| {
            if !wires.iter().any(|wire| wire.has_unreadable()) {
                return Ok(());
            }
            let mut input = input;
            let mut with = Skip {
                language_type: &mut *skip_language_type,
                unreadable: &mut |why| {
                    if let Some(known) = refusals.iter_mut().find(|known| known.what == why) {
                        known.times += 1;
                    } else if refusals.len() < MOST_REFUSALS {
                        refusals.push(Refusal::at(why, name));
                    }
                },
            };
            (0..count).try_for_each(|_| wires.iter().try_for_each(|wire| skip(&mut input, wire, &mut with)))
        };
        let mut go_through_all = || {
            for section in &self.sections {
                let Section { kind, count, plan, .. } = section;
                let fields: Vec<_> = plan.fields.iter().map(|(_, wire)| wire).collect();
                go_through(kind.name, *count, section.heads, &[&section.head])?;
                go_through(kind.name, *count, section.records, &fields)?;
            }
            for table in &self.tables {
                go_through(table.name, table.count, table.entries, &[&table.wire])?;
            }
            Ok(())
        };
        let result: Result<(), Refusal> = go_through_all();
        refusals.extend(result.err());
        self.is_readable = refusals.is_empty();
        if refusals.is_empty() { Ok(()) } else { Err(refusals) }
    }

    /// The entries of a table that is still there.
    pub fn table(&self, name: &str) -> Option<&Table<'a>> {
        self.tables.iter().find(|table| table.name == name)
    }

    /// The entries of one of the tables that from_input() was given.
    pub fn take_table(&mut self, name: &str) -> Table<'a> {
        let place = self.tables.iter().position(|table| table.name == name);
        self.tables
            .swap_remove(place.expect("the file was compared, and each table is taken once"))
    }

    /// How this build reads what the cells of the kind that is being made are made from.
    #[inline]
    pub fn head_wire(&self) -> Rc<Wire> {
        self.head.clone()
    }

    // The steps.

    fn enter(&mut self, context: u32) -> Result<(), Refusal> {
        if self.context_of_record != context {
            self.context_of_record = context;
            (self.enter_context)(self, context)?;
        }
        Ok(())
    }

    /// Makes the context of a cell of the kind the current one, for a kind whose cells are not made one by one.
    pub fn enter_context_of(&mut self, kind: &Kind, index: usize) -> Result<(), Refusal> {
        match self.section_number(kind) {
            Some(place) => self.enter_context_in(place, index),
            None => Ok(()),
        }
    }

    #[inline]
    fn enter_context_in(&mut self, place: usize, index: usize) -> Result<(), Refusal> {
        let contexts = &self.sections[place].contexts;
        let at = match contexts.len() {
            1 => 0,
            _ => contexts.partition_point(|(end, _)| *end <= index),
        };
        let context = contexts.get(at).map_or(0, |(_, context)| *context);
        self.enter(context)
    }

    pub fn leave_context(&mut self) -> Result<(), Refusal> {
        self.enter(0)
    }

    pub fn read_apart<R>(
        &mut self,
        input: ByteReader<'a>,
        read: impl FnOnce(&mut Self) -> Result<R, Refusal>,
    ) -> Result<R, Refusal> {
        let before = core::mem::replace(&mut self.input, input);
        let result = read(self)?;
        if !core::mem::replace(&mut self.input, before).is_at_end() {
            return Err(Refusal::damaged("a kind has more bytes than its cells"));
        }
        Ok(result)
    }

    /// Makes every cell and gives it its state. The cells of the file's first kind are first in the result.
    ///
    /// # Safety
    ///
    /// Nothing may run script meanwhile. If this refuses, some cells have no state, and nothing may look at the heap
    /// again: the process ends.
    pub unsafe fn load(&mut self) -> Result<(), Refusal> {
        let no_language = &mut |_: &mut ByteReader<'a>, _: &Wire| Err(Refusal::new("a type of a language"));
        self.refuse_unreadable(no_language)
            .map_err(|mut refusals| refusals.swap_remove(0))?;
        let kinds: Vec<_> = self.sections.iter().map(|s| s.kind).collect();
        for &kind in &kinds {
            unsafe {
                self.make_cells(kind)?;
            }
        }
        for &kind in &kinds {
            unsafe {
                self.read_records(kind)?;
            }
        }
        unsafe { self.finish(&kinds) }
    }

    pub fn kind_of_number(&self, number: u32) -> Result<&'static Kind, Refusal> {
        self.sections
            .get(number as usize)
            .map(|s| s.kind)
            .ok_or_else(|| Refusal::damaged("a kind is out of bounds"))
    }
    pub fn index_of_record(&self) -> usize {
        self.index_of_record
    }

    /// The cell whose record is being read.
    pub fn cell_of_record(&self) -> Option<AnyCell> {
        self.cell_of_record
    }

    pub fn section_number(&self, kind: &Kind) -> Option<usize> {
        self.sections.iter().position(|s| s.kind == kind)
    }
    /// How many cells of a kind there are, and what they are made from, for a kind whose cells are not made one by one.
    pub fn heads(&self, kind: &Kind) -> Option<(usize, Rc<Wire>, ByteReader<'a>)> {
        let section = &self.sections[self.section_number(kind)?];
        Some((section.count, section.head.clone(), section.heads))
    }

    /// # Safety
    /// The cells must have been made for this kind, in file order, under the conditions of load().
    pub unsafe fn set_cells(&mut self, kind: &Kind, cells: Vec<AnyCell>) -> Result<(), Refusal> {
        if let Some(place) = self.section_number(kind) {
            if cells.len() != self.sections[place].count {
                return Err(Refusal::damaged("the number of cells differs from the records"));
            }
            self.sections[place].cells = cells;
        }
        Ok(())
    }

    /// # Safety
    /// As for load(). Each kind must be made exactly once.
    pub unsafe fn make_cells(&mut self, kind: &'static Kind) -> Result<(), Refusal> {
        let Some(place) = self.section_number(kind) else {
            return Ok(());
        };
        assert!(self.is_readable, "a file is looked through before anything is made");
        let Section { count, heads, .. } = self.sections[place];
        self.sections[place].cells.reserve(count);
        self.head = self.sections[place].head.clone();
        self.read_apart(heads, |loader| {
            for index in 0..count {
                loader.enter_context_in(place, index)?;
                let cell = (kind.make)(loader)?;
                loader.sections[place].cells.push(cell);
            }
            loader.leave_context()
        })
    }

    /// # Safety
    /// As for load(). Make all cells first and read each kind exactly once.
    pub unsafe fn read_records(&mut self, kind: &'static Kind) -> Result<(), Refusal> {
        let Some(place) = self.section_number(kind) else {
            return Ok(());
        };
        let section = &mut self.sections[place];
        let (kind, records) = (section.kind, section.records);
        let read = Plan {
            head: Wire::NOTHING,
            fields: Vec::new(),
            absent: Vec::new(),
        };
        let plan = core::mem::replace(&mut section.plan, read);
        if plan.fields.is_empty() && plan.absent.is_empty() && records.is_at_end() {
            return Ok(());
        }
        let fields: Vec<_> = plan
            .fields
            .iter()
            .map(|(index, wire)| (index.map(|index| kind.part_with_field(index)), wire))
            .collect();
        self.read_apart(records, |loader| {
            for index in 0..loader.sections[place].cells.len() {
                loader.index_of_record = index;
                loader.enter_context_in(place, index)?;
                let cell = loader.sections[place].cells[index];
                loader.cell_of_record = Some(cell);
                for (field, wire) in &fields {
                    if let Some((part, index)) = field {
                        // SAFETY: make() made the cell and the plan visits this field once.
                        unsafe { (part.read_field)(cell, *index, loader, wire) }?;
                    } else {
                        loader.skip(wire)?;
                    }
                }
                for &own in &plan.absent {
                    // SAFETY: As above.
                    unsafe { kind.set_initial(cell, own, loader) };
                }
            }
            loader.cell_of_record = None;
            loader.leave_context()
        })
        .map_err(|refusal| Refusal::at(refusal.what, kind.name))
    }

    /// # Safety
    /// As for load(). All cells must have their state.
    pub unsafe fn finish(&mut self, kinds: &[&'static Kind]) -> Result<(), Refusal> {
        for kind in kinds {
            let Some(place) = self.section_number(kind) else {
                continue;
            };
            for index in 0..self.sections[place].cells.len() {
                self.enter_context_in(place, index)?;
                let (kind, cell) = (self.sections[place].kind, self.sections[place].cells[index]);
                (kind.after_load)(cell, self)?;
            }
        }
        self.leave_context()
    }

    #[inline]
    pub fn cells_of(&self, kind: &'static Kind) -> &[AnyCell] {
        let section = self.sections.iter().find(|section| core::ptr::eq(section.kind, kind));
        section.map_or(&[], |section| &section.cells)
    }
}
