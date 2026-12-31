/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Strings, symbols and BigInts, the global environment, and what weak collections hold.

use std::collections::HashSet;

use super::Wire;
use super::code::BindingFlags;
use super::kinds::{self, Kind, Part, embedder, header};
use super::stream::{ByteWriter, Text};
use super::{Loader, Refusal, Writer, class_of};
use crate::gc::defer_gc::{DeferGc, Deferred};
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::object::Object;
use crate::layout::realm::Realm;
use crate::layout::value::Value;
use crate::runtime::big_int::BigInt;
use crate::runtime::declarative_environment::BindingDescription;
use crate::runtime::finalization_registry::FinalizationRegistry;
use crate::runtime::global_environment::GlobalEnvironment;
use crate::runtime::intl::intl::Intl;
use crate::runtime::primitive_string::PrimitiveString;
use crate::runtime::symbol::{self, Symbol, enumerate_well_known_symbols};
use crate::runtime::weak_map::WeakMap;
use crate::runtime::weak_ref::WeakRef;
use crate::runtime::weak_set::WeakSet;
use crate::snapshot::{Field, JsLoader, JsWriter};
use crate::utf16::Utf16View;
use libsnapshot_rust::SnapshotField;
use libsnapshot_rust::bits::FlagsOf;
use libsnapshot_rust::kind::no_head;

