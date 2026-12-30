/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Walks what a realm reaches and writes each cell as a record of its kind.
//!
//! A cell gets its number when the walk first meets it: its kind, and how many of the kind came before it. The records
//! of a kind are written in that order, one after the other, so a number says all there is to say about a reference, and
//! records need no numbers of their own.

use std::collections::HashMap;

use ak::Utf16FlyString;
use foldhash::fast::RandomState;

use super::builtins::Builtins;
use super::code::CodeWriter;
use super::kinds::{self, Decision, Kind, all_kinds, decision_for, header};
use super::object::PropertyListWriter;
use super::stream::ByteWriter;
use super::{MAGIC, Refusal, ValueType};
use crate::gc::class::class_of;
use crate::gc::defer_gc::DeferGc;
use crate::interpreter::vm::Vm;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::object::Object;
use crate::layout::realm::Realm;
use crate::layout::value::Value;
use crate::runtime::accessor::Accessor;
use crate::runtime::native_function::NativeFunction;
use crate::runtime::native_steps::kind_of_steps;
use crate::runtime::property_key::PropertyKey;
use crate::runtime::symbol::Symbol;
use libsnapshot_rust::numbers::Reference;
use libsnapshot_rust::writer::Cells;
use libsnapshot_rust::{AnyCell, Context, Kept, Rule, Writer};

/// The first byte of a value. Those from SMALL_INTEGER on are integers of their own.
pub mod value_tag {
    pub const EMPTY: u8 = 0;
    pub const UNDEFINED: u8 = 1;
    pub const NULL: u8 = 2;
    pub const FALSE: u8 = 3;
    pub const TRUE: u8 = 4;
    pub const DOUBLE: u8 = 5;
    pub const INTEGER: u8 = 6;
    /// A cell of any kind: the number of the kind, then of the cell.
    pub const REFERENCE: u8 = 7;
    pub const ACCESSOR: u8 = 8;
    /// The kinds that most values are.
    pub const STRING: u8 = 9;
    pub const OBJECT: u8 = 10;
    pub const ARRAY: u8 = 11;
    pub const FUNCTION: u8 = 12;
    pub const HOLES: u8 = 13;
    pub const SMALL_INTEGER: u8 = 128;
}

pub struct RealmWriter<'a> {
    pub defer_gc: &'a DeferGc<'a>,
    pub realm: Gc<Realm>,
    pub builtins: Builtins<'a>,
    pub code: CodeWriter<'a>,
    pub property_lists: PropertyListWriter,
    names: HashMap<Utf16FlyString, u32, RandomState>,
    name_table: ByteWriter,
}

impl Context for RealmWriter<'static> {
    type During<'a> = RealmWriter<'a>;
}

struct Runtime<'a>(&'a Vm);
impl Cells for Runtime<'_> {
    fn vm(&self) -> *const core::ffi::c_void {
        core::ptr::from_ref(self.0).cast()
    }
    fn rule_of(&self, cell: AnyCell) -> Rule {
        match decision_for(class_of(header(cell)).id) {
            Decision::Kind(kind) => Rule::Written(kind),
            Decision::Internal => Rule::MadeAgain("the engine"),
            Decision::BuiltIn => Rule::Written(kinds::BUILTIN),
            Decision::Steps => kind_of_function(header(cell)).map_or(Rule::Refused("a native function"), Rule::Written),
            Decision::Refused(reason) => Rule::Refused(reason),
        }
    }
    fn prepare(&self, writer: &mut Writer<'_>, address: AnyCell) -> Option<&'static Kind> {
        let cell = header(address);
        if writer.js().builtins.knows(cell) {
            return Some(kinds::BUILTIN);
        }
        writer.meet_prototypes_of(cell);
        let class = class_of(cell);
        match decision_for(class.id) {
            Decision::Kind(kind) => return Some(kind),
            Decision::BuiltIn => {
                if writer.js_mut().builtins.find_displaced(self.0, cell) {
                    return Some(kinds::BUILTIN);
                }
                writer.refuse(format!("{}: a built-in object without a name", class.name));
            }
            Decision::Steps => match kind_of_function(cell) {
                Ok(kind) => return Some(kind),
                Err(_) if writer.js_mut().builtins.find_displaced(self.0, cell) => return Some(kinds::BUILTIN),
                Err(reason) => writer.refuse(reason),
            },
            Decision::Internal => writer.refuse(format!("{}: internal to the engine, and still reachable", class.name)),
            Decision::Refused(reason) => writer.refuse(format!("{}: {reason}", class.name)),
        }
        None
    }
}

