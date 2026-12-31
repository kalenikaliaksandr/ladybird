/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The kinds of cells a file has, and the decision for every class of cells.

use core::ffi::c_void;
use core::marker::PhantomData;
use core::ptr::NonNull;
use libsnapshot_rust::{Obstacle, SnapshotInParts};
use std::sync::OnceLock;

use super::{Answers, Field, FieldAnswer, JsLoader, Loader, Refusal, SnapshotField, SnapshotState, Wire, Writer};
use crate::gc::class::{Extends, GcCell};
use crate::gc::class_id::ClassId;
use crate::gc::embedder_cell::{EmbedderCell, EmbedderValue};
use crate::interpreter::vm::Vm;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::object::Object;
use crate::layout::realm::Realm;
use crate::runtime::array_buffer::ArrayBuffer;
use crate::runtime::module::Module;
use crate::runtime::module_request::ModuleRequest;
use crate::runtime::native_steps::KINDS_OF_STEPS;
use libgc_api::capi::GCPrimitiveStorageHandle;
use libsnapshot_rust::kind::{PlaceOf, no_head};
pub use libsnapshot_rust::{AnyCell, Kind, Part};

pub struct InCell;
impl<T: GcCell> PlaceOf<T> for InCell {
    fn place(cell: AnyCell) -> Option<*mut T> {
        Some(cell.cast().as_ptr())
    }
}

pub fn header(cell: AnyCell) -> Gc<CellHeader> {
    // SAFETY: The runtime registers only cells with a header.
    unsafe { Gc::from_non_null(cell.cast()) }
}

pub const fn of<T: SnapshotState + GcCell + Extends<CellHeader>>() -> Kind {
    Kind {
        name: T::KIND,
        meaning: T::MEANING,
        head: no_head,
        retired: T::RETIRED,
        parts: const { &[Part::of::<T, InCell>()] },
        make: |loader| Ok(make_cell::<T>(loader).as_non_null().cast()),
        // SAFETY: decision_for() and make_cell() agree on T.
        after_load: |cell, loader| unsafe { cell.cast::<T>().as_ref() }.after_load(loader),
    }
}

/// CodeLoader creates this kind as a group, after comparing environments.
pub fn with_code(_: &mut Loader<'_>) -> Result<AnyCell, Refusal> {
    Err(Refusal::damaged("a cell is missing from its code"))
}

/// State that is no field of the type, or that several fields have together.
pub trait ExtraState {
    const NAME: &'static str;

