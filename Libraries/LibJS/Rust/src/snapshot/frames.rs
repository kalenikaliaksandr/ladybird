/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Functions that are paused: generators, async functions and async generators.
//!
//! The registers of a paused function have no names, so a file with one is tied to the code of the function. The file
//! does not run its code from there: it has the canonical text of the code that the values belong to, and this build
//! compiles the function from its source, makes the text of that, and refuses the file if they are not the same. That is
//! about each paused function by itself, and about nothing else in the file.
//!
//! Beside each register is the name of the variable it holds, and beside the instruction its place in the source.
//! Nothing reads them but messages: they are what a later build could load a file with that it refuses today.

use crate::snapshot::{Field, JsLoader, JsWriter};
use libjs_abi::{SuspendKind, register};

use super::Wire;
use super::code::{CodeLoader, name_of_function, write_function_code};
use super::kinds::{self, Kind, Part, header, make_cell};
use super::{Loader, Refusal, SnapshotField, SnapshotState, Writer};
use crate::bytecode::canonical_text::{DescribedCode, describe_code, first_difference};
use crate::bytecode::executable::{Executable, ObjectPropertyIteratorCacheData};
use crate::gc::class::{Extends, GcCell};
use crate::gc::root::MarkedVec;
use crate::interpreter::execution_context::OwnedExecutionContext;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::execution_context::ExecutionContext;
use crate::layout::value::Value;
use crate::runtime::ecmascript_function_object::as_ecmascript_function_object;
use crate::runtime::function_object::FunctionObject;
use crate::runtime::native_javascript_backed_function::NativeJavaScriptBackedFunction;
use crate::runtime::property_key::PropertyKey;

/// What code a frame runs, in the order of the choices that wire_of_code() has.
mod code_of_frame {
    /// None: a built-in function made the frame for steps that are not JavaScript.
    pub const NATIVE: u64 = 0;
    /// That of a function of a source.
    pub const FUNCTION: u64 = 1;
    /// That of a built-in function that is written in JavaScript.
    pub const BUILT_IN_FUNCTION: u64 = 2;
}

fn wire_of_code() -> Wire {
    let code_of = |function| {
        Wire::Record(vec![
            Field::new("function", function),
            Field::new("code", Wire::Unsigned),
        ])
    };
    Wire::Choice(vec![
        Field::new("native steps", Wire::NOTHING),
        Field::new("function", code_of(Wire::Unsigned)),
        Field::new("built-in function", code_of(Wire::Reference)),
    ])
}

fn executable_of(context: &ExecutionContext) -> Option<Gc<Executable>> {
    context.executable.get().map(Executable::from_head)
}

/// The code that a function runs, described, if it is one of a source or one that is written in JavaScript.
fn described_code_of(function: Gc<FunctionObject>, executable: &Executable) -> Option<DescribedCode> {
    let shared = as_ecmascript_function_object(function)
        .map(|function| function.shared_data())
        .or_else(|| {
            let function = function.downcast::<NativeJavaScriptBackedFunction>()?;
            Some(function.shared_data())
        })?;
    Some(describe_code(shared, executable))
}

/// Writes which code a paused function goes on in, and the number of the text of it.
fn write_code(writer: &mut Writer<'_>, context: &ExecutionContext) {
    let Some(executable) = executable_of(context) else {
        return writer.write_unsigned(code_of_frame::NATIVE);
    };
    let function = context.function.get();
    if let Some(function) = function.and_then(as_ecmascript_function_object) {
        writer.write_unsigned(code_of_frame::FUNCTION);
        write_function_code(writer, function.shared_data());
    } else if let Some(function) = function.and_then(Gc::downcast::<NativeJavaScriptBackedFunction>) {
        writer.write_unsigned(code_of_frame::BUILT_IN_FUNCTION);
        writer.write_cell(function.upcast());
    } else {
        return writer.refuse("a paused top-level await of a module");
    }
    let code = function
        .and_then(|function| described_code_of(function, &executable))
        .expect("both kinds of functions have code");
    let number = writer.js_mut().code.number_of_paused_code(code.text);
    writer.write_unsigned(u64::from(number));
}