fn kind_of_function(cell: Gc<CellHeader>) -> Result<&'static Kind, String> {
    let function = cell.downcast::<NativeFunction>();
    let steps = function.as_ref().and_then(|function| function.steps());
    kind_of_steps(steps.expect("a function of this class has steps"))
}

pub trait JsWriter<'vm> {
    fn reference(&mut self, cell: Gc<CellHeader>) -> Option<Reference>;
    fn met(&self, cell: Gc<CellHeader>) -> Option<Reference>;
    fn vm(&self) -> &'vm Vm;
    fn js(&self) -> &RealmWriter<'vm>;
    fn js_mut(&mut self) -> &mut RealmWriter<'vm>;
    /// The deferral that lasts longer than the writer, for lists of cells and for functions that make some.
    fn defer_gc(&self) -> &'vm DeferGc<'vm> {
        self.js().defer_gc
    }
    #[inline]
    fn write_value(&mut self, value: Value) {
        self.write_value_as(value, ValueType::Language);
    }
    fn write_value_as(&mut self, value: Value, ty: ValueType);
    fn write_binding_value(&mut self, value: Value);
    fn write_accessor(&mut self, accessor: Gc<Accessor>);
    fn write_cell(&mut self, cell: Gc<CellHeader>);
    fn write_optional_reference(&mut self, cell: Option<Gc<CellHeader>>);
    fn write_property_key(&mut self, key: &PropertyKey);
    fn name(&mut self, name: &Utf16FlyString) -> u32;
    fn write_name(&mut self, name: &Utf16FlyString);
    fn property(&mut self, key: Option<&PropertyKey>);
    fn meet_prototypes_of(&mut self, cell: Gc<CellHeader>);
    fn is_a_builtin_or_well_known(&self, cell: Gc<CellHeader>) -> bool;
    fn write_weak_entries(&mut self) -> ByteWriter;
    fn flags_to_check(&self) -> ByteWriter;
    fn finish(&mut self, weak_entries: &ByteWriter, stored_modules: &ByteWriter) -> Result<Vec<u8>, Vec<Refusal>>;
}

