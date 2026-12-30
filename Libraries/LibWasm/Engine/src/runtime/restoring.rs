/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Giving entities the state that they had in another process, for an embedder that keeps its pages in files. The state is
//! what the core specification has in the store, https://webassembly.github.io/spec/core/exec/runtime.html.
//!
//! The entities refer to each other in circles. So the embedder makes all of their cells first (allocate_unfilled()), and
//! then gives each what it holds: tags and host functions, memories, tables and globals, and the instances of modules
//! last, which make the functions that their modules define. Making an instance here is not instantiating its module: no
//! segment is copied, nothing is imported, and the start function does not run.
//!
//! None of these functions trusts what it is given. What only shows once all entities are there is for check_*().

use super::entity::{self, Handle};
use super::heap::TRACE_FUNCTION;
use super::{
    ExternValue, FunctionAddress, GlobalAddress, GlobalInstance, HostCallback, InstanceAddress, MAX_TABLE_SIZE,
    MemoryAddress, MemoryInstance, Store, TableAddress, TableInstance, TagAddress, TagInstance, Value, canonical_type,
    defined_function, exports_of, gc, jit, refresh_instance_data, values_match,
};
use crate::module::{ImportDescription, Module};
use crate::types::{FuncType, GlobalType, HeapType, MemoryType, RefType, TableType, ValType};
use std::collections::HashMap;
use std::sync::Arc;

/// What a module instance has besides what follows from its module.
pub struct InstanceState {
    pub module: Arc<Module>,
    pub imported_functions: Vec<FunctionAddress>,
    /// The cells, still unfilled, of the functions that the module defines and that something refers to, by the index of
    /// the function. The others get new ones.
    pub defined_functions: HashMap<u32, FunctionAddress>,
    // Imported ones come first in all of these.
    pub tables: Vec<TableAddress>,
    pub memories: Vec<MemoryAddress>,
    pub globals: Vec<GlobalAddress>,
    pub tags: Vec<TagAddress>,
    /// The references of each element segment, of which a dropped one has none.
    pub element_segments: Vec<Vec<u64>>,
    /// Which data segments are dropped.
    pub dropped_data_segments: Vec<bool>,
}

/// The hierarchies of reference types, each of which has references in a form of its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hierarchy {
    Function,
    /// References of the any hierarchy keep their form when they are externalized.
    AnyOrExtern,
    Exception,
}

/// Why an entity does not get the state.
pub type Mismatch = &'static str;

impl Store {
    /// All types of the store, as a module that has them and nothing else. The index of each is its identity.
    pub fn types_as_module(&self) -> Vec<u8> {
        crate::encoder::module_of_types(&self.types, &self.type_group_sizes)
    }

    /// The function type that has the identity, if there is one.
    pub fn function_type_with_identity(&self, identity: u32) -> Option<&FuncType> {
        self.types.get(identity as usize)?.as_func()
    }

    pub fn is_struct_type(&self, identity: u32) -> bool {
        self.has_type_of_kind(identity, crate::abi::RTT_KIND_STRUCT)
    }

    pub fn is_array_type(&self, identity: u32) -> bool {
        self.has_type_of_kind(identity, crate::abi::RTT_KIND_ARRAY)
    }

    fn has_type_of_kind(&self, identity: u32, kind: u32) -> bool {
        (identity as usize) < self.types.len() && self.rtt(identity).kind == kind
    }

    /// The types of the fields of a struct type, or the type of the elements of an array type, as values of them are once
    /// they are read.
    pub fn field_types(&self, identity: u32) -> Vec<ValType> {
        use crate::types::CompositeType;
        match self.types.get(identity as usize).map(|ty| &ty.composite) {
            Some(CompositeType::Struct(fields)) => fields.iter().map(|field| field.storage.unpacked()).collect(),
            Some(CompositeType::Array(element)) => vec![element.storage.unpacked()],
            _ => Vec::new(),
        }
    }

    pub fn hierarchy_of(&self, ty: RefType) -> Hierarchy {
        match ty.heap {
            HeapType::Exn | HeapType::NoExn => Hierarchy::Exception,
            _ if gc::trace_of(ValType::Ref(ty), &self.types) == TRACE_FUNCTION => Hierarchy::Function,
            _ => Hierarchy::AnyOrExtern,
        }
    }

    pub fn allocate_unfilled<T: entity::Entity>(&self) -> Handle<T> {
        entity::allocate_unfilled(&self.heap)
    }

