/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What every object has: [[Prototype]], [[Extensible]], and its own properties in the order they were created.
//!
//! Many objects of a page have the same prototype and the same keys with the same attributes, so the file has each such
//! list once, and an object is the number of its list and its values. The list says what the specification says about
//! the object, and nothing about how this build stores it: any number of lists may be the same.

use crate::snapshot::{Field, JsLoader, JsWriter};
use core::cell::Cell;
use core::ops::ControlFlow;
use core::ptr::NonNull;
use std::collections::HashMap;

use foldhash::fast::RandomState;

use super::Wire;
use super::kinds::{self, Kind, Part, header};
use super::stream::ByteWriter;
use super::writer::value_tag;
use super::{Loader, Refusal, SnapshotState, Writer};
use crate::gc::class::{Class, class_of};
use crate::gc::class_id::ClassId;
use crate::gc::defer_gc::{DeferGc, Deferred};
use crate::interpreter::vm::Vm;
use crate::layout::cell::Gc;
use crate::layout::object::{IndexedStorageKind, Object};
use crate::layout::shape::{MAX_TRANSITIONS_BEFORE_CONVERTING_TO_DICTIONARY, Shape};
use crate::layout::value::Value;
use crate::runtime::array::Array;
use crate::runtime::function_object::FunctionObject;
use crate::runtime::indexed_properties::ValueAndAttributes;
use crate::runtime::object::MayInterfereWithIndexedPropertyAccess;
use crate::runtime::property_attributes::{Attribute, PropertyAttributes};
use crate::runtime::property_key::PropertyKey;
use libsnapshot_rust::kind::no_head;
use libsnapshot_rust::numbers::read_reference;
use libsnapshot_rust::wire::{Table, write_table};

const EXTENSIBLE: u8 = 1 << 0;
/// The object has a [[ParameterMap]] slot: it is the arguments object of a function in strict mode.
const HAS_PARAMETER_MAP: u8 = 1 << 1;

#[derive(Default)]
pub struct PropertyListWriter {
    lists: ByteWriter,
    count: u32,
    lengths: Vec<usize>,
    /// The lists that objects of a shape have, and where such objects have the values.
    of_shapes: HashMap<(usize, bool), (u32, Slots), RandomState>,
}

/// Where the objects of a shape have their values, in the order of the property list.
type Slots = std::rc::Rc<[u32]>;

pub const PROPERTY_LISTS: &str = "lists of properties";

/// What an entry of the table PROPERTY_LISTS is. The names say what the bits are, as they are written and read as they are.
pub fn wire_of_property_list() -> Wire {
    Wire::Record(vec![
        Field::new("flags (1 [[Extensible]], 2 has [[ParameterMap]])", Wire::Unsigned),
        Field::new("[[Prototype]]", Wire::optional(Wire::Reference)),
        Field::new(
            "properties",
            Wire::list(Wire::Record(vec![
                Field::new("key", Wire::PropertyKey),
                Field::new(ATTRIBUTES, Wire::Unsigned),
            ])),
        ),
    ])
}

/// How many properties the objects with each list have, before the lists are read.
pub fn lengths_of_property_lists(loader: &Loader<'_>) -> Result<Vec<usize>, Refusal> {
    let Some(table) = loader.table(PROPERTY_LISTS) else {
        return Ok(Vec::new());
    };
    let mut entries = table.entries;
    let lengths = (0..table.count).map(|_| {
        entries.unsigned()?;
        if entries.byte()? != 0 {
            read_reference(&mut entries)?;
        }
        let count = entries.count()?;
        for _ in 0..count {
            // The key, and the attributes.
            entries.unsigned()?;
            entries.unsigned()?;
        }
        Ok(count)
    });
    lengths.collect()
}

/// The name of a field that has the attributes of a property.
pub const ATTRIBUTES: &str = "attributes (1 [[Writable]], 2 [[Enumerable]], 4 [[Configurable]])";

