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
use super::kinds::{self, Decision, EmbedderDecision, Kind, all_kinds, decision_for, embedder, header};
use super::object::PropertyListWriter;
use super::primitives::WeakEntries;
use super::stream::ByteWriter;
use super::{MAGIC, Refusal, ValueType};
use crate::gc::class::class_of;
use crate::gc::class_id::ClassId;
use crate::gc::defer_gc::{DeferGc, Deferred};
use crate::interpreter::vm::Vm;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::object::{Object, array_flags, object_flag};
use crate::layout::realm::Realm;
use crate::layout::value::Value;
use crate::runtime::accessor::Accessor;
use crate::runtime::array::Array;
use crate::runtime::global_environment::GlobalEnvironment;
use crate::runtime::intl::intl::Intl;
use crate::runtime::module::Module;
use crate::runtime::native_function::NativeFunction;
use crate::runtime::native_steps::kind_of_steps;
use crate::runtime::property_key::PropertyKey;
use crate::runtime::proxy_object::ProxyObject;
use crate::runtime::symbol::Symbol;
use crate::script::Script;
use libsnapshot_rust::loader::{Loader, OwnTable};
use libsnapshot_rust::numbers::Reference;
use libsnapshot_rust::stream::ByteReader;
use libsnapshot_rust::wire::{Field, Wire, write_table};
use libsnapshot_rust::writer::Cells;
use libsnapshot_rust::{AnyCell, Context, Kept, Obstacle, Rule, Writer};

