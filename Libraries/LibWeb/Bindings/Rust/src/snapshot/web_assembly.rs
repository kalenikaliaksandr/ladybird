/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! WebAssembly: the objects of its JavaScript interface, https://webassembly.github.io/spec/js-api/, and what they stand
//! for, the instances of the store, https://webassembly.github.io/spec/core/exec/runtime.html.
//!
//! A module is in the file as the bytes that it was compiled from, once, and is compiled again. An instance is there as
//! what it has: its entities, the references of its element segments, and which of its segments are dropped. Loading does
//! not instantiate the module: no import is read, no segment is copied, and the start function does not run. What follows
//! from the module, such as the functions that it defines, is made again. Those that something refers to have a record,
//! which says whose function it is.
//!
//! Types are in the binary format of the core specification. Those with an index are in one module, which has nothing but
//! types: all types of the store.

use core::ffi::c_void;
use core::marker::PhantomData;
use core::ptr::NonNull;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::rc::Rc;
use std::sync::Arc;

use ak::Utf16String;
use libjs_rust::api::snapshot::{GcCell, Kind, kind_by_hand, kind_of_embedder_cell};
use libjs_rust::api::{DeferGc, Deferred, EmbedderCell, EmbedderClass, EmbedderValue, Object, Trace, Visitor, Vm};
use libwasm_engine::encoder;
use libwasm_engine::parser;
use libwasm_engine::reader::Reader;
use libwasm_engine::runtime::entity::{Entity, Handle};
use libwasm_engine::runtime::gc::ObjectContents;
use libwasm_engine::runtime::memory::MemoryInstance;
use libwasm_engine::runtime::restoring::{Hierarchy, InstanceState};
use libwasm_engine::runtime::{
    FunctionInstance, FunctionKind, GlobalInstance, Instance as CoreInstance, InstanceAddress, Store, TableInstance,
    TagInstance, Value as WasmValue,
};
use libwasm_engine::types::{GlobalType, HeapType, Limits, MemoryType, RefType, TableType, ValType};

use super::groups::{Group, KeptByStandard, NOTHING, RealmOfObjects, object};
use super::interfaces::{interface, internal};
use super::prelude::*;
use super::{page_loader, page_writer};
use crate::bindings::interface::Wrapped;
use crate::bindings::world::StoredValue;
use crate::web_assembly::exported_function::HostFunctionOfFile;
use crate::web_assembly::gc_object::{create_exported_gc_object_in_realm, exported_gc_object_address};
use crate::web_assembly::instance::value_type_in_store;
use crate::web_assembly::tag::Tag;
use crate::web_assembly::values::{host_reference_of, value_of_host_reference};
use crate::web_assembly::web_assembly::WebAssemblyCompileOptions;
use crate::web_assembly::{Agent, CellReference, CompiledModule, EntityRef, host_object};

pub(super) const GROUP: Group = Group {
    kinds: &[
        // NB: They are properties of the namespace object, not of the global object.
        interface::<crate::web_assembly::exception::Exception>("WebAssembly.Exception"),
        interface::<crate::web_assembly::global::Global>("WebAssembly.Global"),
        interface::<crate::web_assembly::instance::Instance>("WebAssembly.Instance"),
        interface::<crate::web_assembly::memory::Memory>("WebAssembly.Memory"),
        interface::<crate::web_assembly::module::Module>("WebAssembly.Module"),
        interface::<crate::web_assembly::suspending::Suspending>("WebAssembly.Suspending"),
        interface::<crate::web_assembly::table::Table>("WebAssembly.Table"),
        interface::<Tag>("WebAssembly.Tag"),
        internal::<WebAssemblyCompileOptions>("WebAssemblyCompileOptions"),
    ],
    realms: &[RealmOfObjects {
        class: || <EmbedderCell<Wrapped<Tag>> as GcCell>::CLASS,
        // NB: Every realm has an object of its own for the JavaScript exception tag.
        realm_of: |cell| Some(object::<Tag>(cell).main_world_wrapper()?.shape().realm()),
    }],
    kept_by_standards: &[KeptByStandard {
        // WebAssembly.JSTag, which is the same object for as long as the realm lives.
        class: || <EmbedderCell<Wrapped<Tag>> as GcCell>::CLASS,
        is_kept: |cell| is_js_tag(object::<Tag>(cell).address()) && object::<Tag>(cell).main_world_wrapper().is_some(),
    }],
    made_again: &[
        // What stands for a value of script that is no cell. The references to it are written as that value.
        "ExternValueBox",
        "PromisingCall",
        "WebAssembly function",
        "WebAssembly runtime type",
        "WebAssembly store",
        "WebAssembly tag",
        "WebAssemblyCompileJob",
        "WebAssemblyImports",
    ],
    what_would_be_lost: &[
        ("PromisingCall", |_| {
            Some("SuspendedWebAssemblyCall: a call of a promising function that waits".to_string())
        }),
        ("WebAssembly function", |cell| {
            // NB: The instance of the module that defines the function makes it again. Its record leads to those that have an
            //     object of script.
            let function = entity_of_cell::<FunctionInstance>(cell);
            // SAFETY: The cell is a live function.
            let is_defined = matches!(unsafe { function.get() }.kind, FunctionKind::Wasm { .. });
            let is_lost = !is_defined || host_object::<c_void>(cell.as_ptr().cast()).is_some();
            is_lost.then(|| "a WebAssembly function that nothing in the page's file would tell".to_string())
        }),
        ("WebAssembly tag", |cell| {
            let is_lost = !is_js_tag(entity_of_cell(cell));
            is_lost.then(|| "a WebAssembly tag that nothing in the page's file would tell".to_string())
        }),
        ("WebAssemblyCompileJob", |_| {
            Some("the compilation of a WebAssembly module: is under way".to_string())
        }),
        ("WebAssemblyImports", |_| {
            Some("the instantiation of a WebAssembly module: is under way".to_string())
        }),
    ],
    ..NOTHING
};

/// The kinds of what the engine has, in the order in which their cells are made and read. Each may look at what those
/// before it have. The objects of the interfaces come after them.
pub(super) static KINDS: [&Kind; 13] = [
    &TYPES,
    &MODULE,
    &JS_TAG,
    &TAG,
    &FUNCTION,
    &MEMORY,
    &TABLE,
    &GLOBAL,
    &EXCEPTION,
    &STRUCT,
    &ARRAY,
    &INSTANCE,
    &EXPORTED_GC_OBJECT,
];

static TYPES: Kind = kind_by_hand::<TypesKind>();
static MODULE: Kind = kind_of_embedder_cell::<ModuleOfFile>("WebAssembly module", |_, _| Ok(()));
static JS_TAG: Kind = kind_by_hand::<ByState<JsTag>>();
static TAG: Kind = kind_by_hand::<ByState<SavedTag>>();
static FUNCTION: Kind = kind_by_hand::<ByState<SavedFunction>>();
static MEMORY: Kind = kind_by_hand::<MemoryKind>();
static TABLE: Kind = kind_by_hand::<ByState<SavedTable>>();
static GLOBAL: Kind = kind_by_hand::<ByState<SavedGlobal>>();
static EXCEPTION: Kind = kind_by_hand::<ByState<SavedException>>();
static STRUCT: Kind = kind_by_hand::<StructKind>();
static ARRAY: Kind = kind_by_hand::<ArrayKind>();
static INSTANCE: Kind = kind_by_hand::<ByState<SavedInstance>>();
static EXPORTED_GC_OBJECT: Kind = kind_by_hand::<ExportedGcObjectKind>();