/// Compiles the function that the next code belongs to, and compares its text with that of the code that was paused.
fn read_code(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    let (wire, choice) = (loader.head_wire(), loader.read_index()?);
    let (executable, shared, name) = match wire.choice(choice)?.0 {
        "native steps" => return Ok(()),
        "function" => {
            let number = loader.read_index()?;
            let executable = CodeLoader::executable_to_go_on_in(loader, number)?;
            let shared = loader.js().code.function(number)?;
            (executable, shared, name_of_function(shared))
        }
        "built-in function" => {
            let function = loader.read_gc::<NativeJavaScriptBackedFunction>()?;
            let executable = function
                .bytecode_executable(loader.vm())
                .map_err(|_| Refusal::new("this build runs out of stack where it compiles a function"))?;
            let name = crate::utf16::Utf16View::of_fly_string(&function.name()).to_utf8();
            (executable, function.shared_data(), name)
        }
        name => return Err(Refusal::unknown_choice("code of a paused function", name)),
    };
    let number = loader.read_index()?;
    let paused = loader.js().code.paused_code(number)?;
    let own = describe_code(shared, &executable).text;
    if paused != own {
        let (before, now) = first_difference(paused, &own);
        return Err(Refusal::new(format!(
            "this build compiles {name} differently, and the function is paused: \"{before}\" is now \"{now}\""
        )));
    }
    Ok(())
}

/// A kind of cell that has a paused function. The head has the code, which is compared before any cell gets its state.
pub const fn kind_with_paused_function<T: SnapshotState + GcCell + Extends<CellHeader> + HasPausedFunction>() -> Kind {
    Kind {
        head: wire_of_code,
        parts: const {
            &[Part {
                write: |cell, writer| {
                    let cell = header(cell);
                    // SAFETY: decision_for() has the kind for the class of the type.
                    let cell = unsafe { cell.cast_unchecked::<T>() };
                    if !writer.is_searching() {
                        writer.write_head(|writer| {
                            let mut has_code = false;
                            cell.with_paused_function(|context| {
                                has_code = true;
                                write_code(writer, context);
                            });
                            if !has_code {
                                writer.write_unsigned(code_of_frame::NATIVE);
                            }
                        });
                    }
                    cell.write_state(writer);
                },
                ..Part::of::<T, kinds::InCell>()
            }]
        },
        make: |loader| {
            read_code(loader)?;
            Ok(make_cell::<T>(loader).as_non_null().cast())
        },
        ..kinds::of::<T>()
    }
}

/// A cell that may have a paused function.
pub trait HasPausedFunction {
    /// Calls `with` with the context of the function, if it did not complete yet.
    fn with_paused_function(&self, with: impl FnOnce(&ExecutionContext));
}

// NB: write() has the number of a choice in the list of wire().
const _: () = assert!(
    SuspendKind::Yield as u8 == 0 && SuspendKind::YieldIteratorResult as u8 == 1 && SuspendKind::Await as u8 == 2
);

struct PausedBy(SuspendKind);
impl SnapshotField for PausedBy {
    fn wire() -> Wire {
        Wire::Choice(
            ["yield", "yield of an iterator result", "await"]
                .map(|name| Field::new(name, Wire::Record(vec![])))
                .to_vec(),
        )
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_unsigned(self.0 as u64);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        Ok(Self(match wire.choice(loader.read_index()?)?.0 {
            "yield" => SuspendKind::Yield,
            "yield of an iterator result" => SuspendKind::YieldIteratorResult,
            "await" => SuspendKind::Await,
            name => return Err(Refusal::unknown_choice("way to pause", name)),
        }))
    }
}

