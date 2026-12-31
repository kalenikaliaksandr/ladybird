/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What compiled code does, as text that is the same in every build that compiles a function to the same instructions.
//!
//! What a paused function holds is the values of its registers, which only mean something to its code. So one that one
//! build paused can go on in the code that another build compiled from the same source only if this text is the same. It
//! leaves out how instructions are encoded: an opcode with another number, a wider field, or one more inline cache leaves
//! a function as it is, and so does every change to an instruction that the function does not have. It has everything
//! else, which is also what the compiler tells about a function besides its instructions: a call made the environments of
//! a paused function by that. The structs of compiled code are taken apart without `..`, so that a new field does not
//! compile until somebody decides whether a paused function depends on it.

use core::fmt::Write;

use libjs_abi::{ArgumentsKind, GetIteratorMode, register};

use super::class_blueprint::{ClassBlueprint, ClassElementDescriptor};
use super::executable::Executable;
use super::executable_data::{ExceptionHandler, ExecutableData, FunctionSfdMetadata, StrictRange};
use super::instruction::{describe_instruction_from_bytes, instruction_length_from_bytes};
use super::operand::Operand;
use crate::layout::cell::Gc;
use crate::layout::value::Value;
use crate::regexp_flags::{REGEXP_FLAGS_WITH_CHARACTERS, RegExpFlags};
use crate::runtime::environment_shape::EnvironmentShape;
use crate::runtime::shared_function_instance_data::{ClassFieldInitializerName, SharedFunctionInstanceData};
use crate::snapshot::place_of;
use crate::utf16::Utf16View;

/// The code of a function, described.
pub struct DescribedCode {
    pub text: String,
    /// The offsets of the instructions, in order: a label is the number of an instruction.
    offsets: Vec<u32>,
    pub(super) instructions: Vec<DescribedInstruction>,
    accesses: Vec<Access>,
    /// From one instruction to another, besides from each to the next.
    pub(super) jumps: Vec<(usize, usize)>,
    /// The instructions of a range, and the one that handles their exceptions.
    pub(super) handlers: Vec<(usize, usize, usize)>,
    pub(super) slot_count: usize,
}

pub(super) struct DescribedInstruction {
    pub name: &'static str,
    /// Whether the next instruction can come after it.
    pub falls_through: bool,
    /// Of an instruction that makes an environment.
    pub layout: Option<u32>,
}

/// A register or local variable that an instruction reads or writes.
pub(super) struct Access {
    instruction: usize,
    pub slot: usize,
    pub field: &'static str,
    pub reads: bool,
    pub writes: bool,
}

pub struct Describer<'a> {
    executable: &'a Executable,
    code: DescribedCode,
    instruction: usize,
}

impl DescribedCode {
    pub(super) fn accesses_of(&self, instruction: usize) -> &[Access] {
        let first = self.accesses.partition_point(|access| access.instruction < instruction);
        let end = self
            .accesses
            .partition_point(|access| access.instruction <= instruction);
        &self.accesses[first..end]
    }

    /// The pairs of an instruction and one that it jumps to, for one of them.
    pub(super) fn jumps_from(&self, instruction: usize) -> &[(usize, usize)] {
        let first = self.jumps.partition_point(|(from, _)| *from < instruction);
        let end = self.jumps.partition_point(|(from, _)| *from <= instruction);
        &self.jumps[first..end]
    }

    /// The registers that hold an Iterator Record, by the instructions that go on with it: those of the [[Iterator]] and of
    /// the [[NextMethod]].
    pub fn registers_of_iterators(&self) -> Vec<(usize, usize)> {
        let mut pairs: Vec<_> = (0..self.instructions.len())
            .filter_map(|instruction| {
                let accesses = self.accesses_of(instruction);
                let slot = |fields: &[&str]| {
                    let access = accesses.iter().find(|access| fields.contains(&access.field));
                    access.map(|access| access.slot)
                };
                Some((
                    slot(&["iterator_object", "dst_iterator_object"])?,
                    slot(&["iterator_next", "iterator_next_method", "dst_iterator_next"])?,
                ))
            })
            .collect();
        pairs.sort_unstable();
        pairs.dedup();
        pairs
    }