/// The kind of a cell that has no class in Rust, if it is one of the engine, by the name of its class.
pub(super) fn kind_of_cell(cell: Gc<CellHeader>, name: &str) -> Option<&'static Kind> {
    Some(match name {
        "WebAssembly exception" => &EXCEPTION,
        "WebAssembly function" => &FUNCTION,
        "WebAssembly global" => &GLOBAL,
        "WebAssembly instance" => &INSTANCE,
        "WebAssembly memory" => &MEMORY,
        "WebAssembly object" if contents_of(cell).is_array() => &ARRAY,
        "WebAssembly object" => &STRUCT,
        "WebAssembly table" => &TABLE,
        "WebAssembly tag" if is_js_tag(entity_of_cell(cell)) => &JS_TAG,
        "WebAssembly tag" => &TAG,
        _ => return None,
    })
}

/// The kind of an object of script that is no wrapper of an interface, if it is one of WebAssembly.
pub(super) fn kind_of_object(object: Gc<Object>) -> Option<&'static Kind> {
    exported_gc_object_address(object).map(|_| &EXPORTED_GC_OBJECT)
}

/// What a page that is written has of WebAssembly beside the cells themselves.
pub(super) struct WriterState<'a> {
    types: Option<Gc<EmbedderCell<TypesOfFile>>>,
    modules: Deferred<'a, Vec<(CompiledModule, Gc<EmbedderCell<ModuleOfFile>>)>>,
    fields: HashMap<u32, Rc<[ValType]>>,
}

impl<'a> WriterState<'a> {
    pub(super) fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            types: None,
            modules: defer_gc.cover(Vec::new()),
            fields: HashMap::new(),
        }
    }
}

#[derive(Default)]
pub(super) struct LoaderState {
    /// The identity that each type of the file has in this store.
    identities: Option<Vec<u32>>,
    /// The functions of instances that are still to be made, by the address of the instance and the index of the function.
    functions: HashMap<InstanceAddress, HashMap<u32, Handle<FunctionInstance>>>,
    fields: HashMap<u32, Rc<[ValType]>>,
}

fn is_js_tag(tag: Handle<TagInstance>) -> bool {
    tag == Agent::current().js_tag()
}

fn cell_from_engine(cell: *mut u8) -> Gc<CellHeader> {
    // SAFETY: The engine has live cells of the heap, which are never null.
    unsafe { Gc::from_non_null(NonNull::new_unchecked(cell.cast())) }
}

fn entity_of_cell<T: Entity>(cell: Gc<CellHeader>) -> Handle<T> {
    // SAFETY: The callers know by the kind of the cell what it is, or will be.
    unsafe { Handle::of_cell(cell.as_ptr().cast()) }
}

fn contents_of(cell: Gc<CellHeader>) -> ObjectContents {
    // SAFETY: The callers know that the cell is a struct or an array, which stays alive while a page is written or loaded.
    unsafe { ObjectContents::of(cell.as_ptr() as u64) }
}

fn store(vm: &Vm) -> &mut Store {
    Agent::the(vm).store()
}

fn as_damaged(mismatch: &'static str) -> Refusal {
    Refusal::damaged(mismatch)
}

/// A cell of one of the kinds.
fn read_cell_of(loader: &mut Loader<'_>, kinds: &[&Kind]) -> Result<Gc<CellHeader>, Refusal> {
    let (cell, kind) = loader.read_reference()?;
    if !kinds.iter().any(|expected| core::ptr::eq(*expected, kind)) {
        return Err(Refusal::damaged(&format!(
            "a field has a {} in place of a {}",
            kind.name, kinds[0].name
        )));
    }
    Ok(cell_from_engine(cell.as_ptr().cast()))
}

/// An object of script that stands for a cell stays the same for as long as the cell lives, so the page can still get to
/// it, and to what script did to it.
fn reference_host_object(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
    if let Some(object) = host_object::<CellHeader>(cell.as_ptr().cast()) {
        writer.enter_field("object of script");
        writer.reference(object);
    }
}

/// Which kinds the entities are of.
pub(crate) trait EntityOfFile: Entity {
    fn kinds() -> &'static [&'static Kind];
}

macro_rules! entities_of_file {
    ($($entity:ty: $($kind:ident),+;)*) => {
        $(impl EntityOfFile for $entity {
            fn kinds() -> &'static [&'static Kind] {
                static KINDS_OF_ENTITY: &[&Kind] = &[$(&$kind),+];
                KINDS_OF_ENTITY
            }
        })*
    };
}

entities_of_file! {
    CoreInstance: INSTANCE;
    FunctionInstance: FUNCTION;
    GlobalInstance: GLOBAL;
    MemoryInstance: MEMORY;
    TableInstance: TABLE;
    TagInstance: TAG, JS_TAG;
}

impl<T: EntityOfFile + 'static> SnapshotField for EntityRef<T> {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_cell(cell_from_engine(self.0.cell()));
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(Self(entity_of_cell(read_cell_of(loader, T::kinds())?)))
    }
}

/// A struct or an array, by its reference.
#[derive(Clone, Copy, Trace)]
struct ObjectRef(CellReference);

/// An exception, by its reference.
#[derive(Clone, Copy, Trace)]
pub(crate) struct ExceptionRef(pub(crate) CellReference);

macro_rules! references_of_file {
    ($($reference:ident: $($kind:ident),+;)*) => {
        $(impl SnapshotField for $reference {
            fn wire() -> Wire {
                Wire::Reference
            }

            fn write(&self, writer: &mut Writer<'_>) {
                writer.write_cell(cell_from_engine(self.0.0 as *mut u8));
            }

            fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
                Ok(Self(CellReference(read_cell_of(loader, &[$(&$kind),+])?.as_ptr() as u64)))
            }
        })*
    };
}

references_of_file! {
    ExceptionRef: EXCEPTION;
    ObjectRef: STRUCT, ARRAY;
}

// Types.

/// All types of the store as a module, which exists while a page is written or loaded.
struct TypesOfFile {
    bytes: Vec<u8>,
}

static TYPES_CLASS: EmbedderClass<TypesOfFile> = EmbedderClass::new("WebAssemblyTypesOfFile");

impl EmbedderValue for TypesOfFile {
    const CLASS: &'static EmbedderClass<Self> = &TYPES_CLASS;
}

// SAFETY: There are only bytes.
unsafe impl Trace for TypesOfFile {
    fn trace<'c>(&'c self, _: &mut Visitor<'c>) {}
}

struct TypesKind;

impl KindByHand for TypesKind {
    const NAME: &'static str = "WebAssembly types";
    const FIELD_COUNT: usize = 0;