impl PropertyListWriter {
    /// How many bytes of what finish() writes are lists.
    pub fn size_of_entries(&self) -> usize {
        self.lists.bytes.len()
    }

    pub fn finish(&self, file: &mut ByteWriter) {
        write_table(
            file,
            PROPERTY_LISTS,
            &wire_of_property_list(),
            self.count as usize,
            &self.lists.bytes,
        );
    }

    /// How many properties the objects with a list have.
    pub fn count_of(&self, list: u32) -> Option<usize> {
        self.lengths.get(list as usize).copied()
    }
}

/// The number of the property list of an object, and the slots of its values in the order of the list.
fn property_list_of(writer: &mut Writer<'_>, object: &Object) -> (u32, Slots) {
    let shape = object.shape();
    let key = (shape.as_ptr() as usize, object.extensible());
    if let Some((list, slots)) = writer.js().property_lists.of_shapes.get(&key) {
        return (*list, slots.clone());
    }
    let mut properties = Vec::with_capacity(shape.property_count() as usize);
    shape.for_each_property_in_insertion_order(|key, metadata| {
        properties.push((key.clone(), metadata));
        ControlFlow::Continue(())
    });
    if shape.realm() != writer.realm() {
        writer.refuse("an object of another realm");
    }
    let bytes = writer.write_apart(|writer| {
        let flags = if object.extensible() { EXTENSIBLE } else { 0 }
            | if shape.has_parameter_map() {
                HAS_PARAMETER_MAP
            } else {
                0
            };
        writer.write_byte(flags);
        writer.enter_field("[[Prototype]]");
        writer.write_optional_reference(shape.prototype().map(Gc::upcast));
        writer.write_unsigned(properties.len() as u64);
        for (key, metadata) in &properties {
            writer.write_property_key(key);
            writer.write_byte(metadata.attributes.bits());
        }
    });
    let slots: Slots = properties.iter().map(|(_, metadata)| metadata.offset).collect();
    if writer.is_searching() || writer.is_refused() {
        return (0, slots);
    }
    let list = writer.js_mut().property_lists.count;
    writer.js_mut().property_lists.count += 1;
    writer.js_mut().property_lists.lists.raw(&bytes.bytes);
    writer.js_mut().property_lists.lengths.push(properties.len());
    // NB: No other object has a dictionary shape, but nothing collects or changes one during the walk.
    writer
        .js_mut()
        .property_lists
        .of_shapes
        .insert(key, (list, slots.clone()));
    (list, slots)
}

fn write_object(writer: &mut Writer<'_>, object: &Object) {
    if object.has_intrinsic_accessors() {
        return writer.refuse("a property of the engine that nothing read yet, outside of the built-in objects");
    }
    let (list, slots) = property_list_of(writer, object);
    writer.write_unsigned(u64::from(list));
    if writer.is_searching() {
        let mut keys = Vec::new();
        object.shape().for_each_property_in_insertion_order(|key, _| {
            keys.push(key.clone());
            ControlFlow::Continue(())
        });
        for (key, &slot) in keys.iter().zip(slots.iter()) {
            writer.property(Some(key));
            writer.write_value_as(object.get_direct(slot), super::ValueType::Property);
        }
    } else {
        for &slot in slots.iter() {
            writer.write_value_as(object.get_direct(slot), super::ValueType::Property);
        }
    }
    write_elements(writer, object);
    writer.property(None);
}

/// A loader takes more holes than this for damage, as each needs memory if the elements are dense.
const MOST_HOLES_AMONG_DENSE_ELEMENTS: usize = 1 << 26;

fn has_too_many_holes_for_dense_elements(object: &Object, size: u32) -> bool {
    size as usize > MOST_HOLES_AMONG_DENSE_ELEMENTS && {
        let indices = object.indexed_indices();
        let end = indices.last().map_or(0, |last| *last as usize + 1);
        end - indices.len() > MOST_HOLES_AMONG_DENSE_ELEMENTS
    }
}

