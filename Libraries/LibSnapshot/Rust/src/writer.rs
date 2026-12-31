/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Walks what a page reaches and writes each cell as a record of its kind.
//!
//! A cell gets its number when the walk first meets it: its kind, and how many of the kind came before it. The records
//! of a kind are written in that order, one after the other, so records need no numbers of their own, and the same page
//! gives the same file.

use core::ffi::c_void;
use std::borrow::Cow;
use std::collections::HashMap;

use ak::Utf16StringUnits;
use libgc_api::DefersCollections;

use crate::context::Kept;
use crate::kind::{AnyCell, Kind, Obstacle, Refusal, Rule};
use crate::numbers::{Numbers, Reference};
use crate::stream::{ByteReader, ByteWriter};
use crate::wire::{Skip, Wire, skip, write_fields};

pub const MAGIC: &[u8; 8] = b"LBPAGE\x00\x02";

/// What the crate that defines the cells says about them.
pub trait Cells {
    fn rule_of(&self, cell: AnyCell) -> Rule;
    fn prepare(&self, writer: &mut Writer<'_>, cell: AnyCell) -> Option<&'static Kind> {
        match self.rule_of(cell) {
            Rule::Written(kind) => Some(kind),
            Rule::Refused(name) => {
                writer.refuse(name);
                None
            }
            Rule::WaitedFor(name) => {
                writer.refuse_for_now(name);
                None
            }
            Rule::PartOf(owner) => {
                writer.refuse(format!("a part of {owner} that something else refers to"));
                None
            }
            Rule::MadeAgain(from) => {
                writer.refuse(format!("a reference to what loading makes again from {from}"));
                None
            }
        }
    }

    /// The VM, for the crates that know its type.
    fn vm(&self) -> *const c_void;

    /// The number of the context that the record of a cell is written and read in, such as the realm that the cell is of.
    /// Finding out may have the walk go on to other cells, or refuse the page, which gives None.
    fn context_of(&self, _: &mut Writer<'_>, _: AnyCell, _: &'static Kind) -> Option<u32> {
        Some(0)
    }

    /// Makes the context with the number the one of the record that is written next.
    fn enter_context(&self, _: &mut Writer<'_>, _: u32) {}

    /// Goes past a value of one of the types that only the crate of the language knows, for check_descriptions().
    fn skip_language_type(&self, _: &Writer<'_>, _: &mut ByteReader<'_>, _: &Wire) -> Result<(), Refusal> {
        Err(Refusal::new("a type of a language that has none"))
    }

    /// What a refusal calls a cell that the walk started from.
    fn name_of(&self, _: &Writer<'_>, _: AnyCell) -> Option<String> {
        None
    }
}

/// A cell that the walk met.
#[derive(Clone, Copy)]
struct Met {
    cell: AnyCell,
    /// The record that led to it first.
    by: Option<Reference>,
    context: u32,
}

struct Section {
    kind: &'static Kind,
    cells: Vec<Met>,
    written: usize,
    /// What the loader needs to make the cells, before any of them has its state.
    heads: ByteWriter,
    says_what_heads_have: bool,
    records: ByteWriter,
}

struct WeakTarget {
    cell: Option<AnyCell>,
    by: Option<Reference>,
    may_be_gone: bool,
}

/// NB: Nothing is collected while a writer lives, so what it is lent to may hold cells in any way.
pub struct Writer<'a> {
    _deferral: &'a dyn DefersCollections,
    pub context: Kept<'a>,
    pub cells: &'a dyn Cells,
    output: ByteWriter,
    sections: Vec<Section>,
    numbers: Numbers,
    /// The targets of weak references, which are looked up once the walk is done, and the records that have them.
    weak_targets: Vec<WeakTarget>,
    weak_targets_met: usize,
    /// How the record that led to a cell first holds it, if it does so weakly.
    held_weakly_as: HashMap<AnyCell, &'static str>,
    /// The cell whose record is being written, and the field.
    writing: Option<Reference>,
    context_of_record: u32,
    current_field: &'static str,
    refusals: Vec<Refusal>,
    search: Option<Search>,
}

// SAFETY: A writer cannot outlive the deferral that it is made with.
unsafe impl DefersCollections for Writer<'_> {}

/// While looking for the field of a record that leads to a cell.
struct Search {
    target: AnyCell,
    property: Option<String>,
    found: Option<String>,
}

/// More refusals than anybody reads.
pub(crate) const MOST_REFUSALS: usize = 200;

impl<'a> Writer<'a> {
    /// `common` are the kinds that most references are to, which get the first numbers.
    pub fn new(deferral: &'a dyn DefersCollections, cells: &'a dyn Cells, common: &[&'static Kind]) -> Self {
        let mut writer = Self {
            _deferral: deferral,
            context: Kept::nothing(deferral),
            cells,
            output: ByteWriter::default(),
            sections: Vec::new(),
            numbers: Numbers::default(),
            weak_targets: Vec::new(),
            weak_targets_met: 0,
            held_weakly_as: HashMap::new(),
            writing: None,
            context_of_record: 0,
            current_field: "",
            refusals: Vec::new(),
            search: None,
        };
        for kind in common {
            writer.section_of(kind);
        }
        writer
    }

    // What fields are made of.

    #[inline]
    pub fn write_byte(&mut self, value: u8) {
        self.output.byte(value);
    }

    #[inline]
    pub fn write_boolean(&mut self, value: bool) {
        self.output.byte(u8::from(value));
    }

    #[inline]
    pub fn write_unsigned(&mut self, value: u64) {
        self.output.unsigned(value);
    }

    pub fn write_signed(&mut self, value: i64) {
        self.output.signed(value);
    }

    pub fn write_double(&mut self, value: f64) {
        self.output.double(value);
    }

    /// Whether one string or buffer of `length` bytes is one that a file can have. Refuses the snapshot if not.
    fn is_reasonable_length(&mut self, length: usize) -> bool {
        const MAXIMUM: usize = 256 << 20;
        if length > MAXIMUM {
            self.refuse(format!("a string or buffer of {} MiB", length >> 20));
        }
        length <= MAXIMUM
    }

    pub fn write_text(&mut self, text: Utf16StringUnits<'_>) {
        if self.is_reasonable_length(text.len()) {
            self.output.text(text);
        }
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) {
        if self.is_reasonable_length(bytes.len()) {
            self.output.length_and_bytes(bytes);
        }
    }

    pub fn write_reference(&mut self, cell: AnyCell) {
        if let Some(reference) = self.reference_to(cell, None) {
            self.output.unsigned(u64::from(reference.kind));
            self.output.unsigned(u64::from(reference.index));
        }
    }

    /// write_reference() for a field whose type says what kind of cell it holds, such as a cell of C++.
    pub fn write_reference_of_kind(&mut self, cell: AnyCell, kind: &'static Kind) {
        if let Some(reference) = self.reference_to(cell, Some(kind)) {
            self.output.unsigned(u64::from(reference.kind));
            self.output.unsigned(u64::from(reference.index));
        }
    }

    /// A reference that does not keep its cell alive. See meet_weak_targets().
    pub fn write_weak_reference(&mut self, cell: Option<AnyCell>) {
        self.output.unsigned(self.weak_targets.len() as u64);
        self.weak_targets.push(WeakTarget {
            cell,
            by: self.writing,
            may_be_gone: false,
        });
    }

    /// A weak reference to something that nobody would miss if only the engine still knows of it. It is null in the
    /// file unless something else there refers to the cell.
    pub fn write_weak_reference_to_what_others_refer_to(&mut self, cell: Option<AnyCell>) {
        self.output.unsigned(self.weak_targets.len() as u64);
        self.weak_targets.push(WeakTarget {
            cell,
            by: self.writing,
            may_be_gone: true,
        });
    }

    /// Meets a cell that the record of `by` only holds weakly. The caller knows that it is alive.
    pub fn meet_weakly_held(&mut self, cell: AnyCell, by: Option<Reference>, held_as: &'static str) {
        if self.numbers.get(cell).is_some() {
            return;
        }
        self.held_weakly_as.insert(cell, held_as);
        let (writing, field) = (core::mem::replace(&mut self.writing, by), self.current_field);
        self.current_field = held_as;
        self.reference_to(cell, None);
        (self.writing, self.current_field) = (writing, field);
    }

    /// refuse() because of something that the record of `by` holds weakly.
    pub fn refuse_weakly_held(&mut self, by: Option<Reference>, held_as: &'static str, what: impl Into<Obstacle>) {
        let (writing, field) = (core::mem::replace(&mut self.writing, by), self.current_field);
        self.current_field = held_as;
        self.refuse(what);
        (self.writing, self.current_field) = (writing, field);
    }

    /// Meets the targets of the weak references that were written since the last call. Garbage was collected before the
    /// walk, so something keeps each of them alive, and the page may find it there. Returns whether there were any.
    pub fn meet_weak_targets(&mut self) -> bool {
        let targets = self.weak_targets.split_off(self.weak_targets_met);
        self.weak_targets_met += targets.len();
        for target in &targets {
            if let (Some(cell), false) = (target.cell, target.may_be_gone) {
                self.meet_weakly_held(cell, target.by, "a weak reference");
            }
        }
        let any = !targets.is_empty();
        self.weak_targets.extend(targets);
        any
    }

    // Where the walk is.

    #[inline]
    pub fn enter_field(&mut self, name: &'static str) {
        self.current_field = name;
    }

    #[inline]
    pub fn current_field(&self) -> &'static str {
        self.current_field
    }