    /// The name of the instruction before one.
    pub fn name_before(&self, instruction: usize) -> Option<&'static str> {
        Some(self.instructions.get(instruction.checked_sub(1)?)?.name)
    }

    pub fn offset_of(&self, instruction: usize) -> Option<u32> {
        self.offsets.get(instruction).copied()
    }

    pub fn instruction_at(&self, offset: u32) -> Option<usize> {
        self.offsets.binary_search(&offset).ok()
    }

    /// The registers and local variables that the code can read before it writes them when it goes on at `instruction`,
    /// in order. The others hold what nothing needs any more. This can name some that it never reads, but leaves none out.
    pub fn slots_needed_at(&self, instruction: usize) -> Vec<usize> {
        let words = self.slot_count.div_ceil(64);
        let mut needed = vec![0u64; words * (self.offsets.len() + 1)];
        let mut changed = true;
        while changed {
            changed = false;
            let mut accesses = self.accesses.iter().rev().peekable();
            let mut jumps = self.jumps.iter().rev().peekable();
            for at in (0..self.offsets.len()).rev() {
                // NB: No instruction is taken to end the code here, which only makes more slots count as needed.
                let mut set: Vec<u64> = needed[(at + 1) * words..(at + 2) * words].to_vec();
                let add = |set: &mut Vec<u64>, from: usize| {
                    for (word, other) in set.iter_mut().zip(&needed[from * words..(from + 1) * words]) {
                        *word |= other;
                    }
                };
                while let Some(&&(_, to)) = jumps.peek().filter(|(from, _)| *from == at) {
                    add(&mut set, to);
                    jumps.next();
                }
                let mut reads = Vec::new();
                while let Some(access) = accesses.peek().filter(|access| access.instruction == at) {
                    if access.writes {
                        set[access.slot / 64] &= !(1 << (access.slot % 64));
                    }
                    if access.reads {
                        reads.push(access.slot);
                    }
                    accesses.next();
                }
                for slot in reads {
                    set[slot / 64] |= 1 << (slot % 64);
                }
                for &(_, _, handler) in self.handlers.iter().filter(|(from, to, _)| (*from..*to).contains(&at)) {
                    add(&mut set, handler);
                }
                let own = &mut needed[at * words..(at + 1) * words];
                if own != set {
                    own.copy_from_slice(&set);
                    changed = true;
                }
            }
        }
        let set = &needed[instruction * words..(instruction + 1) * words];
        (0..self.slot_count)
            .filter(|&slot| match slot as u32 {
                // NB: Code reads these two without saying so, and the others get new values when the function goes on.
                register::THIS_VALUE | register::SAVED_LEXICAL_ENVIRONMENT => true,
                slot if slot < register::RESERVED_REGISTER_COUNT => false,
                _ => set[slot / 64] & (1 << (slot % 64)) != 0,
            })
            .collect()
    }
}

