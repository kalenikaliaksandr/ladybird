/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Makes the cells of a file in a new realm, and then gives them their state.
//!
//! What this build could disagree about with the one that wrote the file is compared first: the names of built-in
//! objects, the positions of functions, the environments that the code around a function makes, and the code of paused
//! functions. Then every cell is made, so that each has an address before the first reference to it is read, and only
//! then the records are read. No script runs, and nothing collects garbage until all of it is done.

use ak::Utf16FlyString;

use core::ffi::c_void;
use core::ptr::NonNull;

use super::code::CodeLoader;
use super::kinds::{self, Kind, KindsInHostDefined, all_kinds, embedder, header};
use super::object::PropertyListLoader;
use super::stream::ByteReader;
use super::writer::{
    FLAGS_TO_CHECK, NAMES, OTHER_ROOT_SHAPE, ROOT_SHAPE_OF_ONE_OBJECT, STORED_MODULES, WEAK_ENTRIES, flags_to_come_to,
    root_shape_to_come_to, value_tag,
};
use super::{MAGIC, Refusal, ValueType};
use crate::gc::class::{Extends, GcCell, class_of};
use crate::gc::defer_gc::DeferGc;
use crate::interpreter::vm::Vm;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::object::Object;
use crate::layout::realm::Realm;
use crate::layout::value::Value;
use crate::runtime::accessor::Accessor;
use crate::runtime::environment::Environment;
use crate::runtime::function_object::FunctionObject;
use crate::runtime::property_key::PropertyKey;
use crate::runtime::symbol::Symbol;
use libsnapshot_rust::wire::Table;
use libsnapshot_rust::{Context, Kept, Loader};

pub struct RealmLoader<'a> {
    pub defer_gc: &'a DeferGc<'a>,
    /// The realm of the cell that is being made or given its state, or of the page.
    pub realm: Gc<Realm>,
    realm_of_page: Gc<Realm>,
    /// What the embedder keeps while it loads.
    pub embedder_state: Kept<'a>,
    pub code: CodeLoader<'a>,
    pub property_lists: PropertyListLoader<'a>,
    pub builtin_patches: std::collections::HashMap<Gc<Object>, super::builtins::BuiltinPatch<'a>>,
    pub dense_elements: Vec<Value>,
    names: Vec<Utf16FlyString>,
}

impl Context for RealmLoader<'static> {
    type During<'a> = RealmLoader<'a>;
}