impl SnapshotField for OwnedExecutionContext {
    fn wire() -> Wire {
        let field = |name: &str, wire| Field::new(name, wire);
        Wire::Record(vec![
            field("Function", Wire::Reference),
            field("has code", Wire::Boolean),
            field("instruction", Wire::Unsigned),
            field("line", Wire::Unsigned),
            field("column", Wire::Unsigned),
            field("paused by", PausedBy::wire()),
            field("this value", Wire::optional(Wire::Value)),
            field("[[NewTarget]]", Wire::Value),
            field("LexicalEnvironment", Wire::optional(Wire::Reference)),
            field(
                "own VariableEnvironment",
                Wire::optional(Wire::optional(Wire::Reference)),
            ),
            field(
                "own PrivateEnvironment",
                Wire::optional(Wire::optional(Wire::Reference)),
            ),
            field("number of passed arguments", Wire::Unsigned),
            field(
                "registers",
                Wire::list(Wire::Record(vec![
                    field("number", Wire::Unsigned),
                    field("variable", Wire::optional(Wire::Text)),
                    field("value", Wire::Register),
                ])),
            ),
            field("arguments", Wire::list(Wire::Value)),
        ])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let context: &ExecutionContext = self;
        let Some(function) = context.function.get() else {
            return writer.refuse("a paused execution context without a function");
        };
        writer.enter_field("the running function");
        writer.write_cell(function.upcast());
        let executable = executable_of(context);
        writer.write_boolean(executable.is_some());
        let mut needed_registers = Vec::new();
        let mut instruction = 0;
        let mut place = None;
        if let Some(executable) = &executable {
            if !context.frame_initialized.get() || !context.is_suspended() {
                return writer.refuse("a function that is not paused at an instruction");
            }
            if context.register(register::EXCEPTION).get() != Value::EMPTY {
                return writer.refuse("a function that is paused with an exception in the air");
            }
            let Some(code) = described_code_of(function, executable) else {
                return writer.refuse("a paused top-level await of a module");
            };
            let offset = context.yield_continuation.get();
            instruction = code
                .instruction_at(offset)
                .expect("a paused function goes on at an instruction");
            needed_registers = code.slots_needed_at(instruction);
            // NB: The place is that of the instruction that paused the function, which is the one before.
            place = code
                .offset_of(instruction.saturating_sub(1))
                .and_then(|offset| executable.source_range_at(offset));
        }
        writer.write_unsigned(instruction as u64);
        writer.write_unsigned(place.as_ref().map_or(0, |place| place.start.line.into()));
        writer.write_unsigned(place.as_ref().map_or(0, |place| place.start.column.into()));
        if executable.is_some() {
            PausedBy(context.suspend_kind.get()).write(writer);
        } else {
            PausedBy(SuspendKind::Yield).write(writer);
        }
        writer.enter_field("the this value of a paused function");
        writer.write_binding_value(context.this_value.get());
        writer.write_value(context.new_target.get());
        writer.enter_field("the LexicalEnvironment of a paused function");
        context.lexical_environment.get().write(writer);
        let keeps_own = context.keeps_variable_environment();
        writer.write_boolean(keeps_own);
        if keeps_own {
            context.variable_environment().write(writer);
        }
        let keeps_own = context.keeps_private_environment();
        writer.write_boolean(keeps_own);
        if keeps_own {
            context.private_environment().write(writer);
        }
        writer.write_unsigned(u64::from(context.passed_argument_count.get()));
        writer.enter_field("a register of a paused function");
        writer.write_unsigned(needed_registers.len() as u64);
        for slot in needed_registers {
            writer.write_unsigned(slot as u64);
            let executable = executable.as_ref().expect("a function without code has no registers");
            let variable = slot
                .checked_sub(executable.number_of_registers() as usize)
                .and_then(|local| executable.code().variable_names.get(local));
            writer.write_boolean(variable.is_some());
            if let Some(variable) = variable {
                writer.write_text(variable.as_units());
            }
            writer.write_value_as(context.slots()[slot].get(), super::ValueType::Register);
        }
        writer.enter_field("an argument of a paused function");
        // NB: The steps of a built-in function that has no code never look at its arguments again.
        let arguments = if executable.is_some() { context.arguments() } else { &[] };
        writer.write_unsigned(arguments.len() as u64);
        for argument in arguments {
            writer.write_value(argument.get());
        }
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let fields = wire.fields()?;
        let function = loader.read_gc::<FunctionObject>()?;
        let has_code = loader.read_boolean()?;
        let instruction = loader.read_index()?;
        let _place = (loader.read_index()?, loader.read_index()?);
        let suspend_kind = PausedBy::read(loader, &fields[5].wire)?.0;
        let this_value = loader.read_binding_value()?;
        let new_target = loader.read_value()?;
        let lexical_environment = loader.read_environment()?;
        let variable_environment = loader.read_boolean()?.then(|| loader.read_environment()).transpose()?;
        let private_environment = loader
            .read_boolean()?
            .then(|| Option::read(loader, &Wire::optional(Wire::Reference)))
            .transpose()?;
        let passed_argument_count = loader.read_index()?;
        let registers = (0..loader.read_count()?)
            .map(|_| {
                let number = loader.read_index()? as usize;
                if loader.read_boolean()? {
                    loader.input.text()?;
                }
                Ok((number, loader.read_value_as(super::ValueType::Register)?))
            })
            .collect::<Result<Vec<(usize, Value)>, Refusal>>()?;
        let arguments = (0..loader.read_count()?)
            .map(|_| loader.read_value())
            .collect::<Result<Vec<Value>, _>>()?;

        // NB: read_code() compiled the code for the head of the cell that has this context.
        let executable = match (has_code, as_ecmascript_function_object(function)) {
            (false, _) => None,
            (true, Some(function)) => function.shared_data().executable(),
            (true, None) => function
                .downcast::<NativeJavaScriptBackedFunction>()
                .and_then(|function| function.shared_data().executable()),
        };
        if executable.is_none() && has_code {
            return Err(Refusal::damaged(
                "a paused function has another code than its cell says",
            ));
        }
        let constants = executable.as_ref().map_or(&[][..], |executable| executable.constants());
        let register_count = executable.map_or(0, |executable| executable.registers_and_locals_count() as usize);
        let mut offset = 0;
        if let Some(executable) = &executable {
            let code = described_code_of(function, executable).expect("the function has code");
            offset = code
                .offset_of(instruction as usize)
                .ok_or_else(|| Refusal::damaged("a paused function goes on behind its code"))?;
            let is_what_the_code_needs = code
                .slots_needed_at(instruction as usize)
                .into_iter()
                .eq(registers.iter().map(|(number, _)| *number));
            if !is_what_the_code_needs {
                return Err(Refusal::new(
                    "a paused function has other registers than this build needs to go on",
                ));
            }
        }
        let count = |values: usize| u32::try_from(values).map_err(|_| Refusal::damaged("a frame is too large"));
        let context =
            OwnedExecutionContext::create(count(register_count + constants.len())?, 0, count(arguments.len())?);
        let slots = context.slots();
        for slot in &slots[..register_count] {
            slot.set(Value::EMPTY);
        }
        for (number, value) in registers {
            slots[number].set(value);
        }
        for (slot, value) in slots[register_count..].iter().zip(constants.iter().chain(&arguments)) {
            slot.set(*value);
        }
        context.function.set(Some(function));
        context.this_value.set(this_value);
        context.new_target.set(new_target);
        context.lexical_environment.set(lexical_environment);
        context.passed_argument_count.set(passed_argument_count);
        context
            .variable_environment_in_frame
            .set(variable_environment.flatten());
        context.private_environment_in_frame.set(private_environment.flatten());
        if let Some(executable) = executable {
            context.executable.set(Some(Executable::head(executable)));
            context.frame_initialized.set(true);
            context.suspend_kind.set(suspend_kind);
            context.yield_continuation.set(offset);
            context.program_counter.set(offset);
        }
        Ok(context)
    }
}