impl Describer<'_> {
    fn field(&mut self, name: &str) {
        let _ = write!(self.code.text, " {name}:");
    }

    fn write(&mut self, text: core::fmt::Arguments<'_>) {
        let _ = self.code.text.write_fmt(text);
    }

    /// Any code units, with their count first, so that no other text can look like it.
    fn units(&mut self, units: Utf16View<'_>) {
        self.write(format_args!("{}'", units.length_in_code_units()));
        for unit in units.code_units() {
            match u8::try_from(unit) {
                Ok(byte) if byte.is_ascii_graphic() || byte == b' ' => self.code.text.push(char::from(byte)),
                _ => self.write(format_args!("\\{unit:x};")),
            }
        }
        self.code.text.push('\'');
    }

    fn slot(&mut self, field: &'static str, slot: u32, reads: bool, writes: bool) {
        let registers = self.executable.number_of_registers();
        let constants = self.executable.registers_and_locals_count();
        let arguments = self.executable.argument_index_base();
        if slot < constants {
            self.code.accesses.push(Access {
                instruction: self.instruction,
                slot: slot as usize,
                field,
                reads,
                writes,
            });
        }
        if slot < registers {
            self.write(format_args!("r{slot}"));
        } else if slot < constants {
            self.write(format_args!("l{}", slot - registers));
        } else if slot < arguments {
            self.constant(self.executable.constants()[(slot - constants) as usize]);
        } else {
            self.write(format_args!("a{}", slot - arguments));
        }
    }

    fn constant(&mut self, value: Value) {
        if value.is_string() {
            self.units(value.as_string().utf16_string_view());
        } else if value.is_bigint() {
            let bigint = value.as_bigint();
            let sign = if bigint.is_negative() { "-" } else { "" };
            self.write(format_args!("{sign}{:x?}n", bigint.magnitude_to_bytes_be()));
        } else if value.is_symbol() {
            self.units(Utf16View::of_string(&value.as_symbol().descriptive_string()));
        } else if value.is_object() {
            // NB: Built-in functions that the code of other built-in functions calls, by the names they have there.
            self.code.text.push('%');
            self.units(Utf16View::of_string(&value.as_function().name_for_call_stack()));
        } else if value.is_number() {
            self.write(format_args!("#{:x}", value.as_f64().to_bits()));
        } else {
            self.code.text.push_str(if value.is_undefined() {
                "undefined"
            } else if value.is_null() {
                "null"
            } else if value.is_empty() {
                "empty"
            } else if value.as_bool() {
                "true"
            } else {
                "false"
            });
        }
    }

    // The generated code calls these, one for each type of field.

    pub fn instruction(&mut self, name: &'static str, falls_through: bool) {
        self.code.instructions.push(DescribedInstruction {
            name,
            falls_through,
            layout: None,
        });
        self.code.text.push_str(name);
    }

    pub fn operand(&mut self, name: &'static str, operand: Operand, reads: bool, writes: bool) {
        self.field(name);
        self.slot(name, operand.raw(), reads, writes);
    }

    pub fn optional_operand(&mut self, name: &'static str, operand: Option<Operand>, reads: bool, writes: bool) {
        match operand {
            Some(operand) => self.operand(name, operand, reads, writes),
            None => self.write(format_args!(" {name}:none")),
        }
    }

    pub fn operands(
        &mut self,
        name: &'static str,
        bytes: &[u8],
        offset: usize,
        count: usize,
        reads: bool,
        writes: bool,
    ) {
        self.field(name);
        for &raw in &bytes[offset..offset + count] {
            self.code.text.push(',');
            self.slot(name, raw.into(), reads, writes);
        }
    }

    pub fn optional_operands(
        &mut self,
        name: &'static str,
        bytes: &[u8],
        offset: usize,
        count: usize,
        reads: bool,
        writes: bool,
    ) {
        self.field(name);
        for &raw in &bytes[offset..offset + count] {
            self.code.text.push(',');
            if raw == u8::MAX {
                self.code.text.push_str("none");
            } else {
                self.slot(name, raw.into(), reads, writes);
            }
        }
    }

    pub fn read_slot(&mut self, name: &'static str, slot: u32) {
        self.field(name);
        self.slot(name, slot, true, false);
    }

    pub fn written_slot(&mut self, name: &'static str, slot: u32) {
        self.field(name);
        self.slot(name, slot, false, true);
    }

    pub fn values(&mut self, name: &str, bytes: &[u8], offset: usize, count: usize) {
        self.field(name);
        for bits in bytes[offset..offset + count * 8].as_chunks::<8>().0 {
            self.code.text.push(',');
            self.constant(Value::from_bits(u64::from_ne_bytes(*bits)));
        }
    }

    fn instruction_from(&self, offset: u32) -> usize {
        self.code.offsets.partition_point(|&other| other < offset)
    }

    pub fn label(&mut self, name: &str, address: u32) {
        let to = self.instruction_from(address);
        self.code.jumps.push((self.instruction, to));
        self.write(format_args!(" {name}:->{to}"));
    }

    pub fn property_key(&mut self, name: &str, index: u32) {
        self.field(name);
        let key = self.executable.property_key(index as usize).to_utf16_string();
        self.units(Utf16View::of_string(&key));
    }

    pub fn identifier(&mut self, name: &str, index: Option<u32>) {
        self.field(name);
        if let Some(index) = index {
            self.units(Utf16View::of_fly_string(
                &self.executable.identifier_table()[index as usize],
            ));
        }
    }

    pub fn string(&mut self, name: &str, index: Option<u32>) {
        self.field(name);
        if let Some(index) = index {
            self.units(Utf16View::of_fly_string(
                &self.executable.string_table()[index as usize],
            ));
        }
    }

    pub fn template(&mut self, _: &str, site: u32) {
        for part in &self.executable.code().template_strings()[site as usize] {
            self.string("cooked", part.cooked.map(|index| index.0));
            self.string("raw", Some(part.raw.0));
        }
    }

    pub fn coordinate(&mut self, name: &str, hops: u32, index: u32) {
        self.write(format_args!(" {name}:{hops}/{index}"));
    }

    /// The bindings of an environment that the code makes.
    pub fn environment(&mut self, name: &str, index: u32) {
        self.field(name);
        let instruction = self.code.instructions.last_mut();
        instruction.expect("the environment is made by an instruction").layout = Some(index);
        self.layout(self.executable.environment_shape(index));
    }

    fn layout(&mut self, shape: Option<Gc<EnvironmentShape>>) {
        let Some(shape) = shape else {
            return self.code.text.push_str("none");
        };
        self.code
            .text
            .push_str(if shape.is_catch_environment() { "catch{" } else { "{" });
        for index in 0..shape.size() {
            self.units(Utf16View::of_fly_string(shape.binding_name(index)));
            self.write(format_args!("{:x}", shape.binding_flags(index)));
        }
        self.code.text.push('}');
    }

    /// A nested function: the place of its text and its role, as more than one can have the same text.
    pub fn function(&mut self, name: &str, index: u32) {
        self.field(name);
        let function = self.executable.shared_function_data_slice()[index as usize];
        match function.payload() {
            Some(payload) => {
                let (start, end, role) = place_of(&payload.script, payload.row.0);
                self.write(format_args!("[{start}..{end} {role}]"));
            }
            None => self.code.text.push_str("[no source]"),
        }
        self.units(Utf16View::of_fly_string(&function.name()));
        match &function.class_field_initializer_name() {
            ClassFieldInitializerName::Empty => {}
            ClassFieldInitializerName::PropertyKey(key) => {
                self.code.text.push_str(" for ");
                self.units(Utf16View::of_string(&key.to_utf16_string()));
            }
            ClassFieldInitializerName::PrivateName(name) => {
                self.code.text.push_str(" for private ");
                self.units(Utf16View::of_fly_string(name));
            }
        }
    }

    pub fn class(&mut self, name: &str, index: u32) {
        self.field(name);
        let ClassBlueprint {
            first_shared_function_data_index_after_heritage: _,
            constructor_shared_function_data_index,
            has_name,
            name,
            elements,
        } = self.executable.class_blueprint(index);
        self.write(format_args!("{has_name}"));
        self.units(Utf16View::of_fly_string(name));
        self.function("constructor", *constructor_shared_function_data_index);
        for element in elements {
            let ClassElementDescriptor {
                kind,
                is_static,
                is_private,
                identifier,
                shared_function_data_index,
                literal_value,
            } = element;
            self.write(format_args!(" {kind:?} static:{is_static} private:{is_private}"));
            if let Some(identifier) = identifier {
                self.units(Utf16View::of_fly_string(identifier));
            }
            if let Some(index) = shared_function_data_index {
                self.function("function", *index);
            }
            if let Some(value) = literal_value {
                self.constant(*value);
            }
        }
    }

    pub fn put_kind(&mut self, name: &str, kind: u8) {
        let kind = ["Normal", "Getter", "Setter", "Prototype", "Own"][usize::from(kind)];
        self.write(format_args!(" {name}:{kind}"));
    }

    pub fn arguments_kind(&mut self, name: &str, kind: u8) {
        let is_mapped = kind == ArgumentsKind::Mapped as u8;
        self.write(format_args!(
            " {name}:{}",
            if is_mapped { "Mapped" } else { "Unmapped" }
        ));
    }

    pub fn iterator_mode(&mut self, name: &str, mode: u8) {
        let mode = match mode {
            mode if mode == GetIteratorMode::Sync as u8 => "Sync",
            mode if mode == GetIteratorMode::SyncAllowFastArray as u8 => "SyncAllowFastArray",
            _ => "Async",
        };
        self.write(format_args!(" {name}:{mode}"));
    }

    pub fn disposal_hint(&mut self, name: &str, hint: u32) {
        let hint = ["Normal", "SyncDispose", "AsyncDispose"][hint as usize];
        self.write(format_args!(" {name}:{hint}"));
    }

    pub fn regexp_flags(&mut self, name: &str, flags: u32) {
        self.field(name);
        for (flag, character) in REGEXP_FLAGS_WITH_CHARACTERS {
            if RegExpFlags::from_bits(flags as u8).has(flag) {
                self.code.text.push(char::from(character));
            }
        }
    }

    pub fn number(&mut self, name: &str, number: i64) {
        self.write(format_args!(" {name}:{number}"));
    }

    /// What the compiler found out about a function, which decides how a call of it starts.
    fn metadata(&mut self, function: Gc<SharedFunctionInstanceData>) {
        // NB: The function has these fields of what the compiler returned in other forms. This is here to not compile
        //     when it returns something new, which then has to be described below.
        let _ = |metadata: FunctionSfdMetadata| {
            let FunctionSfdMetadata {
                parameter_names: _,
                uses_this: _,
                this_value_needs_environment_resolution: _,
                function_environment_needed: _,
                function_environment_layout: _,
                contains_eval: _,
            } = metadata;
        };
        self.write(format_args!(
            "this:{} this from environment:{} own environment:{} eval:{} ",
            function.uses_this(),
            function.this_value_needs_environment_resolution(),
            function.function_environment_needed(),
            function.contains_direct_call_to_eval(),
        ));
        self.layout(function.function_environment_shape());
        for name in function.mapped_argument_names() {
            self.units(Utf16View::of_fly_string(name));
        }
        self.code.text.push('\n');
    }
}