pub trait JsLoader<'a> {
    fn vm(&self) -> &'a Vm;
    fn js(&self) -> &RealmLoader<'a>;
    fn js_mut(&mut self) -> &mut RealmLoader<'a>;
    /// The deferral that lasts longer than the loader, for lists of cells and for functions that make some.
    fn defer_gc(&self) -> &'a DeferGc<'a> {
        self.js().defer_gc
    }
    /// The realm of the cell that is being made or given its state, or of the page.
    fn realm(&self) -> Gc<Realm> {
        self.js().realm
    }
    fn set_realm(&mut self, realm: Gc<Realm>) {
        self.js_mut().realm = realm;
    }
    fn realm_with_number(&self, number: u32) -> Result<Gc<Realm>, Refusal>;
    fn install(&mut self, kind: &'static Kind, cells: Vec<Gc<CellHeader>>) -> Result<(), Refusal>;
    #[inline]
    fn read_value(&mut self) -> Result<Value, Refusal> {
        self.read_value_as(ValueType::Language)
    }
    fn read_value_as(&mut self, ty: ValueType) -> Result<Value, Refusal>;
    fn read_binding_value(&mut self) -> Result<Value, Refusal>;
    fn read_accessor(&mut self) -> Result<Gc<Accessor>, Refusal>;
    fn read_cell(&mut self) -> Result<Gc<CellHeader>, Refusal>;
    /// A cell that Gc::downcast() may be asked about, which is any but those of C++ and of WebAssembly.
    fn read_cell_with_class(&mut self) -> Result<Gc<CellHeader>, Refusal>;
    fn read_host_defined(
        &mut self,
        name_of_kind: fn(&KindsInHostDefined) -> &'static str,
    ) -> Result<Option<NonNull<c_void>>, Refusal>;
    fn read_optional_reference(&mut self) -> Result<Option<Gc<CellHeader>>, Refusal>;
    fn read_gc<T: GcCell + Extends<CellHeader>>(&mut self) -> Result<Gc<T>, Refusal>;
    fn read_environment(&mut self) -> Result<Option<Gc<Environment>>, Refusal>;
    fn cell(&self, kind: &'static Kind, index: u32) -> Result<Gc<CellHeader>, Refusal>;
    fn read_storage_key(&mut self) -> Result<PropertyKey, Refusal>;
    fn read_property_key(&mut self) -> Result<PropertyKey, Refusal> {
        let key = self.read_storage_key()?;
        if key.is_private() {
            return Err(Refusal::damaged("a private name as a public property key"));
        }
        Ok(key)
    }
    fn name(&self, index: u32) -> Result<&Utf16FlyString, Refusal>;
    fn read_name(&mut self) -> Result<Utf16FlyString, Refusal>;
}

impl<'a> JsLoader<'a> for Loader<'a> {
    fn vm(&self) -> &'a Vm {
        unsafe { &*self.vm.cast() }
    }
    fn js(&self) -> &RealmLoader<'a> {
        self.context.get::<RealmLoader<'static>>().expect("loading a realm")
    }
    fn js_mut(&mut self) -> &mut RealmLoader<'a> {
        self.context.get_mut::<RealmLoader<'static>>().expect("loading a realm")
    }
    fn realm_with_number(&self, number: u32) -> Result<Gc<Realm>, Refusal> {
        if number == 0 {
            return Ok(self.js().realm_of_page);
        }
        let realm = self.cell(kinds::REALM, number)?.downcast();
        realm.ok_or_else(|| Refusal::damaged("the file does not have a realm that it refers to"))
    }
    #[inline]
    fn read_binding_value(&mut self) -> Result<Value, Refusal> {
        if self.read_boolean()? {
            self.read_value()
        } else {
            Ok(Value::EMPTY)
        }
    }

    #[inline]
    fn read_value_as(&mut self, ty: ValueType) -> Result<Value, Refusal> {
        let tag = self.input.byte()?;
        if tag >= value_tag::SMALL_INTEGER {
            return Ok(Value::from_i32(i32::from(tag - value_tag::SMALL_INTEGER)));
        }
        Ok(match tag {
            value_tag::STRING..=value_tag::FUNCTION => {
                let cell = header(self.read_short_reference(usize::from(tag - value_tag::STRING))?);
                if tag == value_tag::STRING {
                    // SAFETY: The first short reference always names the string section.
                    Value::from_string(unsafe { cell.cast_unchecked() })
                } else {
                    Value::from_object(cell)
                }
            }
            value_tag::INTEGER => Value::from_i32(
                i32::try_from(self.input.signed()?).map_err(|_| Refusal::damaged("an integer is too large"))?,
            ),
            value_tag::DOUBLE => Value::from_f64(self.input.double()?),
            value_tag::UNDEFINED => Value::UNDEFINED,
            value_tag::NULL => Value::NULL,
            value_tag::TRUE => Value::TRUE,
            value_tag::FALSE => Value::FALSE,
            value_tag::EMPTY if ty == ValueType::Register => Value::EMPTY,
            value_tag::EMPTY => return Err(Refusal::damaged("a hole in a language value")),
            value_tag::REFERENCE => value_of_cell(self.read_cell()?, ty)?,
            value_tag::ACCESSOR if ty == ValueType::Property => Value::from_accessor(self.read_accessor()?),
            value_tag::ACCESSOR => return Err(Refusal::damaged("an accessor outside a property")),
            _ => return Err(Refusal::damaged("a value has an unknown type")),
        })
    }

    fn read_accessor(&mut self) -> Result<Gc<Accessor>, Refusal> {
        let (getter, setter) = (self.read_value()?, self.read_value()?);
        for function in [getter, setter] {
            if !function.is_undefined()
                && !(function.is_object() && class_of(function.as_object()).is_class_of::<FunctionObject>())
            {
                return Err(Refusal::damaged("an accessor has a part that is no function"));
            }
        }
        // NB: The functions may not have their state yet, so this does not ask them whether they are callable.
        let as_function = |value: Value| {
            // SAFETY: The class of the object is one of functions, checked above.
            value
                .is_object()
                .then(|| unsafe { value.as_object().cast_unchecked::<FunctionObject>() })
        };
        Ok(Accessor::create(
            self.vm(),
            as_function(getter),
            as_function(setter),
            None,
        ))
    }

    #[inline]
    fn read_cell(&mut self) -> Result<Gc<CellHeader>, Refusal> {
        Ok(header(self.read_reference()?.0))
    }

    fn read_cell_with_class(&mut self) -> Result<Gc<CellHeader>, Refusal> {
        let cell = self.read_cell()?;
        check_class_of(cell)?;
        Ok(cell)
    }

    fn read_host_defined(
        &mut self,
        name_of_kind: fn(&KindsInHostDefined) -> &'static str,
    ) -> Result<Option<NonNull<c_void>>, Refusal> {
        if !self.read_boolean()? {
            return Ok(None);
        }
        let embedder = embedder().ok_or_else(|| Refusal::damaged("a cell of an embedder where there is none"))?;
        self.read_reference_to(name_of_kind(&embedder.kinds_in_host_defined))
            .map(Some)
    }

    fn read_optional_reference(&mut self) -> Result<Option<Gc<CellHeader>>, Refusal> {
        self.read_boolean()?.then(|| self.read_cell()).transpose()
    }

    fn read_gc<T: GcCell + Extends<CellHeader>>(&mut self) -> Result<Gc<T>, Refusal> {
        let cell = self.read_cell_with_class()?;
        if cell.downcast::<Symbol>().is_some_and(|symbol| symbol.is_private()) {
            return Err(Refusal::damaged("a private name in a public reference"));
        }
        cell.downcast::<T>().ok_or_else(|| {
            Refusal::new(format!(
                "the file is damaged: a field has a {} in place of a {}",
                class_of(cell).name,
                T::CLASS.name
            ))
        })
    }

    fn read_environment(&mut self) -> Result<Option<Gc<Environment>>, Refusal> {
        self.read_boolean()?.then(|| self.read_gc()).transpose()
    }

    #[inline]
    fn cell(&self, kind: &'static Kind, index: u32) -> Result<Gc<CellHeader>, Refusal> {
        self.cells_of(kind)
            .get(index as usize)
            .copied()
            .map(header)
            .ok_or_else(|| Refusal::damaged("a reference is out of bounds"))
    }
    fn install(&mut self, kind: &'static Kind, cells: Vec<Gc<CellHeader>>) -> Result<(), Refusal> {
        // SAFETY: CodeLoader has made the cells for this kind in order.
        unsafe { self.set_cells(kind, cells.into_iter().map(|cell| cell.as_non_null().cast()).collect()) }
    }

    fn read_storage_key(&mut self) -> Result<PropertyKey, Refusal> {
        let word = self.input.unsigned()?;
        let payload =
            u32::try_from(word >> 2).map_err(|_| Refusal::damaged("a property key has too large a number"))?;
        Ok(match word & 3 {
            0 => {
                let key = PropertyKey::from(self.name(payload)?.clone());
                if key.is_number() {
                    return Err(Refusal::damaged("a named property is an index"));
                }
                key
            }
            1 if payload < u32::MAX => PropertyKey::from(payload),
            2 | 3 => {
                // SAFETY: Every cell of the kind is a symbol.
                let symbol = unsafe { self.cell(kinds::SYMBOL, payload)?.cast_unchecked::<Symbol>() };
                if symbol.is_private() != (word & 3 == 3) {
                    return Err(Refusal::damaged("a private name and a public symbol were exchanged"));
                }
                PropertyKey::from(symbol)
            }
            _ => return Err(Refusal::damaged("a property index is out of bounds")),
        })
    }

    fn name(&self, index: u32) -> Result<&Utf16FlyString, Refusal> {
        self.js()
            .names
            .get(index as usize)
            .ok_or_else(|| Refusal::damaged("a name is out of bounds"))
    }

    fn read_name(&mut self) -> Result<Utf16FlyString, Refusal> {
        let index = self.input.index()?;
        self.name(index).cloned()
    }
}

