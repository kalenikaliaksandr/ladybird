/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The names of the objects that every realm has, and what the page changed on them.
//!
//! The names come from a second realm, made the way the loading process will make its own: an object of the page's realm
//! is built in if walking both realms side by side, from the same roots along the same properties, leads to it and to
//! an object of the same nature in the new realm. The way there is its name. Where the two differ is what the page
//! changed, whatever it did to get there, so nothing has to note changes while the page runs.

use crate::snapshot::{Field, JsLoader, JsWriter};
use core::ops::ControlFlow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use ak::{Utf16FlyString, const_str_eq};
use foldhash::fast::RandomState;
use libsnapshot_rust::SnapshotInParts;

use super::Wire;
use super::kinds::{Kind, Part, embedder, header, hidden_objects_of_embedder};
use super::writer::describe_key;
use super::{Loader, Refusal, Writer};
use crate::console::Console;
use crate::embedding::host::host_object::host_class_of;
use crate::gc::class::class_of;
use crate::gc::class_id::ClassId;
use crate::gc::defer_gc::DeferGc;
use crate::interpreter::vm::Vm;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::object::Object;
use crate::layout::realm::Realm;
use crate::layout::value::Value;
use crate::runtime::accessor::AccessorPart;
use crate::runtime::array::Array;
use crate::runtime::common_property_names::NAMES;
use crate::runtime::console_object::ConsoleObject;
use crate::runtime::indexed_properties::ValueAndAttributes;
use crate::runtime::intrinsics::Intrinsics;
use crate::runtime::native_function::NativeFunction;
use crate::runtime::native_javascript_backed_function::NativeJavaScriptBackedFunction;
use crate::runtime::object::UnmadeProperty;
use crate::runtime::property_key::PropertyKey;
use crate::runtime::regexp_constructor::RegExpConstructor;
use crate::runtime::regexp_legacy_static_properties::RegExpLegacyStaticProperties;
use crate::runtime::symbol;
use crate::runtime::value::same_value;

/// Global properties can be deleted or replaced. The realm still uses its own intrinsics.
macro_rules! intrinsic_roots {
    (types { $($name:literal => $constructor:ident, $prototype:ident;)* }
     created { $($created_name:literal => $created:ident;)* }
     lazy { $($lazy_name:literal => $lazy:ident;)* }) => {
        const ROOTS: &[(&str, fn(&Vm, Gc<Realm>) -> Gc<Object>)] = &[
            ("globalThis", |_, realm| realm.global_object()),
            $(
                (concat!("%", $name, "%"), |vm, realm| realm.intrinsics().$constructor(vm).upcast()),
                (concat!("%", $name, ".prototype%"), |vm, realm| realm.intrinsics().$prototype(vm)),
            )*
            $(($created_name, |_, realm| realm.intrinsics().$created().upcast()),)*
            $(($lazy_name, |vm, realm| realm.intrinsics().$lazy(vm).upcast()),)*
            ("%ThrowTypeError%", |vm, realm| {
                realm.intrinsics().throw_type_error_accessor().getter(vm)
                    .expect("%ThrowTypeError% is the getter of its accessor").upcast()
            }),
        ];

        const SLOTS_OF_ROOTS: &[&str] = &[
            $(stringify!($constructor), stringify!($prototype),)*
            $(stringify!($created),)*
            $(stringify!($lazy),)*
        ];
    };
}

