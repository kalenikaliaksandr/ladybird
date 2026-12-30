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

use ak::Utf16StringUnits;
use libgc_api::DefersCollections;

use crate::context::Kept;
use crate::kind::{AnyCell, Kind, Refusal, Rule};
use crate::numbers::{Numbers, Reference};
use crate::stream::ByteWriter;
use crate::wire::write_fields;

pub const MAGIC: &[u8; 8] = b"LBPAGE\x00\x01";

/// What the crate that defines the cells says about them.
pub trait Cells {
    fn rule_of(&self, cell: AnyCell) -> Rule;
    fn prepare(&self, writer: &mut Writer<'_>, cell: AnyCell) -> Option<&'static Kind> {
        match self.rule_of(cell) {
            Rule::Written(kind) => Some(kind),
            Rule::Refused(name) | Rule::WaitedFor(name) => {
                writer.refuse(name);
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
}

struct Section {
    kind: &'static Kind,
    cells: Vec<(AnyCell, Option<Reference>)>,
    written: usize,
    /// What the loader needs to make the cells, before any of them has its state.
    heads: ByteWriter,
    records: ByteWriter,
}

/// NB: Nothing is collected while a writer lives, so what it is lent to may hold cells in any way.
pub struct Writer<'a> {
    _deferral: &'a dyn DefersCollections,
    pub context: Kept<'a>,
    pub cells: &'a dyn Cells,
    output: ByteWriter,
    sections: Vec<Section>,
    numbers: Numbers,
    /// The targets of weak references, which are looked up once the walk knows everything that is reached otherwise.
    weak_targets: Vec<Option<AnyCell>>,
    /// The cell whose record is being written, and the field.
    writing: Option<Reference>,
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
            writing: None,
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

    /// A reference that does not make its cell part of the snapshot.
    pub fn write_weak_reference(&mut self, cell: Option<AnyCell>) {
        self.output.unsigned(self.weak_targets.len() as u64);
        self.weak_targets.push(cell);
    }

    // Where the walk is.

    #[inline]
    pub fn enter_field(&mut self, name: &'static str) {
        self.current_field = name;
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

    /// Notes what keeps the page from being written. The walk goes on, to find everything else that does.
    pub fn refuse(&mut self, what: impl Into<String>) {
        if self.search.is_some() || self.refusals.len() == MOST_REFUSALS {
            return;
        }
        let what = what.into();
        let mut path = vec![self.current_field.to_string()];
        let mut at = self.writing;
        while let Some(reference) = at {
            let section = &self.sections[usize::from(reference.kind)];
            let (cell, by) = section.cells[reference.index as usize];
            path.push(match by {
                Some(by) => self.field_that_leads_to(cell, by),
                None => section.kind.name.to_string(),
            });
            at = by.filter(|_| path.len() < 40);
        }
        path.reverse();
        self.refusals.push(Refusal::at(what, &path.join(" → ")));
    }

    /// Writes the record of `from` once more, to nowhere, to see which of its fields leads to the cell.
    fn field_that_leads_to(&mut self, target: AnyCell, from: Reference) -> String {
        let section = &self.sections[usize::from(from.kind)];
        let (kind, (cell, _)) = (section.kind, section.cells[from.index as usize]);
        self.search = Some(Search {
            target,
            found: None,
            property: None,
        });
        let (output, field) = (core::mem::take(&mut self.output), self.current_field);
        kind.write(cell, self);
        (self.output, self.current_field) = (output, field);
        self.search
            .take()
            .and_then(|search| search.found)
            .unwrap_or_else(|| "?".into())
    }

    /// Writes to what the loader reads before it makes the cells of the kind that is being written.
    pub fn write_head(&mut self, write: impl FnOnce(&mut Self)) {
        if self.is_searching() {
            write(self);
            return;
        }
        let kind = usize::from(self.writing.expect("a record is being written").kind);
        let output = core::mem::replace(&mut self.output, core::mem::take(&mut self.sections[kind].heads));
        write(self);
        self.sections[kind].heads = core::mem::replace(&mut self.output, output);
    }

    // The walk.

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
            .flat_map(|s| s.cells.iter().map(|m| m.0))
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
        let kind = match kind {
            Some(kind) => kind,
            None => self.cells.prepare(self, cell)?,
        };
        let place = self.section_of(kind);
        let cells = &mut self.sections[usize::from(place)].cells;
        let reference = Reference {
            kind: place,
            index: u32::try_from(cells.len()).expect("a page has fewer than 2^32 cells of a kind"),
        };
        cells.push((cell, self.writing));
        self.numbers.insert(cell, reference);
        Some(reference)
    }

    /// Gives the file a record of a kind that has Part::ABOUT.
    pub fn add_record(&mut self, kind: &'static Kind, about: AnyCell) {
        let section = usize::from(self.section_of(kind));
        self.sections[section].cells.push((about, self.writing));
    }

    pub fn write_everything_met(&mut self) {
        loop {
            let mut done = true;
            let mut place = 0;
            while place < self.sections.len() {
                let section = &mut self.sections[place];
                let Some(&(cell, _)) = section.cells.get(section.written) else {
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
                core::mem::swap(&mut self.output, &mut section.records);
                self.current_field = "";
                kind.write(cell, self);
                core::mem::swap(&mut self.output, &mut self.sections[place].records);
            }
            self.writing = None;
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
        Ok(file.bytes)
    }

    pub fn write_sections(&mut self, file: &mut ByteWriter) -> Result<(), Vec<Refusal>> {
        if !self.refusals.is_empty() {
            return Err(core::mem::take(&mut self.refusals));
        }
        file.unsigned(self.sections.len() as u64);
        for section in &self.sections {
            file.name(section.kind.name);
            file.unsigned(u64::from(section.kind.meaning));
            write_fields(&section.kind.fields(), file);
            file.unsigned(section.cells.len() as u64);
            file.length_and_bytes(&section.heads.bytes);
            file.length_and_bytes(&section.records.bytes);
        }
        file.unsigned(self.weak_targets.len() as u64);
        for target in &self.weak_targets {
            match target.and_then(|cell| self.numbers.get(cell)) {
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