fn load(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    if let Some(embedder) = embedder() {
        (embedder.start_loading)(loader)?;
    }
    // SAFETY: A collection is deferred and the process exits on refusal. Only CodeLoader makes the
    // functions, scripts, modules and environments. All cells are made before any record is read.
    unsafe {
        for kind in [
            kinds::STRING,
            kinds::BIG_INT,
            kinds::REALM,
            kinds::SYMBOL,
            kinds::BUILTIN,
            kinds::GLOBAL_ENVIRONMENT,
        ] {
            loader.make_cells(kind)?;
        }
        let templates = CodeLoader::read(loader)?;
        PropertyListLoader::read(loader)?;
        CodeLoader::make_functions_and_environments(loader)?;
        for &kind in all_kinds() {
            if loader.cells_of(kind).is_empty() {
                loader.make_cells(kind)?;
            }
        }
        PropertyListLoader::find_prototypes(loader)?;
        for &kind in all_kinds() {
            if kind != kinds::BUILTIN && kind != kinds::GLOBAL_ENVIRONMENT {
                loader.read_records(kind)?;
            }
        }
        let weak_entries = loader.take_table(WEAK_ENTRIES);
        loader.read_apart(weak_entries.entries, |loader| {
            super::primitives::read_weak_entries(loader, weak_entries.count, &weak_entries.wire)
        })?;
        CodeLoader::release_code(loader, templates)?;
        super::validation::check_chains(loader)?;
        loader.js().code.check_private_names(loader)?;
        loader.finish(all_kinds())?;
        if let Some(embedder) = embedder() {
            (embedder.finish_loading)(loader)?;
        }
        let realm_of_page = loader.js().realm_of_page;
        loader.set_realm(realm_of_page);
        // NB: The page's changes to the built-in objects come last, when all that they are made of has its state, and when
        //     nothing that finishes an object can get to the page's functions through them.
        loader.read_records(kinds::GLOBAL_ENVIRONMENT)?;
        loader.read_records(kinds::BUILTIN)?;
        super::builtins::finish_patches(loader)?;
        super::validation::check_prototype_chains(loader)?;
    }
    let stored_modules = loader.take_table(STORED_MODULES);
    loader.read_apart(stored_modules.entries, |loader| {
        while !loader.input.is_at_end() {
            let filename = loader.input.name()?.to_owned();
            let module = loader.read_gc()?;
            loader.vm().store_module_of_snapshot(loader.realm(), filename, module);
        }
        Ok(())
    })?;
    let mut flags = loader.take_table(FLAGS_TO_CHECK).entries;
    while !flags.is_at_end() {
        let (kind, index) = (flags.index()?, flags.index()?);
        let (before, class_bits_before) = (
            u16::try_from(flags.unsigned()?).map_err(|_| Refusal::damaged("object flags overflow"))?,
            u8::try_from(flags.unsigned()?).map_err(|_| Refusal::damaged("class bits overflow"))?,
        );
        let object = loader.cell(loader.kind_of_number(kind)?, index)?.downcast::<Object>();
        let object = object.ok_or_else(|| Refusal::damaged("flags are about something that is no object"))?;
        let root_shape_before = flags.name()?;
        let (now, class_bits) = (flags_to_come_to(&object), object.class_bits.get());
        if (now, class_bits) != (before, class_bits_before) {
            return Err(Refusal::new(format!(
                "TEST: {} {index} had flags {before:#x} and {class_bits_before:#x}, and has {now:#x} and {class_bits:#x}",
                class_of(object).name
            )));
        }
        let root_shape = root_shape_to_come_to(object);
        if root_shape != root_shape_before
            && root_shape != ROOT_SHAPE_OF_ONE_OBJECT
            && ![ROOT_SHAPE_OF_ONE_OBJECT, OTHER_ROOT_SHAPE].contains(&root_shape_before)
        {
            return Err(Refusal::new(format!(
                "TEST: {} {index} had {root_shape_before} as its root shape, and has {root_shape}",
                class_of(object).name
            )));
        }
    }
    if !loader.input.is_at_end() {
        return Err(Refusal::damaged("more bytes follow the realm"));
    }
    Ok(())
}