intrinsic_roots! {
    types {
        "AggregateError" => aggregate_error_constructor, aggregate_error_prototype;
        "Array" => array_constructor, array_prototype;
        "ArrayBuffer" => array_buffer_constructor, array_buffer_prototype;
        "AsyncDisposableStack" => async_disposable_stack_constructor, async_disposable_stack_prototype;
        "AsyncFunction" => async_function_constructor, async_function_prototype;
        "AsyncGeneratorFunction" => async_generator_function_constructor, async_generator_function_prototype;
        "BigInt" => bigint_constructor, bigint_prototype;
        "Boolean" => boolean_constructor, boolean_prototype;
        "DataView" => data_view_constructor, data_view_prototype;
        "Date" => date_constructor, date_prototype;
        "DisposableStack" => disposable_stack_constructor, disposable_stack_prototype;
        "Error" => error_constructor, error_prototype;
        "FinalizationRegistry" => finalization_registry_constructor, finalization_registry_prototype;
        "Function" => function_constructor, function_prototype;
        "GeneratorFunction" => generator_function_constructor, generator_function_prototype;
        "Iterator" => iterator_constructor, iterator_prototype;
        "Map" => map_constructor, map_prototype;
        "Number" => number_constructor, number_prototype;
        "Object" => object_constructor, object_prototype;
        "Promise" => promise_constructor, promise_prototype;
        "RegExp" => regexp_constructor, regexp_prototype;
        "Set" => set_constructor, set_prototype;
        "SharedArrayBuffer" => shared_array_buffer_constructor, shared_array_buffer_prototype;
        "String" => string_constructor, string_prototype;
        "SuppressedError" => suppressed_error_constructor, suppressed_error_prototype;
        "Symbol" => symbol_constructor, symbol_prototype;
        "WeakMap" => weak_map_constructor, weak_map_prototype;
        "WeakRef" => weak_ref_constructor, weak_ref_prototype;
        "WeakSet" => weak_set_constructor, weak_set_prototype;
        "TypedArray" => typed_array_constructor, typed_array_prototype;
        "EvalError" => eval_error_constructor, eval_error_prototype;
        "InternalError" => internal_error_constructor, internal_error_prototype;
        "RangeError" => range_error_constructor, range_error_prototype;
        "ReferenceError" => reference_error_constructor, reference_error_prototype;
        "SyntaxError" => syntax_error_constructor, syntax_error_prototype;
        "TypeError" => type_error_constructor, type_error_prototype;
        "URIError" => uri_error_constructor, uri_error_prototype;
        "Uint8Array" => uint8_array_constructor, uint8_array_prototype;
        "Uint8ClampedArray" => uint8_clamped_array_constructor, uint8_clamped_array_prototype;
        "Uint16Array" => uint16_array_constructor, uint16_array_prototype;
        "Uint32Array" => uint32_array_constructor, uint32_array_prototype;
        "BigUint64Array" => big_uint64_array_constructor, big_uint64_array_prototype;
        "Int8Array" => int8_array_constructor, int8_array_prototype;
        "Int16Array" => int16_array_constructor, int16_array_prototype;
        "Int32Array" => int32_array_constructor, int32_array_prototype;
        "BigInt64Array" => big_int64_array_constructor, big_int64_array_prototype;
        "Float16Array" => float16_array_constructor, float16_array_prototype;
        "Float32Array" => float32_array_constructor, float32_array_prototype;
        "Float64Array" => float64_array_constructor, float64_array_prototype;
        "Intl.Collator" => intl_collator_constructor, intl_collator_prototype;
        "Intl.DateTimeFormat" => intl_date_time_format_constructor, intl_date_time_format_prototype;
        "Intl.DisplayNames" => intl_display_names_constructor, intl_display_names_prototype;
        "Intl.DurationFormat" => intl_duration_format_constructor, intl_duration_format_prototype;
        "Intl.ListFormat" => intl_list_format_constructor, intl_list_format_prototype;
        "Intl.Locale" => intl_locale_constructor, intl_locale_prototype;
        "Intl.NumberFormat" => intl_number_format_constructor, intl_number_format_prototype;
        "Intl.PluralRules" => intl_plural_rules_constructor, intl_plural_rules_prototype;
        "Intl.RelativeTimeFormat" => intl_relative_time_format_constructor, intl_relative_time_format_prototype;
        "Intl.Segmenter" => intl_segmenter_constructor, intl_segmenter_prototype;
        "Temporal.Duration" => temporal_duration_constructor, temporal_duration_prototype;
        "Temporal.Instant" => temporal_instant_constructor, temporal_instant_prototype;
        "Temporal.PlainDate" => temporal_plain_date_constructor, temporal_plain_date_prototype;
        "Temporal.PlainDateTime" => temporal_plain_date_time_constructor, temporal_plain_date_time_prototype;
        "Temporal.PlainMonthDay" => temporal_plain_month_day_constructor, temporal_plain_month_day_prototype;
        "Temporal.PlainTime" => temporal_plain_time_constructor, temporal_plain_time_prototype;
        "Temporal.PlainYearMonth" => temporal_plain_year_month_constructor, temporal_plain_year_month_prototype;
        "Temporal.ZonedDateTime" => temporal_zoned_date_time_constructor, temporal_zoned_date_time_prototype;
    }
    created {
        "%Proxy%" => proxy_constructor;
        "%AsyncFromSyncIteratorPrototype%" => async_from_sync_iterator_prototype;
        "%AsyncGeneratorPrototype%" => async_generator_prototype;
        "%GeneratorPrototype%" => generator_prototype;
        "%WrapForValidIteratorPrototype%" => wrap_for_valid_iterator_prototype;
        "%IntlSegmentsPrototype%" => intl_segments_prototype;
        "%eval%" => eval_function;
        "%isFinite%" => is_finite_function;
        "%isNaN%" => is_nan_function;
        "%parseFloat%" => parse_float_function;
        "%parseInt%" => parse_int_function;
        "%decodeURI%" => decode_uri_function;
        "%decodeURIComponent%" => decode_uri_component_function;
        "%encodeURI%" => encode_uri_function;
        "%encodeURIComponent%" => encode_uri_component_function;
        "%escape%" => escape_function;
        "%unescape%" => unescape_function;
        "%Array.prototype.values%" => array_prototype_values_function;
        "%Date.now%" => date_constructor_now_function;
        "%GeneratorFunction.prototype.prototype.next%" => generator_prototype_next_function;
        "%JSON.parse%" => json_parse_function;
        "%JSON.stringify%" => json_stringify_function;
        "%Object.prototype.toString%" => object_prototype_to_string_function;
        "%ArrayIteratorPrototype%" => array_iterator_prototype;
        "%AsyncIteratorPrototype%" => async_iterator_prototype;
        "%IntlSegmentIteratorPrototype%" => intl_segment_iterator_prototype;
        "%IteratorHelperPrototype%" => iterator_helper_prototype;
        "%MapIteratorPrototype%" => map_iterator_prototype;
        "%RegExpStringIteratorPrototype%" => regexp_string_iterator_prototype;
        "%SetIteratorPrototype%" => set_iterator_prototype;
        "%StringIteratorPrototype%" => string_iterator_prototype;
    }
    lazy {
        "%Atomics%" => atomics_object;
        "%Intl%" => intl_object;
        "%JSON%" => json_object;
        "%Math%" => math_object;
        "%Temporal%" => temporal_object;
        "%Reflect%" => reflect_object;
        "%console%" => console_object;
        "%Array.fromAsync%" => from_async_array_constructor_function;
        "%Array.prototype.every%" => every_array_prototype_function;
        "%Array.prototype.filter%" => filter_array_prototype_function;
        "%Array.prototype.find%" => find_array_prototype_function;
        "%Array.prototype.findIndex%" => find_index_array_prototype_function;
        "%Array.prototype.findLast%" => find_last_array_prototype_function;
        "%Array.prototype.findLastIndex%" => find_last_index_array_prototype_function;
        "%Array.prototype.forEach%" => for_each_array_prototype_function;
        "%Array.prototype.map%" => map_array_prototype_function;
        "%Array.prototype.reduce%" => reduce_array_prototype_function;
        "%Array.prototype.reduceRight%" => reduce_right_array_prototype_function;
        "%Array.prototype.some%" => some_array_prototype_function;
    }
}

/// Whether only the engine calls the function, or uses the object.
const fn is_out_of_reach_of_script(slot: &str) -> bool {
    const ABSTRACT_OPERATION: &str = "_abstract_operation_function";
    let is_abstract_operation = slot.len() > ABSTRACT_OPERATION.len()
        && const_str_eq(
            slot.split_at(slot.len() - ABSTRACT_OPERATION.len()).1,
            ABSTRACT_OPERATION,
        );
    is_abstract_operation || const_str_eq(slot, "default_collator")
}

const fn is_root(slot: &str) -> bool {
    let mut i = 0;
    while i < SLOTS_OF_ROOTS.len() {
        if const_str_eq(slot, SLOTS_OF_ROOTS[i]) {
            return true;
        }
        i += 1;
    }
    false
}