    pub fn is_refused(&self) -> bool {
        !self.refusals.is_empty()
    }
    pub fn is_searching(&self) -> bool {
        self.search.is_some()
    }
    pub fn enter_property(&mut self, describe: impl FnOnce() -> Option<String>) {
        if let Some(search) = &mut self.search {
            search.property = describe();
        }
    }
    /// Runs `write` with its output going to a buffer of its own, which it returns.
    pub fn write_apart(&mut self, write: impl FnOnce(&mut Self)) -> ByteWriter {
        let output = core::mem::take(&mut self.output);
        write(self);
        core::mem::replace(&mut self.output, output)
    }

    /// Writes what write_apart() returned.
    pub fn write_raw(&mut self, output: &ByteWriter) {
        self.output.raw(&output.bytes);
    }

    /// Notes what keeps the page from being written. The walk goes on, to find everything else that does.
    pub fn refuse(&mut self, what: impl Into<Obstacle>) {
        self.refuse_because_of(None, what.into());
    }

    /// refuse() because of something that is over a little later as a rule.
    pub fn refuse_for_now(&mut self, what: impl Into<Cow<'static, str>>) {
        self.refuse(Obstacle::that_passes(what));
    }

    /// refuse() because of a cell that the current record refers to.
    pub fn refuse_cell(&mut self, cell: AnyCell, what: impl Into<Obstacle>) {
        self.refuse_because_of(Some(cell), what.into());
    }