impl<'vm> JsWriter<'vm> for Writer<'vm> {
    fn vm(&self) -> &'vm Vm {
        unsafe { &*self.cells.vm().cast() }
    }
    fn js(&self) -> &RealmWriter<'vm> {
        self.context.get::<RealmWriter<'static>>().expect("writing a realm")
    }
    fn js_mut(&mut self) -> &mut RealmWriter<'vm> {
        self.context.get_mut::<RealmWriter<'static>>().expect("writing a realm")
    }
    fn reference(&mut self, cell: Gc<CellHeader>) -> Option<Reference> {
        self.reference_to(cell.as_non_null().cast(), None)
    }
    fn met(&self, cell: Gc<CellHeader>) -> Option<Reference> {
        self.reference_if_met(cell.as_non_null().cast())
    }
    #[inline]
    fn write_binding_value(&mut self, value: Value) {
        self.write_boolean(!value.is_empty());
        if !value.is_empty() {
            self.write_value(value);
        }
    }

    #[inline]
    fn write_value_as(&mut self, value: Value, ty: ValueType) {
        if value.is_int32() {
            let integer = value.as_i32();
            if (0..128).contains(&integer) {
                return self.write_byte(value_tag::SMALL_INTEGER + integer as u8);
            }
            self.write_byte(value_tag::INTEGER);
            return self.write_signed(i64::from(integer));
        }
        if value.is_accessor() {
            if ty != ValueType::Property {
                return self.refuse("an accessor outside a property");
            }
            return self.write_accessor(value.as_accessor());
        }
        if value.is_cell() {
            if value.is_symbol() && value.as_symbol().is_private() {
                return self.refuse("a private name in a value");
            }
            if ty != ValueType::Register
                && !(value.is_string() || value.is_object() || value.is_bigint() || value.is_symbol())
            {
                return self.refuse("an internal cell outside a register");
            }
            let Some(reference) = self.reference(value.as_cell()) else {
                return;
            };
            let kind = self.kind(reference);
            if kind == kinds::STRING {
                self.write_byte(value_tag::STRING);
            } else if kind == kinds::OBJECT {
                self.write_byte(value_tag::OBJECT);
            } else if kind == kinds::ARRAY {
                self.write_byte(value_tag::ARRAY);
            } else if kind == kinds::FUNCTION {
                self.write_byte(value_tag::FUNCTION);
            } else {
                self.write_byte(value_tag::REFERENCE);
                self.write_unsigned(reference.kind.into());
            }
            return self.write_unsigned(u64::from(reference.index));
        }
        if value.is_double() {
            self.write_byte(value_tag::DOUBLE);
            return self.write_double(value.as_f64());
        }
        self.write_byte(if value.is_undefined() {
            value_tag::UNDEFINED
        } else if value.is_null() {
            value_tag::NULL
        } else if value.is_empty() {
            if ty == ValueType::Language {
                return self.refuse("a hole in a language value");
            }
            value_tag::EMPTY
        } else if value.as_bool() {
            value_tag::TRUE
        } else {
            value_tag::FALSE
        });
    }

    /// The [[Get]] and [[Set]] of an accessor property. That both are in one cell is nothing script can tell.
    fn write_accessor(&mut self, accessor: Gc<Accessor>) {
        if accessor.has_unmade_functions() {
            return self.refuse("an accessor of the engine that nothing read yet, outside of the built-in objects");
        }
        if accessor.cache_on_receiver() || accessor.cached_value_key().is_some() {
            return self.refuse("an accessor that caches its value");
        }
        self.write_byte(value_tag::ACCESSOR);
        for function in [accessor.getter_if_made(), accessor.setter_if_made()] {
            self.write_value(function.map_or(Value::UNDEFINED, Value::from_object));
        }
    }

    fn write_cell(&mut self, cell: Gc<CellHeader>) {
        let Some(reference) = self.reference(cell) else {
            return;
        };
        self.write_unsigned(reference.kind.into());
        self.write_unsigned(u64::from(reference.index));
    }

    fn write_optional_reference(&mut self, cell: Option<Gc<CellHeader>>) {
        self.write_boolean(cell.is_some());
        if let Some(cell) = cell {
            self.write_cell(cell);
        }
    }

    /// A string as its number among the names, an array index as itself, a symbol as a reference.
    fn write_property_key(&mut self, key: &PropertyKey) {
        if key.is_string() {
            let name = self.name(key.as_string());
            self.write_unsigned(u64::from(name) << 2);
        } else if key.is_number() {
            self.write_unsigned(u64::from(key.as_number()) << 2 | 1);
        } else if let Some(reference) = self.reference(key.as_symbol().upcast()) {
            debug_assert!(self.kind(reference) == kinds::SYMBOL);
            self.write_unsigned(u64::from(reference.index) << 2 | if key.is_private() { 3 } else { 2 });
        }
    }

    /// The number of a string that names something, which the file has once.
    fn name(&mut self, name: &Utf16FlyString) -> u32 {
        let js = self.js_mut();
        let next = js.names.len() as u32;
        if let Some(&index) = js.names.get(name) {
            return index;
        }
        js.name_table.text(name.as_units());
        js.names.insert(name.clone(), next);
        next
    }

    fn write_name(&mut self, name: &Utf16FlyString) {
        let name = self.name(name);
        self.write_unsigned(u64::from(name));
    }

    fn property(&mut self, key: Option<&PropertyKey>) {
        self.enter_property(|| key.map(describe_key));
    }

    /// Gives the prototypes of an object their numbers before the object gets its own, those furthest up first: the loader
    /// goes through the objects of a kind in this order, and a prototype that changes when others inherit from it makes
    /// work for each of them.
    fn meet_prototypes_of(&mut self, cell: Gc<CellHeader>) {
        let mut chain = Vec::new();
        let mut object = cell.downcast::<Object>();
        while let Some(prototype) = object.and_then(|object| object.shape().prototype()) {
            let cell = prototype.upcast::<CellHeader>();
            if self.met(cell).is_some() || self.js().builtins.knows(cell) {
                break;
            }
            let Decision::Kind(kind) = decision_for(class_of(cell).id) else {
                break;
            };
            chain.push((cell, kind));
            object = Some(prototype);
        }
        while let Some((prototype, kind)) = chain.pop() {
            self.reference_to(prototype.as_non_null().cast(), Some(kind));
        }
    }

    /// Whether the page always reaches a cell, even if nothing that was written refers to it.
    fn is_a_builtin_or_well_known(&self, cell: Gc<CellHeader>) -> bool {
        self.js().builtins.knows(cell)
            || cell
                .downcast::<Symbol>()
                .is_some_and(|symbol| super::primitives::is_known_to_all(self, symbol))
    }

    /// Entries of weak collections are state only as long as something else reaches what they are about, and an entry
    /// that is can lead to more that is reached.
    fn write_weak_entries(&mut self) -> ByteWriter {
        let mut entries = super::primitives::WeakEntries::new(self.defer_gc());
        loop {
            let found = self.write_apart(|writer| entries.write_what_became_reachable(writer));
            entries.output.raw(&found.bytes);
            if found.bytes.is_empty() || self.is_refused() {
                break;
            }
            self.write_everything_met();
            if self.is_refused() {
                break;
            }
        }
        entries.output
    }

    /// For tests with one build, which LIBJS_CHECK_STATE asks for: the flags and class bits that the engine keeps for each
    /// object, which the loader has to come to by itself. They are no part of the format, and other files have none.
    fn flags_to_check(&self) -> ByteWriter {
        let mut output = ByteWriter::default();
        if std::env::var_os("LIBJS_CHECK_STATE").is_none() {
            return output;
        }
        for kind in all_kinds() {
            for (index, cell) in self.cells_met(kind).enumerate() {
                if kind != kinds::BUILTIN
                    && let Some(object) = header(cell).downcast::<Object>()
                {
                    let reference = self.reference_if_met(cell).expect("a numbered cell");
                    output.unsigned(reference.kind.into());
                    output.unsigned(index as u64);
                    output.unsigned(object.flags.get().into());
                    output.byte(object.class_bits.get());
                }
            }
        }
        output
    }

    fn finish(&mut self, weak_entries: &ByteWriter, stored_modules: &ByteWriter) -> Result<Vec<u8>, Vec<Refusal>> {
        let mut file = ByteWriter::default();
        file.raw(MAGIC);
        file.unsigned(self.js().names.len() as u64);
        file.length_and_bytes(&self.js().name_table.bytes);
        self.write_sections(&mut file)?;
        self.js().code.finish(&mut file);
        self.js().property_lists.finish(&mut file);
        file.length_and_bytes(&weak_entries.bytes);
        file.length_and_bytes(&self.flags_to_check().bytes);
        file.length_and_bytes(&stored_modules.bytes);
        if super::check_file() {
            let checksum = super::checksum(&file.bytes);
            file.raw(&checksum);
        }
        Ok(file.bytes)
    }
}