/// The properties whose keys are array indices, as they are stored: that decides nothing but how long the record is.
fn write_elements(writer: &mut Writer<'_>, object: &Object) {
    let size = if object.has_magical_length_property() {
        object.indexed_array_like_size()
    } else {
        // NB: What an object keeps room for beyond its last element is no property of it.
        object.indexed_indices().last().map_or(0, |last| last + 1)
    };
    let kind = match object.indexed_storage_kind() {
        _ if size == 0 => IndexedStorageKind::None,
        IndexedStorageKind::Holey if has_too_many_holes_for_dense_elements(object, size) => {
            IndexedStorageKind::Dictionary
        }
        kind => kind,
    };
    match kind {
        IndexedStorageKind::None => writer.write_byte(0),
        IndexedStorageKind::Packed | IndexedStorageKind::Holey => {
            writer.write_byte(1);
            writer.write_unsigned(u64::from(size));
            let mut holes = 0u64;
            for index in 0..size {
                let Some(element) = object.indexed_get(index) else {
                    holes += 1;
                    continue;
                };
                write_holes(writer, &mut holes);
                if writer.is_searching() {
                    writer.property(Some(&PropertyKey::from(index)));
                }
                writer.write_value_as(element.value, super::ValueType::Property);
            }
            write_holes(writer, &mut holes);
        }
        IndexedStorageKind::Dictionary => {
            writer.write_byte(2);
            writer.write_unsigned(u64::from(size));
            let indices = object.indexed_indices();
            writer.write_unsigned(indices.len() as u64);
            for index in indices {
                let element = object.indexed_get(index).expect("the object has the index");
                writer.write_unsigned(u64::from(index));
                writer.write_byte(element.attributes.bits());
                if writer.is_searching() {
                    writer.property(Some(&PropertyKey::from(index)));
                }
                writer.write_value_as(element.value, super::ValueType::Property);
            }
        }
    }
}

fn write_holes(writer: &mut Writer<'_>, holes: &mut u64) {
    if *holes != 0 {
        writer.write_byte(value_tag::HOLES);
        writer.write_unsigned(core::mem::take(holes));
    }
}

/// A property list as the file has it, and the shapes that this build made for it.
pub struct PropertyList<'a> {
    flags: u8,
    /// Read before the cells exist, so this is where the reference is in the file.
    prototype: Option<(u32, u32)>,
    prototype_object: Option<Gc<Object>>,
    properties: Deferred<'a, Vec<(PropertyKey, PropertyAttributes)>>,
    /// For objects without a root shape of their own, unless each object needs a shape of its own. Made for the first of
    /// them, when its prototype mostly has its state already.
    shape: Cell<Option<Option<Gc<Shape>>>>,
    /// For the class that last read an object with the list, if it has a root shape of its own.
    shape_of_root: Cell<Option<(Gc<Shape>, Gc<Shape>)>>,
}

pub struct PropertyListLoader<'a> {
    lists: Deferred<'a, Vec<PropertyList<'a>>>,
}