// NB: Script can change an intrinsic while nothing else that the page has leads to it.
const _: () = {
    let mut i = 0;
    while i < Intrinsics::SLOTS.len() {
        let (slot_missing_in_intrinsic_roots, holds_an_object) = Intrinsics::SLOTS[i];
        if holds_an_object
            && !is_root(slot_missing_in_intrinsic_roots)
            && !is_out_of_reach_of_script(slot_missing_in_intrinsic_roots)
        {
            panic!("{}", slot_missing_in_intrinsic_roots);
        }
        i += 1;
    }
};

/// One step on the way from a root to a built-in object.
#[derive(Clone, PartialEq, Eq)]
enum Step {
    /// The value of an own property.
    Value(PropertyKey),
    Getter(PropertyKey),
    Setter(PropertyKey),
    /// [[Prototype]]
    Prototype,
}

/// An object of a new realm, how the walk got there, and the object of the page's realm it stands for, if any.
struct Node {
    new: Gc<Object>,
    /// The number of the realm.
    realm: u32,
    parent: Option<(u32, Step)>,
    root: Option<Rc<str>>,
    page: Option<Gc<Object>>,
}

pub struct Builtins<'a> {
    defer_gc: &'a DeferGc<'a>,
    nodes: Vec<Node>,
    of_new: HashMap<usize, u32, RandomState>,
    of_page: HashMap<usize, u32, RandomState>,
    changed: Vec<Gc<Object>>,
    /// How many of `nodes` were walked to have every built-in object of the new realms, rather than those that the
    /// page's realms have as well.
    completed: usize,
    /// The nodes of the first `indexed` that have such a nature, in their order.
    by_nature: HashMap<Nature, Vec<u32>, RandomState>,
    indexed: usize,
}

/// What objects that has_same_nature() holds for have in common, with the number of their realm.
#[derive(PartialEq, Eq, Hash)]
struct Nature {
    realm: u32,
    class: usize,
    function_name: Option<Utf16FlyString>,
}

impl Nature {
    fn of(object: Gc<Object>, realm: u32) -> Self {
        let name_of_native_function = || object.downcast::<NativeFunction>().map(|function| function.name());
        Self {
            realm,
            class: class_of(object).id as usize,
            function_name: object
                .downcast::<NativeJavaScriptBackedFunction>()
                .map(|function| function.shared_data().name())
                .or_else(name_of_native_function),
        }
    }
}

fn address<T>(cell: Gc<T>) -> usize {
    cell.as_ptr() as usize
}