pub fn describe_key(key: &PropertyKey) -> String {
    if key.is_symbol() {
        let symbol: Gc<Symbol> = key.as_symbol();
        let description = symbol.description().map_or_else(String::new, |description| {
            crate::utf16::Utf16View::of_string(description).to_utf8()
        });
        return if symbol.is_private() {
            description
        } else {
            format!("[{}]", description.replace("Symbol.", "@@"))
        };
    }
    let name = crate::utf16::Utf16View::of_string(&key.to_utf16_string()).to_utf8();
    if key.is_number() { format!("[{name}]") } else { name }
}

/// Writes the state of `realm`, which `make_realm` can make a new one of, as the loading process will: what differs
/// between the two is what the page changed.
pub fn write_realm(vm: &Vm, realm: Gc<Realm>, make_realm: &dyn Fn(&Vm) -> Gc<Realm>) -> Result<Vec<u8>, Vec<Refusal>> {
    if std::env::var_os("LIBJS_CHECK_STATE").is_some() {
        kinds::check_kinds().map_err(|reason| vec![reason])?;
    }
    if let Some(what) = vm.what_keeps_it_from_a_snapshot() {
        return Err(vec![Refusal::new(what)]);
    }
    // NB: This decides which weakly held cells are gone.
    vm.heap().collect_garbage();
    let new_realm = make_realm(vm);
    DeferGc::scope(vm, |defer_gc| {
        let builtins = Builtins::compare(vm, defer_gc, realm, new_realm);
        let runtime = Runtime(vm);
        let mut writer = Writer::new(defer_gc, &runtime, &[]);
        let context = RealmWriter {
            defer_gc,
            realm,
            builtins,
            code: CodeWriter::new(defer_gc),
            property_lists: PropertyListWriter::default(),
            names: HashMap::default(),
            name_table: ByteWriter::default(),
        };
        writer.context = Kept::new::<RealmWriter<'static>>(defer_gc, context);
        writer.enter_field("the global object");
        writer.reference(realm.global_object().upcast());
        for changed in writer.js().builtins.changed(defer_gc) {
            writer.reference(changed.upcast());
        }
        writer.reference(realm.global_environment().upcast());
        writer.enter_field("the modules of the host");
        let stored_modules = writer.write_apart(|writer| {
            for (filename, module) in vm.stored_modules_for_snapshot(defer_gc) {
                writer.write_bytes(filename.as_bytes());
                writer.write_cell(module.upcast());
            }
        });
        writer.write_everything_met();
        let mut weak_entries = ByteWriter::default();
        if !writer.is_refused() {
            weak_entries = writer.write_weak_entries();
            super::code::write_template_objects(&mut writer);
            writer.write_everything_met();
        }
        writer.finish(&weak_entries, &stored_modules)
    })
}

/// An object of the realm being written, as its record is.
pub fn as_object(cell: Gc<CellHeader>) -> Gc<Object> {
    cell.downcast::<Object>().expect("the kind is one of objects")
}