impl<'a> PropertyListLoader<'a> {
    pub fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            lists: defer_gc.cover(Vec::new()),
        }
    }

    pub fn read(loader: &mut Loader<'a>) -> Result<(), Refusal> {
        let Table { count, entries, .. } = loader.take_table(PROPERTY_LISTS);
        let lists = loader.read_apart(entries, |loader| {
            (0..count)
                .map(|_| {
                    let flags = loader.read_byte()?;
                    if flags & !(EXTENSIBLE | HAS_PARAMETER_MAP) != 0 {
                        return Err(Refusal::damaged("a property list has unknown flags"));
                    }
                    let prototype = loader
                        .read_boolean()?
                        .then(|| Ok::<_, Refusal>((loader.read_index()?, loader.read_index()?)))
                        .transpose()?;
                    let mut keys = std::collections::HashSet::new();
                    let mut properties = loader.defer_gc().cover(Vec::new());
                    for _ in 0..loader.read_count()? {
                        let key = loader.read_storage_key()?;
                        if key.is_number() || !keys.insert(key.clone()) {
                            return Err(Refusal::damaged("a property list repeats a key or contains an index"));
                        }
                        properties.push((key, read_attributes(loader)?));
                    }
                    Ok(PropertyList {
                        flags,
                        prototype,
                        prototype_object: None,
                        properties,
                        shape: Cell::new(None),
                        shape_of_root: Cell::new(None),
                    })
                })
                .collect::<Result<Vec<_>, Refusal>>()
        })?;
        *loader.js_mut().property_lists.lists = lists;
        Ok(())
    }

    /// Finds the prototypes of the lists, once they have addresses.
    pub fn find_prototypes(loader: &mut Loader<'_>) -> Result<(), Refusal> {
        for index in 0..loader.js().property_lists.lists.len() {
            let prototype = match loader.js().property_lists.lists[index].prototype {
                Some((kind, cell)) => Some(
                    header(loader.cell_at(kind as usize, cell)?.0)
                        .downcast::<Object>()
                        .ok_or_else(|| Refusal::damaged("a prototype is not an object"))?,
                ),
                None => None,
            };
            loader.js_mut().property_lists.lists[index].prototype_object = prototype;
        }
        Ok(())
    }

    /// How many properties the objects with a list have.
    pub fn count_of(&self, list: u32) -> Option<usize> {
        Some(self.lists.get(list as usize)?.properties.len())
    }

    pub fn prototypes(&self) -> impl Iterator<Item = Gc<Object>> + '_ {
        self.lists.iter().filter_map(|list| list.prototype_object)
    }

    fn list(&self, index: u32) -> Result<&PropertyList<'a>, Refusal> {
        self.lists
            .get(index as usize)
            .ok_or_else(|| Refusal::damaged("a property list is out of bounds"))
    }
}

fn root_shape_with_prototype(loader: &Loader<'_>, prototype: Option<Gc<Object>>, flags: u8) -> Gc<Shape> {
    let (vm, realm) = (loader.vm(), loader.realm());
    if flags & HAS_PARAMETER_MAP != 0 {
        let root = Shape::create(vm, realm);
        root.set_has_parameter_map();
        if let Some(prototype) = prototype {
            root.set_prototype_without_transition(vm, prototype);
        }
        return root;
    }
    if prototype == Some(realm.object_prototype()) {
        return realm.new_object_shape();
    }
    Object::shape_for_new_object_with_prototype(vm, realm, prototype)
}

/// The shape of objects with the properties of `list`, from a shape that has none of them, or None if there are too many
/// for objects to share a shape.
fn shape_of_list(vm: &Vm, root: Gc<Shape>, list: &PropertyList<'_>) -> Option<Gc<Shape>> {
    if list.properties.len() >= MAX_TRANSITIONS_BEFORE_CONVERTING_TO_DICTIONARY as usize {
        return None;
    }
    let mut shape = root;
    for (key, attributes) in list.properties.iter() {
        shape = shape.create_put_transition(vm, key, *attributes);
    }
    if list.flags & EXTENSIBLE == 0 {
        shape = shape.create_non_extensible_transition(vm);
    }
    Some(shape)
}

