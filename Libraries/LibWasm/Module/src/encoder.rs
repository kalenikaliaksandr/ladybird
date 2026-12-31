/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Types in the binary format, https://webassembly.github.io/spec/core/binary/types.html, as the parser reads them. It
//! is for embedders that keep types outside of the process.

use crate::types::{AddressType, CompositeType, FieldType, HeapType, Limits, RefType, StorageType, SubType, ValType};

/// An unsigned LEB128 integer.
pub(crate) fn encode_unsigned(mut value: u64, output: &mut Vec<u8>) {
    while value >= 0x80 {
        output.push(value as u8 | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
}

/// A type index as an s33, which is never negative.
fn encode_index_as_heap_type(index: u32, output: &mut Vec<u8>) {
    let mut value = u64::from(index);
    while value >= 0x40 {
        output.push(value as u8 & 0x7f | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
}

fn encode_heap_type(heap: HeapType, output: &mut Vec<u8>) {
    output.push(match heap {
        HeapType::Func => 0x70,
        HeapType::NoFunc => 0x73,
        HeapType::Extern => 0x6f,
        HeapType::NoExtern => 0x72,
        HeapType::Any => 0x6e,
        HeapType::Eq => 0x6d,
        HeapType::I31 => 0x6c,
        HeapType::Struct => 0x6b,
        HeapType::Array => 0x6a,
        HeapType::None => 0x71,
        HeapType::Exn => 0x69,
        HeapType::NoExn => 0x74,
        HeapType::Concrete(index) => return encode_index_as_heap_type(index, output),
        HeapType::Bottom => unreachable!("only validation has the bottom of every hierarchy"),
    });
}

pub fn encode_reference_type(ty: RefType, output: &mut Vec<u8>) {
    output.push(if ty.nullable { 0x63 } else { 0x64 });
    encode_heap_type(ty.heap, output);
}

pub fn encode_value_type(ty: ValType, output: &mut Vec<u8>) {
    output.push(match ty {
        ValType::I32 => 0x7f,
        ValType::I64 => 0x7e,
        ValType::F32 => 0x7d,
        ValType::F64 => 0x7c,
        ValType::V128 => 0x7b,
        ValType::Ref(reference) => return encode_reference_type(reference, output),
    });
}

pub fn encode_limits(limits: &Limits, output: &mut Vec<u8>) {
    let is_64_bit = limits.address_type == AddressType::I64;
    output.push(u8::from(limits.max.is_some()) | u8::from(limits.shared) << 1 | u8::from(is_64_bit) << 2);
    encode_unsigned(limits.min, output);
    if let Some(max) = limits.max {
        encode_unsigned(max, output);
    }
}

fn encode_value_types(types: &[ValType], output: &mut Vec<u8>) {
    encode_unsigned(types.len() as u64, output);
    for &ty in types {
        encode_value_type(ty, output);
    }
}

fn encode_field_type(field: FieldType, output: &mut Vec<u8>) {
    match field.storage {
        StorageType::I8 => output.push(0x78),
        StorageType::I16 => output.push(0x77),
        StorageType::Val(value) => encode_value_type(value, output),
    }
    output.push(u8::from(field.mutable));
}

fn encode_sub_type(ty: &SubType, output: &mut Vec<u8>) {
    if !ty.is_final || !ty.supertypes.is_empty() {
        output.push(if ty.is_final { 0x4f } else { 0x50 });
        encode_unsigned(ty.supertypes.len() as u64, output);
        for &supertype in &ty.supertypes {
            encode_unsigned(u64::from(supertype), output);
        }
    }
    match &ty.composite {
        CompositeType::Func(function) => {
            output.push(0x60);
            encode_value_types(&function.params, output);
            encode_value_types(&function.results, output);
        }
        CompositeType::Struct(fields) => {
            output.push(0x5f);
            encode_unsigned(fields.len() as u64, output);
            for &field in fields {
                encode_field_type(field, output);
            }
        }
        CompositeType::Array(element) => {
            output.push(0x5e);
            encode_field_type(*element, output);
        }
    }
}

/// A module that has the types and nothing else. `group_sizes` says how many of them each recursion group has.
pub fn module_of_types(types: &[SubType], group_sizes: &[u32]) -> Vec<u8> {
    let mut section = Vec::new();
    encode_unsigned(group_sizes.len() as u64, &mut section);
    let mut types = types.iter();
    for &size in group_sizes {
        if size != 1 {
            section.push(0x4e);
            encode_unsigned(u64::from(size), &mut section);
        }
        for ty in types.by_ref().take(size as usize) {
            encode_sub_type(ty, &mut section);
        }
    }
    let mut module = b"\0asm\x01\0\0\0\x01".to_vec();
    encode_unsigned(section.len() as u64, &mut module);
    module.extend(section);
    module
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::Reader;
    use crate::types::FuncType;

    fn reference(nullable: bool, heap: HeapType) -> ValType {
        ValType::Ref(RefType { nullable, heap })
    }

    #[test]
    fn a_module_of_types_has_the_same_types_and_groups_when_it_is_compiled() {
        let mutable = |storage| FieldType { storage, mutable: true };
        let types = [
            SubType {
                is_final: true,
                supertypes: vec![],
                composite: CompositeType::Func(FuncType {
                    params: vec![ValType::I32, ValType::V128, reference(true, HeapType::Extern)],
                    results: vec![ValType::F64],
                }),
            },
            SubType {
                is_final: false,
                supertypes: vec![],
                composite: CompositeType::Struct(vec![
                    mutable(StorageType::I8),
                    mutable(StorageType::Val(reference(false, HeapType::Concrete(2)))),
                ]),
            },
            SubType {
                is_final: true,
                supertypes: vec![],
                composite: CompositeType::Array(mutable(StorageType::Val(reference(true, HeapType::Concrete(1))))),
            },
            SubType {
                is_final: true,
                supertypes: vec![1],
                composite: CompositeType::Struct(vec![
                    mutable(StorageType::I8),
                    mutable(StorageType::Val(reference(false, HeapType::Concrete(2)))),
                    mutable(StorageType::I16),
                ]),
            },
        ];
        let module = crate::compile(&module_of_types(&types, &[1, 2, 1])).expect("the types are valid");
        assert_eq!(module.types, types);
        let sizes: Vec<u32> = module.recursion_groups.iter().map(|group| group.count).collect();
        assert_eq!(sizes, [1, 2, 1]);
    }

    #[test]
    fn types_are_read_as_they_were_written() {
        for index in [0, 63, 64, 127, 128, 8191, 8192, u32::MAX] {
            for ty in [
                reference(true, HeapType::Concrete(index)),
                reference(false, HeapType::Eq),
            ] {
                let mut bytes = Vec::new();
                encode_value_type(ty, &mut bytes);
                assert_eq!(crate::parser::parse_value_type(&mut Reader::new(&bytes)), Ok(ty));
            }
        }
        for (max, shared, address_type) in [
            (None, false, AddressType::I32),
            (Some(65536), true, AddressType::I32),
            (Some(1 << 40), false, AddressType::I64),
        ] {
            let limits = Limits {
                min: 300,
                max,
                address_type,
                shared,
            };
            let mut bytes = Vec::new();
            encode_limits(&limits, &mut bytes);
            assert_eq!(crate::parser::parse_limits(&mut Reader::new(&bytes), true), Ok(limits));
        }
    }
}