    fn head() -> Wire {
        // The module of all types, in the binary format.
        Wire::Bytes
    }

    fn fields(_: &mut Vec<Field>) {}

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        // SAFETY: The kind has cells of the class only.
        let types = unsafe { cell.cast_unchecked::<EmbedderCell<TypesOfFile>>() };
        // NB: Structs and arrays are made with their types, before there are records.
        writer.write_head(|writer| writer.write_bytes(&types.bytes));
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let vm = loader.vm();
        let bytes = loader.read_bytes()?;
        let module = libwasm_engine::compile(bytes)
            .map_err(|error| Refusal::new(format!("this build does not accept the WebAssembly types: {error}")))?;
        let identities = store(vm).module_type_identities(&module);
        if page_loader(loader)
            .web_assembly
            .identities
            .replace(identities)
            .is_some()
        {
            return Err(Refusal::damaged("it has the WebAssembly types twice"));
        }
        let types = TYPES_CLASS.allocate(vm, |_| TypesOfFile { bytes: Vec::new() });
        Ok(types.upcast())
    }

    fn read_field(_: Gc<CellHeader>, _: usize, _: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        Ok(())
    }
}

/// Has the file have the types that numbers of types are about.
fn meet_types(writer: &mut Writer<'_>) {
    if writer.is_searching() {
        return;
    }
    let vm = writer.vm();
    let types = page_writer(writer).web_assembly.types.get_or_insert_with(|| {
        let bytes = store(vm).types_as_module();
        TYPES_CLASS.allocate(vm, |_| TypesOfFile { bytes })
    });
    let types = types.as_non_null().cast();
    writer.reference_to(types, Some(&TYPES));
}

/// The identity that a type of the file has in this store.
fn identity_of_type(loader: &mut Loader<'_>, number: u32) -> Result<u32, Refusal> {
    let identities = page_loader(loader).web_assembly.identities.as_ref();
    identities
        .and_then(|identities| identities.get(number as usize))
        .copied()
        .ok_or_else(|| Refusal::damaged("it has no WebAssembly type with the number"))
}

/// The identity of a type in the store, which is its index in the module of all types.
#[derive(Clone, Copy)]
pub(crate) struct TypeNumber(pub(crate) u32);

impl SnapshotField for TypeNumber {
    fn wire() -> Wire {
        Wire::Unsigned
    }

    fn write(&self, writer: &mut Writer<'_>) {
        meet_types(writer);
        writer.write_unsigned(u64::from(self.0));
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let number = loader.read_index()?;
        identity_of_type(loader, number).map(Self)
    }
}

fn as_unreadable(_: libwasm_engine::Error) -> Refusal {
    Refusal::damaged("a WebAssembly type is none")
}

/// A type of values, in the binary format.
#[derive(Clone, Copy)]
struct SavedValueType(ValType);

impl SnapshotField for SavedValueType {
    fn wire() -> Wire {
        Wire::Bytes
    }

    fn write(&self, writer: &mut Writer<'_>) {
        if let ValType::Ref(RefType {
            heap: HeapType::Concrete(_),
            ..
        }) = self.0
        {
            meet_types(writer);
        }
        let mut bytes = Vec::new();
        encoder::encode_value_type(self.0, &mut bytes);
        writer.write_bytes(&bytes);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let mut reader = Reader::new(loader.read_bytes()?);
        let ty = parser::parse_value_type(&mut reader).map_err(as_unreadable)?;
        if !reader.is_at_end() {
            return Err(Refusal::damaged("a WebAssembly type is too long"));
        }
        let ValType::Ref(RefType {
            nullable,
            heap: HeapType::Concrete(number),
        }) = ty
        else {
            return Ok(Self(ty));
        };
        let heap = HeapType::Concrete(identity_of_type(loader, number)?);
        Ok(Self(ValType::Ref(RefType { nullable, heap })))
    }
}

/// The limits of a memory or a table, in the binary format of those of a memory. The minimum is the size it has now.
struct SavedLimits(Limits);

impl SnapshotField for SavedLimits {
    fn wire() -> Wire {
        Wire::Bytes
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let mut bytes = Vec::new();
        encoder::encode_limits(&self.0, &mut bytes);
        writer.write_bytes(&bytes);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let mut reader = Reader::new(loader.read_bytes()?);
        let limits = parser::parse_limits(&mut reader, true).map_err(as_unreadable)?;
        if !reader.is_at_end() {
            return Err(Refusal::damaged("the limits of a memory or a table are too long"));
        }
        Ok(Self(limits))
    }
}

// Values. https://webassembly.github.io/spec/core/exec/runtime.html#values

#[derive(Clone, Copy, Snapshot, Trace)]
enum SavedReference {
    #[snapshot("ref.null")]
    Null,
    #[snapshot("ref.func")]
    Function {
        #[snapshot("function")]
        function: EntityRef<FunctionInstance>,
    },
    #[snapshot("ref.i31")]
    I31 {
        #[snapshot("value")]
        value: u32,
    },
    /// https://webassembly.github.io/spec/js-api/#host-value-cache
    #[snapshot("ref.host")]
    Host {
        #[snapshot("value")]
        value: StoredValue,
    },
    #[snapshot("ref.struct or ref.array")]
    Object {
        #[snapshot("object")]
        object: ObjectRef,
    },
    #[snapshot("ref.exn")]
    Exception {
        #[snapshot("exception")]
        exception: ExceptionRef,
    },
}

impl SavedReference {
    fn of(store: &Store, reference: u64, hierarchy: Hierarchy) -> Self {
        match hierarchy {
            _ if reference == 0 => Self::Null,
            Hierarchy::Function => Self::Function {
                function: EntityRef(
                    store
                        .function_from_reference(reference)
                        .expect("the reference is not null"),
                ),
            },
            Hierarchy::Exception => Self::Exception {
                exception: ExceptionRef(CellReference(reference)),
            },
            Hierarchy::AnyOrExtern if reference & 1 != 0 => Self::I31 {
                value: (reference >> 1) as u32,
            },
            Hierarchy::AnyOrExtern if reference & 2 != 0 => Self::Host {
                value: StoredValue::from_snapshot(value_of_host_reference(reference)),
            },
            Hierarchy::AnyOrExtern => Self::Object {
                object: ObjectRef(CellReference(reference)),
            },
        }
    }

    /// The reference as the engine has it. Whether it is of the type itself shows once everything has its state.
    fn into_reference(self, vm: &Vm, hierarchy: Hierarchy) -> Result<u64, Refusal> {
        Ok(match (self, hierarchy) {
            (Self::Null, _) => 0,
            (Self::Function { function }, Hierarchy::Function) => store(vm).function_reference(function.0),
            (Self::Exception { exception }, Hierarchy::Exception) => exception.0.0,
            (Self::I31 { value }, Hierarchy::AnyOrExtern) if value <= 0x7fff_ffff => u64::from(value) << 1 | 1,
            (Self::Host { value }, Hierarchy::AnyOrExtern) => host_reference_of(vm, value.raw_for_snapshot()),
            (Self::Object { object }, Hierarchy::AnyOrExtern) => object.0.0,
            _ => {
                return Err(Refusal::damaged(
                    "a WebAssembly reference is of another hierarchy than its type",
                ));
            }
        })
    }
}