impl<'a> Builtins<'a> {
    pub fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            defer_gc,
            nodes: Vec::new(),
            of_new: HashMap::default(),
            of_page: HashMap::default(),
            changed: Vec::new(),
            completed: 0,
            by_nature: HashMap::default(),
            indexed: 0,
        }
    }

    /// Finds the built-in objects of a realm of the page, whose number is `realm`, and returns those that are changed.
    /// This makes functions of the new realm that nothing read yet, but none of the page's, and the built-in types of
    /// both. Each realm of the page needs a new realm of its own.
    pub fn compare(
        &mut self,
        vm: &Vm,
        defer_gc: &DeferGc<'_>,
        realm: u32,
        page_realm: Gc<Realm>,
        new_realm: Gc<Realm>,
    ) -> Vec<Gc<Object>> {
        let builtins = self;
        let first = builtins.nodes.len();
        let mut queue = VecDeque::new();
        // NB: Prototypes that no property leads to come last, so that names say as much as they can.
        let mut prototypes = VecDeque::new();
        for (name, find) in ROOTS {
            let (page, new) = (find(vm, page_realm), find(vm, new_realm));
            if builtins.of_new.contains_key(&address(new)) {
                continue;
            }
            builtins.add(new, realm, Some(page), None, Some((*name).into()));
            queue.push_back((page, new));
        }
        for hidden in hidden_objects_of_embedder() {
            if let Some(page) = (hidden.find)(vm, page_realm, false)
                && let Some(new) = (hidden.find)(vm, new_realm, true)
                && !builtins.of_new.contains_key(&address(new))
            {
                builtins.add(new, realm, Some(page), None, Some(hidden.name.into()));
                queue.push_back((page, new));
            }
        }
        loop {
            while let Some((page, new)) = queue.pop_front() {
                if builtins.compare_objects(vm, defer_gc, page, new, &mut queue) {
                    builtins.changed.push(page);
                }
                prototypes.push_back((page, new));
            }
            let Some((page, new)) = prototypes.pop_front() else {
                break;
            };
            if let (Some(page_prototype), Some(new_prototype)) = (page.prototype(), new.prototype())
                && !builtins.of_page.contains_key(&address(page_prototype))
                && !builtins.of_new.contains_key(&address(new_prototype))
                && has_same_nature(page_prototype, new_prototype)
            {
                let parent = builtins.of_new[&address(new)];
                builtins.add(
                    new_prototype,
                    realm,
                    Some(page_prototype),
                    Some((parent, Step::Prototype)),
                    None,
                );
                queue.push_back((page_prototype, new_prototype));
            }
        }
        for index in first..builtins.nodes.len() {
            let node = &builtins.nodes[index];
            if let Some(page) = node.page
                && (!builtins.stands_for(page.prototype(), node.new.prototype()) || has_changed_slots(page))
                && !builtins.changed.contains(&page)
            {
                builtins.changed.push(page);
            }
        }
        core::mem::take(&mut builtins.changed)
    }

    fn add(
        &mut self,
        new: Gc<Object>,
        realm: u32,
        page: Option<Gc<Object>>,
        parent: Option<(u32, Step)>,
        root: Option<Rc<str>>,
    ) -> u32 {
        let index = self.nodes.len() as u32;
        self.nodes.push(Node {
            new,
            realm,
            parent,
            root,
            page,
        });
        self.of_new.entry(address(new)).or_insert(index);
        if let Some(page) = page {
            self.of_page.entry(address(page)).or_insert(index);
        }
        index
    }

    /// Whether the object of the page is the one that stands for the object of the new realm.
    fn stands_for(&self, page: Option<Gc<Object>>, new: Option<Gc<Object>>) -> bool {
        match (page, new) {
            (None, None) => true,
            (Some(page), Some(new)) => match self.of_page.get(&address(page)) {
                Some(&node) => self.nodes[node as usize].new == new,
                None => false,
            },
            _ => false,
        }
    }

    pub fn knows(&self, cell: Gc<CellHeader>) -> bool {
        self.of_page.contains_key(&address(cell))
    }

    /// Whether the object of the page at the end of `step` from `parent` stands for the one of the new realm. The first
    /// time the walk gets to both, it does if they are of the same nature, and the walk goes on from there.
    fn is_same_object(
        &mut self,
        page: Gc<Object>,
        new: Gc<Object>,
        parent: u32,
        step: Step,
        queue: &mut VecDeque<(Gc<Object>, Gc<Object>)>,
    ) -> bool {
        match (self.of_page.get(&address(page)), self.of_new.get(&address(new))) {
            (Some(page_node), Some(new_node)) => return page_node == new_node,
            (Some(_), None) => return false,
            (None, Some(&new_node)) if self.nodes[new_node as usize].page.is_some() => return false,
            _ => {}
        }
        if !has_same_nature(page, new) {
            return false;
        }
        let realm = self.nodes[parent as usize].realm;
        self.add(new, realm, Some(page), Some((parent, step)), None);
        queue.push_back((page, new));
        true
    }

    /// Whether the page changed anything about a built-in object but its [[Prototype]].
    fn compare_objects(
        &mut self,
        vm: &Vm,
        defer_gc: &DeferGc<'_>,
        page: Gc<Object>,
        new: Gc<Object>,
        queue: &mut VecDeque<(Gc<Object>, Gc<Object>)>,
    ) -> bool {
        let parent = self.of_new[&address(new)];
        let mut is_changed = page.extensible() != new.extensible();
        let page_keys = keys_of(defer_gc, page);
        let new_keys = keys_of(defer_gc, new);
        is_changed |= page_keys != new_keys;
        for key in &new_keys {
            is_changed |= !self.is_same_property(vm, page, new, key, parent, queue);
        }
        is_changed
    }

    /// Whether an own property of a built-in object is as the realm made it. If only its attributes are not, what it holds
    /// still has the name of the place.
    fn is_same_property(
        &mut self,
        vm: &Vm,
        page: Gc<Object>,
        new: Gc<Object>,
        key: &PropertyKey,
        parent: u32,
        queue: &mut VecDeque<(Gc<Object>, Gc<Object>)>,
    ) -> bool {
        let attributes_of = |object: Gc<Object>| object.property_as_stored(key).map(|property| property.attributes);
        self.holds_the_same(vm, page, new, key, parent, queue) && attributes_of(page) == attributes_of(new)
    }

    fn holds_the_same(
        &mut self,
        vm: &Vm,
        page: Gc<Object>,
        new: Gc<Object>,
        key: &PropertyKey,
        parent: u32,
        queue: &mut VecDeque<(Gc<Object>, Gc<Object>)>,
    ) -> bool {
        let (Some(page_property), Some(new_property)) = (page.property_as_stored(key), new.property_as_stored(key))
        else {
            return false;
        };
        match page.unmade_property(vm, key, page_property.value) {
            // NB: Nothing read it, so nothing can have changed it. complete() reads those of the new realm.
            Some(UnmadeProperty::Native(record)) => {
                let new_value = new_property.value;
                return match new.unmade_property(vm, key, new_value) {
                    Some(unmade) => unmade == UnmadeProperty::Native(record),
                    None if new_value.is_accessor() => new_value.as_accessor().native_record() == Some(record),
                    None => {
                        let placeholder = page_property.value.as_accessor();
                        new_value.is_object()
                            && placeholder.is_function_placeholder()
                            && has_same_nature(
                                placeholder
                                    .make_function_of_placeholder(vm, new.shape().realm())
                                    .upcast(),
                                new_value.as_object(),
                            )
                    }
                };
            }
            // NB: Script gets at built-in types without reading the global that has their names: %Array.prototype% through
            //     an array literal, and a match changes %RegExp%. So this makes them, as reading the global would.
            Some(UnmadeProperty::Intrinsic) => {
                let (Some(page_property), Some(new_property)) = (page.storage_get(vm, key), new.storage_get(vm, key))
                else {
                    return false;
                };
                let (page, new) = (page_property.value, new_property.value);
                return page.is_object()
                    && new.is_object()
                    && self.is_same_object(
                        page.as_object(),
                        new.as_object(),
                        parent,
                        Step::Value(key.clone()),
                        queue,
                    );
            }
            None if page_property.value.is_accessor() => {
                let accessor = page_property.value.as_accessor();
                let offset = new.shape().lookup(key).expect("the object has the property").offset;
                if !new.get_direct(offset).is_accessor() {
                    return false;
                }
                let new_accessor = new.own_accessor(vm, offset);
                if accessor.has_unmade_functions() && accessor.native_record() != new_accessor.native_record() {
                    return false;
                }
                for part in [AccessorPart::Getter, AccessorPart::Setter] {
                    if accessor.has_unmade_part(part) {
                        continue;
                    }
                    let (page_function, new_function, step) = match part {
                        AccessorPart::Getter => (
                            accessor.getter_if_made(),
                            new_accessor.getter(vm),
                            Step::Getter(key.clone()),
                        ),
                        AccessorPart::Setter => (
                            accessor.setter_if_made(),
                            new_accessor.setter(vm),
                            Step::Setter(key.clone()),
                        ),
                    };
                    let is_same = match (page_function, new_function) {
                        (None, None) => true,
                        (Some(page), Some(new)) => {
                            self.is_same_object(page.upcast(), new.upcast(), parent, step, queue)
                        }
                        _ => false,
                    };
                    if !is_same {
                        return false;
                    }
                }
                return true;
            }
            None => {}
        }
        let new_value = new.storage_get(vm, key).expect("the object has the property").value;
        let page_value = page_property.value;
        if page_value.is_object() && new_value.is_object() {
            return self.is_same_object(
                page_value.as_object(),
                new_value.as_object(),
                parent,
                Step::Value(key.clone()),
                queue,
            );
        }
        !page_value.is_object()
            && !new_value.is_object()
            && !new_value.is_accessor()
            && same_value(page_value, new_value)
    }

    /// Gives a built-in object its name that the page took from its place, for example to call it from what it put
    /// there. Returns false if no object of the new realm with the number `realm` is of the same nature.
    pub fn find_displaced(&mut self, vm: &Vm, realm: u32, cell: Gc<CellHeader>) -> bool {
        let Some(page) = cell.downcast::<Object>() else {
            return false;
        };
        self.complete(vm, self.defer_gc);
        for (index, node) in self.nodes.iter().enumerate().skip(self.indexed) {
            let alike = self.by_nature.entry(Nature::of(node.new, node.realm)).or_default();
            alike.push(index as u32);
        }
        self.indexed = self.nodes.len();
        // NB: Some native functions are in several places as an object each. Where more than one of them is displaced,
        //     any of those places tells the objects apart as well as another.
        let alike = self.by_nature.get(&Nature::of(page, realm)).into_iter().flatten();
        let node = alike.copied().find(|node| {
            let node = &self.nodes[*node as usize];
            node.page.is_none() && has_same_nature(page, node.new)
        });
        let Some(node) = node else {
            return false;
        };
        self.nodes[node as usize].page = Some(page);
        self.of_page.insert(address(page), node);
        true
    }

    /// Walks all of the new realms.
    fn complete(&mut self, vm: &Vm, defer_gc: &DeferGc<'_>) {
        let mut index = self.completed;
        while index < self.nodes.len() {
            let new = self.nodes[index].new;
            for key in keys_of(defer_gc, new) {
                let property = new.storage_get(vm, &key).expect("the object has the property");
                if property.value.is_object() {
                    self.add_new(property.value.as_object(), index, Step::Value(key));
                } else if property.value.is_accessor() {
                    let offset = property
                        .property_offset
                        .expect("accessors of built-in objects are named properties");
                    let accessor = new.own_accessor(vm, offset);
                    if let Some(getter) = accessor.getter(vm) {
                        self.add_new(getter.upcast(), index, Step::Getter(key.clone()));
                    }
                    if let Some(setter) = accessor.setter(vm) {
                        self.add_new(setter.upcast(), index, Step::Setter(key));
                    }
                }
            }
            if let Some(prototype) = new.prototype() {
                self.add_new(prototype, index, Step::Prototype);
            }
            index += 1;
        }
        self.completed = index;
    }

    fn add_new(&mut self, new: Gc<Object>, parent: usize, step: Step) {
        if !self.of_new.contains_key(&address(new)) {
            let realm = self.nodes[parent].realm;
            self.add(new, realm, None, Some((parent as u32, step)), None);
        }
    }

    /// The root and the steps that lead to a node.
    fn way_to(&self, _: &DeferGc<'_>, mut node: u32) -> (Rc<str>, Vec<Step>) {
        let mut steps = Vec::new();
        loop {
            let at = &self.nodes[node as usize];
            match (&at.parent, &at.root) {
                (_, Some(root)) => {
                    steps.reverse();
                    return (Rc::clone(root), steps);
                }
                (Some((parent, step)), None) => {
                    steps.push(step.clone());
                    node = *parent;
                }
                (None, None) => unreachable!("every node that is no root has a parent"),
            }
        }
    }

    pub fn name_of(&self, defer_gc: &DeferGc<'_>, cell: Gc<CellHeader>) -> Option<String> {
        let node = *self.of_page.get(&address(cell))?;
        let (root, steps) = self.way_to(defer_gc, node);
        let name = name_of_way(&root, &steps);
        Some(match self.nodes[node as usize].realm {
            0 => name,
            realm => format!("realm {realm}: {name}"),
        })
    }
}