macro_rules! value_tags {
    ($($(#[$attribute:meta])* $tag:ident = $number:literal $meaning:literal;)*) => {
        /// The first byte of a value. Those from SMALL_INTEGER on are integers of their own.
        pub mod value_tag {
            $($(#[$attribute])* pub const $tag: u8 = $number;)*
        }

        const MEANINGS_OF_VALUE_TAGS: &[(u8, &str)] = &[$(($number, $meaning)),*];
    };
}

value_tags! {
    EMPTY = 0 "hole";
    UNDEFINED = 1 "undefined";
    NULL = 2 "null";
    FALSE = 3 "false";
    TRUE = 4 "true";
    DOUBLE = 5 "Number as double";
    INTEGER = 6 "Number as signed";
    /// A cell of any kind: the number of the kind, then of the cell.
    REFERENCE = 7 "reference";
    ACCESSOR = 8 "accessor: [[Get]] and [[Set]] as values";
    /// The kinds that most values are.
    STRING = 9 "String by its number";
    OBJECT = 10 "Object by its number";
    ARRAY = 11 "Array by its number";
    FUNCTION = 12 "Function by its number";
    HOLES = 13 "in dense elements: a count of holes";
    SMALL_INTEGER = 128 "Number, from here on the byte less 128";
}

pub const NAMES: &str = "names";
const FORMS: &str = "forms of what the language defines";
pub const WEAK_ENTRIES: &str = "entries of weak collections";
pub const STORED_MODULES: &str = "modules of the host";
pub const FLAGS_TO_CHECK: &str = "flags to check";

/// The tables besides those of `code`, in the order in which they are in a file.
pub const TABLES: &[OwnTable] = &[
    (NAMES, || Wire::Text),
    (FORMS, || Wire::Bytes),
    (super::object::PROPERTY_LISTS, super::object::wire_of_property_list),
    (WEAK_ENTRIES, super::primitives::wire_of_weak_entry),
    (STORED_MODULES, || {
        Wire::Record(vec![
            Field::new("name", Wire::Bytes),
            Field::new("module", Wire::Reference),
        ])
    }),
    (FLAGS_TO_CHECK, || {
        let numbers = ["kind", "index", "flags of an object", "class bits"];
        let mut fields = numbers.map(|name| Field::new(name, Wire::Unsigned)).to_vec();
        fields.push(Field::new("root shape", Wire::Bytes));
        Wire::Record(fields)
    }),
];

/// What the types that only this crate knows are written as, for the build that reads them. A type that is written in
/// another way needs other words here.
fn forms() -> Vec<String> {
    let mut forms: Vec<String> = MEANINGS_OF_VALUE_TAGS
        .iter()
        .map(|(tag, meaning)| format!("value {tag}: {meaning}"))
        .collect();
    forms.extend(
        [
            "property key: four times the number of a name, an index and 1, the number of a Symbol and 2, or of a Private \
             Name and 3",
            "object: number of its list of properties, their values, elements",
            "elements 0: none",
            "elements 1: count, then values and holes",
            "elements 2: length, then a list of index, attributes and value",
        ]
        .map(str::to_string),
    );
    forms
}

/// Refuses a file whose values are written in a way that this build does not know. This build may know more.
pub fn check_forms(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    let (own, mut table) = (forms(), loader.take_table(FORMS));
    for _ in 0..table.count {
        let form = table.entries.name()?;
        if !own.iter().any(|own| own == form) {
            return Err(Refusal::at("this build does not know the form", form));
        }
    }
    Ok(())
}

pub struct RealmWriter<'a> {
    pub defer_gc: &'a DeferGc<'a>,
    /// The realm of the cell whose record is being written, or of the page.
    pub realm: Gc<Realm>,
    /// The realms that the file has. The first is that of the page, and the others were added as the walk got to them.
    pub realms: Vec<Gc<Realm>>,
    pub builtins: Builtins<'a>,
    pub code: CodeWriter<'a>,
    pub property_lists: PropertyListWriter,
    names: HashMap<Utf16FlyString, u32, RandomState>,
    name_table: ByteWriter,
    /// What the file would hold weakly, and what is alive because of something that nobody knows of.
    pub alive_for_unknown_reasons: Deferred<'a, Vec<Gc<CellHeader>>>,
    /// What the embedder keeps while it writes.
    pub embedder_state: Kept<'a>,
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
            Decision::Embedder => Rule::Refused("only an embedder has these"),
            Decision::Refused(reason) => Rule::Refused(reason),
        }
    }

    fn prepare(&self, writer: &mut Writer<'_>, address: AnyCell) -> Option<&'static Kind> {
        let cell = header(address);
        if let Some(realm) = writer.realm_of(cell) {
            writer.number_of_realm(realm)?;
            // NB: Adding a realm has the walk go on to all that its window keeps.
            if writer.met(cell).is_some() {
                return None;
            }
        }
        if writer.js().builtins.knows(cell) {
            return Some(kinds::BUILTIN);
        }
        if embedder().is_some_and(|embedder| (embedder.has_no_class)(cell)) {
            return self.prepare_cell_of_embedder(writer, cell);
        }
        writer.meet_prototypes_of(cell);
        let class = class_of(cell);
        let obstacle = match decision_for(class.id) {
            Decision::Embedder => return self.prepare_cell_of_embedder(writer, cell),
            Decision::Kind(kind) => return Some(kind),
            Decision::BuiltIn if writer.find_displaced(cell) => return Some(kinds::BUILTIN),
            Decision::BuiltIn => format!("{}: a built-in object without a name", class.name).into(),
            Decision::Steps => match kind_of_function(cell) {
                Ok(kind) => return Some(kind),
                Err(_) if writer.find_displaced(cell) => return Some(kinds::BUILTIN),
                Err(reason) => reason,
            },
            Decision::Internal => format!("{}: internal to the engine, and still reachable", class.name).into(),
            Decision::Refused(reason) => format!("{}: {reason}", class.name).into(),
        };
        writer.refuse_cell(address, obstacle);
        None
    }

    fn context_of(&self, writer: &mut Writer<'_>, cell: AnyCell, kind: &'static Kind) -> Option<u32> {
        // NB: The realms themselves are made one after the other, in the realm of the page.
        if kind == kinds::REALM {
            return Some(0);
        }
        let cell = header(cell);
        match writer.realm_of(cell) {
            Some(realm) => writer.number_of_realm(realm),
            // NB: Which realm such a cell is of is only known by what leads to it.
            None if is_cell_of_embedder(cell) => writer.number_of_realm(writer.realm()),
            None => Some(0),
        }
    }

    fn enter_context(&self, writer: &mut Writer<'_>, realm: u32) {
        let js = writer.js_mut();
        js.realm = js.realms[realm as usize];
    }

    fn name_of(&self, writer: &Writer<'_>, cell: AnyCell) -> Option<String> {
        writer.js().builtins.name_of(writer.defer_gc(), header(cell))
    }

    fn skip_language_type(&self, writer: &Writer<'_>, input: &mut ByteReader<'_>, wire: &Wire) -> Result<(), Refusal> {
        skip_language_type(input, wire, &|list| writer.js().property_lists.count_of(list))
    }
}

impl Runtime<'_> {
    #[cold]
    fn prepare_cell_of_embedder(&self, writer: &mut Writer<'_>, cell: Gc<CellHeader>) -> Option<&'static Kind> {
        let obstacle = match embedder() {
            None => format!("{}: only an embedder has these", class_of(cell).name).into(),
            Some(embedder) => match (embedder.decide)(writer, cell) {
                EmbedderDecision::Kind(kind) => return Some(kind),
                EmbedderDecision::Met => return None,
                EmbedderDecision::BuiltIn if writer.find_displaced(cell) => return Some(kinds::BUILTIN),
                EmbedderDecision::BuiltIn => "a built-in object of the embedder without a name".into(),
                EmbedderDecision::Refused(what) => what,
            },
        };
        writer.refuse_cell(cell.as_non_null().cast(), obstacle);
        None
    }
}

/// Whether only the embedder knows what the cell holds.
fn is_cell_of_embedder(cell: Gc<CellHeader>) -> bool {
    embedder().is_some_and(|embedder| (embedder.has_no_class)(cell)) || class_of(cell).id == ClassId::EmbedderCell
}

fn kind_of_function(cell: Gc<CellHeader>) -> Result<&'static Kind, Obstacle> {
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
    /// The realm of the cell whose record is being written, or of the page.
    fn realm(&self) -> Gc<Realm> {
        self.js().realm
    }
    /// The realm that the state of a cell is of. Cells of the language without one, like environments, are of none.
    fn realm_of(&self, cell: Gc<CellHeader>) -> Option<Gc<Realm>>;
    /// The number of a realm, which is added to the file now if this is the first time the walk gets to it.
    fn number_of_realm(&mut self, realm: Gc<Realm>) -> Option<u32>;
    /// Gives a built-in object its name that the page took from its place.
    fn find_displaced(&mut self, cell: Gc<CellHeader>) -> bool;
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
    fn write_weak_entries(&mut self) -> WeakEntries<'vm>;
    fn flags_to_check(&self) -> (usize, ByteWriter);
    fn finish(
        &mut self,
        weak_entries: &WeakEntries,
        stored_modules: (usize, &ByteWriter),
    ) -> Result<Vec<u8>, Vec<Refusal>>;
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
    fn realm_of(&self, cell: Gc<CellHeader>) -> Option<Gc<Realm>> {
        if let Some(embedder) = embedder()
            && is_cell_of_embedder(cell)
        {
            return (embedder.realm_of)(cell);
        }
        if let Some(object) = cell.downcast::<Object>() {
            let is_of_embedder = class_of(cell).id == ClassId::HostObject;
            let realm = is_of_embedder
                .then(embedder)
                .flatten()
                .and_then(|embedder| (embedder.realm_of)(cell));
            // NB: Windows of other processes are of no realm that has a global object.
            let realm_of_shape = || Some(object.shape().realm());
            return realm
                .or_else(|| realm_of_shape().filter(|realm| Some(*realm) != self.vm().empty_realm_if_created()));
        }
        if let Some(script) = cell.downcast::<Script>() {
            return Some(script.realm());
        }
        if let Some(module) = cell.downcast::<Module>() {
            return Some(module.realm());
        }
        if cell.downcast::<GlobalEnvironment>().is_some() {
            let mut realms = self.js().realms.iter().copied();
            return realms.find(|realm| cell == realm.global_environment().upcast());
        }
        if let Some(symbol) = cell.downcast::<Symbol>() {
            return super::primitives::realm_of_fallback_symbol(self, symbol);
        }
        cell.downcast::<Realm>()
    }

    fn number_of_realm(&mut self, realm: Gc<Realm>) -> Option<u32> {
        if let Some(number) = self.js().realms.iter().position(|other| *other == realm) {
            return Some(number as u32);
        }
        if self.is_searching() {
            return None;
        }
        let Some(new_realm) = embedder().and_then(|embedder| (embedder.add_realm)(self, realm)) else {
            self.refuse("an object of another realm");
            return None;
        };
        // NB: Before it, the embedder adds the realms that it needs, and what they keep can lead to this one.
        if let Some(number) = self.js().realms.iter().position(|other| *other == realm) {
            return Some(number as u32);
        }
        if Intl::fallback_symbol_if_made(realm).is_some_and(|symbol| self.met(symbol.upcast()).is_some()) {
            self.refuse("the [[FallbackSymbol]] of an %Intl% that the page's file gets to only later");
        }
        let vm = self.vm();
        let number = self.js().realms.len() as u32;
        self.js_mut().realms.push(realm);
        let field = self.current_field();
        self.enter_field("a realm that the page reaches");
        let realm_before = core::mem::replace(&mut self.js_mut().realm, realm);
        self.reference_to(realm.as_non_null().cast(), Some(kinds::REALM));
        let defer_gc = self.defer_gc();
        for changed in self.js_mut().builtins.compare(vm, defer_gc, number, realm, new_realm) {
            self.reference(changed.upcast());
        }
        self.reference(realm.global_object().upcast());
        self.reference(realm.global_environment().upcast());
        if let Some(embedder) = embedder() {
            (embedder.add_roots_of_realm)(self, realm);
        }
        self.enter_field(field);
        self.js_mut().realm = realm_before;
        Some(number)
    }

    fn find_displaced(&mut self, cell: Gc<CellHeader>) -> bool {
        let vm = self.vm();
        let realm = self.realm_of(cell).and_then(|realm| self.number_of_realm(realm));
        realm.is_some_and(|realm| self.js_mut().builtins.find_displaced(vm, realm, cell))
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

    /// Writes the entries of weak collections, which can lead to more collections. Garbage was collected before the walk,
    /// so what an entry is about is alive even if nothing in the file refers to it: script may get to it in a way that
    /// the file has no need to mention, like the classList of an element or the template object of a template literal.
    fn write_weak_entries(&mut self) -> WeakEntries<'vm> {
        let mut entries = WeakEntries::new(self.defer_gc());
        loop {
            let count = entries.count();
            let found = self.write_apart(|writer| entries.write_those_about_what_is_met(writer));
            entries.output.raw(&found.bytes);
            self.write_everything_met();
            if entries.count() != count {
                continue;
            }
            let has_more_entries = entries.meet_what_script_gets_to(self);
            let has_more_references = self.meet_weak_targets();
            if !has_more_entries && !has_more_references {
                entries.refuse_the_rest(self);
                return entries;
            }
            self.write_everything_met();
        }
    }

    /// For tests with one build, which LIBJS_CHECK_STATE asks for: the flags, class bits and root shape that the engine
    /// has for each object, which the loader has to come to by itself. They are no part of the format, and other files
    /// have none.
    fn flags_to_check(&self) -> (usize, ByteWriter) {
        let (mut count, mut output) = (0, ByteWriter::default());
        if std::env::var_os("LIBJS_CHECK_STATE").is_none() {
            return (count, output);
        }
        for &kind in all_kinds() {
            for (index, cell) in self.cells_met(kind).enumerate() {
                let has_class = !embedder().is_some_and(|embedder| (embedder.has_no_class)(header(cell)));
                if kind != kinds::BUILTIN
                    && has_class
                    && let Some(object) = header(cell).downcast::<Object>()
                {
                    let reference = self.reference_if_met(cell).expect("a numbered cell");
                    output.unsigned(reference.kind.into());
                    output.unsigned(index as u64);
                    output.unsigned(flags_to_come_to(&object).into());
                    output.unsigned(class_bits_to_come_to(object, self).into());
                    output.name(root_shape_to_come_to(object));
                    count += 1;
                }
            }
        }
        (count, output)
    }

    fn finish(
        &mut self,
        weak_entries: &WeakEntries,
        (module_count, stored_modules): (usize, &ByteWriter),
    ) -> Result<Vec<u8>, Vec<Refusal>> {
        if std::env::var_os("LIBJS_CHECK_STATE").is_some() && !self.is_refused() {
            self.check_descriptions().map_err(|refusal| vec![refusal])?;
        }
        let scopes = super::code::write_scopes(self);
        let mut file = ByteWriter::default();
        let js = self.js();
        let size_of_content = self.size_of_heads_and_records()
            + js.name_table.bytes.len()
            + js.property_lists.size_of_entries()
            + js.code.size_of_entries()
            + scopes.bytes.len()
            + weak_entries.output.bytes.len()
            + stored_modules.bytes.len();
        // NB: The names, types and weak references between them have room in the rest.
        file.bytes.reserve(size_of_content + size_of_content / 8);
        file.raw(MAGIC);
        self.write_sections(&mut file)?;
        let js = self.js();
        file.unsigned((TABLES.len() + super::code::TABLES.len()) as u64);
        let mut forms_table = ByteWriter::default();
        let forms = forms();
        forms.iter().for_each(|form| forms_table.name(form));
        let (flag_count, flags) = self.flags_to_check();
        let tables = [
            (NAMES, js.names.len(), &js.name_table),
            (FORMS, forms.len(), &forms_table),
            (WEAK_ENTRIES, weak_entries.count(), &weak_entries.output),
            (STORED_MODULES, module_count, stored_modules),
            (FLAGS_TO_CHECK, flag_count, &flags),
        ];
        for (name, count, entries) in tables {
            let (_, wire) = TABLES
                .iter()
                .find(|(known, _)| *known == name)
                .expect("the table is listed");
            write_table(&mut file, name, &wire(), count, &entries.bytes);
        }
        js.property_lists.finish(&mut file);
        js.code.finish(&scopes, &mut file);
        if super::check_file() {
            let checksum = super::checksum(&file.bytes);
            file.raw(&checksum);
        }
        Ok(file.bytes)
    }
}

/// The flags of an object that the loader has to come to by itself. An object of the embedder loses the other one when
/// nothing can drop it any more, which the loader may do earlier than the page did.
pub(super) fn flags_to_come_to(object: &Object) -> u16 {
    object.flags.get() & !object_flag::REQUIRES_SLOW_ADD_OWN_PROPERTY
}

/// An array is no longer the target of a proxy if nothing in the file leads to the proxy.
fn class_bits_to_come_to(object: Gc<Object>, writer: &Writer<'_>) -> u8 {
    let class_bits = object.class_bits.get();
    let has_target = |cell| {
        header(cell)
            .downcast::<ProxyObject>()
            .is_some_and(|proxy| proxy.target() == object)
    };
    if object.downcast::<Array>().is_some_and(|array| array.is_proxy_target())
        && !writer.cells_met(kinds::PROXY_OBJECT).any(has_target)
    {
        return class_bits & !array_flags::IS_PROXY_TARGET;
    }
    class_bits
}

pub(super) const ROOT_SHAPE_OF_ONE_OBJECT: &str = "one of its own";
pub(super) const OTHER_ROOT_SHAPE: &str = "another one";

/// The root shape that a loaded object has to have as well: property lookup caches and compiled code take objects with
/// one shape for alike.
pub(super) fn root_shape_to_come_to(object: Gc<Object>) -> &'static str {
    let shape = object.shape();
    if shape.is_dictionary() || shape.is_prototype_shape() {
        return ROOT_SHAPE_OF_ONE_OBJECT;
    }
    let intrinsics = shape.realm().intrinsics();
    match intrinsics.name_of_root_shape(shape) {
        // NB: Some ordinary objects with %Object.prototype% start like those with other prototypes, and some like `{}`.
        Some("empty_object_shape" | "new_object_shape") if class_of(object).id == ClassId::Object => {
            "that of ordinary objects"
        }
        Some(name) => name,
        None => OTHER_ROOT_SHAPE,
    }
}