fn saved_references(store: &Store, _: &DeferGc<'_>, references: &[u64], ty: RefType) -> Vec<SavedReference> {
    let hierarchy = store.hierarchy_of(ty);
    let references = references.iter();
    references
        .map(|&reference| SavedReference::of(store, reference, hierarchy))
        .collect()
}

fn into_references(vm: &Vm, _: &DeferGc<'_>, saved: Vec<SavedReference>, ty: RefType) -> Result<Vec<u64>, Refusal> {
    let hierarchy = store(vm).hierarchy_of(ty);
    let saved = saved.into_iter();
    saved.map(|reference| reference.into_reference(vm, hierarchy)).collect()
}

#[derive(Clone, Copy, Snapshot, Trace)]
enum SavedValue {
    #[snapshot("i32")]
    I32 {
        #[snapshot("value")]
        value: i32,
    },
    #[snapshot("i64")]
    I64 {
        #[snapshot("value")]
        value: i64,
    },
    // NB: The bits of a NaN say which one it is.
    #[snapshot("f32")]
    F32 {
        #[snapshot("bits")]
        bits: u32,
    },
    #[snapshot("f64")]
    F64 {
        #[snapshot("bits")]
        bits: u64,
    },
    #[snapshot("v128")]
    V128 {
        #[snapshot("low bits")]
        low: u64,
        #[snapshot("high bits")]
        high: u64,
    },
    #[snapshot("reference")]
    Reference {
        #[snapshot("reference")]
        reference: SavedReference,
    },
}

impl SavedValue {
    fn of(store: &Store, value: WasmValue, ty: ValType) -> Self {
        match (value, ty) {
            (WasmValue::I32(value), _) => Self::I32 { value },
            (WasmValue::I64(value), _) => Self::I64 { value },
            (WasmValue::F32(bits), _) => Self::F32 { bits },
            (WasmValue::F64(bits), _) => Self::F64 { bits },
            (WasmValue::V128(bits), _) => Self::V128 {
                low: bits as u64,
                high: (bits >> 64) as u64,
            },
            (WasmValue::Ref(reference), ValType::Ref(ty)) => Self::Reference {
                reference: SavedReference::of(store, reference, store.hierarchy_of(ty)),
            },
            (WasmValue::Ref(_), _) => unreachable!("only a type of references has references"),
        }
    }

    fn into_value(self, vm: &Vm, ty: ValType) -> Result<WasmValue, Refusal> {
        let value = match (self, ty) {
            (Self::I32 { value }, _) => WasmValue::I32(value),
            (Self::I64 { value }, _) => WasmValue::I64(value),
            (Self::F32 { bits }, _) => WasmValue::F32(bits),
            (Self::F64 { bits }, _) => WasmValue::F64(bits),
            (Self::V128 { low, high }, _) => WasmValue::V128(u128::from(low) | u128::from(high) << 64),
            (Self::Reference { reference }, ValType::Ref(ty)) => {
                WasmValue::Ref(reference.into_reference(vm, store(vm).hierarchy_of(ty))?)
            }
            (Self::Reference { .. }, _) => return Err(Refusal::damaged("a WebAssembly number is a reference")),
        };
        if !value.matches(ty) {
            return Err(Refusal::damaged("a WebAssembly value is of another type"));
        }
        Ok(value)
    }
}

// Modules.

/// A module as the file has it, which exists while a page is written or loaded.
struct ModuleOfFile {
    module: CompiledModule,
}

static MODULE_CLASS: EmbedderClass<ModuleOfFile> = EmbedderClass::new("WebAssemblyModuleOfFile");

impl EmbedderValue for ModuleOfFile {
    const CLASS: &'static EmbedderClass<Self> = &MODULE_CLASS;
}

// SAFETY: A module has no cells.
unsafe impl Trace for ModuleOfFile {
    fn trace<'c>(&'c self, _: &mut Visitor<'c>) {}
}

impl SnapshotField for ModuleOfFile {
    fn wire() -> Wire {
        Wire::Record(vec![Field::new("[[Bytes]]", Wire::Bytes)])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_bytes(&self.module.original_bytes());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let start = std::time::Instant::now();
        let bytes = loader.read_bytes()?;
        // NB: The page was allowed to compile them.
        let module = libwasm_engine::compile_owned(bytes.into())
            .map_err(|error| Refusal::new(format!("this build does not accept a WebAssembly module: {error}")))?;
        if std::env::var_os("LADYBIRD_MEASURE_PAGE").is_some() {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "PAGE SNAPSHOT: a WebAssembly module of {} bytes compiled in {elapsed:.1} ms",
                bytes.len()
            );
        }
        Ok(Self {
            module: Arc::new(module),
        })
    }
}

/// A module that a record refers to. The file has the bytes of equal modules once.
pub(crate) struct ModuleRef(pub(crate) CompiledModule);

impl SnapshotField for ModuleRef {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let vm = writer.vm();
        let modules = &mut page_writer(writer).web_assembly.modules;
        let is_equal = |other: &CompiledModule| {
            Arc::ptr_eq(other, &self.0)
                || other.bytes == self.0.bytes && other.was_compiled_from(&self.0.original_bytes())
        };
        let known = modules.iter().find(|(other, _)| is_equal(other)).map(|(_, cell)| *cell);
        let cell = known.unwrap_or_else(|| {
            let module = self.0.clone();
            let cell = MODULE_CLASS.allocate(vm, |_| ModuleOfFile { module });
            modules.push((self.0.clone(), cell));
            cell
        });
        writer.write_reference_of_kind(cell.as_non_null().cast(), &MODULE);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let cell = read_cell_of(loader, &[&MODULE])?;
        // SAFETY: The kind has cells of the class only, and all modules are read before what refers to them.
        let module = unsafe { cell.cast_unchecked::<EmbedderCell<ModuleOfFile>>() };
        Ok(Self(module.module.clone()))
    }
}

// The instances of the store.

/// The state of a cell of the engine.
trait StateOfCell: SnapshotField {
    const NAME: &'static str;

    fn of(vm: &Vm, defer_gc: &DeferGc<'_>, cell: Gc<CellHeader>) -> Result<Self, &'static str>;

    fn make(vm: &Vm) -> Gc<CellHeader>;

    fn restore(self, cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal>;

    /// Whether what the cell refers to is of the types that it has to be of, once everything has its state.
    fn check(_: &Vm, _: Gc<CellHeader>) -> bool {
        true
    }

    /// Has the walk go on to what is not in the state.
    fn reference_others(_: &mut Writer<'_>, _: Gc<CellHeader>) {}
}

struct ByState<S>(PhantomData<S>);

impl<S: StateOfCell> KindByHand for ByState<S> {
    const NAME: &'static str = S::NAME;
    const FIELD_COUNT: usize = 1;

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("state", S::wire()));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        writer.enter_field("state");
        match S::of(writer.vm(), writer.defer_gc(), cell) {
            Ok(state) => state.write(writer),
            Err(what) => writer.refuse(what),
        }
        S::reference_others(writer, cell);
        reference_host_object(writer, cell);
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        Ok(S::make(loader.vm()))
    }

    fn read_field(cell: Gc<CellHeader>, _: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        S::read(loader, wire)?.restore(cell, loader)
    }

    fn after_load(cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        if !S::check(loader.vm(), cell) {
            return Err(Refusal::damaged(&format!(
                "a {} refers to something of another type",
                S::NAME
            )));
        }
        Ok(())
    }
}

fn unfilled_cell<T: Entity>(vm: &Vm) -> Gc<CellHeader> {
    cell_from_engine(store(vm).allocate_unfilled::<T>().cell())
}

/// The JavaScript exception tag, which every agent has. https://webassembly.github.io/spec/js-api/#javascript-exception-tag
#[derive(Snapshot)]
struct JsTag {}

impl StateOfCell for JsTag {
    const NAME: &'static str = "WebAssembly JavaScript exception tag";