/// The name of a built-in object as the specifications write it, like `%Array.prototype.map%` or
/// `get Map.prototype.size`.
fn name_of_way(root: &str, steps: &[Step]) -> String {
    let mut name = root.trim_matches('%').to_string();
    let mut prefix = "";
    for step in steps {
        match step {
            Step::Prototype => name.push_str(".[[Prototype]]"),
            Step::Value(key) | Step::Getter(key) | Step::Setter(key) => {
                let key = describe_key(key);
                if name == "globalThis" {
                    name.clear();
                } else if !key.starts_with('[') {
                    name.push('.');
                }
                name.push_str(&key);
            }
        }
        match step {
            Step::Getter(_) => prefix = "get ",
            Step::Setter(_) => prefix = "set ",
            _ => {}
        }
    }
    if name == "globalThis" {
        name
    } else {
        format!("{prefix}%{name}%")
    }
}

/// The keys of an object's own properties, in the order they were created, without those that only save the engine a call.
fn keys_of(_: &DeferGc<'_>, object: Gc<Object>) -> Vec<PropertyKey> {
    let mut keys: Vec<PropertyKey> = object.indexed_indices().into_iter().map(PropertyKey::from).collect();
    object.shape().for_each_property_in_insertion_order(|key, _| {
        if !only_saves_a_call(key) {
            keys.push(key.clone());
        }
        ControlFlow::Continue(())
    });
    keys
}

/// Whether keys_of() finds any.
fn has_keys(object: Gc<Object>) -> bool {
    let mut has_key = !object.indexed_indices().is_empty();
    object.shape().for_each_property_in_insertion_order(|key, _| {
        has_key |= !only_saves_a_call(key);
        match has_key {
            true => ControlFlow::Break(()),
            false => ControlFlow::Continue(()),
        }
    });
    has_key
}

fn only_saves_a_call(key: &PropertyKey) -> bool {
    key.is_symbol() && key.as_symbol().kind() == symbol::Kind::CachedValue
}

/// Whether two objects could be the same built-in object of two realms: of the same class, and the same function if they
/// are functions.
fn has_same_nature(page: Gc<Object>, new: Gc<Object>) -> bool {
    let class = class_of(page);
    if class.id != class_of(new).id || matches!(class.id, ClassId::Array) {
        return false;
    }
    if let (Some(page), Some(new)) = (
        page.downcast::<NativeJavaScriptBackedFunction>(),
        new.downcast::<NativeJavaScriptBackedFunction>(),
    ) {
        return page.shared_data().name() == new.shared_data().name();
    }
    // NB: A host class table says what an object of the embedder is, and there is one for each interface.
    let table_of = |object: Gc<Object>| host_class_of(&object).map(core::ptr::from_ref);
    if table_of(page) != table_of(new) {
        return false;
    }
    match (page.downcast::<NativeFunction>(), new.downcast::<NativeFunction>()) {
        (Some(page), Some(new)) => page.runs_the_same_code_as(&new),
        _ => true,
    }
}