/// The keys that a `for`-`in` loop of a paused function goes through. The loop itself knows how many it has seen.
pub const PROPERTY_ENUMERATION: Kind = Kind {
    name: "PropertyEnumeration",
    meaning: 1,
    head: || Wire::list(Wire::PropertyKey),
    retired: &[],
    parts: &[Part {
        count: 0,
        fields: |_| {},
        write: |cell, writer| {
            let cell = header(cell);
            let enumeration: Gc<ObjectPropertyIteratorCacheData> =
                cell.downcast().expect("the kind is that of enumerations");
            writer.write_head(|writer| {
                let indices = enumeration.indexed_property_count();
                writer.write_unsigned(u64::from(indices) + enumeration.property_count() as u64);
                for index in 0..indices {
                    writer.write_property_key(&PropertyKey::from(index));
                }
                for index in 0..enumeration.property_count() {
                    writer.write_property_key(&enumeration.property(index));
                }
            });
        },
        read_field: |_, _, _, _| Ok(()),
        set_initial: |_, _, _| {},
    }],
    make: |loader| {
        let count = loader.read_count()?;
        let keys = MarkedVec::with_capacity(loader.vm(), count);
        for _ in 0..count {
            keys.push(loader.read_property_key()?);
        }
        Ok(ObjectPropertyIteratorCacheData::create(loader.vm(), &keys)
            .as_non_null()
            .cast())
    },
    after_load: |_, _| Ok(()),
};

/// [[GeneratorBrand]], which only the engine's own generators have.
pub struct GeneratorBrand(Option<&'static str>);
impl libsnapshot_rust::StandsFor<Option<&'static str>> for GeneratorBrand {
    fn of(field: &Option<&'static str>, _: &Writer<'_>) -> Self {
        Self(*field)
    }
    fn into_field(self, _: &mut Loader<'_>) -> Result<Option<&'static str>, Refusal> {
        Ok(self.0)
    }
}
impl SnapshotField for GeneratorBrand {
    fn wire() -> Wire {
        Wire::optional(Wire::Bytes)
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_boolean(self.0.is_some());
        if let Some(brand) = self.0 {
            writer.write_bytes(brand.as_bytes());
        }
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        if !loader.read_boolean()? {
            return Ok(Self(None));
        }
        let brand = loader.read_bytes()?;
        [crate::runtime::iterator_helper::ITERATOR_HELPER_BRAND]
            .into_iter()
            .find(|known| known.as_bytes() == brand)
            .map(|brand| Self(Some(brand)))
            .ok_or_else(|| Refusal::new("this build has no such [[GeneratorBrand]]"))
    }
}