    fn wire() -> Wire;
    fn write(&self, writer: &mut Writer<'_>);
    fn read(&self, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal>;
}

/// A kind whose format `#[derive(Snapshot)]` made, with one more field.
pub const fn kind_with_extra_state<T: SnapshotState + GcCell + Extends<CellHeader> + ExtraState>() -> Kind {
    Kind {
        parts: const {
            &[
                Part::of::<T, InCell>(),
                Part {
                    answers: &[],
                    count: 1,
                    fields: |fields| fields.push(Field::new(T::NAME, T::wire())),
                    write: |cell, writer| {
                        writer.enter_field(T::NAME);
                        // SAFETY: The cell is of the class registered for this kind.
                        ExtraState::write(unsafe { cell.cast::<T>().as_ref() }, writer);
                    },
                    // SAFETY: make_cell() made this T.
                    read_field: |cell, _, loader, wire| {
                        ExtraState::read(unsafe { cell.cast::<T>().as_ref() }, loader, wire)
                    },
                    set_initial: |_, _, _| {},
                },
            ]
        },
        ..of::<T>()
    }
}

/// A cell with what its type starts out with, whose state is still to be read.
pub fn make_cell<T: SnapshotState + GcCell>(loader: &mut Loader<'_>) -> Gc<T> {
    let vm = loader.vm();
    let cell = vm.heap().allocate_zeroed(|storage: *mut T| {
        // SAFETY: The heap passes zeroed storage of a cell of the class.
        unsafe { T::initialize(storage, core::ptr::from_ref(T::CLASS).cast(), loader) };
    });
    super::object::finish_object(cell.as_non_null().cast(), T::CLASS);
    cell
}

/// Nothing looks at the fields of a built-in object when a page is saved, so a page would go on without what is in one
/// that says `quiet` or the like.
const fn has_only_answers_that_nobody_checks<T: SnapshotInParts>() -> bool {
    let mut index = 0;
    while index < T::ANSWERS.len() {
        if matches!(
            T::ANSWERS[index].1,
            FieldAnswer::Quiet(_)
                | FieldAnswer::Unanswered(_)
                | FieldAnswer::Flags(_)
                | FieldAnswer::FlagsByClass(_)
                | FieldAnswer::InParts(_)
        ) {
            return false;
        }
        index += 1;
    }
    true
}

/// Each kind comes with the classes whose cells it is for, and BUILTIN without, as Decision::BuiltIn leads to it.
macro_rules! define_kinds {
    (
        kinds { $($id:ident $(: $($class:ident)|+)? = $kind:expr;)* }
        built_in_classes_with_fields { $($class_with_fields:ident = $type:ty;)* }
        slots_of_built_in_objects { $($slots:ty;)* }
        other_classes { $($decisions_for_other_classes:tt)* }
    ) => {
        $(pub const $id: &'static Kind = {
            static KIND: Kind = $kind;
            &KIND
        };)*
        pub static KINDS: &[&Kind] = &[$($id,)*];

        /// The decision for each class. There is no other arm on purpose: a new class of cells does not compile until
        /// somebody decides what a snapshot does with it.
        pub const fn decision_for(class: ClassId) -> Decision {
            use Decision::{BuiltIn, Embedder, Internal, Refused, Steps};
            match class {
                $($($(ClassId::$class)|+ => Decision::Kind($id),)?)*
                $(ClassId::$class_with_fields => BuiltIn,)*
                $($decisions_for_other_classes)*
            }
        }

        const _: () = {
            $(assert!(
                has_only_answers_that_nobody_checks::<$type>(),
                concat!(stringify!($type), " has a field that has to be looked at when a page is saved")
            );)*
            $(assert!(
                has_only_answers_that_nobody_checks::<$slots>(),
                concat!(stringify!($slots), " has a field that has to be looked at when a page is saved")
            );)*
        };

        /// Whether nothing says what becomes of the fields that the class adds to the one that it extends, so that it
        /// must not have any.
        pub(crate) const fn is_built_in_and_must_not_have_fields(class: ClassId) -> bool {
            matches!(decision_for(class), Decision::BuiltIn) && !matches!(class, $(ClassId::$class_with_fields)|*)
        }
    };
}

/// A kind of cells of the embedder that hold a T each, whose form in the file the type says itself. `after_load` runs
/// once all cells have their state.
pub const fn kind_of_embedder_cell<T: EmbedderValue + SnapshotField>(
    name: &'static str,
    after_load: fn(AnyCell, &mut Loader<'_>) -> Result<(), Refusal>,
) -> Kind {
    struct ByItself<T>(PhantomData<T>);

    impl<T: EmbedderValue + SnapshotField> StateOfEmbedderCell for ByItself<T> {
        type Value = T;
        const ANSWERS: Answers = T::ANSWERS;

        fn wire() -> Wire {
            T::wire()
        }

        fn write(value: &T, writer: &mut Writer<'_>) {
            value.write(writer);
        }

        fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<T, Refusal> {
            T::read(loader, wire)
        }
    }

    Kind {
        after_load,
        ..kind_of_embedder_cell_with::<ByItself<T>>(name)
    }
}

/// The form in a file of some of the cells of the embedder that hold a Value, where cells of one class are of several
/// kinds.
pub trait StateOfEmbedderCell {
    type Value: EmbedderValue;
    const ANSWERS: Answers = &[];

    fn wire() -> Wire;
    fn write(value: &Self::Value, writer: &mut Writer<'_>);
    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self::Value, Refusal>;
}

pub const fn kind_of_embedder_cell_with<S: StateOfEmbedderCell>(name: &'static str) -> Kind {
    Kind {
        name,
        meaning: 1,
        head: no_head,
        retired: &[],
        parts: const {
            &[Part {
                answers: &[("state", FieldAnswer::Written("state", || S::ANSWERS))],
                count: 1,
                fields: |fields| fields.push(Field::new("state", S::wire())),
                write: |cell, writer| {
                    writer.enter_field("state");
                    // SAFETY: The embedder has the kind for cells of the class of the type.
                    S::write(unsafe { cell.cast::<EmbedderCell<S::Value>>().as_ref() }, writer);
                },
                read_field: |cell, _, loader, wire| {
                    let value = S::read(loader, wire)?;
                    // SAFETY: allocate_unfilled_embedder_cell() made the cell, and it has no value yet.
                    unsafe { EmbedderCell::<S::Value>::fill(cell.cast(), value) };
                    Ok(())
                },
                set_initial: |_, _, _| {},
            }]
        },
        make: |loader| {
            let cell = loader.vm().heap().allocate_unfilled_embedder_cell::<S::Value>();
            Ok(cell.as_non_null().cast())
        },
        after_load: |_, _| Ok(()),
    }
}

/// A kind of cells that are made in a way of their own, or that a new realm has already, for kind_by_hand().
pub trait KindByHand {
    const NAME: &'static str;
    /// How many fields() adds.
    const FIELD_COUNT: usize;
    /// See Kind::retired. A field with an absent_before() starts out as make() leaves it.
    const RETIRED: &'static [(&'static str, &'static str)] = &[];

    fn fields(fields: &mut Vec<Field>);

    /// The type of what make() reads, which gets it from Loader::head_wire(): that is how the file has it. A kind that
    /// writes a head and does not say what is in it is refused when it is saved.
    fn head() -> Wire {
        no_head()
    }

    /// Writes the fields in their order, and with Writer::write_head() what make() needs.
    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>);

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal>;

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal>;

    fn after_load(_: Gc<CellHeader>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        Ok(())
    }
}

pub const fn kind_by_hand<K: KindByHand>() -> Kind {
    Kind {
        name: K::NAME,
        meaning: 1,
        head: K::head,
        retired: K::RETIRED,
        parts: const {
            &[Part {
                answers: &[],
                count: K::FIELD_COUNT,
                fields: K::fields,
                write: |cell, writer| K::write(writer, header(cell)),
                read_field: |cell, index, loader, wire| K::read_field(header(cell), index, loader, wire),
                set_initial: |_, _, _| {},
            }]
        },
        make: |loader| Ok(K::make(loader)?.as_non_null().cast()),
        after_load: |cell, loader| K::after_load(header(cell), loader),
    }
}

/// Takes the [[HostDefined]] of the script or module that imports.
type LoadsModuleAgain = fn(&Vm, Option<NonNull<c_void>>, &ModuleRequest, Gc<Module>) -> bool;

/// What an embedder adds to page snapshots: the kinds of its own cells, and what it says about cells that the language
/// does not know.
pub struct Embedder {
    /// In the order in which their cells are made.
    pub kinds: fn() -> Vec<&'static Kind>,
    pub kinds_in_host_defined: KindsInHostDefined,
    /// Whether a script or module with the [[HostDefined]] that imports what is requested gets the module.
    pub loads_module_again: LoadsModuleAgain,
    pub hidden_objects: fn() -> Vec<HiddenObject>,
    /// Whether the cell is one that the embedder allocates without telling LibGC a class of this library.
    pub has_no_class: fn(Gc<CellHeader>) -> bool,
    pub decide: fn(&mut Writer<'_>, Gc<CellHeader>) -> EmbedderDecision,
    /// Whether script gets to an object of the embedder from what the walk has met, although no record refers to it.
    pub is_led_to: fn(&mut Writer<'_>, Gc<Object>) -> bool,
    /// The realm that a cell of the embedder is of, if it is of one: its record is written and read with that realm.
    pub realm_of: fn(Gc<CellHeader>) -> Option<Gc<Realm>>,
    /// Makes a new realm to compare another realm of the page with, or refuses.
    pub add_realm: fn(&mut Writer<'_>, Gc<Realm>) -> Option<Gc<Realm>>,
    /// Refers to what the page keeps for a realm that was added.
    pub add_roots_of_realm: fn(&mut Writer<'_>, Gc<Realm>),
    /// The storage that a cell of the embedder owns and that a buffer has as its Data Block, or None if the cell is of a
    /// kind whose record says nothing about it, or does not know the buffer. The writer has no buffer to ask about.
    pub storage_owned_by: fn(Gc<CellHeader>, Option<Gc<ArrayBuffer>>) -> Option<GCPrimitiveStorageHandle>,
    /// Writes what make_realm() needs to make a realm like it, which wire_of_realm() is the type of.
    pub describe_realm: fn(&mut Writer<'_>, Gc<Realm>),
    pub wire_of_realm: fn() -> Wire,
    pub make_realm: fn(&mut Loader<'_>, &Wire) -> Result<Gc<Realm>, Refusal>,
    /// Runs before the first cell of a file is made, and once all have their state.
    pub start_loading: fn(&mut Loader<'_>) -> Result<(), Refusal>,
    pub finish_loading: fn(&mut Loader<'_>) -> Result<(), Refusal>,
    /// Runs for each built-in object that has again what script did to it, which the realm may make anew otherwise.
    pub keep_changed_builtin: fn(&Vm, Gc<Object>),
}

/// The names of the kinds of cells that the embedder has in the [[HostDefined]] of a Script Record, a Source Text Module
/// Record and a JobCallback Record.
pub struct KindsInHostDefined {
    pub script: &'static str,
    pub module: &'static str,
    pub job_callback: &'static str,
}

/// A built-in object that no property of the global object leads to, by the name that its standard gives it.
pub struct HiddenObject {
    pub name: String,
    /// Finds the one of the realm. If the realm has not made it yet, this does so only if it may.
    pub find: Box<FindHiddenObject>,
}

type FindHiddenObject = dyn Fn(&Vm, Gc<Realm>, bool) -> Option<Gc<Object>>;

pub enum EmbedderDecision {
    Kind(&'static Kind),
    /// The embedder gave the cell a number itself.
    Met,
    BuiltIn,
    Refused(Obstacle),
}

static EMBEDDER: OnceLock<&'static Embedder> = OnceLock::new();

pub(super) fn hidden_objects_of_embedder() -> Vec<HiddenObject> {
    EMBEDDER
        .get()
        .map_or_else(Vec::new, |embedder| (embedder.hidden_objects)())
}

pub fn set_embedder(embedder: &'static Embedder) {
    EMBEDDER.get_or_init(|| embedder);
}

pub fn embedder() -> Option<&'static Embedder> {
    EMBEDDER.get().copied()
}

/// Every kind that a file can have, in the order in which their cells are made and read.
pub fn all_kinds() -> &'static [&'static Kind] {
    static ALL: OnceLock<Vec<&'static Kind>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut kinds = KINDS.to_vec();
        kinds.extend(KINDS_OF_STEPS.iter().flatten());
        if let Some(embedder) = embedder() {
            kinds.extend((embedder.kinds)());
        }
        kinds
    })
}

pub fn find_kind(name: &str) -> Option<&'static Kind> {
    all_kinds().iter().copied().find(|kind| kind.name == name)
}

pub fn check_kinds() -> Result<(), Refusal> {
    for &kind in all_kinds() {
        let mut fields = kind.fields();
        let mut names = std::collections::HashSet::new();
        if find_kind(kind.name) != Some(kind) || fields.iter().any(|field| !names.insert(field.name.clone())) {
            return Err(Refusal::at("duplicate kind or field name", kind.name));
        }
        fields.reverse();
        if let Err(errors) = libsnapshot_rust::wire::plan_for(kind, kind.meaning, &(kind.head)(), &fields) {
            return Err(Refusal::at(format!("inconsistent kind: {errors:?}"), kind.name));
        }
    }
    Ok(())
}

/// What becomes of the cells of a class.
pub enum Decision {
    Kind(&'static Kind),
    /// The realm makes them, and the page can reach them. They have a name, and what the page changed is written.
    BuiltIn,
    /// The steps of the function have an answer, see runtime::native_steps.
    Steps,
    /// Nothing that is written refers to them: they are made again, or are part of the record of another cell.
    Internal,
    /// The embedder decides.
    Embedder,
    Refused(&'static str),
}

define_kinds! {
    kinds {
        STRING: PrimitiveString | RopeString | Substring | InlineString | InlineString16 | InlineString48 | InlineString64
            | InlineString128 = super::primitives::STRING;
        SYMBOL: Symbol = super::primitives::SYMBOL;
        BIG_INT: BigInt = super::primitives::BIGINT;
        REALM: Realm = super::primitives::REALM;
        BUILTIN = super::builtins::BUILTIN;
        GLOBAL_ENVIRONMENT: GlobalEnvironment = super::primitives::GLOBAL_ENVIRONMENT;
        SCRIPT: Script = super::code::SCRIPT;
        DECLARATIVE_ENVIRONMENT: DeclarativeEnvironment = super::code::DECLARATIVE_ENVIRONMENT;
        FUNCTION_ENVIRONMENT: FunctionEnvironment = super::code::FUNCTION_ENVIRONMENT;
        FUNCTION: EcmascriptFunctionObject | EcmascriptFunctionObjectWithRareData = super::code::FUNCTION;
        OBJECT: Object = super::object::OBJECT;
        ARRAY: Array = super::object::ARRAY;
        PRIVATE_ENVIRONMENT: PrivateEnvironment = super::code::PRIVATE_ENVIRONMENT;
        MODULE_ENVIRONMENT: ModuleEnvironment = super::code::MODULE_ENVIRONMENT;
        SOURCE_TEXT_MODULE: SourceTextModule = super::code::SOURCE_TEXT_MODULE;
        MODULE_NAMESPACE: ModuleNamespaceObject =
            of::<crate::runtime::module_namespace_object::ModuleNamespaceObject>();
        OBJECT_ENVIRONMENT: ObjectEnvironment = super::code::OBJECT_ENVIRONMENT;
        JOB_CALLBACK: JobCallback = of::<crate::runtime::job_callback::JobCallback>();
        DATE: Date = of::<crate::runtime::date::Date>();
        NUMBER_OBJECT: NumberObject = of::<crate::runtime::number_object::NumberObject>();
        BOOLEAN_OBJECT: BooleanObject = of::<crate::runtime::boolean_object::BooleanObject>();
        STRING_OBJECT: StringObject = of::<crate::runtime::string_object::StringObject>();
        SYMBOL_OBJECT: SymbolObject = of::<crate::runtime::symbol_object::SymbolObject>();
        BIG_INT_OBJECT: BigIntObject = of::<crate::runtime::big_int_object::BigIntObject>();
        MAP: Map = of::<crate::runtime::map::Map>();
        SET: Set = of::<crate::runtime::set::Set>();
        WEAK_MAP: WeakMap = of::<crate::runtime::weak_map::WeakMap>();
        WEAK_SET: WeakSet = of::<crate::runtime::weak_set::WeakSet>();
        WEAK_REF: WeakRef = of::<crate::runtime::weak_ref::WeakRef>();
        FINALIZATION_REGISTRY: FinalizationRegistry =
            of::<crate::runtime::finalization_registry::FinalizationRegistry>();
        SET_ITERATOR: SetIterator = of::<crate::runtime::set_iterator::SetIterator>();
        PROMISE: Promise = of::<crate::runtime::promise::Promise>();
        PROMISE_CAPABILITY: PromiseCapability = of::<crate::runtime::promise_capability::PromiseCapability>();
        RESOLVING_FUNCTIONS: ResolvingFunctions = of::<crate::runtime::promise_capability::ResolvingFunctions>();
        PROMISE_REACTION: PromiseReaction = of::<crate::runtime::promise_reaction::PromiseReaction>();
        PROMISE_RESOLVING_FUNCTION: PromiseResolvingFunction =
            of::<crate::runtime::promise_resolving_function::PromiseResolvingFunction>();
        REMAINING_ELEMENTS: RemainingElements =
            of::<crate::runtime::promise_resolving_element_functions::RemainingElements>();
        PROMISE_VALUE_LIST: PromiseValueList =
            of::<crate::runtime::promise_resolving_element_functions::PromiseValueList>();
        PROMISE_ALL_RESOLVE_ELEMENT_FUNCTION: PromiseAllResolveElementFunction =
            of::<crate::runtime::promise_resolving_element_functions::PromiseAllResolveElementFunction>();
        PROMISE_ALL_SETTLED_RESOLVE_ELEMENT_FUNCTION: PromiseAllSettledResolveElementFunction =
            of::<crate::runtime::promise_resolving_element_functions::PromiseAllSettledResolveElementFunction>();
        PROMISE_ALL_SETTLED_REJECT_ELEMENT_FUNCTION: PromiseAllSettledRejectElementFunction =
            of::<crate::runtime::promise_resolving_element_functions::PromiseAllSettledRejectElementFunction>();
        PROMISE_ANY_REJECT_ELEMENT_FUNCTION: PromiseAnyRejectElementFunction =
            of::<crate::runtime::promise_resolving_element_functions::PromiseAnyRejectElementFunction>();
        GENERATOR: GeneratorObject =
            super::frames::kind_with_paused_function::<crate::runtime::generator_object::GeneratorObject>();
        ITERATOR_HELPER: IteratorHelper =
            super::frames::kind_with_paused_function::<crate::runtime::iterator_helper::IteratorHelper>();
        ASYNC_GENERATOR: AsyncGenerator =
            super::frames::kind_with_paused_function::<crate::runtime::async_generator::AsyncGenerator>();
        ASYNC_FUNCTION: AsyncFunctionDriverWrapper =
            super::frames::kind_with_paused_function::<crate::runtime::async_function_driver_wrapper::AsyncFunctionDriverWrapper>();
        ITERATOR_RECORD: IteratorRecord = of::<crate::runtime::iterator::IteratorRecord>();
        ITERATOR: Iterator = of::<crate::runtime::iterator::Iterator>();
        WINDOWS_ITERATOR: WindowsIterator = of::<crate::runtime::iterator_prototype::WindowsIterator>();
        FLAT_MAP_ITERATOR: FlatMapIterator = of::<crate::runtime::iterator_prototype::FlatMapIterator>();
        CONCAT_ITERATOR: ConcatIterator = of::<crate::runtime::iterator_constructor::ConcatIterator>();
        ZIP_ITERATOR: ZipIterator = of::<crate::runtime::iterator_constructor::ZipIterator>();
        ARRAY_ITERATOR: ArrayIterator = of::<crate::runtime::array_iterator::ArrayIterator>();
        STRING_ITERATOR: StringIterator = of::<crate::runtime::string_iterator::StringIterator>();
        REG_EXP_STRING_ITERATOR: RegExpStringIterator =
            of::<crate::runtime::regexp_string_iterator::RegExpStringIterator>();
        ASYNC_FROM_SYNC_ITERATOR: AsyncFromSyncIterator =
            of::<crate::runtime::async_from_sync_iterator::AsyncFromSyncIterator>();
        RAW_JSON_OBJECT: RawJSONObject = of::<crate::runtime::raw_json_object::RawJSONObject>();
        DISPOSABLE_STACK: DisposableStack = of::<crate::runtime::disposable_stack::DisposableStack>();
        ASYNC_DISPOSABLE_STACK: AsyncDisposableStack =
            of::<crate::runtime::async_disposable_stack::AsyncDisposableStack>();
        DISPOSABLE_RESOURCE_STACK: DisposableResourceStack =
            of::<crate::runtime::disposable_resource_stack::DisposableResourceStack>();
        PROPERTY_ENUMERATION: ObjectPropertyIteratorCacheData = super::frames::PROPERTY_ENUMERATION;
        MAP_ITERATOR: MapIterator = of::<crate::runtime::map_iterator::MapIterator>();
        ERROR: Error = of::<crate::runtime::error::Error>();
        EVAL_ERROR: EvalError = of::<crate::runtime::error::EvalError>();
        INTERNAL_ERROR: InternalError = of::<crate::runtime::error::InternalError>();
        RANGE_ERROR: RangeError = of::<crate::runtime::error::RangeError>();
        REFERENCE_ERROR: ReferenceError = of::<crate::runtime::error::ReferenceError>();
        SYNTAX_ERROR: SyntaxError = of::<crate::runtime::error::SyntaxError>();
        TYPE_ERROR: TypeError = of::<crate::runtime::error::TypeError>();
        URI_ERROR: URIError = of::<crate::runtime::error::URIError>();
        AGGREGATE_ERROR: AggregateError = of::<crate::runtime::aggregate_error::AggregateError>();
        SUPPRESSED_ERROR: SuppressedError = of::<crate::runtime::suppressed_error::SuppressedError>();
        REG_EXP_OBJECT: RegExpObject = of::<crate::runtime::regexp_object::RegExpObject>();
        ARRAY_BUFFER: ArrayBuffer = of::<crate::runtime::array_buffer::ArrayBuffer>();
        UINT8_ARRAY: Uint8Array = of::<crate::runtime::typed_array::Uint8Array>();
        UINT8_CLAMPED_ARRAY: Uint8ClampedArray = of::<crate::runtime::typed_array::Uint8ClampedArray>();
        UINT16_ARRAY: Uint16Array = of::<crate::runtime::typed_array::Uint16Array>();
        UINT32_ARRAY: Uint32Array = of::<crate::runtime::typed_array::Uint32Array>();
        BIG_UINT64_ARRAY: BigUint64Array = of::<crate::runtime::typed_array::BigUint64Array>();
        INT8_ARRAY: Int8Array = of::<crate::runtime::typed_array::Int8Array>();
        INT16_ARRAY: Int16Array = of::<crate::runtime::typed_array::Int16Array>();
        INT32_ARRAY: Int32Array = of::<crate::runtime::typed_array::Int32Array>();
        BIG_INT64_ARRAY: BigInt64Array = of::<crate::runtime::typed_array::BigInt64Array>();
        FLOAT16_ARRAY: Float16Array = of::<crate::runtime::typed_array::Float16Array>();
        FLOAT32_ARRAY: Float32Array = of::<crate::runtime::typed_array::Float32Array>();
        FLOAT64_ARRAY: Float64Array = of::<crate::runtime::typed_array::Float64Array>();
        DATA_VIEW: DataView = of::<crate::runtime::data_view::DataView>();
        PROXY_OBJECT: ProxyObject = of::<crate::runtime::proxy_object::ProxyObject>();
        LOCALE: Locale = of::<crate::runtime::intl::locale::Locale>();
        COLLATOR: Collator = of::<crate::runtime::intl::collator::Collator>();
        COLLATOR_COMPARE_FUNCTION: CollatorCompareFunction =
            of::<crate::runtime::intl::collator_compare_function::CollatorCompareFunction>();
        LIST_FORMAT: ListFormat = of::<crate::runtime::intl::list_format::ListFormat>();
        DISPLAY_NAMES: DisplayNames = of::<crate::runtime::intl::display_names::DisplayNames>();
        SEGMENTER: Segmenter = of::<crate::runtime::intl::segmenter::Segmenter>();
        SEGMENTS: Segments = of::<crate::runtime::intl::segments::Segments>();
        NUMBER_FORMAT: NumberFormat = of::<crate::runtime::intl::number_format::NumberFormat>();
        NUMBER_FORMAT_FUNCTION: NumberFormatFunction =
            of::<crate::runtime::intl::number_format_function::NumberFormatFunction>();
        PLURAL_RULES: PluralRules = of::<crate::runtime::intl::plural_rules::PluralRules>();
        DURATION_FORMAT: DurationFormat = of::<crate::runtime::intl::duration_format::DurationFormat>();
        DATE_TIME_FORMAT: DateTimeFormat = of::<crate::runtime::intl::date_time_format::DateTimeFormat>();
        DATE_TIME_FORMAT_FUNCTION: DateTimeFormatFunction =
            of::<crate::runtime::intl::date_time_format_function::DateTimeFormatFunction>();
        RELATIVE_TIME_FORMAT: RelativeTimeFormat =
            of::<crate::runtime::intl::relative_time_format::RelativeTimeFormat>();
        DURATION: Duration = of::<crate::runtime::temporal::duration::Duration>();
        INSTANT: Instant = of::<crate::runtime::temporal::instant::Instant>();
        PLAIN_TIME: PlainTime = of::<crate::runtime::temporal::plain_time::PlainTime>();
        PLAIN_DATE: PlainDate = of::<crate::runtime::temporal::plain_date::PlainDate>();
        PLAIN_DATE_TIME: PlainDateTime = of::<crate::runtime::temporal::plain_date_time::PlainDateTime>();
        PLAIN_MONTH_DAY: PlainMonthDay = of::<crate::runtime::temporal::plain_month_day::PlainMonthDay>();
        PLAIN_YEAR_MONTH: PlainYearMonth = of::<crate::runtime::temporal::plain_year_month::PlainYearMonth>();
        ZONED_DATE_TIME: ZonedDateTime = of::<crate::runtime::temporal::zoned_date_time::ZonedDateTime>();
        BOUND_FUNCTION: BoundFunction = kind_with_extra_state::<crate::runtime::bound_function::BoundFunction>();
        ARGUMENTS_OBJECT: ArgumentsObject =
            kind_with_extra_state::<crate::runtime::arguments_object::ArgumentsObject>();
        SEGMENT_ITERATOR: SegmentIterator =
            kind_with_extra_state::<crate::runtime::intl::segment_iterator::SegmentIterator>();
    }
    built_in_classes_with_fields {
        ConsoleObject = crate::runtime::console_object::ConsoleObject;
        DirectGetterFunction = crate::layout::function_object::DirectGetterFunction;
        Intl = crate::runtime::intl::intl::Intl;
        MapPrototype = crate::runtime::map_prototype::MapPrototype;
        NativeJavaScriptBackedFunction =
            crate::runtime::native_javascript_backed_function::NativeJavaScriptBackedFunction;
        RegExpConstructor = crate::runtime::regexp_constructor::RegExpConstructor;
        SetPrototype = crate::runtime::set_prototype::SetPrototype;
    }
    slots_of_built_in_objects {
        crate::console::Console;
        crate::runtime::regexp_legacy_static_properties::RegExpLegacyStaticProperties;
    }
    other_classes {
        ClassId::CapturingNativeFunction => Steps,

        // Parts of other cells, and what the engine makes again.
        ClassId::Executable
        | ClassId::Accessor
        | ClassId::NativeAccessor
        | ClassId::Shape
        | ClassId::WatchpointSet
        | ClassId::SpecialPropertyCache
        | ClassId::DeclarativeEnvironmentRareData
        | ClassId::DescriptorArray
        | ClassId::ValueStorage
        | ClassId::IndexedDictionary
        | ClassId::Environment
        | ClassId::GlobalDeclarativeEnvironment
        | ClassId::EnvironmentShape
        | ClassId::SharedFunctionInstanceData
        | ClassId::CallEnvironmentTemplate
        | ClassId::Intrinsics
        | ClassId::ErrorDataCell
        | ClassId::TemplateObjectCache
        | ClassId::GlobalSymbolRegistry
        | ClassId::HeapFunction
        | ClassId::JobQueues
        | ClassId::GraphLoadingState
        | ClassId::LoadedModules => Internal,

        // Types that only others extend.
        ClassId::FunctionObject
        | ClassId::NativeFunction
        | ClassId::TypedArrayBase
        | ClassId::Module
        | ClassId::CyclicModule
        | ClassId::NumberFormatBase
        | ClassId::PromiseResolvingElementFunction => Internal,

        ClassId::RawNativeFunction
        | ClassId::GlobalObject
        | ClassId::ObjectPrototype
        | ClassId::ObjectConstructor
        | ClassId::FunctionPrototype
        | ClassId::FunctionConstructor
        | ClassId::ArrayPrototype
        | ClassId::ArrayConstructor
        | ClassId::StringPrototype
        | ClassId::StringConstructor
        | ClassId::NumberPrototype
        | ClassId::NumberConstructor
        | ClassId::BooleanPrototype
        | ClassId::BooleanConstructor
        | ClassId::SymbolPrototype
        | ClassId::SymbolConstructor
        | ClassId::BigIntPrototype
        | ClassId::BigIntConstructor
        | ClassId::ErrorPrototype
        | ClassId::ErrorConstructor
        | ClassId::EvalErrorPrototype
        | ClassId::EvalErrorConstructor
        | ClassId::InternalErrorPrototype
        | ClassId::InternalErrorConstructor
        | ClassId::RangeErrorPrototype
        | ClassId::RangeErrorConstructor
        | ClassId::ReferenceErrorPrototype
        | ClassId::ReferenceErrorConstructor
        | ClassId::SyntaxErrorPrototype
        | ClassId::SyntaxErrorConstructor
        | ClassId::TypeErrorPrototype
        | ClassId::TypeErrorConstructor
        | ClassId::URIErrorPrototype
        | ClassId::URIErrorConstructor
        | ClassId::AggregateErrorPrototype
        | ClassId::AggregateErrorConstructor
        | ClassId::IteratorPrototype
        | ClassId::IteratorConstructor
        | ClassId::ArrayIteratorPrototype
        | ClassId::AsyncIteratorPrototype
        | ClassId::IteratorHelperPrototype
        | ClassId::MapIteratorPrototype
        | ClassId::RegExpStringIteratorPrototype
        | ClassId::SetIteratorPrototype
        | ClassId::StringIteratorPrototype
        | ClassId::AsyncFromSyncIteratorPrototype
        | ClassId::WrapForValidIteratorPrototype
        | ClassId::GeneratorPrototype
        | ClassId::AsyncGeneratorPrototype
        | ClassId::GeneratorFunctionPrototype
        | ClassId::GeneratorFunctionConstructor
        | ClassId::AsyncGeneratorFunctionPrototype
        | ClassId::AsyncGeneratorFunctionConstructor
        | ClassId::AsyncFunctionPrototype
        | ClassId::AsyncFunctionConstructor
        | ClassId::ProxyConstructor
        | ClassId::ReflectObject
        | ClassId::MathObject
        | ClassId::JSONObject
        | ClassId::ConsoleObjectPrototype
        | ClassId::ScriptObject
        | ClassId::PromisePrototype
        | ClassId::PromiseConstructor
        | ClassId::MapConstructor
        | ClassId::SetConstructor
        | ClassId::WeakMapPrototype
        | ClassId::WeakMapConstructor
        | ClassId::WeakSetPrototype
        | ClassId::WeakSetConstructor
        | ClassId::WeakRefPrototype
        | ClassId::WeakRefConstructor
        | ClassId::FinalizationRegistryPrototype
        | ClassId::FinalizationRegistryConstructor
        | ClassId::RegExpPrototype
        | ClassId::ArrayBufferPrototype
        | ClassId::ArrayBufferConstructor
        | ClassId::SharedArrayBufferPrototype
        | ClassId::SharedArrayBufferConstructor
        | ClassId::TypedArrayPrototype
        | ClassId::TypedArrayConstructor
        | ClassId::Uint8ArrayPrototype
        | ClassId::Uint8ArrayConstructor
        | ClassId::Uint8ClampedArrayPrototype
        | ClassId::Uint8ClampedArrayConstructor
        | ClassId::Uint16ArrayPrototype
        | ClassId::Uint16ArrayConstructor
        | ClassId::Uint32ArrayPrototype
        | ClassId::Uint32ArrayConstructor
        | ClassId::BigUint64ArrayPrototype
        | ClassId::BigUint64ArrayConstructor
        | ClassId::Int8ArrayPrototype
        | ClassId::Int8ArrayConstructor
        | ClassId::Int16ArrayPrototype
        | ClassId::Int16ArrayConstructor
        | ClassId::Int32ArrayPrototype
        | ClassId::Int32ArrayConstructor
        | ClassId::BigInt64ArrayPrototype
        | ClassId::BigInt64ArrayConstructor
        | ClassId::Float16ArrayPrototype
        | ClassId::Float16ArrayConstructor
        | ClassId::Float32ArrayPrototype
        | ClassId::Float32ArrayConstructor
        | ClassId::Float64ArrayPrototype
        | ClassId::Float64ArrayConstructor
        | ClassId::DataViewPrototype
        | ClassId::DataViewConstructor
        | ClassId::AtomicsObject
        | ClassId::DisposableStackPrototype
        | ClassId::DisposableStackConstructor
        | ClassId::AsyncDisposableStackPrototype
        | ClassId::AsyncDisposableStackConstructor
        | ClassId::SuppressedErrorPrototype
        | ClassId::SuppressedErrorConstructor
        | ClassId::DatePrototype
        | ClassId::DateConstructor
        | ClassId::LocalePrototype
        | ClassId::LocaleConstructor
        | ClassId::CollatorPrototype
        | ClassId::CollatorConstructor
        | ClassId::ListFormatPrototype
        | ClassId::ListFormatConstructor
        | ClassId::DisplayNamesPrototype
        | ClassId::DisplayNamesConstructor
        | ClassId::SegmenterPrototype
        | ClassId::SegmenterConstructor
        | ClassId::SegmentsPrototype
        | ClassId::SegmentIteratorPrototype
        | ClassId::DurationPrototype
        | ClassId::DurationConstructor
        | ClassId::InstantPrototype
        | ClassId::InstantConstructor
        | ClassId::PlainTimePrototype
        | ClassId::PlainTimeConstructor
        | ClassId::Now
        | ClassId::Temporal
        | ClassId::PlainDatePrototype
        | ClassId::PlainDateConstructor
        | ClassId::PlainDateTimePrototype
        | ClassId::PlainDateTimeConstructor
        | ClassId::PlainYearMonthPrototype
        | ClassId::PlainYearMonthConstructor
        | ClassId::PlainMonthDayPrototype
        | ClassId::PlainMonthDayConstructor
        | ClassId::ZonedDateTimePrototype
        | ClassId::ZonedDateTimeConstructor
        | ClassId::NumberFormatPrototype
        | ClassId::NumberFormatConstructor
        | ClassId::PluralRulesPrototype
        | ClassId::PluralRulesConstructor
        | ClassId::DurationFormatPrototype
        | ClassId::DurationFormatConstructor
        | ClassId::DateTimeFormatPrototype
        | ClassId::DateTimeFormatConstructor
        | ClassId::RelativeTimeFormatPrototype
        | ClassId::RelativeTimeFormatConstructor => BuiltIn,

        ClassId::Test262GlobalObject | ClassId::Dollar262Object | ClassId::AgentObject | ClassId::IsHTMLDDA => {
            Refused("only test262 has these")
        }
        ClassId::ReplObject | ClassId::ReplConsoleClient => Refused("only the REPL has these"),
        ClassId::HostObject
        | ClassId::HostFunction
        | ClassId::HostArray
        | ClassId::HostModule
        | ClassId::EmbedderCell => Embedder,

        ClassId::Console | ClassId::ConsoleClient | ClassId::SyntheticModule => {
            Refused("this kind of cell is not in snapshots yet")
        }
    }
}