/// Makes the shape without properties that an object with a prototype starts from.
type MakeRootShape = fn(&Loader<'_>, Gc<Object>, Option<Gc<Object>>) -> Gc<Shape>;

/// What the constructor of a class starts its objects with, or None for the classes that have it from their property
/// list. Property lookup caches and compiled code go by the shape alone, so an object that answers in another way than
/// ordinary objects must not have a shape that those can have.
fn root_shape_of_class(class: ClassId) -> Option<MakeRootShape> {
    match class {
        ClassId::Object | ClassId::ArgumentsObject => None,
        ClassId::ProxyObject => Some(|loader, _, prototype| {
            let shape = loader.realm().intrinsics().proxy_object_shape(loader.vm());
            if shape.prototype() == prototype {
                return shape;
            }
            shape.create_prototype_transition(loader.vm(), prototype)
        }),
        // NB: Only ordinary objects start with the shape of `{}`.
        _ => Some(|loader, _, prototype| {
            Object::shape_for_new_object_with_prototype(loader.vm(), loader.realm(), prototype)
        }),
    }
}

/// Gives a new object the state of the next record. `root` is for classes whose objects may not share shapes with others.
pub fn read_object_from_root(
    loader: &mut Loader<'_>,
    object: Gc<Object>,
    root: Option<MakeRootShape>,
) -> Result<(), Refusal> {
    let vm = loader.vm();
    let index = loader.read_index()?;
    let list = loader.js().property_lists.list(index)?;
    let (count, flags, prototype) = (list.properties.len(), list.flags, list.prototype_object);
    let shape = match root {
        None => list.shape.get().unwrap_or_else(|| {
            let root = root_shape_with_prototype(loader, prototype, flags);
            let shape = shape_of_list(vm, root, list);
            list.shape.set(Some(shape));
            shape
        }),
        Some(root) => {
            let root = root(loader, object, prototype);
            match list.shape_of_root.get() {
                Some((shape_root, shape)) if shape_root == root => Some(shape),
                _ => {
                    let shape = shape_of_list(vm, root, list);
                    list.shape_of_root.set(shape.map(|shape| (root, shape)));
                    shape
                }
            }
        }
    };
    if let Some(shape) = shape
        && object.shape().property_count() == 0
        && !object.shape().is_prototype_shape()
    {
        let mut few_values = [Value::UNDEFINED; 16];
        let mut many_values = Vec::new();
        let values = match few_values.get_mut(..count) {
            Some(values) => values,
            None => {
                many_values.resize(count, Value::UNDEFINED);
                &mut many_values
            }
        };
        for value in values.iter_mut() {
            *value = loader.read_value_as(super::ValueType::Property)?;
        }
        object.initialize_named_properties(shape, values);
        if flags & EXTENSIBLE == 0 {
            object.set_non_extensible(vm);
        }
    } else {
        // NB: Another list has the object as its prototype already, or it has too many properties to share a shape.
        object.set_prototype(vm, prototype);
        let has_parameter_map = flags & HAS_PARAMETER_MAP != 0;
        if has_parameter_map || count >= MAX_TRANSITIONS_BEFORE_CONVERTING_TO_DICTIONARY as usize {
            object.start_with_dictionary_shape(vm);
        }
        if has_parameter_map {
            object.shape().set_has_parameter_map();
        }
        for position in 0..count {
            let value = loader.read_value_as(super::ValueType::Property)?;
            let (key, attributes) = &loader.js().property_lists.list(index)?.properties[position];
            object.storage_add(vm, key, ValueAndAttributes::new(value, *attributes));
        }
        if flags & EXTENSIBLE == 0 {
            object.set_non_extensible(vm);
        }
    }
    read_elements(loader, object)
}

pub fn read_attributes(loader: &mut Loader<'_>) -> Result<PropertyAttributes, Refusal> {
    let attributes = loader.read_byte()?;
    if attributes > 7 {
        return Err(Refusal::damaged("a property has unknown attributes"));
    }
    Ok(PropertyAttributes::new(attributes))
}

fn read_elements(loader: &mut Loader<'_>, object: Gc<Object>) -> Result<(), Refusal> {
    let vm = loader.vm();
    let storage = loader.read_byte()?;
    if storage != 0 && (object.is_typed_array() || object.is_proxy_object()) {
        return Err(Refusal::damaged(
            "an object with no ordinary indexed storage has elements",
        ));
    }
    match storage {
        0 => {}
        1 => {
            let size = loader.read_index()? as usize;
            let (mut index, mut hole_count) = (0, 0);
            let mut elements = core::mem::take(&mut loader.js_mut().dense_elements);
            while index < size {
                let mut ahead = loader.input;
                if ahead.byte()? == value_tag::HOLES {
                    let holes = ahead.unsigned()? as usize;
                    loader.input = ahead;
                    if holes == 0 || holes > size - index {
                        return Err(Refusal::damaged("an object has more holes than elements"));
                    }
                    index += holes;
                    if index == size {
                        break;
                    }
                    hole_count += holes;
                    if hole_count > MOST_HOLES_AMONG_DENSE_ELEMENTS {
                        return Err(Refusal::damaged("a dense array has too many holes"));
                    }
                    elements.resize(index, Value::EMPTY);
                    continue;
                }
                elements.push(loader.read_value()?);
                index += 1;
            }
            if object.is_ecmascript_function_object() {
                // A function uses the space for dense elements for its own slots.
                for (index, value) in elements.iter().copied().enumerate() {
                    if !value.is_empty() {
                        object.storage_set(
                            vm,
                            &PropertyKey::from(index as u32),
                            ValueAndAttributes::new(value, crate::runtime::property_attributes::DEFAULT_ATTRIBUTES),
                        );
                    }
                }
            } else {
                object.set_indexed_property_elements_from(elements.iter().copied());
            }
            // NB: An array can be longer than its last element. Other objects have a length of their own, if any.
            if elements.len() < size && object.downcast::<Array>().is_some() {
                object.set_indexed_array_like_size(size);
            }
            elements.clear();
            loader.js_mut().dense_elements = elements;
        }
        2 => {
            let size = loader.read_index()? as usize;
            let mut previous = None;
            for _ in 0..loader.read_count()? {
                let index = loader.read_index()?;
                if index as usize >= size || previous.is_some_and(|last| last >= index) {
                    return Err(Refusal::damaged(
                        "an element index repeats, is out of order or out of bounds",
                    ));
                }
                previous = Some(index);
                let attributes = read_attributes(loader)?;
                let value = loader.read_value_as(super::ValueType::Property)?;
                object.storage_set(
                    vm,
                    &PropertyKey::from(index),
                    ValueAndAttributes::new(value, attributes),
                );
            }
            if object.downcast::<Array>().is_some() {
                object.set_indexed_array_like_size(size);
            }
        }
        _ => return Err(Refusal::damaged("an object has unknown elements")),
    }
    Ok(())
}

/// # Safety
/// The initialized base object must be followed by exactly N inline values.
pub unsafe fn inline_storage<const N: usize>(object: *mut Object) -> [Cell<Value>; N] {
    unsafe {
        (*object).inline_named_capacity.set(N as u8);
    }
    [const { Cell::new(Value::UNDEFINED) }; N]
}

pub fn finish_object(cell: NonNull<crate::layout::cell::CellHeader>, class: &'static Class) {
    if class.object_methods.is_some() {
        // SAFETY: The class is one of objects, and the cell was just made.
        let object = unsafe { Gc::<Object>::from_non_null(cell.cast()) };
        object.set_up_named_storage_of_new_object();
    }
}

// SAFETY: initialize() writes the whole object.
unsafe impl SnapshotState for Object {
    const KIND: &'static str = "Object";
    const FIELD_COUNT: usize = 1;

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("object", Wire::Object));
    }

    fn write_state(&self, writer: &mut Writer<'_>) {
        write_object(writer, self);
    }

    unsafe fn initialize(this: *mut Self, class: *const core::ffi::c_void, loader: &mut Loader<'_>) {
        let class: &'static crate::gc::class::Class = unsafe { &*class.cast() };
        // NB: Typed arrays and arguments objects say so themselves.
        let interferes = matches!(
            class.id,
            ClassId::StringObject | ClassId::ProxyObject | ClassId::ModuleNamespaceObject
        );
        let object = Object::new_with_shape(
            class,
            loader.realm().empty_object_shape(),
            if interferes {
                MayInterfereWithIndexedPropertyAccess::Yes
            } else {
                MayInterfereWithIndexedPropertyAccess::No
            },
        );
        // SAFETY: The caller passes the storage of an object.
        unsafe { this.write(object) };
    }

    unsafe fn read_field(this: *mut Self, _: usize, loader: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        // SAFETY: The caller passes a live object.
        let object = unsafe { Gc::from_non_null(NonNull::new_unchecked(this)) };
        read_object_from_root(loader, object, root_shape_of_class(class_of(object).id))
    }
}