    fn of(_: &Vm, _: &DeferGc<'_>, _: Gc<CellHeader>) -> Result<Self, &'static str> {
        Ok(Self {})
    }

    fn make(vm: &Vm) -> Gc<CellHeader> {
        cell_from_engine(Agent::the(vm).js_tag().cell())
    }

    fn restore(self, _: Gc<CellHeader>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        Ok(())
    }
}

/// https://webassembly.github.io/spec/core/exec/runtime.html#tag-instances
#[derive(Snapshot)]
struct SavedTag {
    #[snapshot("type")]
    ty: TypeNumber,
}

impl StateOfCell for SavedTag {
    const NAME: &'static str = "WebAssembly tag";

    fn of(vm: &Vm, _: &DeferGc<'_>, cell: Gc<CellHeader>) -> Result<Self, &'static str> {
        let tag = store(vm).tag(entity_of_cell(cell));
        Ok(Self {
            ty: TypeNumber(tag.type_identity),
        })
    }

    fn make(vm: &Vm) -> Gc<CellHeader> {
        unfilled_cell::<TagInstance>(vm)
    }

    fn restore(self, cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let restored = store(loader.vm()).restore_tag(entity_of_cell(cell), self.ty.0);
        restored.map_err(as_damaged)
    }
}

/// https://webassembly.github.io/spec/core/exec/runtime.html#function-instances
#[derive(Snapshot)]
enum SavedFunction {
    #[snapshot("defined by a module")]
    Defined {
        #[snapshot("module instance")]
        instance: EntityRef<CoreInstance>,
        #[snapshot("function index")]
        index: u32,
    },
    #[snapshot("host function")]
    Host {
        #[snapshot("type")]
        ty: TypeNumber,
        #[snapshot("code")]
        code: HostFunctionOfFile,
    },
    /// https://webassembly.github.io/spec/js-api/#builtins
    #[snapshot("builtin")]
    Builtin {
        #[snapshot("set")]
        set: Utf16String,
        #[snapshot("name")]
        name: Utf16String,
    },
}

impl StateOfCell for SavedFunction {
    const NAME: &'static str = "WebAssembly function";

    fn of(vm: &Vm, _: &DeferGc<'_>, cell: Gc<CellHeader>) -> Result<Self, &'static str> {
        let function = store(vm).function(entity_of_cell(cell));
        let host = match &function.kind {
            FunctionKind::Wasm { index, instance, .. } => {
                return Ok(Self::Defined {
                    instance: EntityRef(*instance),
                    index: *index,
                });
            }
            FunctionKind::Host(host) => host,
        };
        if let Some((set, name)) = crate::web_assembly::builtins::name_of_builtin_function(&**host) {
            let [set, name] = [set, name].map(Utf16String::from_utf8);
            return Ok(Self::Builtin { set, name });
        }
        let code =
            HostFunctionOfFile::of(&**host).ok_or("a host function of WebAssembly that is not in snapshots yet")?;
        Ok(Self::Host {
            ty: TypeNumber(function.header.type_identity),
            code,
        })
    }

    fn make(vm: &Vm) -> Gc<CellHeader> {
        unfilled_cell::<FunctionInstance>(vm)
    }

    fn restore(self, cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let vm = loader.vm();
        let function = entity_of_cell(cell);
        let (ty, callback) = match self {
            Self::Defined { instance, index } => {
                // NB: The record of the instance makes the function.
                let functions = &mut page_loader(loader).web_assembly.functions;
                return match functions.entry(instance.0).or_default().entry(index) {
                    Entry::Vacant(entry) => {
                        entry.insert(function);
                        Ok(())
                    }
                    Entry::Occupied(_) => Err(Refusal::damaged("it has a WebAssembly function twice")),
                };
            }
            Self::Host { ty, code } => {
                let ty = store(vm).function_type_with_identity(ty.0).cloned();
                let ty = ty.ok_or_else(|| Refusal::damaged("the type of a function is none of functions"))?;
                return code.restore_to(vm, loader.defer_gc(), function, ty).map_err(as_damaged);
            }
            Self::Builtin { set, name } => {
                let (set, name) = (to_utf8(&set), to_utf8(&name));
                crate::web_assembly::builtins::builtin_function_with_name(vm, &set, &name)
                    .ok_or_else(|| Refusal::new(format!("this build has no WebAssembly builtin {set}/{name}")))?
            }
        };
        let restored = store(vm).restore_host_function(function, ty, callback);
        restored.map_err(as_damaged)
    }
}

/// https://webassembly.github.io/spec/core/exec/runtime.html#memory-instances
struct MemoryKind;

/// Memory that is zero is left out in pieces of this size.
const PIECE_OF_MEMORY: usize = 4096;

/// Not more bytes than a file has in one piece.
const LONGEST_RUN: usize = 64 << 20;

/// Where the bytes of a memory are not zero, in pieces.
fn runs_of_bytes(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (index, piece) in bytes.chunks(PIECE_OF_MEMORY).enumerate() {
        let (words, rest) = piece.as_chunks::<16>();
        if words.iter().all(|word| u128::from_ne_bytes(*word) == 0) && rest.iter().all(|byte| *byte == 0) {
            continue;
        }
        let start = index * PIECE_OF_MEMORY;
        match runs.last_mut() {
            Some((from, length)) if *from + *length == start && *length < LONGEST_RUN => *length += piece.len(),
            _ => runs.push((start, piece.len())),
        }
    }
    runs
}

impl KindByHand for MemoryKind {
    const NAME: &'static str = "WebAssembly memory";
    const FIELD_COUNT: usize = 2;

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("limits", SavedLimits::wire()));
        fields.push(Field::new(
            "bytes that are not zero",
            Wire::list(Wire::Record(vec![
                Field::new("address", Wire::Unsigned),
                Field::new("bytes", Wire::Bytes),
            ])),
        ));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let memory = store(writer.vm()).memory(entity_of_cell(cell));
        if memory.shared().is_some_and(|shared| Arc::strong_count(shared) != 1) {
            writer.refuse("a shared WebAssembly memory that a worker, or another WebAssembly.Memory, has as well");
        }
        if !writer.is_searching() {
            let limits = Limits {
                min: memory.pages(),
                ..memory.ty.limits
            };
            SavedLimits(limits).write(writer);
            // NB: No other agent has the memory, and no code of this one runs.
            let bytes = memory.bytes();
            let runs = runs_of_bytes(bytes);
            writer.write_unsigned(runs.len() as u64);
            for (start, length) in runs {
                writer.write_unsigned(start as u64);
                writer.write_bytes(&bytes[start..start + length]);
            }
        }
        reference_host_object(writer, cell);
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        Ok(unfilled_cell::<MemoryInstance>(loader.vm()))
    }

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        let vm = loader.vm();
        let address: Handle<MemoryInstance> = entity_of_cell(cell);
        if index == 0 {
            let SavedLimits(limits) = SavedLimits::read(loader, wire)?;
            let restored = store(vm).restore_memory(address, MemoryType { limits });
            return restored.map_err(as_damaged);
        }
        if !address.is_filled() {
            return Err(Refusal::damaged("a WebAssembly memory has bytes and no limits"));
        }
        for _ in 0..loader.read_count()? {
            let start = loader.read_unsigned()? as usize;
            let bytes = loader.read_bytes()?;
            let memory = store(vm).memory_mut(address);
            if start.checked_add(bytes.len()).is_none_or(|end| end > memory.size()) {
                return Err(Refusal::damaged("a WebAssembly memory has bytes past its end"));
            }
            memory.write(start, bytes);
        }
        Ok(())
    }
}

/// https://webassembly.github.io/spec/core/exec/runtime.html#table-instances
#[derive(Snapshot, Trace)]
struct SavedTable {
    #[gc(untraced)]
    #[snapshot("type of the elements")]
    element: SavedValueType,
    #[gc(untraced)]
    #[snapshot("limits")]
    limits: SavedLimits,
    #[snapshot("elements")]
    elements: Vec<SavedReference>,
}

impl StateOfCell for SavedTable {
    const NAME: &'static str = "WebAssembly table";