    /// A struct of the type with fields that are all zero, or an array of as many elements. Returns None if there is no
    /// memory for it.
    pub fn allocate_unfilled_object(&mut self, identity: u32, length: u32) -> Option<u64> {
        let rtt: *const crate::abi::Rtt = self.rtt(identity);
        // SAFETY: The store keeps its runtime types alive.
        let (size, is_array) = unsafe { (u64::from((*rtt).size), (*rtt).kind == crate::abi::RTT_KIND_ARRAY) };
        let size = if is_array { size * u64::from(length) } else { size };
        // SAFETY: The runtime type is one of the store.
        let object = unsafe { self.allocate_object(rtt, size, u64::from(length)) };
        (object != 0).then_some(object)
    }

    /// An exception without a payload. `tag` stands for its tag until it gets that.
    pub fn allocate_unfilled_exception(&mut self, tag: TagAddress) -> u64 {
        gc::allocate_exception(&self.heap, tag, &[], &[])
    }

    // NB: The cells that the functions below fill are ones that allocate_unfilled() made, which each of them checks.

    pub fn restore_tag(&mut self, address: TagAddress, type_identity: u32) -> Result<(), Mismatch> {
        let ty = self.function_type_with_identity(type_identity);
        let ty = ty.filter(|ty| ty.results.is_empty()).cloned();
        let ty = ty.ok_or("the type of a tag is no type of a function without results")?;
        fill(address, TagInstance { ty, type_identity })
    }

    pub fn restore_host_function(
        &mut self,
        address: FunctionAddress,
        ty: FuncType,
        callback: HostCallback,
    ) -> Result<(), Mismatch> {
        let mut function = self.host_function_instance(ty, callback);
        function.header.host = address.as_ptr().cast_const().cast();
        fill(address, function)
    }

    /// The memory is zero where the embedder writes nothing to it.
    pub fn restore_memory(&mut self, address: MemoryAddress, ty: MemoryType) -> Result<(), Mismatch> {
        crate::validator::check_memory_type(&ty).map_err(|_| "the limits of a memory are out of bounds")?;
        let memory = MemoryInstance::new(ty, &self.heap).ok_or("there is no memory for a WebAssembly memory")?;
        let size = memory.size();
        fill(address, memory)?;
        self.heap.did_allocate_external_memory_without_collecting(size);
        Ok(())
    }

    pub fn restore_table(
        &mut self,
        address: TableAddress,
        mut ty: TableType,
        elements: Vec<u64>,
    ) -> Result<(), Mismatch> {
        let length = elements.len() as u64;
        if length > MAX_TABLE_SIZE || ty.limits.max.is_some_and(|max| length > max) || ty.limits.shared {
            return Err("the limits of a table are out of bounds");
        }
        ty.limits.min = 0;
        let trace = gc::trace_of(ValType::Ref(ty.element), &self.types);
        let mut table = TableInstance::new(ty, 0, trace);
        table.ty.limits.min = length;
        table.elements = elements;
        table.sync();
        let size = table.external_memory_size();
        fill(address, table)?;
        self.heap.did_allocate_external_memory_without_collecting(size);
        Ok(())
    }

    pub fn restore_global(&mut self, address: GlobalAddress, ty: GlobalType, value: Value) -> Result<(), Mismatch> {
        if !value.matches(ty.value) {
            return Err("a global has a value of another type");
        }
        let mut global = GlobalInstance {
            value: [0; 2],
            ty,
            trace: gc::trace_of(ty.value, &self.types),
        };
        global.set(value);
        fill(address, global)
    }

    /// `exception` must be one of allocate_unfilled_exception().
    pub fn restore_exception(&mut self, exception: u64, tag: TagAddress, values: &[Value]) -> Result<(), Mismatch> {
        if !values_match(values, &self.tag(tag).ty.params) {
            return Err("an exception has values of other types than its tag");
        }
        if !self.exception(exception).payload.is_empty() {
            return Err("an exception has its values twice");
        }
        let traces = self.traces_of_payload(tag);
        // SAFETY: The exception has no payload yet.
        unsafe { gc::set_exception(exception as *mut u8, tag, &Value::operand_slots_of(values), &traces) };
        Ok(())
    }

