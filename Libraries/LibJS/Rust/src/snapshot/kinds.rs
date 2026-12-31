/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The kinds of cells a file has, and the decision for every class of cells.

use core::ffi::c_void;
use core::marker::PhantomData;
use core::ptr::NonNull;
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

macro_rules! define_kinds {
    ($($id:ident = $kind:expr;)*) => {
        $(pub const $id: &'static Kind = {
            static KIND: Kind = $kind;
            &KIND
        };)*
        pub static KINDS: &[&Kind] = &[$($id,)*];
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
    Refused(String),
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

define_kinds! {
    STRING = super::primitives::STRING;
    SYMBOL = super::primitives::SYMBOL;
    BIG_INT = super::primitives::BIGINT;
    REALM = super::primitives::REALM;
    BUILTIN = super::builtins::BUILTIN;
    GLOBAL_ENVIRONMENT = super::primitives::GLOBAL_ENVIRONMENT;
    SCRIPT = super::code::SCRIPT;
    DECLARATIVE_ENVIRONMENT = super::code::DECLARATIVE_ENVIRONMENT;
    FUNCTION_ENVIRONMENT = super::code::FUNCTION_ENVIRONMENT;
    FUNCTION = super::code::FUNCTION;
    OBJECT = super::object::OBJECT;
    ARRAY = super::object::ARRAY;
    PRIVATE_ENVIRONMENT = super::code::PRIVATE_ENVIRONMENT;
    MODULE_ENVIRONMENT = super::code::MODULE_ENVIRONMENT;
    SOURCE_TEXT_MODULE = super::code::SOURCE_TEXT_MODULE;
    MODULE_NAMESPACE = of::<crate::runtime::module_namespace_object::ModuleNamespaceObject>();
    OBJECT_ENVIRONMENT = super::code::OBJECT_ENVIRONMENT;
    JOB_CALLBACK = of::<crate::runtime::job_callback::JobCallback>();
    DATE = of::<crate::runtime::date::Date>();
    NUMBER_OBJECT = of::<crate::runtime::number_object::NumberObject>();
    BOOLEAN_OBJECT = of::<crate::runtime::boolean_object::BooleanObject>();
    STRING_OBJECT = of::<crate::runtime::string_object::StringObject>();
    SYMBOL_OBJECT = of::<crate::runtime::symbol_object::SymbolObject>();
    BIG_INT_OBJECT = of::<crate::runtime::big_int_object::BigIntObject>();
    MAP = of::<crate::runtime::map::Map>();
    SET = of::<crate::runtime::set::Set>();
    WEAK_MAP = of::<crate::runtime::weak_map::WeakMap>();
    WEAK_SET = of::<crate::runtime::weak_set::WeakSet>();
    WEAK_REF = of::<crate::runtime::weak_ref::WeakRef>();
    FINALIZATION_REGISTRY =
        of::<crate::runtime::finalization_registry::FinalizationRegistry>();
    SET_ITERATOR = of::<crate::runtime::set_iterator::SetIterator>();
    PROMISE = of::<crate::runtime::promise::Promise>();
    PROMISE_CAPABILITY = of::<crate::runtime::promise_capability::PromiseCapability>();
    RESOLVING_FUNCTIONS = of::<crate::runtime::promise_capability::ResolvingFunctions>();
    PROMISE_REACTION = of::<crate::runtime::promise_reaction::PromiseReaction>();
    PROMISE_RESOLVING_FUNCTION = of::<crate::runtime::promise_resolving_function::PromiseResolvingFunction>();
    REMAINING_ELEMENTS = of::<crate::runtime::promise_resolving_element_functions::RemainingElements>();
    PROMISE_VALUE_LIST = of::<crate::runtime::promise_resolving_element_functions::PromiseValueList>();
    PROMISE_ALL_RESOLVE_ELEMENT_FUNCTION = of::<crate::runtime::promise_resolving_element_functions::PromiseAllResolveElementFunction>();
    PROMISE_ALL_SETTLED_RESOLVE_ELEMENT_FUNCTION = of::<crate::runtime::promise_resolving_element_functions::PromiseAllSettledResolveElementFunction>();
    PROMISE_ALL_SETTLED_REJECT_ELEMENT_FUNCTION = of::<crate::runtime::promise_resolving_element_functions::PromiseAllSettledRejectElementFunction>();
    PROMISE_ANY_REJECT_ELEMENT_FUNCTION = of::<crate::runtime::promise_resolving_element_functions::PromiseAnyRejectElementFunction>();
    GENERATOR = super::frames::kind_with_paused_function::<crate::runtime::generator_object::GeneratorObject>();
    ITERATOR_HELPER = super::frames::kind_with_paused_function::<crate::runtime::iterator_helper::IteratorHelper>();
    ASYNC_GENERATOR = super::frames::kind_with_paused_function::<crate::runtime::async_generator::AsyncGenerator>();
    ASYNC_FUNCTION = super::frames::kind_with_paused_function::<crate::runtime::async_function_driver_wrapper::AsyncFunctionDriverWrapper>();
    ITERATOR_RECORD = of::<crate::runtime::iterator::IteratorRecord>();
    ITERATOR = of::<crate::runtime::iterator::Iterator>();
    WINDOWS_ITERATOR = of::<crate::runtime::iterator_prototype::WindowsIterator>();
    FLAT_MAP_ITERATOR = of::<crate::runtime::iterator_prototype::FlatMapIterator>();
    CONCAT_ITERATOR = of::<crate::runtime::iterator_constructor::ConcatIterator>();
    ZIP_ITERATOR = of::<crate::runtime::iterator_constructor::ZipIterator>();
    ARRAY_ITERATOR = of::<crate::runtime::array_iterator::ArrayIterator>();
    STRING_ITERATOR = of::<crate::runtime::string_iterator::StringIterator>();
    REG_EXP_STRING_ITERATOR = of::<crate::runtime::regexp_string_iterator::RegExpStringIterator>();
    ASYNC_FROM_SYNC_ITERATOR = of::<crate::runtime::async_from_sync_iterator::AsyncFromSyncIterator>();
    RAW_JSON_OBJECT = of::<crate::runtime::raw_json_object::RawJSONObject>();
    DISPOSABLE_STACK = of::<crate::runtime::disposable_stack::DisposableStack>();
    ASYNC_DISPOSABLE_STACK = of::<crate::runtime::async_disposable_stack::AsyncDisposableStack>();
    DISPOSABLE_RESOURCE_STACK = of::<crate::runtime::disposable_resource_stack::DisposableResourceStack>();
    PROPERTY_ENUMERATION = super::frames::PROPERTY_ENUMERATION;
    MAP_ITERATOR = of::<crate::runtime::map_iterator::MapIterator>();
    ERROR = of::<crate::runtime::error::Error>();
    EVAL_ERROR = of::<crate::runtime::error::EvalError>();
    INTERNAL_ERROR = of::<crate::runtime::error::InternalError>();
    RANGE_ERROR = of::<crate::runtime::error::RangeError>();
    REFERENCE_ERROR = of::<crate::runtime::error::ReferenceError>();
    SYNTAX_ERROR = of::<crate::runtime::error::SyntaxError>();
    TYPE_ERROR = of::<crate::runtime::error::TypeError>();
    URI_ERROR = of::<crate::runtime::error::URIError>();
    AGGREGATE_ERROR = of::<crate::runtime::aggregate_error::AggregateError>();
    SUPPRESSED_ERROR = of::<crate::runtime::suppressed_error::SuppressedError>();
    REG_EXP_OBJECT = of::<crate::runtime::regexp_object::RegExpObject>();
    ARRAY_BUFFER = of::<crate::runtime::array_buffer::ArrayBuffer>();
    UINT8_ARRAY = of::<crate::runtime::typed_array::Uint8Array>();
    UINT8_CLAMPED_ARRAY = of::<crate::runtime::typed_array::Uint8ClampedArray>();
    UINT16_ARRAY = of::<crate::runtime::typed_array::Uint16Array>();
    UINT32_ARRAY = of::<crate::runtime::typed_array::Uint32Array>();
    BIG_UINT64_ARRAY = of::<crate::runtime::typed_array::BigUint64Array>();
    INT8_ARRAY = of::<crate::runtime::typed_array::Int8Array>();
    INT16_ARRAY = of::<crate::runtime::typed_array::Int16Array>();
    INT32_ARRAY = of::<crate::runtime::typed_array::Int32Array>();
    BIG_INT64_ARRAY = of::<crate::runtime::typed_array::BigInt64Array>();
    FLOAT16_ARRAY = of::<crate::runtime::typed_array::Float16Array>();
    FLOAT32_ARRAY = of::<crate::runtime::typed_array::Float32Array>();
    FLOAT64_ARRAY = of::<crate::runtime::typed_array::Float64Array>();
    DATA_VIEW = of::<crate::runtime::data_view::DataView>();
    PROXY_OBJECT = of::<crate::runtime::proxy_object::ProxyObject>();
    LOCALE = of::<crate::runtime::intl::locale::Locale>();
    COLLATOR = of::<crate::runtime::intl::collator::Collator>();
    COLLATOR_COMPARE_FUNCTION = of::<crate::runtime::intl::collator_compare_function::CollatorCompareFunction>();
    LIST_FORMAT = of::<crate::runtime::intl::list_format::ListFormat>();
    DISPLAY_NAMES = of::<crate::runtime::intl::display_names::DisplayNames>();
    SEGMENTER = of::<crate::runtime::intl::segmenter::Segmenter>();
    SEGMENTS = of::<crate::runtime::intl::segments::Segments>();
    NUMBER_FORMAT = of::<crate::runtime::intl::number_format::NumberFormat>();
    NUMBER_FORMAT_FUNCTION = of::<crate::runtime::intl::number_format_function::NumberFormatFunction>();
    PLURAL_RULES = of::<crate::runtime::intl::plural_rules::PluralRules>();
    DURATION_FORMAT = of::<crate::runtime::intl::duration_format::DurationFormat>();
    DATE_TIME_FORMAT = of::<crate::runtime::intl::date_time_format::DateTimeFormat>();
    DATE_TIME_FORMAT_FUNCTION = of::<crate::runtime::intl::date_time_format_function::DateTimeFormatFunction>();
    RELATIVE_TIME_FORMAT = of::<crate::runtime::intl::relative_time_format::RelativeTimeFormat>();
    DURATION = of::<crate::runtime::temporal::duration::Duration>();
    INSTANT = of::<crate::runtime::temporal::instant::Instant>();
    PLAIN_TIME = of::<crate::runtime::temporal::plain_time::PlainTime>();
    PLAIN_DATE = of::<crate::runtime::temporal::plain_date::PlainDate>();
    PLAIN_DATE_TIME = of::<crate::runtime::temporal::plain_date_time::PlainDateTime>();
    PLAIN_MONTH_DAY = of::<crate::runtime::temporal::plain_month_day::PlainMonthDay>();
    PLAIN_YEAR_MONTH = of::<crate::runtime::temporal::plain_year_month::PlainYearMonth>();
    ZONED_DATE_TIME = of::<crate::runtime::temporal::zoned_date_time::ZonedDateTime>();
    BOUND_FUNCTION = kind_with_extra_state::<crate::runtime::bound_function::BoundFunction>();
    ARGUMENTS_OBJECT = kind_with_extra_state::<crate::runtime::arguments_object::ArgumentsObject>();
    SEGMENT_ITERATOR = kind_with_extra_state::<crate::runtime::intl::segment_iterator::SegmentIterator>();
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

/// The decision for each class. There is no other arm on purpose: a new class of cells does not compile until
/// somebody decides what a snapshot does with it.
pub fn decision_for(class: ClassId) -> Decision {
    use Decision::{BuiltIn, Embedder, Internal, Kind, Refused, Steps};
    const TODO: &str = "this kind of cell is not in snapshots yet";
    match class {
        ClassId::PrimitiveString
        | ClassId::RopeString
        | ClassId::Substring
        | ClassId::InlineString
        | ClassId::InlineString16
        | ClassId::InlineString48
        | ClassId::InlineString64
        | ClassId::InlineString128 => Kind(STRING),
        ClassId::Symbol => Kind(SYMBOL),
        ClassId::BigInt => Kind(BIG_INT),
        ClassId::Realm => Kind(REALM),
        ClassId::GlobalEnvironment => Kind(GLOBAL_ENVIRONMENT),
        ClassId::Script => Kind(SCRIPT),
        ClassId::ModuleEnvironment => Kind(MODULE_ENVIRONMENT),
        ClassId::SourceTextModule => Kind(SOURCE_TEXT_MODULE),
        ClassId::ModuleNamespaceObject => Kind(MODULE_NAMESPACE),
        ClassId::DeclarativeEnvironment => Kind(DECLARATIVE_ENVIRONMENT),
        ClassId::FunctionEnvironment => Kind(FUNCTION_ENVIRONMENT),
        ClassId::EcmascriptFunctionObject | ClassId::EcmascriptFunctionObjectWithRareData => Kind(FUNCTION),
        ClassId::Object => Kind(OBJECT),
        ClassId::Array => Kind(ARRAY),
        ClassId::Promise => Kind(PROMISE),
        ClassId::PromiseCapability => Kind(PROMISE_CAPABILITY),
        ClassId::ResolvingFunctions => Kind(RESOLVING_FUNCTIONS),
        ClassId::PromiseReaction => Kind(PROMISE_REACTION),
        ClassId::PromiseResolvingFunction => Kind(PROMISE_RESOLVING_FUNCTION),
        ClassId::RemainingElements => Kind(REMAINING_ELEMENTS),
        ClassId::PromiseValueList => Kind(PROMISE_VALUE_LIST),
        ClassId::PromiseAllResolveElementFunction => Kind(PROMISE_ALL_RESOLVE_ELEMENT_FUNCTION),
        ClassId::PromiseAllSettledResolveElementFunction => Kind(PROMISE_ALL_SETTLED_RESOLVE_ELEMENT_FUNCTION),
        ClassId::PromiseAllSettledRejectElementFunction => Kind(PROMISE_ALL_SETTLED_REJECT_ELEMENT_FUNCTION),
        ClassId::PromiseAnyRejectElementFunction => Kind(PROMISE_ANY_REJECT_ELEMENT_FUNCTION),
        ClassId::GeneratorObject => Kind(GENERATOR),
        ClassId::IteratorHelper => Kind(ITERATOR_HELPER),
        ClassId::AsyncGenerator => Kind(ASYNC_GENERATOR),
        ClassId::AsyncFunctionDriverWrapper => Kind(ASYNC_FUNCTION),
        ClassId::IteratorRecord => Kind(ITERATOR_RECORD),
        ClassId::Iterator => Kind(ITERATOR),
        ClassId::WindowsIterator => Kind(WINDOWS_ITERATOR),
        ClassId::FlatMapIterator => Kind(FLAT_MAP_ITERATOR),
        ClassId::ConcatIterator => Kind(CONCAT_ITERATOR),
        ClassId::ZipIterator => Kind(ZIP_ITERATOR),
        ClassId::ArrayIterator => Kind(ARRAY_ITERATOR),
        ClassId::StringIterator => Kind(STRING_ITERATOR),
        ClassId::RegExpStringIterator => Kind(REG_EXP_STRING_ITERATOR),
        ClassId::AsyncFromSyncIterator => Kind(ASYNC_FROM_SYNC_ITERATOR),
        ClassId::RawJSONObject => Kind(RAW_JSON_OBJECT),
        ClassId::DisposableStack => Kind(DISPOSABLE_STACK),
        ClassId::AsyncDisposableStack => Kind(ASYNC_DISPOSABLE_STACK),
        ClassId::DisposableResourceStack => Kind(DISPOSABLE_RESOURCE_STACK),
        ClassId::ObjectPropertyIteratorCacheData => Kind(PROPERTY_ENUMERATION),
        ClassId::SetIterator => Kind(SET_ITERATOR),
        ClassId::MapIterator => Kind(MAP_ITERATOR),
        ClassId::PrivateEnvironment => Kind(PRIVATE_ENVIRONMENT),
        ClassId::ObjectEnvironment => Kind(OBJECT_ENVIRONMENT),
        ClassId::JobCallback => Kind(JOB_CALLBACK),
        ClassId::Date => Kind(DATE),
        ClassId::NumberObject => Kind(NUMBER_OBJECT),
        ClassId::BooleanObject => Kind(BOOLEAN_OBJECT),
        ClassId::StringObject => Kind(STRING_OBJECT),
        ClassId::SymbolObject => Kind(SYMBOL_OBJECT),
        ClassId::BigIntObject => Kind(BIG_INT_OBJECT),
        ClassId::Map => Kind(MAP),
        ClassId::Set => Kind(SET),
        ClassId::WeakMap => Kind(WEAK_MAP),
        ClassId::WeakSet => Kind(WEAK_SET),
        ClassId::WeakRef => Kind(WEAK_REF),
        ClassId::FinalizationRegistry => Kind(FINALIZATION_REGISTRY),

        ClassId::Error => Kind(ERROR),
        ClassId::EvalError => Kind(EVAL_ERROR),
        ClassId::InternalError => Kind(INTERNAL_ERROR),
        ClassId::RangeError => Kind(RANGE_ERROR),
        ClassId::ReferenceError => Kind(REFERENCE_ERROR),
        ClassId::SyntaxError => Kind(SYNTAX_ERROR),
        ClassId::TypeError => Kind(TYPE_ERROR),
        ClassId::URIError => Kind(URI_ERROR),
        ClassId::AggregateError => Kind(AGGREGATE_ERROR),
        ClassId::SuppressedError => Kind(SUPPRESSED_ERROR),
        ClassId::RegExpObject => Kind(REG_EXP_OBJECT),
        ClassId::ArrayBuffer => Kind(ARRAY_BUFFER),
        ClassId::Uint8Array => Kind(UINT8_ARRAY),
        ClassId::Uint8ClampedArray => Kind(UINT8_CLAMPED_ARRAY),
        ClassId::Uint16Array => Kind(UINT16_ARRAY),
        ClassId::Uint32Array => Kind(UINT32_ARRAY),
        ClassId::BigUint64Array => Kind(BIG_UINT64_ARRAY),
        ClassId::Int8Array => Kind(INT8_ARRAY),
        ClassId::Int16Array => Kind(INT16_ARRAY),
        ClassId::Int32Array => Kind(INT32_ARRAY),
        ClassId::BigInt64Array => Kind(BIG_INT64_ARRAY),
        ClassId::Float16Array => Kind(FLOAT16_ARRAY),
        ClassId::Float32Array => Kind(FLOAT32_ARRAY),
        ClassId::Float64Array => Kind(FLOAT64_ARRAY),
        ClassId::DataView => Kind(DATA_VIEW),
        ClassId::ProxyObject => Kind(PROXY_OBJECT),
        ClassId::Locale => Kind(LOCALE),
        ClassId::Collator => Kind(COLLATOR),
        ClassId::CollatorCompareFunction => Kind(COLLATOR_COMPARE_FUNCTION),
        ClassId::ListFormat => Kind(LIST_FORMAT),
        ClassId::DisplayNames => Kind(DISPLAY_NAMES),
        ClassId::Segmenter => Kind(SEGMENTER),
        ClassId::Segments => Kind(SEGMENTS),
        ClassId::NumberFormat => Kind(NUMBER_FORMAT),
        ClassId::NumberFormatFunction => Kind(NUMBER_FORMAT_FUNCTION),
        ClassId::PluralRules => Kind(PLURAL_RULES),
        ClassId::DurationFormat => Kind(DURATION_FORMAT),
        ClassId::DateTimeFormat => Kind(DATE_TIME_FORMAT),
        ClassId::DateTimeFormatFunction => Kind(DATE_TIME_FORMAT_FUNCTION),
        ClassId::RelativeTimeFormat => Kind(RELATIVE_TIME_FORMAT),
        ClassId::Duration => Kind(DURATION),
        ClassId::Instant => Kind(INSTANT),
        ClassId::PlainTime => Kind(PLAIN_TIME),
        ClassId::PlainDate => Kind(PLAIN_DATE),
        ClassId::PlainDateTime => Kind(PLAIN_DATE_TIME),
        ClassId::PlainMonthDay => Kind(PLAIN_MONTH_DAY),
        ClassId::PlainYearMonth => Kind(PLAIN_YEAR_MONTH),
        ClassId::ZonedDateTime => Kind(ZONED_DATE_TIME),
        ClassId::BoundFunction => Kind(BOUND_FUNCTION),
        ClassId::CapturingNativeFunction => Steps,
        ClassId::ArgumentsObject => Kind(ARGUMENTS_OBJECT),
        ClassId::SegmentIterator => Kind(SEGMENT_ITERATOR),

        // Parts of other cells, and what the engine makes again.
        ClassId::Executable
        | ClassId::Accessor
        | ClassId::NativeAccessor
        | ClassId::Shape
        | ClassId::WatchpointSet
        | ClassId::SpecialPropertyCache
        | ClassId::DeclarativeEnvironmentRareData
        | ClassId::DescriptorArray
        | ClassId::DictionaryPropertyTable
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
        | ClassId::NativeJavaScriptBackedFunction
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
        | ClassId::ConsoleObject
        | ClassId::ConsoleObjectPrototype
        | ClassId::ScriptObject
        | ClassId::PromisePrototype
        | ClassId::PromiseConstructor
        | ClassId::MapPrototype
        | ClassId::MapConstructor
        | ClassId::SetPrototype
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
        | ClassId::RegExpConstructor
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
        | ClassId::Intl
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

        ClassId::DirectGetterFunction => BuiltIn,

        ClassId::Console | ClassId::ConsoleClient | ClassId::SyntheticModule => Refused(TODO),
    }
}