/// Describes the code of `function` that is linked as `executable`.
pub fn describe_code(function: Gc<SharedFunctionInstanceData>, executable: &Executable) -> DescribedCode {
    let ExecutableData {
        bytecode,
        number_of_registers,
        number_of_arguments,
        is_strict,
        rest_parameter_is_only_forwarded,
        local_variable_metadata,
        rare_data: _, // The handlers and strict ranges below, and what instructions refer to.
        // Described where instructions use them.
        identifier_table: _,
        property_key_table: _,
        constants: _,
        shared_function_data: _,
        class_blueprints: _,
        // What nothing in a paused function depends on.
        source_map: _,
        position_source: _,
        variable_names: _,
        cache_counts: _,
        tables: _,
        link_tables: _,
        // Only constructors have it, and they cannot pause.
        returns_object_from_super: _,
    } = &**executable.code();
    let mut offsets = Vec::new();
    let mut at = 0;
    while at < bytecode.len() {
        offsets.push(at as u32);
        at += instruction_length_from_bytes(bytecode[at], bytecode, at)
            .expect("generated bytecode has valid instruction lengths");
    }
    let mut describer = Describer {
        executable,
        code: DescribedCode {
            text: String::new(),
            offsets,
            instructions: Vec::new(),
            accesses: Vec::new(),
            jumps: Vec::new(),
            handlers: Vec::new(),
            slot_count: executable.registers_and_locals_count() as usize,
        },
        instruction: 0,
    };
    describer.write(format_args!(
        "registers:{number_of_registers} locals:{} arguments:{number_of_arguments} strict:{is_strict} forwards \
         rest:{rest_parameter_is_only_forwarded} ",
        local_variable_metadata.len()
    ));
    describer.metadata(function);
    for instruction in 0..describer.code.offsets.len() {
        let at = describer.code.offsets[instruction] as usize;
        describer.instruction = instruction;
        describer.write(format_args!("{instruction} "));
        describe_instruction_from_bytes(bytecode[at], bytecode, at, &mut describer);
        describer.code.text.push('\n');
    }
    for handler in executable.exception_handlers() {
        let ExceptionHandler {
            start_offset,
            end_offset,
            handler_offset,
            catches_exception,
        } = handler;
        let [from, to, handler] =
            [start_offset, end_offset, handler_offset].map(|&offset| describer.instruction_from(offset));
        describer.code.handlers.push((from, to, handler));
        describer.write(format_args!(
            "handler {from}..{to} ->{handler} catches:{catches_exception}\n"
        ));
    }
    for StrictRange {
        start_offset,
        end_offset,
    } in executable.code().strict_ranges()
    {
        let [from, to] = [start_offset, end_offset].map(|&offset| describer.instruction_from(offset));
        describer.write(format_args!("strict {from}..{to}\n"));
    }
    describer.code
}

/// The first line that two texts do not have in common.
pub fn first_difference<'a>(before: &'a str, now: &'a str) -> (&'a str, &'a str) {
    let mut lines = before.lines().zip(now.lines());
    lines.find(|(before, now)| before != now).unwrap_or_else(|| {
        let common = before.lines().count().min(now.lines().count());
        (
            before.lines().nth(common).unwrap_or(""),
            now.lines().nth(common).unwrap_or(""),
        )
    })
}