/// Refuses a cell of C++ or of WebAssembly, which has no class, where the file has to have one of the language.
pub(super) fn check_class_of(cell: Gc<CellHeader>) -> Result<(), Refusal> {
    // SAFETY: The loader has only live cells.
    if unsafe { super::block_class_pointer_at(cell.as_ptr().cast()) }.is_null() {
        return Err(Refusal::damaged("a field has a cell that only the embedder knows"));
    }
    Ok(())
}

/// The value that holds a cell, as the language or the interpreter has it.
fn value_of_cell(cell: Gc<CellHeader>, ty: ValueType) -> Result<Value, Refusal> {
    use crate::layout::cell::CellKind;
    check_class_of(cell)?;
    // SAFETY: The kind of a cell says what it is.
    unsafe {
        Ok(match class_of(cell).kind() {
            CellKind::Object => Value::from_object(cell),
            CellKind::PrimitiveString => Value::from_string(cell.cast_unchecked()),
            CellKind::Symbol => {
                let symbol = cell.cast_unchecked::<Symbol>();
                if symbol.is_private() {
                    return Err(Refusal::damaged("a private name in a value"));
                }
                Value::from_symbol(symbol)
            }
            CellKind::BigInt => Value::from_bigint(cell.cast_unchecked()),
            CellKind::Other if ty == ValueType::Register => Value::from_internal_cell(cell),
            _ => return Err(Refusal::damaged("an internal cell outside a register")),
        })
    }
}