/// Goes past a value of a type that only this crate knows. `count_of` says how many properties a list of them has.
pub fn skip_language_type(
    input: &mut ByteReader<'_>,
    wire: &Wire,
    count_of: &dyn Fn(u32) -> Option<usize>,
) -> Result<(), Refusal> {
    fn skip_value(input: &mut ByteReader<'_>) -> Result<(), Refusal> {
        match input.byte()? {
            value_tag::STRING..=value_tag::FUNCTION | value_tag::INTEGER => input.unsigned().map(drop),
            value_tag::DOUBLE => input.double().map(drop),
            value_tag::REFERENCE => libsnapshot_rust::numbers::read_reference(input).map(drop),
            value_tag::ACCESSOR => skip_value(input).and_then(|()| skip_value(input)),
            value_tag::EMPTY..=value_tag::TRUE | value_tag::SMALL_INTEGER.. => Ok(()),
            _ => Err(Refusal::damaged("a value has an unknown type")),
        }
    }
    match wire {
        Wire::PropertyKey => return input.unsigned().map(drop),
        Wire::Object => {}
        _ => return skip_value(input),
    }
    let count = count_of(input.index()?).ok_or_else(|| Refusal::damaged("a property list is out of bounds"))?;
    (0..count).try_for_each(|_| skip_value(input))?;
    match input.byte()? {
        0 => Ok(()),
        1 => {
            let (size, mut index) = (input.unsigned()?, 0);
            while index < size {
                let mut ahead = *input;
                if ahead.byte()? == value_tag::HOLES {
                    index += ahead.unsigned()?.max(1);
                    *input = ahead;
                } else {
                    skip_value(input)?;
                    index += 1;
                }
            }
            Ok(())
        }
        2 => {
            input.unsigned()?;
            (0..input.count()?).try_for_each(|_| {
                input.unsigned()?;
                input.byte()?;
                skip_value(input)
            })
        }
        _ => Err(Refusal::damaged("an object has unknown elements")),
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
    if let Some(what) = what_keeps_agent_from_a_snapshot(vm) {
        return Err(vec![what]);
    }
    write_realm_with(vm, realm, make_realm, |_| {}, |_| {})
}

/// What script is in the middle of, in whatever realm.
pub fn what_keeps_agent_from_a_snapshot(vm: &Vm) -> Option<Refusal> {
    vm.what_keeps_it_from_a_snapshot().map(Refusal::new)
}

/// As write_realm(), for an embedder that has more roots than the realm, which `add_roots` refers to, and that has a
/// look at what the walk met in `after_walk`. The embedder asks what_keeps_agent_from_a_snapshot() first.
pub fn write_realm_with(
    vm: &Vm,
    realm: Gc<Realm>,
    make_realm: &dyn Fn(&Vm) -> Gc<Realm>,
    add_roots: impl FnOnce(&mut Writer<'_>),
    after_walk: impl FnOnce(&mut Writer<'_>),
) -> Result<Vec<u8>, Vec<Refusal>> {
    if std::env::var_os("LIBJS_CHECK_STATE").is_some() {
        kinds::check_kinds().map_err(|reason| vec![reason])?;
    }
    // NB: This decides which weakly held cells are gone.
    vm.heap().collect_garbage();
    let new_realm = make_realm(vm);
    DeferGc::scope(vm, |defer_gc| {
        let mut builtins = Builtins::new(defer_gc);
        let changed = builtins.compare(vm, defer_gc, 0, realm, new_realm);
        let runtime = Runtime(vm);
        let mut writer = Writer::new(defer_gc, &runtime, &[]);
        let context = RealmWriter {
            defer_gc,
            realm,
            realms: vec![realm],
            builtins,
            code: CodeWriter::new(defer_gc),
            property_lists: PropertyListWriter::default(),
            names: HashMap::default(),
            name_table: ByteWriter::default(),
            alive_for_unknown_reasons: defer_gc.cover(Vec::new()),
            embedder_state: Kept::nothing(defer_gc),
        };
        writer.context = Kept::new::<RealmWriter<'static>>(defer_gc, context);
        writer.enter_field("the global object");
        // NB: The first realm that the file has is that of the page.
        writer.reference_to(realm.as_non_null().cast(), Some(kinds::REALM));
        writer.reference(realm.global_object().upcast());
        for changed in changed {
            writer.reference(changed.upcast());
        }
        writer.reference(realm.global_environment().upcast());
        writer.enter_field("the modules of the host");
        let modules = vm.stored_modules_for_snapshot(defer_gc);
        let module_count = modules.len();
        let stored_modules = writer.write_apart(|writer| {
            for (filename, module) in modules {
                writer.write_bytes(filename.as_bytes());
                writer.write_cell(module.upcast());
            }
        });
        add_roots(&mut writer);
        writer.write_everything_met();
        let weak_entries = writer.write_weak_entries();
        super::code::write_template_objects(&mut writer);
        writer.write_everything_met();
        after_walk(&mut writer);
        weak_entries.refuse_if_one_is_missing(&mut writer);
        writer.finish(&weak_entries, (module_count, &stored_modules))
    })
}

/// An object of the realm being written, as its record is.
pub fn as_object(cell: Gc<CellHeader>) -> Gc<Object> {
    cell.downcast::<Object>().expect("the kind is one of objects")
}