/// The slots of a built-in object that running script changes, besides its properties.
pub trait BuiltinSlots: SnapshotInParts {
    fn wire() -> Wire;
    fn are_as_new(&self) -> bool;
    fn write(&self, writer: &mut Writer<'_>);
    fn read(&self, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal>;
}

/// Calls `with` with the slots of an object that has some.
fn with_console<R>(object: Gc<Object>, with: impl FnOnce(&Console) -> R) -> Option<R> {
    object.downcast::<ConsoleObject>().map(|object| with(&object.console()))
}

fn with_regexp_statics<R>(object: Gc<Object>, with: impl FnOnce(&RegExpLegacyStaticProperties) -> R) -> Option<R> {
    object
        .downcast::<RegExpConstructor>()
        .map(|constructor| with(constructor.legacy_static_properties()))
}

fn has_changed_slots(object: Gc<Object>) -> bool {
    if let Some(array) = object.downcast::<Array>() {
        return array.indexed_array_like_size() != 0 || !array.length_is_writable();
    }
    with_console(object, |slots| !slots.are_as_new())
        .or_else(|| with_regexp_statics(object, |slots| !slots.are_as_new()))
        .unwrap_or(false)
}

/// A built-in object: its name, and what the page changed on it.
pub const BUILTIN: Kind = Kind {
    name: "Builtin",
    meaning: 1,
    // The way to it, along properties from the global object or an intrinsic.
    head: || {
        let step = |name: &str| Field::new(name, Wire::Record(vec![Field::new("key", Wire::PropertyKey)]));
        // NB: These are read in this order.
        Wire::Record(vec![
            Field::new("from", Wire::Bytes),
            Field::new(
                "steps",
                Wire::list(Wire::Choice(vec![
                    step("value of"),
                    step("getter of"),
                    step("setter of"),
                    Field::new("[[Prototype]]", Wire::NOTHING),
                ])),
            ),
        ])
    },
    retired: &[],
    parts: &[Part {
        answers: &[],
        count: 8,
        fields: |fields| {
            fields.push(Field::new(
                "[[Prototype]]",
                Wire::optional(Wire::optional(Wire::Reference)),
            ));
            fields.push(Field::new("is no longer extensible", Wire::Boolean));
            fields.push(Field::new("deleted", Wire::list(Wire::PropertyKey)));
            fields.push(Field::new(
                "defined",
                Wire::list(Wire::Record(vec![
                    Field::new("key", Wire::PropertyKey),
                    Field::new(super::object::ATTRIBUTES, Wire::Unsigned),
                    Field::new("value", Wire::PropertyValue),
                ])),
            ));
            fields.push(Field::new(
                "slots of %RegExp%",
                Wire::optional(RegExpLegacyStaticProperties::wire()),
            ));
            fields.push(Field::new("slots of console", Wire::optional(Console::wire())));
            fields.push(Field::new(
                "length of %Array.prototype%",
                Wire::optional(Wire::Record(vec![
                    Field::new("value", Wire::Unsigned),
                    Field::new("[[Writable]]", Wire::Boolean),
                ])),
            ));
            fields.push(Field::new(
                "property order",
                Wire::optional(Wire::list(Wire::PropertyKey)),
            ));
        },
        write: |cell, writer| write_builtin(writer, header(cell)),
        read_field: |cell, index, loader, wire| read_builtin(header(cell), index, loader, wire),
        set_initial: |_, _, _| {},
    }],
    make: |loader| find_builtin(loader).map(|c| c.as_non_null().cast()),
    after_load: |_, _| Ok(()),
};

fn write_builtin(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
    let page = super::writer::as_object(cell);
    let node = writer.js().builtins.of_page[&address(cell)];
    let new = writer.js().builtins.nodes[node as usize].new;
    if !writer.is_searching() {
        let (root, steps) = writer.js().builtins.way_to(writer.defer_gc(), node);
        writer.write_head(|writer| {
            writer.write_bytes(root.as_bytes());
            writer.write_unsigned(steps.len() as u64);
            for step in &steps {
                let (tag, key) = match step {
                    Step::Value(key) => (0, Some(key)),
                    Step::Getter(key) => (1, Some(key)),
                    Step::Setter(key) => (2, Some(key)),
                    Step::Prototype => (3, None),
                };
                writer.write_unsigned(tag);
                if let Some(key) = key {
                    writer.write_property_key(key);
                }
            }
        });
    }

    writer.enter_field("[[Prototype]]");
    let has_same_prototype = writer.js().builtins.stands_for(page.prototype(), new.prototype());
    writer.write_boolean(!has_same_prototype);
    if !has_same_prototype {
        writer.write_optional_reference(page.prototype().map(Gc::upcast));
    }
    writer.write_boolean(new.extensible() && !page.extensible());

    let (page_keys, new_keys) = (keys_of(writer.defer_gc(), page), keys_of(writer.defer_gc(), new));
    let page_set: HashSet<_> = page_keys.iter().collect();
    let new_set: HashSet<_> = new_keys.iter().collect();
    let deleted: Vec<_> = new_keys.iter().filter(|key| !page_set.contains(key)).collect();
    writer.write_unsigned(deleted.len() as u64);
    for key in deleted {
        writer.write_property_key(key);
    }

    let vm = writer.vm();
    let mut unread = VecDeque::new();
    let defined: Vec<PropertyKey> = page_keys
        .iter()
        .filter(|key| {
            !new_set.contains(key)
                || !writer
                    .js_mut()
                    .builtins
                    .is_same_property(vm, page, new, key, node, &mut unread)
        })
        .cloned()
        .collect();
    writer.write_unsigned(defined.len() as u64);
    for key in &defined {
        let property = page.storage_get(vm, key).expect("the object has the property");
        let mut value = property.value;
        if value.is_accessor()
            && let Some(offset) = property.property_offset
        {
            let accessor = page.own_accessor(vm, offset);
            let _ = (accessor.getter(vm), accessor.setter(vm));
            value = Value::from_accessor(accessor);
        }
        writer.write_property_key(key);
        writer.write_unsigned(u64::from(property.attributes.bits()));
        writer.property(Some(key));
        writer.write_value_as(value, super::ValueType::Property);
    }
    writer.property(None);

    writer.enter_field("slots");
    let has_regexp = with_regexp_statics(page, |slots| !slots.are_as_new()).unwrap_or(false);
    writer.write_boolean(has_regexp);
    if has_regexp {
        with_regexp_statics(page, |slots| slots.write(writer));
    }
    let has_console = with_console(page, |slots| !slots.are_as_new()).unwrap_or(false);
    writer.write_boolean(has_console);
    if has_console {
        with_console(page, |slots| slots.write(writer));
    }
    let array = page.downcast::<Array>();
    writer.write_boolean(array.is_some());
    if let Some(array) = array {
        writer.write_unsigned(u64::from(array.indexed_array_like_size()));
        writer.write_boolean(array.length_is_writable());
    }

    // Surviving keys keep their positions and new keys are appended. Indices always sort numerically.
    let retained = new_keys.iter().filter(|key| !key.is_number() && page_set.contains(key));
    let added = page_keys
        .iter()
        .filter(|key| !key.is_number() && !new_set.contains(key));
    let named = page_keys.iter().filter(|key| !key.is_number());
    let reordered = retained.chain(added).ne(named.clone());
    writer.write_boolean(reordered);
    if reordered {
        writer.write_unsigned(named.clone().count() as u64);
        for key in named {
            writer.write_property_key(key);
        }
    }
}

pub struct BuiltinPatch<'a> {
    _defer_gc: &'a DeferGc<'a>,
    changed_keys: HashSet<PropertyKey>,
    array_length: Option<(u32, bool)>,
    order: Option<Vec<PropertyKey>>,
}

impl<'a> BuiltinPatch<'a> {
    fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            _defer_gc: defer_gc,
            changed_keys: HashSet::new(),
            array_length: None,
            order: None,
        }
    }

    fn apply(self, vm: &Vm, defer_gc: &DeferGc<'_>, object: Gc<Object>) -> Result<(), Refusal> {
        match (object.downcast::<Array>(), self.array_length) {
            (Some(array), Some((length, writable))) => {
                if length < array.indexed_array_like_size() || !array.set_indexed_array_like_size(length as usize) {
                    return Err(Refusal::damaged("an element exceeds the length of %Array.prototype%"));
                }
                array.set_length_is_writable(writable);
            }
            (None, None) => {}
            _ => {
                return Err(Refusal::damaged(
                    "the length of %Array.prototype% is on the wrong object or missing",
                ));
            }
        }
        let Some(order) = self.order else {
            return Ok(());
        };
        let keys = keys_of(defer_gc, object);
        let named = keys.iter().filter(|key| !key.is_number());
        let mut remaining: HashSet<_> = named.clone().collect();
        if remaining.len() != order.len() || !order.iter().all(|key| remaining.remove(key)) {
            return Err(Refusal::damaged("a built-in property order does not match the keys"));
        }
        let unchanged = named.zip(&order).take_while(|(a, b)| a == b).count();
        for key in &order[unchanged..] {
            let property = object
                .storage_get(vm, key)
                .ok_or_else(|| Refusal::damaged("a built-in property is missing"))?;
            object.storage_delete(vm, key);
            object.storage_set(vm, key, property);
        }
        Ok(())
    }
}