    fn of(vm: &Vm, defer_gc: &DeferGc<'_>, cell: Gc<CellHeader>) -> Result<Self, &'static str> {
        let store = store(vm);
        let table = store.table(entity_of_cell(cell));
        Ok(Self {
            element: SavedValueType(ValType::Ref(table.ty.element)),
            limits: SavedLimits(Limits {
                min: table.elements.len() as u64,
                ..table.ty.limits
            }),
            elements: saved_references(store, defer_gc, &table.elements, table.ty.element),
        })
    }

    fn make(vm: &Vm) -> Gc<CellHeader> {
        unfilled_cell::<TableInstance>(vm)
    }

    fn restore(self, cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let vm = loader.vm();
        let Self {
            element: SavedValueType(ValType::Ref(element)),
            limits: SavedLimits(limits),
            elements,
        } = self
        else {
            return Err(Refusal::damaged("a WebAssembly table has numbers"));
        };
        if limits.min != elements.len() as u64 {
            return Err(Refusal::damaged("a WebAssembly table has another size than elements"));
        }
        let elements = into_references(vm, loader.defer_gc(), elements, element)?;
        let restored = store(vm).restore_table(entity_of_cell(cell), TableType { element, limits }, elements);
        restored.map_err(as_damaged)
    }

    fn check(vm: &Vm, cell: Gc<CellHeader>) -> bool {
        let store = store(vm);
        let table = store.table(entity_of_cell(cell));
        let mut elements = table.elements.iter();
        elements.all(|&reference| store.check_reference(reference, table.ty.element))
    }
}

/// https://webassembly.github.io/spec/core/exec/runtime.html#global-instances
#[derive(Snapshot, Trace)]
struct SavedGlobal {
    #[gc(untraced)]
    #[snapshot("type of the value")]
    ty: SavedValueType,
    #[snapshot("mutable")]
    is_mutable: bool,
    #[snapshot("value")]
    value: SavedValue,
}

impl StateOfCell for SavedGlobal {
    const NAME: &'static str = "WebAssembly global";

    fn of(vm: &Vm, _: &DeferGc<'_>, cell: Gc<CellHeader>) -> Result<Self, &'static str> {
        let store = store(vm);
        let global = store.global(entity_of_cell(cell));
        Ok(Self {
            ty: SavedValueType(global.ty.value),
            is_mutable: global.ty.mutable,
            value: SavedValue::of(store, global.get(), global.ty.value),
        })
    }

    fn make(vm: &Vm) -> Gc<CellHeader> {
        unfilled_cell::<GlobalInstance>(vm)
    }

    fn restore(self, cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let vm = loader.vm();
        let value = self.value.into_value(vm, self.ty.0)?;
        let ty = GlobalType {
            value: self.ty.0,
            mutable: self.is_mutable,
        };
        let restored = store(vm).restore_global(entity_of_cell(cell), ty, value);
        restored.map_err(as_damaged)
    }

    fn check(vm: &Vm, cell: Gc<CellHeader>) -> bool {
        let store = store(vm);
        let global = store.global(entity_of_cell(cell));
        store.check_value(global.get(), global.ty.value)
    }
}

/// https://webassembly.github.io/spec/core/exec/runtime.html#exception-instances
#[derive(Snapshot, Trace)]
struct SavedException {
    #[snapshot("tag")]
    tag: EntityRef<TagInstance>,
    #[snapshot("fields")]
    fields: Vec<SavedValue>,
}

impl StateOfCell for SavedException {
    const NAME: &'static str = "WebAssembly exception";

    fn of(vm: &Vm, _: &DeferGc<'_>, cell: Gc<CellHeader>) -> Result<Self, &'static str> {
        let store = store(vm);
        let reference = cell.as_ptr() as u64;
        let tag = store.exception(reference).tag;
        let types = &store.tag(tag).ty.params;
        let values = store.exception_values(reference);
        Ok(Self {
            tag: EntityRef(tag),
            fields: values
                .iter()
                .zip(types)
                .map(|(&value, &ty)| SavedValue::of(store, value, ty))
                .collect(),
        })
    }

    fn make(vm: &Vm) -> Gc<CellHeader> {
        let agent = Agent::the(vm);
        cell_from_engine(agent.store().allocate_unfilled_exception(agent.js_tag()) as *mut u8)
    }

    fn restore(self, cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let vm = loader.vm();
        // NB: All tags have their state before the first exception.
        let types = store(vm).tag(self.tag.0).ty.params.clone();
        if types.len() != self.fields.len() {
            return Err(Refusal::damaged(
                "an exception has another number of values than its tag",
            ));
        }
        let fields = self.fields.into_iter().zip(types);
        let values = fields
            .map(|(value, ty)| value.into_value(vm, ty))
            .collect::<Result<Vec<_>, _>>()?;
        let restored = store(vm).restore_exception(cell.as_ptr() as u64, self.tag.0, &values);
        restored.map_err(as_damaged)
    }

    fn check(vm: &Vm, cell: Gc<CellHeader>) -> bool {
        let store = store(vm);
        let reference = cell.as_ptr() as u64;
        let types = &store.tag(store.exception(reference).tag).ty.params;
        let values = store.exception_values(reference);
        let mut values = values.iter().zip(types);
        values.all(|(&value, &ty)| store.check_value(value, ty))
    }
}

/// https://webassembly.github.io/spec/core/exec/runtime.html#module-instances
#[derive(Snapshot, Trace)]
struct SavedInstance {
    #[gc(untraced)]
    #[snapshot("module")]
    module: ModuleRef,
    #[snapshot("imported functions")]
    imported_functions: Vec<EntityRef<FunctionInstance>>,
    #[snapshot("tables")]
    tables: Vec<EntityRef<TableInstance>>,
    #[snapshot("memories")]
    memories: Vec<EntityRef<MemoryInstance>>,
    #[snapshot("globals")]
    globals: Vec<EntityRef<GlobalInstance>>,
    #[snapshot("tags")]
    tags: Vec<EntityRef<TagInstance>>,
    #[snapshot("element segments")]
    element_segments: Vec<Vec<SavedReference>>,
    #[snapshot("whether data segments are dropped")]
    dropped_data_segments: Vec<bool>,
}

impl StateOfCell for SavedInstance {
    const NAME: &'static str = "WebAssembly instance";

