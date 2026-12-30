/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! An instance that is given the state of one of another store, as an embedder that keeps pages in files does.

#![cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", not(windows))))]

use libwasm_engine::runtime::restoring::InstanceState;
use libwasm_engine::runtime::{ExternValue, FunctionAddress, InstanceAddress, Store, Value};
use std::collections::HashMap;
use std::sync::Arc;

/// (module
///   (memory (export "memory") 1 3) (table 2 funcref) (global $count (mut i32) (i32.const 5))
///   (func $start (i32.store (i32.const 0) (i32.add (i32.load (i32.const 0)) (i32.const 1)))) (start $start)
///   (func $count (export "count") (result i32) (global.set 0 (i32.add (global.get 0) (i32.const 1))) (global.get 0))
///   (func (export "init") (memory.init 0 (i32.const 100) (i32.const 0) (i32.const 3)))
///   (elem (i32.const 1) $count) (data $passive "abc") (data (i32.const 8) "xyz"))
#[rustfmt::skip]
const MODULE: &[u8] = &[
    0, 97, 115, 109, 1, 0, 0, 0, 1, 8, 2, 96, 0, 0, 96, 0, 1, 127, 3, 4, 3, 0, 1, 0, 4, 4, 1, 112, 0, 2, 5, 4, 1, 1,
    1, 3, 6, 6, 1, 127, 1, 65, 5, 11, 7, 25, 3, 6, 109, 101, 109, 111, 114, 121, 2, 0, 5, 99, 111, 117, 110, 116, 0,
    1, 4, 105, 110, 105, 116, 0, 2, 8, 1, 0, 9, 7, 1, 0, 65, 1, 11, 1, 1, 12, 1, 2, 10, 43, 3, 15, 0, 65, 0, 65, 0,
    40, 2, 0, 65, 1, 106, 54, 2, 0, 11, 11, 0, 35, 0, 65, 1, 106, 36, 0, 35, 0, 11, 13, 0, 65, 228, 0, 65, 0, 65, 3,
    252, 8, 0, 0, 11, 11, 14, 2, 1, 3, 97, 98, 99, 0, 65, 8, 11, 3, 120, 121, 122,
];

fn function(store: &Store, instance: InstanceAddress, name: &str) -> FunctionAddress {
    match store.instance(instance).export(name) {
        Some(ExternValue::Function(function)) => function,
        _ => panic!("no function export {name}"),
    }
}

fn call(store: &mut Store, instance: InstanceAddress, name: &str) -> Vec<Value> {
    let function = function(store, instance, name);
    store.invoke(function, &[]).expect("the call succeeds").to_vec()
}

#[test]
fn a_restored_instance_goes_on_where_the_other_was_without_instantiating_its_module() {
    let mut before = Store::new();
    let module = Arc::new(libwasm_engine::compile(MODULE).expect("the module is valid"));
    let old = before
        .instantiate(module.clone(), &[])
        .expect("the module has no imports");
    assert_eq!(call(&mut before, old, "count"), [Value::I32(6)]);
    let old_state = before.instance(old);
    let old_memory = before.memory(old_state.memories[0]);
    let types = before.types_as_module();

    let mut after = Store::new();
    let count = after.allocate_unfilled();
    let table = after.allocate_unfilled();
    let memory = after.allocate_unfilled();
    let global = after.allocate_unfilled();
    let instance = after.allocate_unfilled();
    after
        .restore_memory(memory, old_memory.ty)
        .expect("the memory is there");
    after.memory_mut(memory).write(0, old_memory.bytes());
    let elements = vec![0, after.function_reference(count)];
    after
        .restore_table(table, before.table(old_state.tables[0]).ty, elements)
        .expect("the table is there");
    let old_global = before.global(old_state.globals[0]);
    after
        .restore_global(global, old_global.ty, old_global.get())
        .expect("the global is there");
    let state = |data_segments: Vec<bool>, functions: &[(u32, FunctionAddress)]| InstanceState {
        module: module.clone(),
        imported_functions: vec![],
        defined_functions: HashMap::from_iter(functions.iter().copied()),
        tables: vec![table],
        memories: vec![memory],
        globals: vec![global],
        tags: vec![],
        element_segments: vec![vec![]],
        dropped_data_segments: data_segments,
    };
    assert!(after.restore_instance(instance, state(vec![false], &[])).is_err());
    after
        .restore_instance(instance, state(vec![false, true], &[(1, count)]))
        .expect("the instance is there");
    assert!(after.restore_instance(instance, state(vec![false, true], &[])).is_err());
    assert!(after.check_instance(instance));

    assert_eq!(function(&after, instance, "count"), count);
    assert_eq!(call(&mut after, instance, "count"), [Value::I32(7)]);
    // The start function ran once, and the passive segment is still there.
    assert_eq!(after.memory(memory).bytes()[..12], *b"\x01\0\0\0\0\0\0\0xyz\0");
    call(&mut after, instance, "init");
    assert_eq!(after.memory(memory).bytes()[100..103], *b"abc");

    let compiled = libwasm_engine::compile(&types).expect("the types are a module");
    assert_eq!(
        after.module_type_identities(&compiled),
        before.module_type_identities(&compiled)
    );
}