/// A kind whose cells are complete once they are made, as they refer to no others.
macro_rules! made_whole {
    ($name:literal, $head:expr, $write:expr, $make:expr,) => {
        Kind {
            name: $name,
            meaning: 1,
            head: $head,
            retired: &[],
            parts: &[Part {
                answers: &[],
                count: 0,
                fields: |_| {},
                write: |cell, writer| {
                    let write: fn(&mut Writer<'_>, Gc<CellHeader>) = $write;
                    write(writer, header(cell));
                },
                read_field: |_, _, _, _| Ok(()),
                set_initial: |_, _, _| {},
            }],
            make: |loader| {
                let make: fn(&mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> = $make;
                make(loader).map(|cell| cell.as_non_null().cast())
            },
            after_load: |_, _| Ok(()),
        }
    };
}

pub const STRING: Kind = made_whole!(
    "String",
    || Wire::Text,
    |writer, cell| {
        let string: Gc<PrimitiveString> = cell.downcast().expect("the kind is that of strings");
        writer.write_head(|writer| writer.write_text(string.utf16_string_view().as_units()));
    },
    |loader| {
        let string = match loader.input.text_units()? {
            Text::Latin1(bytes) => PrimitiveString::create_from_latin1(loader.vm(), bytes),
            text => PrimitiveString::create(loader.vm(), text.to_utf16_string()),
        };
        Ok(string.upcast())
    },
);

macro_rules! define_well_known_symbol_names {
    ($(($symbol_name:ident, $snake_name:ident),)*) => {
        fn intrinsic_symbol_name(writer: &Writer<'_>, symbol: Gc<Symbol>) -> Option<&'static str> {
            let symbols = writer.vm().well_known_symbols();
            $(
                if symbols.$snake_name == symbol {
                    return Some(stringify!($symbol_name));
                }
            )*
            realm_of_fallback_symbol(writer, symbol).map(|_| "%Intl%.[[FallbackSymbol]]")
        }

        fn intrinsic_symbol(loader: &Loader<'_>, name: &str) -> Option<Gc<Symbol>> {
            let symbols = loader.vm().well_known_symbols();
            match name {
                $(stringify!($symbol_name) => Some(symbols.$snake_name),)*
                "%Intl%.[[FallbackSymbol]]" => Some(Intl::fallback_symbol(loader.vm(), loader.realm()).as_symbol()),
                _ => None,
            }
        }
    };
}

enumerate_well_known_symbols!(define_well_known_symbol_names);

/// The realm of the file whose %Intl%.[[FallbackSymbol]] the symbol is.
pub fn realm_of_fallback_symbol(writer: &Writer<'_>, symbol: Gc<Symbol>) -> Option<Gc<Realm>> {
    let mut realms = writer.js().realms.iter().copied();
    realms.find(|realm| Intl::fallback_symbol_if_made(*realm) == Some(symbol))
}

/// Whether a registry or the realm itself keeps the symbol alive.
pub fn is_known_to_all(writer: &Writer<'_>, symbol: Gc<Symbol>) -> bool {
    symbol.is_global() || intrinsic_symbol_name(writer, symbol).is_some()
}

/// A symbol is an intrinsic, one of the global symbol registry, one of the page, or a Private Name.
pub const SYMBOL: Kind = made_whole!(
    "Symbol",
    || {
        let description = || Wire::Record(vec![Field::new("[[Description]]", Wire::optional(Wire::Text))]);
        Wire::Choice(vec![
            Field::new("intrinsic", Wire::Record(vec![Field::new("name", Wire::Bytes)])),
            Field::new("of the GlobalSymbolRegistry", description()),
            Field::new("unique", description()),
            Field::new("Private Name", description()),
        ])
    },
    |writer, cell| {
        let symbol: Gc<Symbol> = cell.downcast().expect("the kind is that of symbols");
        let intrinsic = intrinsic_symbol_name(writer, symbol);
        if symbol.kind() == symbol::Kind::CachedValue {
            writer.refuse("a property that only the engine knows of, outside of the built-in and platform objects");
        }
        writer.write_head(|writer| {
            if let Some(name) = intrinsic {
                writer.write_unsigned(0);
                return writer.write_bytes(name.as_bytes());
            }
            writer.write_unsigned(match symbol.kind() {
                symbol::Kind::Global => 1,
                symbol::Kind::Unique => 2,
                symbol::Kind::Private | symbol::Kind::CachedValue => 3,
            });
            writer.write_boolean(symbol.description().is_some());
            if let Some(description) = symbol.description() {
                writer.write_text(description.as_units());
            }
        });
    },
    |loader| {
        let vm = loader.vm();
        let (wire, choice) = (loader.head_wire(), loader.read_index()?);
        let (kind, _) = wire.choice(choice)?;
        if kind == "intrinsic" {
            let name = loader.input.name()?;
            return intrinsic_symbol(loader, name)
                .map(Gc::upcast)
                .ok_or_else(|| Refusal::new(format!("this build has no intrinsic symbol {name}")));
        }
        let description = loader.read_boolean()?.then(|| loader.read_text()).transpose()?;
        Ok(match (kind, description) {
            ("of the GlobalSymbolRegistry", Some(key)) => {
                let registry = vm.global_symbol_registry();
                let registry_key = ak::Utf16FlyString::from_utf16_string(&key);
                registry
                    .get(&registry_key)
                    .unwrap_or_else(|| {
                        let symbol = Symbol::create(vm, Some(key), symbol::Kind::Global);
                        registry.set(vm, registry_key, symbol);
                        symbol
                    })
                    .upcast()
            }
            ("unique", description) => Symbol::create(vm, description, symbol::Kind::Unique).upcast(),
            ("Private Name", None) => Symbol::create_private(vm).upcast(),
            _ => return Err(Refusal::damaged("a symbol is of an unknown type")),
        })
    },
);

pub const BIGINT: Kind = made_whole!(
    "BigInt",
    || {
        Wire::Record(vec![
            Field::new("is negative", Wire::Boolean),
            Field::new("magnitude, the highest byte first", Wire::Bytes),
        ])
    },
    |writer, cell| {
        let bigint: Gc<BigInt> = cell.downcast().expect("the kind is that of BigInts");
        writer.write_head(|writer| {
            writer.write_boolean(bigint.is_negative());
            writer.write_bytes(&bigint.magnitude_to_bytes_be());
        });
    },
    |loader| {
        let is_negative = loader.read_boolean()?;
        let magnitude = loader.read_bytes()?;
        Ok(BigInt::create_from_magnitude_bytes_be(loader.vm(), is_negative, magnitude).upcast())
    },
);

/// The realm itself, for the cells that have a [[Realm]].
pub const REALM: Kind = made_whole!(
    "Realm",
    || Wire::optional(super::kinds::embedder().map_or(Wire::NOTHING, |embedder| (embedder.wire_of_realm)())),
    |writer, cell| {
        if writer.is_searching() {
            return;
        }
        writer.write_head(|writer| {
            let is_of_page = cell == writer.js().realms[0].upcast();
            writer.write_boolean(!is_of_page);
            if !is_of_page && let Some(embedder) = super::kinds::embedder() {
                // SAFETY: The kind is that of realms.
                (embedder.describe_realm)(writer, unsafe { cell.cast_unchecked() });
            }
        });
    },
    |loader| {
        let is_of_page = !loader.read_boolean()?;
        if is_of_page != loader.cells_of(super::kinds::REALM).is_empty() {
            return Err(Refusal::damaged("the first realm is not that of the page"));
        }
        match super::kinds::embedder() {
            _ if is_of_page => Ok(loader.realm().upcast()),
            Some(embedder) => {
                let wire = loader.head_wire();
                (embedder.make_realm)(loader, wire.element()?).map(Gc::upcast)
            }
            None => Err(Refusal::new("only an embedder can make a second realm")),
        }
    },
);

/// The global environment of the realm, which the loading process has already. Its state is what scripts declared with
/// `let`, `const` and `class` at their top level.
pub const GLOBAL_ENVIRONMENT: Kind = Kind {
    name: "GlobalEnvironment",
    meaning: 1,
    head: no_head,
    retired: &[],
    parts: &[Part {
        answers: &[],
        count: 1,
        fields: |fields| {
            fields.push(Field::new(
                "[[DeclarativeRecord]]",
                Wire::list(Wire::Record(vec![
                    Field::new("name", Wire::Unsigned),
                    Field::new("flags", FlagsOf::<BindingFlags>::wire()),
                    Field::new("value", Wire::optional(Wire::Value)),
                ])),
            ));
        },
        write: |cell, writer| {
            let cell = header(cell);
            let environment: Gc<GlobalEnvironment> = cell.downcast().expect("the kind is that of global environments");
            debug_assert!(environment == writer.realm().global_environment());
            writer.enter_field("a top-level declaration");
            let bindings = environment.declarative_record().describe_bindings(writer.defer_gc());
            writer.write_unsigned(bindings.len() as u64);
            for BindingDescription { name, flags, value } in bindings {
                writer.write_name(&name);
                BindingFlags::write(writer, flags);
                if writer.is_searching() {
                    writer.property(Some(&crate::runtime::property_key::PropertyKey::from(name)));
                }
                writer.write_binding_value(value);
            }
            writer.property(None);
        },
        read_field: |_, _, loader, wire| {
            let wire_of_flags = &wire.element()?.fields()?[1].wire;
            let record = loader.realm().global_environment().declarative_record();
            for _ in 0..loader.read_count()? {
                let name = loader.read_name()?;
                let flags = FlagsOf::<BindingFlags>::read(loader, wire_of_flags)?.word;
                let value = loader.read_binding_value()?;
                if record.has_binding_described(&name) {
                    return Err(Refusal::new(format!(
                        "a new realm already declares {}",
                        Utf16View::of_fly_string(&name).to_utf8()
                    )));
                }
                record.add_described_binding(loader.vm(), &BindingDescription { name, flags, value });
            }
            Ok(())
        },
        set_initial: |_, _, _| {},
    }],
    make: |loader| Ok(loader.realm().global_environment().as_non_null().cast()),
    after_load: |_, _| Ok(()),
};

/// An entry of a weak collection, or a weak reference: the collection, and what the entry is about.
struct WeakEntry {
    collection: Gc<CellHeader>,
    about: Gc<CellHeader>,
    part: WeakPart,
}

impl WeakEntry {
    fn held_as(&self) -> &'static str {
        match self.part {
            WeakPart::MapEntry => "a key of the WeakMap",
            WeakPart::SetEntry => "a value of the WeakSet",
            WeakPart::WeakRefTarget => "the target of the WeakRef",
            WeakPart::FinalizationTarget(_) => "a target of the FinalizationRegistry",
            WeakPart::UnregisterToken(_) => "a token of the FinalizationRegistry",
        }
    }

    /// Returns whether the file can have it.
    fn meet_what_it_is_about(&self, writer: &mut Writer<'_>) -> bool {
        let collection = writer.met(self.collection);
        writer.meet_weakly_held(self.about.as_non_null().cast(), collection, self.held_as());
        writer.met(self.about).is_some()
    }
}

enum WeakPart {
    MapEntry,
    SetEntry,
    WeakRefTarget,
    FinalizationTarget(u32),
    UnregisterToken(u32),
}

impl WeakPart {
    fn number(&self) -> u64 {
        match self {
            Self::MapEntry => 0,
            Self::SetEntry => 1,
            Self::WeakRefTarget => 2,
            Self::FinalizationTarget(_) => 3,
            Self::UnregisterToken(_) => 4,
        }
    }
}

const WEAK_COLLECTIONS: [&Kind; 4] = [
    kinds::WEAK_MAP,
    kinds::WEAK_SET,
    kinds::WEAK_REF,
    kinds::FINALIZATION_REGISTRY,
];

fn for_each_weak_part(collection: Gc<CellHeader>, mut callback: impl FnMut(Gc<CellHeader>, WeakPart)) {
    if let Some(map) = collection.downcast::<WeakMap>() {
        map.for_each_entry(|key, _| callback(key, WeakPart::MapEntry));
    } else if let Some(set) = collection.downcast::<WeakSet>() {
        set.for_each_value(|value| callback(value, WeakPart::SetEntry));
    } else if let Some(reference) = collection.downcast::<WeakRef>() {
        if !reference.value().is_empty() {
            callback(reference.value().as_cell(), WeakPart::WeakRefTarget);
        }
    } else if let Some(registry) = collection.downcast::<FinalizationRegistry>() {
        registry.for_each_weak_part(|index, is_target, cell| {
            let part = match is_target {
                true => WeakPart::FinalizationTarget(index),
                false => WeakPart::UnregisterToken(index),
            };
            callback(cell, part);
        });
    }
}

/// The entries of the weak collections that the walk met.
pub struct WeakEntries<'a> {
    pub output: ByteWriter,
    count: usize,
    /// Those that are not in the output, as the walk did not meet what they are about.
    pending: Deferred<'a, Vec<WeakEntry>>,
    collections_seen: [usize; WEAK_COLLECTIONS.len()],
}

impl<'a> WeakEntries<'a> {
    pub fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            output: ByteWriter::default(),
            count: 0,
            pending: defer_gc.cover(Vec::new()),
            collections_seen: [0; WEAK_COLLECTIONS.len()],
        }
    }

    /// How many entries the output has.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Writes the entries whose key, target or token has become part of the file since the last call. Their values may
    /// lead to more cells.
    pub fn write_those_about_what_is_met(&mut self, writer: &mut Writer<'_>) {
        for (kind, seen) in WEAK_COLLECTIONS.into_iter().zip(&mut self.collections_seen) {
            let collections: Vec<_> = writer.cells_met(kind).skip(*seen).map(header).collect();
            *seen += collections.len();
            for collection in collections {
                for_each_weak_part(collection, |about, part| {
                    self.pending.push(WeakEntry {
                        collection,
                        about,
                        part,
                    });
                });
            }
        }
        let is_about_what_is_met =
            |entry: &mut WeakEntry| writer.met(entry.about).is_some() || writer.is_a_builtin_or_well_known(entry.about);
        let found = self.pending.extract_if(.., is_about_what_is_met).collect();
        let mut found: Deferred<'_, Vec<WeakEntry>> = writer.defer_gc().cover(found);
        let number_of_collection =
            |writer: &Writer<'_>, entry: &WeakEntry| writer.met(entry.collection).expect("the collection is met").index;
        // NB: Maps and sets give their entries in another order each time.
        found.sort_by_cached_key(|entry| {
            let about = writer.write_apart(|writer| writer.write_cell(entry.about)).bytes;
            (entry.part.number(), number_of_collection(writer, entry), about)
        });
        for entry in found.iter() {
            let collection = number_of_collection(writer, entry);
            self.count += 1;
            writer.write_unsigned(entry.part.number());
            writer.write_unsigned(u64::from(collection));
            writer.write_cell(entry.about);
            match entry.part {
                WeakPart::MapEntry => {
                    let map: Gc<WeakMap> = entry.collection.downcast().expect("the entry is one of a WeakMap");
                    writer.write_value(map.weak_map_get(entry.about).expect("the map has the entry"));
                }
                WeakPart::FinalizationTarget(index) | WeakPart::UnregisterToken(index) => {
                    writer.write_unsigned(u64::from(index));
                }
                WeakPart::SetEntry | WeakPart::WeakRefTarget => {}
            }
        }
    }

    /// Has the file have what the entries are about that are left, if script gets to it from what the walk has met.
    /// Returns whether there was something.
    pub fn meet_what_script_gets_to(&self, writer: &mut Writer<'_>) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        let template_objects = super::code::template_objects(writer);
        let template_objects: HashSet<_> = template_objects
            .iter()
            .map(|template| template.object.upcast::<CellHeader>())
            .collect();
        let mut has_met_something = false;
        for entry in self.pending.iter() {
            let is_led_to = entry.about.downcast::<Object>().is_some_and(|object| {
                template_objects.contains(&entry.about)
                    || embedder().is_some_and(|embedder| (embedder.is_led_to)(writer, object))
            });
            if is_led_to {
                has_met_something |= entry.meet_what_it_is_about(writer);
            }
        }
        has_met_something
    }

    /// What is left is alive because of something that is not in the file, so a loaded page would not find it again.
    pub fn refuse_the_rest(&self, writer: &mut Writer<'_>) {
        for entry in self.pending.iter() {
            // NB: This refuses what no file can have, and says why.
            if entry.meet_what_it_is_about(writer) {
                let class = class_of(entry.about).name;
                let what = format!("{class}: one that is alive, and nothing in the page's file leads to it");
                writer.refuse_weakly_held(writer.met(entry.collection), entry.held_as(), what);
                writer.js_mut().alive_for_unknown_reasons.push(entry.about);
            }
        }
    }

    /// Script could tell that an entry is gone, so the file has all of them or there is none.
    pub fn refuse_if_one_is_missing(&self, writer: &mut Writer<'_>) {
        if writer.is_refused() {
            return;
        }
        let mut alive = 0;
        for collection in WEAK_COLLECTIONS.iter().flat_map(|kind| writer.cells_met(kind)) {
            for_each_weak_part(header(collection), |_, _| alive += 1);
        }
        if alive != self.count {
            writer.refuse(format!(
                "{alive} entries of weak collections are alive, and the file would have {}",
                self.count
            ));
        }
    }
}