pub fn finish_patches(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    let (vm, defer_gc) = (loader.vm(), loader.defer_gc());
    for (object, patch) in loader.js_mut().builtin_patches.drain() {
        patch.apply(vm, defer_gc, object)?;
        if let Some(embedder) = embedder() {
            (embedder.keep_changed_builtin)(vm, object);
        }
    }
    Ok(())
}

/// Finds the object with the next name in the realm, which nothing has changed yet.
fn find_builtin(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
    let (vm, defer_gc) = (loader.vm(), loader.defer_gc());
    let root_name = core::str::from_utf8(loader.read_bytes()?).map_err(|_| Refusal::damaged("a name is not UTF-8"))?;
    let root = match ROOTS.iter().find(|(name, _)| *name == root_name) {
        Some((_, find)) => Some(find(vm, loader.realm())),
        None => {
            let mut hidden = hidden_objects_of_embedder().into_iter();
            let hidden = hidden.find(|hidden| hidden.name == root_name);
            hidden.and_then(|hidden| (hidden.find)(vm, loader.realm(), true))
        }
    };
    let mut object = root.ok_or_else(|| Refusal::new(format!("this build has no built-in object {root_name}")))?;
    let mut steps = Vec::new();
    let wire = loader.head_wire();
    let wire_of_step = wire.fields()?[1].wire.element()?;
    for _ in 0..loader.read_count()? {
        let step = match wire_of_step.choice(loader.read_index()?)?.0 {
            "value of" => Step::Value(loader.read_property_key()?),
            "getter of" => Step::Getter(loader.read_property_key()?),
            "setter of" => Step::Setter(loader.read_property_key()?),
            "[[Prototype]]" => Step::Prototype,
            name => return Err(Refusal::unknown_choice("step in the name of a built-in object", name)),
        };
        let next = match &step {
            Step::Value(key) => object
                .storage_get(vm, key)
                .filter(|property| property.value.is_object())
                .map(|property| property.value.as_object()),
            Step::Getter(key) | Step::Setter(key) => object.shape().lookup(key).and_then(|metadata| {
                if !object.get_direct(metadata.offset).is_accessor() {
                    return None;
                }
                let accessor = object.own_accessor(vm, metadata.offset);
                match step {
                    Step::Getter(_) => accessor.getter(vm),
                    _ => accessor.setter(vm),
                }
                .map(Gc::upcast)
            }),
            Step::Prototype => object.prototype(),
        };
        steps.push(step);
        object = next.ok_or_else(|| {
            Refusal::new(format!(
                "this build has no built-in object {}",
                name_of_way(root_name, &steps)
            ))
        })?;
    }
    if loader
        .js_mut()
        .builtin_patches
        .insert(object, BuiltinPatch::new(defer_gc))
        .is_some()
    {
        return Err(Refusal::damaged("a built-in object occurs twice"));
    }
    Ok(object.upcast())
}