    fn refuse_because_of(&mut self, cell: Option<AnyCell>, obstacle: Obstacle) {
        if self.search.is_some() {
            return;
        }
        if let Some(known) = self.refusals.iter_mut().find(|refusal| refusal.what == obstacle.what) {
            known.times += 1;
            known.passes &= obstacle.passes;
            return;
        }
        if self.refusals.len() == MOST_REFUSALS {
            return;
        }
        let mut path = Vec::new();
        match (cell, self.writing) {
            (Some(cell), Some(from)) => path.push(self.field_that_leads_to(cell, from)),
            _ => path.push(self.current_field.to_string()),
        }
        let mut at = self.writing;
        while let Some(reference) = at {
            let section = &self.sections[usize::from(reference.kind)];
            let (Met { cell, by, .. }, kind) = (section.cells[reference.index as usize], section.kind);
            path.push(match by {
                Some(by) => self.field_that_leads_to(cell, by),
                None => self.cells.name_of(self, cell).unwrap_or_else(|| kind.name.to_string()),
            });
            at = by.filter(|_| path.len() < 40);
        }
        path.retain(|step| !step.is_empty());
        path.reverse();
        self.refusals.push(Refusal::at(obstacle, &path.join(" → ")));
    }

    /// Writes the record of `from` once more, to nowhere, to see which of its fields leads to the cell.
    fn field_that_leads_to(&mut self, target: AnyCell, from: Reference) -> String {
        let section = &self.sections[usize::from(from.kind)];
        let (kind, Met { cell, context, .. }) = (section.kind, section.cells[from.index as usize]);
        self.search = Some(Search {
            target,
            found: None,
            property: None,
        });
        let (output, field) = (core::mem::take(&mut self.output), self.current_field);
        let context_before = self.context_of_record;
        self.enter_context(context);
        self.current_field = "";
        kind.write(cell, self);
        self.enter_context(context_before);
        (self.output, self.current_field) = (output, field);
        let found = self.search.take().and_then(|search| search.found);
        found.unwrap_or_else(|| self.held_weakly_as.get(&target).copied().unwrap_or("?").into())
    }