/// The entries of weak collections, in the order in which their keys, targets and tokens became part of the file.
pub fn wire_of_weak_entry() -> Wire {
    let entry = |name: &str, more: Option<Field>| {
        let mut fields = vec![
            Field::new("collection", Wire::Unsigned),
            Field::new("about", Wire::Reference),
        ];
        fields.extend(more);
        Field::new(name, Wire::Record(fields))
    };
    let cell = || Some(Field::new("cell", Wire::Unsigned));
    Wire::Choice(vec![
        entry("entry of a WeakMap", Some(Field::new("value", Wire::Value))),
        entry("value of a WeakSet", None),
        entry("[[WeakRefTarget]]", None),
        entry("[[WeakRefTarget]] of a cell", cell()),
        entry("[[UnregisterToken]] of a cell", cell()),
    ])
}

pub fn read_weak_entries(loader: &mut Loader<'_>, count: usize, wire: &Wire) -> Result<(), Refusal> {
    let vm = loader.vm();
    for _ in 0..count {
        let (part, _) = wire.choice(loader.read_index()?)?;
        let collection = loader.read_index()?;
        let about = loader.read_cell_with_class()?;
        let kind = match part {
            "entry of a WeakMap" => kinds::WEAK_MAP,
            "value of a WeakSet" => kinds::WEAK_SET,
            "[[WeakRefTarget]]" => kinds::WEAK_REF,
            "[[WeakRefTarget]] of a cell" | "[[UnregisterToken]] of a cell" => kinds::FINALIZATION_REGISTRY,
            name => return Err(Refusal::unknown_choice("entry of a weak collection", name)),
        };
        if about.downcast::<Object>().is_none()
            && !about
                .downcast::<Symbol>()
                .is_some_and(|symbol| !symbol.is_private() && !symbol.is_global())
        {
            return Err(Refusal::damaged(
                "a weak target is not an object or a non-registered symbol",
            ));
        }
        if let Some(object) = about.downcast::<Object>() {
            object.preserve_identity();
        }
        // NB: Two things that a weak collection told apart must not have become one.
        let twice = || Refusal::new("two entries of a weak collection are about the same");
        let collection = loader.cell(kind, collection)?;
        if let Some(map) = collection.downcast::<WeakMap>() {
            let value = loader.read_value()?;
            if map.weak_map_has(about) {
                return Err(twice());
            }
            map.weak_map_set(vm, about, value);
        } else if let Some(set) = collection.downcast::<WeakSet>() {
            if set.weak_set_has(about) {
                return Err(twice());
            }
            set.weak_set_add(vm, about);
        } else if let Some(reference) = collection.downcast::<WeakRef>() {
            if !reference.value().is_empty() {
                return Err(twice());
            }
            reference.set_loaded_target(match about.downcast::<Symbol>() {
                Some(symbol) => Value::from_symbol(symbol),
                None => Value::from_object(about.downcast::<Object>().ok_or_else(|| {
                    Refusal::damaged("a WeakRef has a target that is neither an object nor a symbol")
                })?),
            });
        } else if let Some(registry) = collection.downcast::<FinalizationRegistry>() {
            let index = loader.read_index()?;
            if !registry.set_loaded_weak_part(vm, index, part == "[[WeakRefTarget]] of a cell", about) {
                return Err(Refusal::damaged(
                    "a finalization record is out of bounds, or has two targets or tokens",
                ));
            }
        }
    }
    Ok(())
}