/// Loads the state of a file into `realm`, a new one that no script ran in.
///
/// If this refuses, the realm may have some of the state already and must not be used any more.
pub fn load_realm(vm: &Vm, realm: Gc<Realm>, file: &[u8]) -> Result<(), Vec<Refusal>> {
    DeferGc::scope(vm, |defer_gc| load_realm_with(vm, defer_gc, realm, file).map(|_| ()))
}

/// As load_realm(), for an embedder that goes on with cells that nothing else keeps alive yet. Returns its state.
pub fn load_realm_with<'a>(
    vm: &'a Vm,
    defer_gc: &'a DeferGc<'a>,
    realm: Gc<Realm>,
    file: &'a [u8],
) -> Result<Kept<'a>, Vec<Refusal>> {
    let file = super::checked_body(file).map_err(|reason| vec![reason])?;
    let mut input = ByteReader::new(file);
    if input.raw(MAGIC.len()).ok() != Some(&MAGIC[..]) {
        return Err(vec![Refusal::new("this is not a snapshot of this format")]);
    }
    let tables = [super::writer::TABLES, super::code::TABLES].concat();
    let mut loader = Loader::from_input(
        defer_gc,
        core::ptr::from_ref(vm).cast(),
        input,
        &kinds::find_kind,
        &tables,
    )?;
    super::writer::check_forms(&mut loader).map_err(|e| vec![e])?;
    let lengths = super::object::lengths_of_property_lists(&loader).map_err(|e| vec![e])?;
    loader.refuse_unreadable(&mut |input, wire| {
        super::writer::skip_language_type(input, wire, &|list| lengths.get(list as usize).copied())
    })?;
    let names = read_names(loader.take_table(NAMES)).map_err(|e| vec![e])?;
    loader.skip_language_type = |loader, input, wire| {
        super::writer::skip_language_type(input, wire, &|list| loader.js().property_lists.count_of(list))
    };
    loader.set_short_references(&[kinds::STRING, kinds::OBJECT, kinds::ARRAY, kinds::FUNCTION]);
    loader.enter_context = |loader, number| {
        let realm = loader.realm_with_number(number)?;
        loader.set_realm(realm);
        Ok(())
    };
    let context = RealmLoader {
        defer_gc,
        realm,
        realm_of_page: realm,
        embedder_state: Kept::nothing(defer_gc),
        names,
        dense_elements: Vec::new(),
        code: CodeLoader::new(defer_gc),
        property_lists: PropertyListLoader::new(defer_gc),
        builtin_patches: Default::default(),
    };
    loader.context = Kept::new::<RealmLoader<'static>>(defer_gc, context);
    load(&mut loader).map_err(|e| vec![e])?;
    let nothing = Kept::nothing(defer_gc);
    Ok(core::mem::replace(&mut loader.js_mut().embedder_state, nothing))
}

fn read_names(mut table: Table<'_>) -> Result<Vec<Utf16FlyString>, Refusal> {
    let result = (0..table.count)
        .map(|_| Ok(Utf16FlyString::from_utf16_string(&table.entries.text()?)))
        .collect::<Result<_, Refusal>>()?;
    if !table.entries.is_at_end() {
        return Err(Refusal::damaged("extra names"));
    }
    Ok(result)
}

impl Gc<CellHeader> {
    /// # Safety
    ///
    /// The cell must be a T.
    pub unsafe fn cast_unchecked<T>(self) -> Gc<T> {
        // SAFETY: Guaranteed by the caller.
        unsafe { Gc::from_non_null(self.as_non_null().cast()) }
    }
}

impl Gc<Object> {
    /// # Safety
    ///
    /// The object must be a T.
    pub unsafe fn cast_unchecked<T>(self) -> Gc<T> {
        // SAFETY: Guaranteed by the caller.
        unsafe { Gc::from_non_null(self.as_non_null().cast()) }
    }
}