    fn of(vm: &Vm, defer_gc: &DeferGc<'_>, cell: Gc<CellHeader>) -> Result<Self, &'static str> {
        fn all<T>(_: &DeferGc<'_>, entities: &[Handle<T>]) -> Vec<EntityRef<T>> {
            entities.iter().copied().map(EntityRef).collect()
        }
        let store = store(vm);
        let instance = store.instance(entity_of_cell(cell));
        let module = &instance.module;
        let element_segments = instance.element_segments.iter().zip(&instance.element_storage);
        let element_segments = element_segments.zip(&module.elements);
        let data_segments = instance.data_segments.iter().zip(&module.data);
        Ok(Self {
            module: ModuleRef(module.clone()),
            imported_functions: all(defer_gc, &instance.functions[..module.imported_function_count as usize]),
            tables: all(defer_gc, &instance.tables),
            memories: all(defer_gc, &instance.memories),
            globals: all(defer_gc, &instance.globals),
            tags: all(defer_gc, &instance.tags),
            element_segments: element_segments
                .map(|((segment, references), element)| {
                    // NB: Whether an index of a type is that of a function shows without its identity.
                    let is_dropped = segment.length == 0;
                    let references = if is_dropped { &[][..] } else { &references[..] };
                    let ty = match element.ty.heap {
                        HeapType::Concrete(index) => RefType {
                            heap: HeapType::Concrete(instance.type_identities[index as usize]),
                            ..element.ty
                        },
                        _ => element.ty,
                    };
                    saved_references(store, defer_gc, references, ty)
                })
                .collect(),
            dropped_data_segments: data_segments
                .map(|(segment, data)| segment.length == 0 && !data.bytes.is_empty())
                .collect(),
        })
    }

    fn make(vm: &Vm) -> Gc<CellHeader> {
        unfilled_cell::<CoreInstance>(vm)
    }

    fn restore(self, cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        fn all<T>(_: &DeferGc<'_>, entities: Vec<EntityRef<T>>) -> Vec<Handle<T>> {
            entities.into_iter().map(|entity| entity.0).collect()
        }
        let vm = loader.vm();
        let address = entity_of_cell(cell);
        let module = self.module.0;
        if self.element_segments.len() != module.elements.len() {
            return Err(Refusal::damaged(
                "a WebAssembly instance has other element segments than its module",
            ));
        }
        let element_segments = self.element_segments.into_iter().zip(&module.elements);
        let element_segments = element_segments
            .map(|(references, element)| {
                let ty = value_type_in_store(vm, &module, ValType::Ref(element.ty));
                let ValType::Ref(ty) = ty else {
                    unreachable!("the type is one of references");
                };
                into_references(vm, loader.defer_gc(), references, ty)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let functions = page_loader(loader).web_assembly.functions.remove(&address);
        let defer_gc = loader.defer_gc();
        let state = InstanceState {
            module,
            imported_functions: all(defer_gc, self.imported_functions),
            defined_functions: functions.unwrap_or_default(),
            tables: all(defer_gc, self.tables),
            memories: all(defer_gc, self.memories),
            globals: all(defer_gc, self.globals),
            tags: all(defer_gc, self.tags),
            element_segments,
            dropped_data_segments: self.dropped_data_segments,
        };
        store(vm).restore_instance(address, state).map_err(as_damaged)
    }

    fn check(vm: &Vm, cell: Gc<CellHeader>) -> bool {
        store(vm).check_instance(entity_of_cell(cell))
    }

    fn reference_others(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        // NB: Nothing says that a function had an object of script but the function itself, which nothing else has to
        //     refer to.
        let store = store(writer.vm());
        let instance = store.instance(entity_of_cell(cell));
        writer.enter_field("a function with an object of script");
        for function in &instance.functions {
            if host_object::<c_void>(function.cell()).is_some() {
                writer.reference(cell_from_engine(function.cell()));
            }
        }
    }
}

// Structs and arrays. https://webassembly.github.io/spec/core/exec/runtime.html#aggregate-instances

fn fields_of_type(cache: &mut HashMap<u32, Rc<[ValType]>>, vm: &Vm, identity: u32) -> Rc<[ValType]> {
    let fields = cache.entry(identity);
    fields.or_insert_with(|| store(vm).field_types(identity).into()).clone()
}

struct StructKind;

impl KindByHand for StructKind {
    const NAME: &'static str = "WebAssembly struct";
    const FIELD_COUNT: usize = 1;

    fn head() -> Wire {
        TypeNumber::wire()
    }

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("fields", Vec::<SavedValue>::wire()));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let vm = writer.vm();
        let contents = contents_of(cell);
        let identity = contents.type_identity();
        writer.write_head(|writer| TypeNumber(identity).write(writer));
        let types = fields_of_type(&mut page_writer(writer).web_assembly.fields, vm, identity);
        writer.enter_field("fields");
        writer.write_unsigned(types.len() as u64);
        for (index, &ty) in types.iter().enumerate() {
            let value = WasmValue::from_slots(ty, &contents.slots(index));
            SavedValue::of(store(vm), value, ty).write(writer);
        }
        reference_host_object(writer, cell);
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let wire = loader.head_wire();
        let TypeNumber(identity) = TypeNumber::read(loader, &wire)?;
        let store = store(loader.vm());
        if !store.is_struct_type(identity) {
            return Err(Refusal::damaged(
                "a WebAssembly struct is of a type that is none of structs",
            ));
        }
        let object = store.allocate_unfilled_object(identity, 0);
        let object = object.ok_or_else(|| Refusal::new("there is no memory for a WebAssembly struct"))?;
        Ok(cell_from_engine(object as *mut u8))
    }

    fn read_field(cell: Gc<CellHeader>, _: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        let vm = loader.vm();
        let contents = contents_of(cell);
        let types = fields_of_type(
            &mut page_loader(loader).web_assembly.fields,
            vm,
            contents.type_identity(),
        );
        if loader.read_count()? != types.len() {
            return Err(Refusal::damaged(
                "a WebAssembly struct has another number of fields than its type",
            ));
        }
        let wire = wire.element()?;
        for (index, &ty) in types.iter().enumerate() {
            contents.set(index, SavedValue::read(loader, wire)?.into_value(vm, ty)?);
        }
        Ok(())
    }

    fn after_load(cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let vm = loader.vm();
        let contents = contents_of(cell);
        let types = fields_of_type(
            &mut page_loader(loader).web_assembly.fields,
            vm,
            contents.type_identity(),
        );
        let is_valid = |(index, &ty): (usize, &ValType)| {
            !ty.is_reference() || store(vm).check_value(WasmValue::from_slots(ty, &contents.slots(index)), ty)
        };
        if !types.iter().enumerate().all(is_valid) {
            return Err(Refusal::damaged(
                "a WebAssembly struct refers to something of another type",
            ));
        }
        Ok(())
    }
}

struct ArrayKind;

#[derive(Snapshot, Trace)]
enum SavedElements {
    /// Numbers and vectors, in little-endian byte order.
    #[snapshot("numbers")]
    Numbers {
        #[gc(untraced)]
        #[snapshot("bytes")]
        bytes: SavedBytes,
    },
    #[snapshot("references")]
    References {
        #[snapshot("references")]
        references: Vec<SavedReference>,
    },
}

/// The type of the elements of an array of references.
fn type_of_references(vm: &Vm, contents: &ObjectContents) -> Option<RefType> {
    match store(vm).field_types(contents.type_identity())[..] {
        [ValType::Ref(ty)] => Some(ty),
        _ => None,
    }
}

fn references_of(contents: &ObjectContents) -> Vec<u64> {
    (0..contents.length()).map(|index| contents.slots(index)[0]).collect()
}

/// What an array is made with.
#[derive(Snapshot)]
struct ArrayHead {
    #[snapshot("type")]
    ty: TypeNumber,
    #[snapshot("length")]
    length: u32,
}

impl KindByHand for ArrayKind {
    const NAME: &'static str = "WebAssembly array";
    const FIELD_COUNT: usize = 1;