// SAFETY: A function object is an object, and nothing else.
unsafe impl SnapshotState for FunctionObject {
    const KIND: &'static str = "FunctionObject";
    const FIELD_COUNT: usize = Object::FIELD_COUNT;

    fn fields(fields: &mut Vec<Field>) {
        Object::fields(fields);
    }

    fn write_state(&self, writer: &mut Writer<'_>) {
        self.base.write_state(writer);
    }

    unsafe fn initialize(this: *mut Self, class: *const core::ffi::c_void, loader: &mut Loader<'_>) {
        // SAFETY: Guaranteed by the caller.
        unsafe { <Object as SnapshotState>::initialize(this.cast(), class, loader) };
        // SAFETY: As above.
        unsafe { (*this).base.set_is_function() };
    }

    unsafe fn read_field(this: *mut Self, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        // SAFETY: Guaranteed by the caller.
        unsafe { Object::read_field(this.cast(), index, loader, wire) }
    }
}

/// An ordinary object. Its head is the number of its properties, for how much room to make for them.
pub const OBJECT: Kind = Kind {
    head: || Wire::Unsigned,
    parts: &[Part {
        write: |cell, writer| {
            let cell = header(cell);
            let object = super::writer::as_object(cell);
            let count = object.shape().property_count();
            if !writer.is_searching() {
                writer.write_head(|writer| writer.write_unsigned(u64::from(count)));
            }
            write_object(writer, &object);
        },
        ..kinds::of::<Object>().parts[0]
    }],
    make: |loader| {
        let count = loader
            .read_index()?
            .min(MAX_TRANSITIONS_BEFORE_CONVERTING_TO_DICTIONARY);
        let shape = loader.realm().empty_object_shape();
        Ok(Object::create_with_premade_shape_and_reserve(loader.vm(), shape, count)
            .as_non_null()
            .cast())
    },
    ..kinds::of::<Object>()
};