    /// Writes to what the loader reads before it makes the cells of the kind that is being written.
    pub fn write_head(&mut self, write: impl FnOnce(&mut Self)) {
        if self.is_searching() {
            write(self);
            return;
        }
        let kind = usize::from(self.writing.expect("a record is being written").kind);
        if !self.sections[kind].says_what_heads_have {
            // NB: Another build could not tell that it reads something else.
            let name = self.sections[kind].kind.name;
            return self.refuse(format!("the kind {name} has a head and does not say what is in it"));
        }
        let output = core::mem::replace(&mut self.output, core::mem::take(&mut self.sections[kind].heads));
        write(self);
        self.sections[kind].heads = core::mem::replace(&mut self.output, output);
    }

    // The walk.

    fn enter_context(&mut self, context: u32) {
        if self.context_of_record != context {
            self.context_of_record = context;
            self.cells.enter_context(self, context);
        }
    }

    fn section_of(&mut self, kind: &'static Kind) -> u16 {
        let known = self
            .sections
            .iter()
            .position(|section| core::ptr::eq(section.kind, kind));
        let place = known.unwrap_or_else(|| {
            self.sections.push(Section {
                kind,
                cells: Vec::new(),
                written: 0,
                heads: ByteWriter::default(),
                says_what_heads_have: !(kind.head)().is_nothing(),
                records: ByteWriter::default(),
            });
            self.sections.len() - 1
        });
        u16::try_from(place).expect("there are fewer than 2^16 kinds")
    }