    fn head() -> Wire {
        ArrayHead::wire()
    }

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("elements", SavedElements::wire()));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let vm = writer.vm();
        let contents = contents_of(cell);
        let head = ArrayHead {
            ty: TypeNumber(contents.type_identity()),
            length: u32::try_from(contents.length()).expect("an array has fewer than 2^32 elements"),
        };
        writer.write_head(|writer| head.write(writer));
        writer.enter_field("elements");
        let elements = match type_of_references(vm, &contents) {
            Some(ty) => SavedElements::References {
                references: saved_references(store(vm), writer.defer_gc(), &references_of(&contents), ty),
            },
            None => SavedElements::Numbers {
                bytes: SavedBytes(
                    contents
                        .bytes_of_elements()
                        .expect("the elements are no references")
                        .to_vec(),
                ),
            },
        };
        elements.write(writer);
        reference_host_object(writer, cell);
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let wire = loader.head_wire();
        let ArrayHead {
            ty: TypeNumber(identity),
            length,
        } = ArrayHead::read(loader, &wire)?;
        let store = store(loader.vm());
        if !store.is_array_type(identity) {
            return Err(Refusal::damaged(
                "a WebAssembly array is of a type that is none of arrays",
            ));
        }
        let object = store.allocate_unfilled_object(identity, length);
        let object = object.ok_or_else(|| Refusal::new("there is no memory for a WebAssembly array"))?;
        Ok(cell_from_engine(object as *mut u8))
    }

    fn read_field(cell: Gc<CellHeader>, _: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        let vm = loader.vm();
        let contents = contents_of(cell);
        let other_length = || Refusal::damaged("a WebAssembly array has another number of elements than its length");
        match (SavedElements::read(loader, wire)?, type_of_references(vm, &contents)) {
            (SavedElements::Numbers { bytes }, None) => {
                if !contents.set_bytes_of_elements(&bytes.0) {
                    return Err(other_length());
                }
            }
            (SavedElements::References { references }, Some(ty)) => {
                if references.len() != contents.length() {
                    return Err(other_length());
                }
                for (index, reference) in into_references(vm, loader.defer_gc(), references, ty)?
                    .into_iter()
                    .enumerate()
                {
                    contents.set(index, WasmValue::Ref(reference));
                }
            }
            _ => return Err(Refusal::damaged("a WebAssembly array has elements of another type")),
        }
        Ok(())
    }

    fn after_load(cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let vm = loader.vm();
        let contents = contents_of(cell);
        if let Some(ty) = type_of_references(vm, &contents)
            && !references_of(&contents)
                .into_iter()
                .all(|reference| store(vm).check_reference(reference, ty))
        {
            return Err(Refusal::damaged(
                "a WebAssembly array refers to something of another type",
            ));
        }
        Ok(())
    }
}

/// https://webassembly.github.io/spec/js-api/#exported-gc-object. Script can do nothing to one.
struct ExportedGcObjectKind;

impl KindByHand for ExportedGcObjectKind {
    const NAME: &'static str = "WebAssembly exported GC object";
    const FIELD_COUNT: usize = 0;

    fn head() -> Wire {
        ObjectRef::wire()
    }

    fn fields(_: &mut Vec<Field>) {}

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let object = cell.downcast::<Object>().expect("the kind is one of objects");
        let address = exported_gc_object_address(object).expect("the kind is that of exported GC objects");
        writer.enter_field("[[ObjectAddress]]");
        writer.write_head(|writer| ObjectRef(CellReference(address)).write(writer));
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let wire = loader.head_wire();
        let ObjectRef(CellReference(address)) = ObjectRef::read(loader, &wire)?;
        if host_object::<c_void>(address as *mut u8).is_some() {
            return Err(Refusal::damaged("a WebAssembly object has two objects of script"));
        }
        let (vm, realm) = (loader.vm(), loader.realm());
        Ok(create_exported_gc_object_in_realm(vm, realm, address).upcast())
    }

    fn read_field(_: Gc<CellHeader>, _: usize, _: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        Ok(())
    }
}

/// Makes the object the one that stands for the cell, as creating the object does.
pub(crate) fn set_loaded_host_object<T>(cell: *mut u8, object: Gc<T>) -> Result<(), Refusal> {
    if host_object::<c_void>(cell).is_some() {
        return Err(Refusal::damaged("a WebAssembly entity has two objects of script"));
    }
    crate::web_assembly::set_host_object(cell, object);
    Ok(())
}

/// The storage of a memory that the buffer is a buffer of, see libjs_rust::api::snapshot::Embedder.
pub(super) fn storage_owned_by(owner: Gc<CellHeader>, buffer: Option<Gc<libjs_rust::api::ArrayBuffer>>) -> Option<u64> {
    use crate::web_assembly::memory::Memory;
    // NB: A file may name any cell.
    let has_class = !super::is_cpp_cell(owner) && super::as_node(owner).is_none();
    if !has_class || !super::interfaces::is_of_interface::<Memory>(owner) {
        return None;
    }
    object::<Memory>(owner).storage_of_buffer(buffer)
}