    /// Makes the instance of a module, and the functions that the module defines. The tables, memories, globals and tags
    /// have to be there. Imported functions may still be missing, as those that another instance makes.
    pub fn restore_instance(&mut self, address: InstanceAddress, state: InstanceState) -> Result<(), Mismatch> {
        let InstanceState {
            module,
            imported_functions,
            mut defined_functions,
            tables,
            memories,
            globals,
            tags,
            element_segments,
            dropped_data_segments,
        } = state;
        if imported_functions.len() != module.imported_function_count as usize
            || tables.len() != module.table_space.len()
            || memories.len() != module.memory_space.len()
            || globals.len() != module.global_space.len()
            || tags.len() != module.tag_space.len()
            || dropped_data_segments.len() != module.data.len()
            || element_segments.len() != module.elements.len()
        {
            return Err("an instance does not have what its module declares");
        }
        let is_whole = |(segment, element): (&Vec<u64>, &crate::module::Element)| {
            segment.is_empty() || segment.len() == element.items.len()
        };
        if !element_segments.iter().zip(&module.elements).all(is_whole) {
            return Err("an element segment has another length than in its module");
        }

        let type_identities = self.module_type_identities_of(&module);
        let mut instance = self.instance_without_entities(&module, &type_identities);
        instance.functions = imported_functions;
        for offset in 0..module.functions.len() {
            let function = defined_function(&module, offset, address, &type_identities);
            let index = module.imported_function_count + offset as u32;
            instance.functions.push(match defined_functions.remove(&index) {
                Some(cell) => {
                    fill(cell, function)?;
                    cell
                }
                None => entity::allocate(&self.heap, function),
            });
        }
        if !defined_functions.is_empty() {
            return Err("a function is none that its module defines");
        }
        instance.tables = tables;
        instance.memories = memories;
        instance.globals = globals;
        instance.tags = tags;
        instance.exports = exports_of(&instance);
        instance.element_traces = self.element_traces_of(&module, &type_identities);
        instance.element_storage = element_segments;
        let segments = instance.element_storage.iter();
        instance.element_segments = segments
            .map(|references| crate::abi::Segment {
                contents: references.as_ptr().cast(),
                length: references.len() as u64,
            })
            .collect();
        for (segment, _) in instance
            .data_segments
            .iter_mut()
            .zip(dropped_data_segments)
            .filter(|(_, is_dropped)| *is_dropped)
        {
            segment.length = 0;
        }
        refresh_instance_data(&mut instance);
        instance.data.element_segments = instance.element_segments.as_ptr();
        instance.data.data_segments = instance.data_segments.as_ptr();
        fill(address, instance)
    }

    // What only shows once every entity has its state.

    /// Whether a reference that is of the hierarchy of the type is of the type itself.
    pub fn check_reference(&self, reference: u64, ty: RefType) -> bool {
        match reference {
            0 => ty.nullable,
            _ => self.reference_matches(reference, ty.heap),
        }
    }

    pub fn check_value(&self, value: Value, ty: ValType) -> bool {
        match (value, ty) {
            (Value::Ref(reference), ValType::Ref(ty)) => self.check_reference(reference, ty),
            _ => value.matches(ty),
        }
    }

    /// Whether everything that an instance has is of the type that its module declares. Code can run after this.
    pub fn check_instance(&mut self, address: InstanceAddress) -> bool {
        // SAFETY: The caller has a live instance, which nothing changes meanwhile.
        let instance = unsafe { address.get() };
        let (module, identities) = (&instance.module, &instance.type_identities);
        let functions = instance.functions.iter().zip(&module.function_space);
        let tables = instance.tables.iter().zip(&module.table_space);
        let memories = instance.memories.iter().zip(&module.memory_space);
        let globals = instance.globals.iter().zip(&module.global_space);
        let tags = instance.tags.iter().zip(&module.tag_space);
        let mut entities = functions
            .map(|(&address, &ty)| (ExternValue::Function(address), ImportDescription::Function(ty)))
            .chain(tables.map(|(&address, &ty)| (ExternValue::Table(address), ImportDescription::Table(ty))))
            .chain(memories.map(|(&address, &ty)| (ExternValue::Memory(address), ImportDescription::Memory(ty))))
            .chain(globals.map(|(&address, &ty)| (ExternValue::Global(address), ImportDescription::Global(ty))))
            .chain(tags.map(|(&address, &ty)| (ExternValue::Tag(address), ImportDescription::Tag(ty))));
        if !entities.all(|(value, description)| self.matches_import(&value, &description, identities)) {
            return false;
        }
        let has_references_of_its_type = |(segment, element): (&Vec<u64>, &crate::module::Element)| {
            let ValType::Ref(ty) = canonical_type(ValType::Ref(element.ty), identities) else {
                return false;
            };
            segment.iter().all(|&reference| self.check_reference(reference, ty))
        };
        if !instance
            .element_storage
            .iter()
            .zip(&module.elements)
            .all(has_references_of_its_type)
        {
            return false;
        }
        jit::instantiated(self, address);
        true
    }
}

fn fill<T: entity::Entity>(address: Handle<T>, entity: T) -> Result<(), Mismatch> {
    if address.is_filled() {
        return Err("an entity has its state twice");
    }
    // SAFETY: The embedder has the cell from allocate_unfilled(), and it has no entity yet.
    unsafe { address.fill(entity) };
    Ok(())
}