/// An Array exotic object. Its "length" is the size of its elements.
pub const ARRAY: Kind = Kind {
    name: "Array",
    meaning: 1,
    head: no_head,
    retired: &[],
    parts: &[Part {
        answers: &[],
        count: 2,
        fields: |fields| {
            fields.push(Field::new("[[Writable]] of length", Wire::Boolean));
            fields.push(Field::new("object", Wire::Object));
        },
        write: |cell, writer| {
            let cell = header(cell);
            let array: Gc<Array> = cell.downcast().expect("the kind is that of arrays");
            writer.write_boolean(array.length_is_writable());
            write_object(writer, &array);
        },
        read_field: |cell, index, loader, _| {
            let cell = header(cell);
            let array: Gc<Array> = cell.downcast().expect("the kind is that of arrays");
            if index == 0 {
                array.set_length_is_writable(loader.read_boolean()?);
                return Ok(());
            }
            read_object_from_root(
                loader,
                array.upcast(),
                Some(|loader, _, prototype| {
                    let shape = loader
                        .js()
                        .realm
                        .intrinsics()
                        .new_array_shape_if_created()
                        .expect("a new realm has the shape of arrays");
                    if shape.prototype() == prototype {
                        return shape;
                    }
                    shape.create_prototype_transition(loader.vm(), prototype)
                }),
            )
        },
        set_initial: |_, _, _| {},
    }],
    make: |loader| {
        let shape = loader
            .js()
            .realm
            .intrinsics()
            .new_array_shape_if_created()
            .expect("a new realm has the shape of arrays");
        Ok(Array::create_with_premade_shape(loader.vm(), loader.realm(), shape)
            .as_non_null()
            .cast())
    },
    after_load: |_, _| Ok(()),
};

// The format has these bits as they are. If the engine numbers them differently one day, write and read them through a
// table here, so that older files keep their meaning.
const _: () = {
    assert!(Attribute::WRITABLE == 1 && Attribute::ENUMERABLE == 2 && Attribute::CONFIGURABLE == 4);
};