fn read_builtin(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
    let vm = loader.vm();
    let object = super::writer::as_object(cell);
    match index {
        0 => {
            if loader.read_boolean()? {
                let prototype = loader.read_boolean()?.then(|| loader.read_gc::<Object>()).transpose()?;
                object.set_prototype(vm, prototype);
            }
        }
        1 => {
            // NB: This comes before the fields that define properties, which are not asked whether they may.
            if loader.read_boolean()? {
                object.set_non_extensible(vm);
            }
        }
        2 | 3 => {
            for _ in 0..loader.read_count()? {
                let key = loader.read_storage_key()?;
                if key == NAMES.length && object.downcast::<Array>().is_some() {
                    return Err(Refusal::damaged("the array length is not an ordinary property"));
                }
                let patch = loader
                    .js_mut()
                    .builtin_patches
                    .get_mut(&object)
                    .ok_or_else(|| Refusal::damaged("a built-in has no head"))?;
                if !patch.changed_keys.insert(key.clone()) {
                    return Err(Refusal::damaged("a built-in property key occurs twice"));
                }
                if index == 2 {
                    // NB: What a newer build no longer has is gone already.
                    if object.storage_has(&key) {
                        object.storage_delete(vm, &key);
                    }
                } else {
                    let attributes = super::object::read_attributes(loader)?;
                    let value = loader.read_value_as(super::ValueType::Property)?;
                    object.storage_set(vm, &key, ValueAndAttributes::new(value, attributes));
                }
            }
        }
        4 | 5 => {
            if !loader.read_boolean()? {
                return Ok(());
            }
            let wire = wire.element()?;
            let read = if index == 4 {
                with_regexp_statics(object, |slots| slots.read(loader, wire))
            } else {
                with_console(object, |slots| slots.read(loader, wire))
            };
            return read.unwrap_or_else(|| Err(Refusal::damaged("an object has the slots of another")));
        }
        6 => {
            if loader.read_boolean()? {
                let length = (loader.read_index()?, loader.read_boolean()?);
                loader
                    .js_mut()
                    .builtin_patches
                    .get_mut(&object)
                    .ok_or_else(|| Refusal::damaged("a built-in has no head"))?
                    .array_length = Some(length);
            }
        }
        7 => {
            if loader.read_boolean()? {
                let order = (0..loader.read_count()?)
                    .map(|_| loader.read_storage_key())
                    .collect::<Result<_, _>>()?;
                loader
                    .js_mut()
                    .builtin_patches
                    .get_mut(&object)
                    .ok_or_else(|| Refusal::damaged("a built-in has no head"))?
                    .order = Some(order);
            }
        }
        _ => unreachable!("the kind has no such field"),
    }
    Ok(())
}

/// What script did to an object of the embedder that is no built-in one, but starts out with a [[Prototype]] and
/// properties that the embedder gives it: `new` is its counterpart in the new realm.
pub fn wire_of_changes() -> Wire {
    Wire::optional(Wire::Record(vec![
        Field::new("[[Prototype]]", Wire::optional(Wire::optional(Wire::Reference))),
        Field::new("is no longer extensible", Wire::Boolean),
        Field::new(
            "defined",
            Wire::list(Wire::Record(vec![
                Field::new("key", Wire::PropertyKey),
                Field::new(super::object::ATTRIBUTES, Wire::Unsigned),
                Field::new("value", Wire::PropertyValue),
            ])),
        ),
    ]))
}

/// The own properties of `page` that `new` does not have. Those that both have are not configurable, so they are the
/// same.
fn keys_that_script_added(defer_gc: &DeferGc<'_>, page: Gc<Object>, new: Gc<Object>) -> Vec<PropertyKey> {
    let mut keys = keys_of(defer_gc, page);
    if !keys.is_empty() {
        let initial = keys_of(defer_gc, new);
        keys.retain(|key| !initial.contains(key));
    }
    keys
}

pub fn has_changes(writer: &Writer<'_>, page: Gc<Object>, new: Gc<Object>) -> bool {
    !writer.js().builtins.stands_for(page.prototype(), new.prototype())
        || page.extensible() != new.extensible()
        || !keys_that_script_added(writer.defer_gc(), page, new).is_empty()
}

/// Whether script changed a function that only the engine gives properties: as has_changes(), but these are configurable.
pub fn is_changed_function(writer: &Writer<'_>, page: Gc<Object>, new: Gc<Object>) -> bool {
    let has_kept = |key: &PropertyKey| {
        let [before, now] = [new, page].map(|function| function.storage_get(writer.vm(), key));
        before
            .zip(now)
            .is_some_and(|(before, now)| before.attributes == now.attributes && same_value(before.value, now.value))
    };
    has_changes(writer, page, new) || !keys_of(writer.defer_gc(), new).iter().all(has_kept)
}

/// Whether script may have changed an object of the embedder. has_changes() is sure, but needs a counterpart.
pub fn may_have_changes(writer: &Writer<'_>, object: Gc<Object>) -> bool {
    let is_builtin = |prototype: Gc<Object>| writer.js().builtins.knows(prototype.upcast());
    has_keys(object) || !object.extensible() || !object.prototype().is_some_and(is_builtin)
}

pub fn write_changes(writer: &mut Writer<'_>, page: Gc<Object>, new: Gc<Object>) {
    let is_changed = has_changes(writer, page, new);
    writer.write_boolean(is_changed);
    if !is_changed {
        return;
    }
    writer.enter_field("[[Prototype]]");
    let has_same_prototype = writer.js().builtins.stands_for(page.prototype(), new.prototype());
    writer.write_boolean(!has_same_prototype);
    if !has_same_prototype {
        writer.write_optional_reference(page.prototype().map(Gc::upcast));
    }
    writer.write_boolean(new.extensible() && !page.extensible());
    let keys = keys_that_script_added(writer.defer_gc(), page, new);
    writer.write_unsigned(keys.len() as u64);
    for key in &keys {
        let property = page.storage_get(writer.vm(), key).expect("the object has the property");
        writer.write_property_key(key);
        writer.write_unsigned(u64::from(property.attributes.bits()));
        writer.property(Some(key));
        writer.write_value_as(property.value, super::ValueType::Property);
    }
    writer.property(None);
}

/// Does to `object` what script did to the one of write_changes(). Returns whether it did anything.
pub fn read_changes(loader: &mut Loader<'_>, object: Gc<Object>) -> Result<bool, Refusal> {
    let vm = loader.vm();
    if !loader.read_boolean()? {
        return Ok(false);
    }
    if loader.read_boolean()? {
        let prototype = loader.read_boolean()?.then(|| loader.read_gc::<Object>()).transpose()?;
        object.set_prototype(vm, prototype);
    }
    let is_no_longer_extensible = loader.read_boolean()?;
    let mut keys = HashSet::new();
    for _ in 0..loader.read_count()? {
        let key = loader.read_storage_key()?;
        if !keys.insert(key.clone()) {
            return Err(Refusal::damaged("a property key occurs twice"));
        }
        let attributes = super::object::read_attributes(loader)?;
        let value = loader.read_value_as(super::ValueType::Property)?;
        object.storage_set(vm, &key, ValueAndAttributes::new(value, attributes));
    }
    if is_no_longer_extensible {
        object.set_non_extensible(vm);
    }
    Ok(true)
}