    /// The number of a cell, which it gets now if this is the first time the walk meets it. None if there is no snapshot
    /// because of it.
    #[inline]
    pub fn reference_if_met(&self, cell: AnyCell) -> Option<Reference> {
        self.numbers.get(cell)
    }
    #[inline]
    pub fn kind(&self, reference: Reference) -> &'static Kind {
        self.sections[usize::from(reference.kind)].kind
    }
    pub fn cells_met(&self, kind: &'static Kind) -> impl Iterator<Item = AnyCell> + '_ {
        self.sections
            .iter()
            .filter(move |s| s.kind == kind)
            .flat_map(|s| s.cells.iter().map(|met| met.cell))
    }

    #[inline]
    pub fn reference_to(&mut self, cell: AnyCell, kind: Option<&'static Kind>) -> Option<Reference> {
        if let Some(search) = &mut self.search {
            if search.target == cell && search.found.is_none() {
                search.found = Some(search.property.clone().unwrap_or_else(|| self.current_field.into()));
            }
            return None;
        }
        if let Some(reference) = self.numbers.get(cell) {
            return Some(reference);
        }
        self.meet(cell, kind)
    }

    fn meet(&mut self, cell: AnyCell, kind: Option<&'static Kind>) -> Option<Reference> {
        let kind = kind.or_else(|| self.cells.prepare(self, cell));
        // NB: What prepares a cell may have the walk get to the cell on another way.
        if let Some(reference) = self.numbers.get(cell) {
            return Some(reference);
        }
        let kind = kind?;
        let context = self.cells.context_of(self, cell, kind)?;
        if let Some(reference) = self.numbers.get(cell) {
            return Some(reference);
        }
        let place = self.section_of(kind);
        let cells = &mut self.sections[usize::from(place)].cells;
        let reference = Reference {
            kind: place,
            index: u32::try_from(cells.len()).expect("a page has fewer than 2^32 cells of a kind"),
        };
        cells.push(Met {
            cell,
            by: self.writing,
            context,
        });
        self.numbers.insert(cell, reference);
        Some(reference)
    }

    pub fn write_everything_met(&mut self) {
        loop {
            let mut done = true;
            let mut place = 0;
            while place < self.sections.len() {
                let section = &mut self.sections[place];
                let Some(&Met { cell, context, .. }) = section.cells.get(section.written) else {
                    place += 1;
                    continue;
                };
                done = false;
                let kind = section.kind;
                self.writing = Some(Reference {
                    kind: place as u16,
                    index: section.written as u32,
                });
                section.written += 1;
                self.enter_context(context);
                core::mem::swap(&mut self.output, &mut self.sections[place].records);
                self.current_field = "";
                kind.write(cell, self);
                core::mem::swap(&mut self.output, &mut self.sections[place].records);
            }
            self.writing = None;
            self.enter_context(0);
            if done {
                break;
            }
        }
    }

    /// The file with everything that the roots lead to, or everything that keeps it from being written.
    pub fn write(mut self, roots: &[AnyCell]) -> Result<Vec<u8>, Vec<Refusal>> {
        for &root in roots {
            self.reference_to(root, None);
        }
        self.write_everything_met();
        let mut file = ByteWriter::default();
        file.raw(MAGIC);
        self.write_sections(&mut file)?;
        // NB: The crates that have tables write them here.
        file.unsigned(0);
        Ok(file.bytes)
    }

    /// Reads what was written by what the kinds say of it, which is what another build compares: for tests, as one that
    /// is not true would have that build load something else in silence.
    pub fn check_descriptions(&self) -> Result<(), Refusal> {
        let mut with = Skip {
            language_type: &mut |input, wire| self.cells.skip_language_type(self, input, wire),
            unreadable: &mut |_| unreachable!("a build reads what it wrote"),
        };
        for Section {
            kind,
            cells,
            heads,
            records,
            ..
        } in &self.sections
        {
            let (head, fields) = ((kind.head)(), kind.fields());
            let (mut heads, mut records) = (ByteReader::new(&heads.bytes), ByteReader::new(&records.bytes));
            for index in 0..cells.len() {
                let mut check = || {
                    if !head.is_nothing() {
                        skip(&mut heads, &head, &mut with)?;
                    }
                    let mut fields = fields.iter();
                    fields.try_for_each(|field| skip(&mut records, &field.wire, &mut with))
                };
                check().map_err(|refusal: Refusal| {
                    Refusal::at(
                        format!("not written as described: {refusal}"),
                        &format!("{} {index}", kind.name),
                    )
                })?;
            }
            if !heads.is_at_end() || !records.is_at_end() {
                return Err(Refusal::at("more was written than is described", kind.name));
            }
        }
        Ok(())
    }

    /// How many bytes of what write_sections() writes are heads and records.
    pub fn size_of_heads_and_records(&self) -> usize {
        let sections = self.sections.iter();
        sections
            .map(|section| section.heads.bytes.len() + section.records.bytes.len())
            .sum()
    }

    pub fn write_sections(&mut self, file: &mut ByteWriter) -> Result<(), Vec<Refusal>> {
        let is_missing = |target: &WeakTarget| {
            !target.may_be_gone && target.cell.is_some_and(|cell| self.numbers.get(cell).is_none())
        };
        if !self.is_refused() && self.weak_targets.iter().any(is_missing) {
            self.refuse("a weak reference to something alive that the file does not have");
        }
        if !self.refusals.is_empty() {
            return Err(core::mem::take(&mut self.refusals));
        }
        file.unsigned(self.sections.len() as u64);
        for section in &self.sections {
            file.name(section.kind.name);
            file.unsigned(u64::from(section.kind.meaning));
            (section.kind.head)().write(file);
            write_fields(&section.kind.fields(), file);
            file.unsigned(section.cells.len() as u64);
            let contexts: Vec<&[Met]> = section.cells.chunk_by(|a, b| a.context == b.context).collect();
            file.unsigned(contexts.len() as u64);
            for cells in contexts {
                file.unsigned(cells.len() as u64);
                file.unsigned(u64::from(cells[0].context));
            }
            file.length_and_bytes(&section.heads.bytes);
            file.length_and_bytes(&section.records.bytes);
        }
        file.unsigned(self.weak_targets.len() as u64);
        for target in &self.weak_targets {
            match target.cell.and_then(|cell| self.numbers.get(cell)) {
                Some(reference) => {
                    file.unsigned(u64::from(reference.kind) + 1);
                    file.unsigned(u64::from(reference.index));
                }
                None => file.unsigned(0),
            }
        }
        Ok(())
    }
}
