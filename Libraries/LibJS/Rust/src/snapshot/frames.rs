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
//! The interpreter trusts what its own code left in the registers. So the file says of each register what it holds, and both
//! the build that writes and the one that reads work out from the code what that can be, see `register_contents`.
//!
//! Beside each register is the name of the variable it holds, and beside the instruction its place in the source.
//! Nothing reads them but messages: they are what a later build could load a file with that it refuses today.

use crate::snapshot::{Field, JsLoader, JsWriter};
use libjs_abi::{SuspendKind, register};
use libsnapshot_rust::made_again;
use std::sync::Arc;

use super::Wire;
use super::code::{BINDING_FLAGS, CodeLoader, name_of_function, write_function_code};
use super::kinds::{self, Kind, Part, header, make_cell};
use super::{Loader, Refusal, SnapshotField, SnapshotState, Writer};
use crate::bytecode::canonical_text::{DescribedCode, describe_code, first_difference};
use crate::bytecode::executable::{Executable, ObjectPropertyIteratorCacheData};
use crate::bytecode::register_contents::{Content, FrameContents, MadeEnvironment, Which, contents_at};
use crate::gc::class::{Extends, GcCell};
use crate::gc::root::MarkedVec;
use crate::interpreter::execution_context::OwnedExecutionContext;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::environment::{DeclarativeEnvironment, Environment, EnvironmentShape};
use crate::layout::execution_context::ExecutionContext;
use crate::layout::function_object::SharedFunctionInstanceData;
use crate::layout::value::Value;
use crate::runtime::array::Array;
use crate::runtime::async_function_driver_wrapper::AsyncFunctionDriverWrapper;
use crate::runtime::async_generator::AsyncGenerator;
use crate::runtime::disposable_resource_stack::DisposableResourceStack;
use crate::runtime::ecmascript_function_object::as_ecmascript_function_object;
use crate::runtime::function_environment::FunctionEnvironment;
use crate::runtime::function_object::FunctionObject;
use crate::runtime::generator_object::GeneratorObject;
use crate::runtime::global_environment::GlobalEnvironment;
use crate::runtime::iterator_helper::IteratorHelper;
use crate::runtime::native_javascript_backed_function::NativeJavaScriptBackedFunction;
use crate::runtime::object_environment::ObjectEnvironment;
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

/// What the code of a function is made from, if it is one of a source or one that is written in JavaScript.
fn shared_data_of(function: Gc<FunctionObject>) -> Option<Gc<SharedFunctionInstanceData>> {
    as_ecmascript_function_object(function)
        .map(|function| function.shared_data())
        .or_else(|| {
            let function = function.downcast::<NativeJavaScriptBackedFunction>()?;
            Some(function.shared_data())
        })
}

fn described_code_of(function: Gc<FunctionObject>, executable: &Executable) -> Option<DescribedCode> {
    Some(describe_code(shared_data_of(function)?, executable))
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
fn read_code(loader: &mut Loader<'_>) -> Result<Option<Gc<SharedFunctionInstanceData>>, Refusal> {
    let (wire, choice) = (loader.head_wire(), loader.read_index()?);
    let (executable, shared, name) = match wire.choice(choice)?.0 {
        "native steps" => return Ok(None),
        "function" => {
            let number = loader.read_index()?;
            let executable = CodeLoader::executable_to_go_on_in(loader, number)?;
            let shared = loader.js().code.function(number)?.shared;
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
    Ok(Some(shared))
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
            let code = read_code(loader)?;
            let cell = make_cell::<T>(loader).upcast();
            loader.js_mut().code.set_code_of_paused_function(cell, code);
            Ok(cell.as_non_null().cast())
        },
        ..kinds::of::<T>()
    }
}

/// A cell that may have a paused function.
pub trait HasPausedFunction {
    /// Calls `with` with the context of the function, if it did not complete yet.
    fn with_paused_function(&self, with: impl FnOnce(&ExecutionContext));
}

/// If the cell has a paused function, empties the registers that its code never reads again, as loading does. What only
/// they hold is garbage, which the next collection frees, together with the entries of weak collections about it. Returns
/// whether one of them held a cell.
pub fn empty_registers_that_a_paused_function_never_reads_again(cell: Gc<CellHeader>) -> bool {
    let mut held_a_cell = false;
    let empty = |context: &ExecutionContext| held_a_cell = empty_registers_never_read_again(context);
    if let Some(generator) = cell.downcast::<GeneratorObject>() {
        generator.with_paused_function(empty);
    } else if let Some(helper) = cell.downcast::<IteratorHelper>() {
        helper.with_paused_function(empty);
    } else if let Some(generator) = cell.downcast::<AsyncGenerator>() {
        generator.with_paused_function(empty);
    } else if let Some(function) = cell.downcast::<AsyncFunctionDriverWrapper>() {
        function.with_paused_function(empty);
    }
    held_a_cell
}

fn empty_registers_never_read_again(context: &ExecutionContext) -> bool {
    let (Some(function), Some(executable)) = (context.function.get(), executable_of(context)) else {
        return false;
    };
    if !context.frame_initialized.get() || !context.is_suspended() {
        return false;
    }
    let Some(code) = described_code_of(function, &executable) else {
        return false;
    };
    let Some(instruction) = code.instruction_at(context.yield_continuation.get()) else {
        return false;
    };
    let needed = code.slots_needed_at(instruction);
    let of_the_code = register::RESERVED_REGISTER_COUNT as usize..executable.registers_and_locals_count() as usize;
    let mut held_a_cell = false;
    for slot in of_the_code.filter(|slot| needed.binary_search(slot).is_err()) {
        held_a_cell |= context.slots()[slot].replace(Value::EMPTY).is_cell();
    }
    held_a_cell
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

fn wire_of_content() -> Wire {
    let names = Content::ALL
        .iter()
        .map(|content| Field::new(content.name(), Wire::NOTHING));
    Wire::Choice(names.collect())
}

/// Whether a register that holds the value holds that.
fn is_content(value: Value, content: Content) -> bool {
    let is_language_value = !value.is_cell()
        || (value.is_object() || value.is_string() || value.is_symbol() || value.is_bigint()) && !value.is_accessor();
    let is_internal_cell = |is_it: fn(Gc<CellHeader>) -> bool| !is_language_value && is_it(value.as_cell());
    match content {
        Content::Value | Content::NextMethod => is_language_value,
        Content::Environment => is_internal_cell(|cell| cell.downcast::<Environment>().is_some()),
        Content::ResolvedBinding => value.is_null() || is_content(value, Content::Environment),
        Content::EnumeratedKeys => {
            is_internal_cell(|cell| cell.downcast::<ObjectPropertyIteratorCacheData>().is_some())
        }
        Content::DisposableResources => is_internal_cell(|cell| cell.downcast::<DisposableResourceStack>().is_some()),
        Content::Iterator => value.is_object() || value.is_number(),
        Content::IteratorIsDone => value.is_boolean(),
    }
}

/// What a frame has that its code has to have put there.
struct FrameToCheck<'a> {
    function: Gc<FunctionObject>,
    executable: Gc<Executable>,
    code: &'a DescribedCode,
    instruction: usize,
    suspend_kind: SuspendKind,
    registers: &'a [(usize, Value)],
    lexical_environment: Option<Gc<Environment>>,
    /// If the frame keeps its own.
    variable_environment: Option<Option<Gc<Environment>>>,
    argument_count: usize,
    passed_argument_count: usize,
}

impl FrameToCheck<'_> {
    /// What each of the registers holds, or why the code cannot have left the frame like this.
    fn check(&self) -> Result<Vec<Content>, String> {
        let paused_by = match self.suspend_kind {
            SuspendKind::Yield => "Yield",
            SuspendKind::YieldIteratorResult => "YieldIteratorResult",
            SuspendKind::Await => "Await",
        };
        if self.code.name_before(self.instruction) != Some(paused_by) {
            return Err("it goes on where nothing paused it".to_string());
        }
        if self.argument_count < self.executable.number_of_arguments() as usize
            || self.argument_count < self.passed_argument_count
        {
            return Err("it has fewer arguments than its code reads".to_string());
        }
        let executable = self.executable;
        let same_layout = |layout| {
            let shape = executable.environment_shape(layout);
            (0..layout)
                .find(|&other| {
                    shape.is_some_and(|shape| {
                        let other = executable.environment_shape(other);
                        other.is_some_and(|other| shape_has(shape, other) && shape_has(other, shape))
                    })
                })
                .unwrap_or(layout)
        };
        let frame = contents_at(self.code, self.instruction, &same_layout);
        let mut contents = Vec::with_capacity(self.registers.len());
        for &(number, value) in self.registers {
            let held = frame.registers[number];
            // NB: Most registers can hold any value, so that comes last.
            let mut possible = Content::ALL.iter().rev().filter(|content| held.has(**content));
            let content = possible
                .find(|content| is_content(value, **content))
                .ok_or_else(|| format!("its code puts something else into register {number}"))?;
            if *content == Content::Environment {
                self.check_environment(&frame, value.as_environment(), held.environment)?;
            }
            contents.push(*content);
        }
        for (iterator, next) in self.code.registers_of_iterators() {
            let value_of = |register| {
                let found = self.registers.iter().find(|(number, _)| *number == register);
                found.map(|(_, value)| *value)
            };
            if let (Some(iterator), Some(next)) = (value_of(iterator), value_of(next))
                && iterator.is_number()
            {
                let is_index = iterator.as_f64() >= 0.0 && iterator.as_f64().fract() == 0.0;
                if !is_index || !next.is_object() || next.as_object().downcast::<Array>().is_none() {
                    return Err("it goes through something else than an array by an index".to_string());
                }
            }
        }
        let variable_environment = self.variable_environment.map(|own| (own, frame.variable_environment));
        for (environment, which) in [(self.lexical_environment, frame.lexical_environment)]
            .into_iter()
            .chain(variable_environment)
        {
            let environment = environment.ok_or("it has no environment")?;
            self.check_environment(&frame, environment, which)?;
        }
        Ok(contents)
    }

    /// Whether an environment is the one that the code makes, inside of the ones that it makes that one in: compiled code
    /// finds variables by counting environments and slots.
    fn check_environment(
        &self,
        frame: &FrameContents,
        mut environment: Gc<Environment>,
        mut which: Which,
    ) -> Result<(), String> {
        let refused = || Err("it runs in another environment than its code makes".to_string());
        loop {
            let made = match which {
                Which::One(made) => made,
                Which::None => return refused(),
                Which::Several => {
                    return Err("its code does not say which environment it runs in".to_string());
                }
            };
            let is_it = match made {
                MadeEnvironment::AtStart => {
                    return if self.is_environment_at_start(environment) {
                        Ok(())
                    } else {
                        refused()
                    };
                }
                MadeEnvironment::OfObject(_) => environment
                    .downcast::<ObjectEnvironment>()
                    .is_some_and(|environment| environment.is_with_environment()),
                MadeEnvironment::WithLayout(layout) => {
                    has_shape(environment, self.executable.environment_shape(layout))
                }
            };
            let Some(outer) = environment.outer.get().filter(|_| is_it) else {
                return refused();
            };
            environment = outer;
            which = frame.outer.get(&made).copied().unwrap_or_default();
        }
    }

    fn is_environment_at_start(&self, environment: Gc<Environment>) -> bool {
        let Some(function) = as_ecmascript_function_object(self.function) else {
            // NB: Built-in functions that are written in JavaScript close over nothing.
            let of_function = environment.downcast::<FunctionEnvironment>();
            return of_function.is_some_and(|of_function| of_function.is_of_function(self.function))
                || environment.downcast::<GlobalEnvironment>().is_some();
        };
        let shared = function.shared_data();
        if !shared.function_environment_needed() {
            return Some(environment) == function.environment();
        }
        has_shape(environment, shared.function_environment_shape())
            && environment.outer.get() == function.environment()
            && environment
                .downcast::<FunctionEnvironment>()
                .is_none_or(|of_function| of_function.is_of_function(self.function))
    }
}

/// Whether an environment starts with the bindings of the shape, which an eval may have added others to.
fn has_shape(environment: Gc<Environment>, shape: Option<Gc<EnvironmentShape>>) -> bool {
    let Some(environment) = environment.downcast::<DeclarativeEnvironment>() else {
        return false;
    };
    shape.is_none_or(|shape| environment.shape.get().is_some_and(|own| shape_has(own, shape)))
}

fn shape_has(shape: Gc<EnvironmentShape>, start: Gc<EnvironmentShape>) -> bool {
    let (layout, expected) = (&shape.storage, &start.storage);
    let flags = |flags: u8| flags & BINDING_FLAGS;
    Arc::ptr_eq(layout, expected)
        || (layout.script_id == expected.script_id
            && layout.scope == expected.scope
            && layout.is_catch_environment == expected.is_catch_environment
            && layout.names.len() >= expected.names.len()
            && layout.names.iter().zip(&expected.names).all(|(own, name)| own == name)
            && layout
                .flags
                .iter()
                .zip(&expected.flags)
                .all(|(a, b)| flags(*a) == flags(*b)))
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
                    field("holds", wire_of_content()),
                    field("value", Wire::Register),
                ])),
            ),
            field("arguments", Wire::list(Wire::Value)),
        ])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let context: &ExecutionContext = self;
        let ExecutionContext {
            function,
            realm_without_function: made_again!("the frame has a function, whose realm it runs in"),
            script_or_module_without_function: made_again!("the frame has a function, which says it"),
            lexical_environment,
            variable_environment_in_frame: made_again!("written if the frame keeps its own"),
            private_environment_in_frame: made_again!("written if the frame keeps its own"),
            frame_id: made_again!("the debugger gives a frame a number when it asks for one"),
            program_counter: made_again!("the instruction that the frame goes on at"),
            caller_is_construct: made_again!("goes on without a caller in the interpreter"),
            frame_initialized,
            suspend_kind,
            yield_continuation,
            this_value,
            executable: made_again!("the head of the cell has the code"),
            caller_frame: made_again!("goes on without a caller in the interpreter"),
            passed_argument_count,
            caller_return_pc: made_again!("goes on without a caller in the interpreter"),
            caller_dst_raw: made_again!("goes on without a caller in the interpreter"),
            registers_and_constants_and_locals_and_arguments_count: made_again!("the code and the arguments say it"),
            argument_count: made_again!("the number of arguments"),
            returns_to_native_caller: made_again!("goes on without a caller in the interpreter"),
            runs_jit_code: made_again!("nothing runs a paused frame"),
            caller_is_derived_construct: made_again!("goes on without a caller in the interpreter"),
            returns_promise_to_caller: made_again!("the first await returned the promise"),
            new_target,
        } = context;
        let Some(function) = function.get() else {
            return writer.refuse("a paused execution context without a function");
        };
        writer.enter_field("the running function");
        writer.write_cell(function.upcast());
        let executable = executable_of(context);
        writer.write_boolean(executable.is_some());
        let mut registers: Vec<(usize, Value)> = Vec::new();
        let mut contents = Vec::new();
        let mut instruction = 0;
        let mut place = None;
        if let Some(executable) = &executable {
            if !frame_initialized.get() || !context.is_suspended() {
                return writer.refuse("a function that is not paused at an instruction");
            }
            if context.register(register::EXCEPTION).get() != Value::EMPTY {
                return writer.refuse("a function that is paused with an exception in the air");
            }
            let Some(code) = described_code_of(function, executable) else {
                return writer.refuse("a paused top-level await of a module");
            };
            let offset = yield_continuation.get();
            instruction = code
                .instruction_at(offset)
                .expect("a paused function goes on at an instruction");
            let needed = code.slots_needed_at(instruction).into_iter();
            registers = needed.map(|slot| (slot, context.slots()[slot].get())).collect();
            let frame = FrameToCheck {
                function,
                executable: *executable,
                code: &code,
                instruction,
                suspend_kind: suspend_kind.get(),
                registers: &registers,
                lexical_environment: lexical_environment.get(),
                variable_environment: context
                    .keeps_variable_environment()
                    .then(|| context.variable_environment()),
                argument_count: context.arguments().len(),
                passed_argument_count: passed_argument_count.get() as usize,
            };
            contents = match frame.check() {
                Ok(contents) => contents,
                Err(why) => return writer.refuse(format!("a paused function is not as expected: {why}")),
            };
            // NB: The place is that of the instruction that paused the function, which is the one before.
            place = code
                .offset_of(instruction.saturating_sub(1))
                .and_then(|offset| executable.source_range_at(offset));
        }
        writer.write_unsigned(instruction as u64);
        writer.write_unsigned(place.as_ref().map_or(0, |place| place.start.line.into()));
        writer.write_unsigned(place.as_ref().map_or(0, |place| place.start.column.into()));
        if executable.is_some() {
            PausedBy(suspend_kind.get()).write(writer);
        } else {
            PausedBy(SuspendKind::Yield).write(writer);
        }
        writer.enter_field("the this value of a paused function");
        writer.write_binding_value(this_value.get());
        writer.write_value(new_target.get());
        writer.enter_field("the LexicalEnvironment of a paused function");
        lexical_environment.get().write(writer);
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
        writer.write_unsigned(u64::from(passed_argument_count.get()));
        writer.enter_field("a register of a paused function");
        writer.write_unsigned(registers.len() as u64);
        for ((slot, value), content) in registers.into_iter().zip(contents) {
            writer.write_unsigned(slot as u64);
            let executable = executable.as_ref().expect("a function without code has no registers");
            let variable = slot
                .checked_sub(executable.number_of_registers() as usize)
                .and_then(|local| executable.code().variable_names.get(local));
            writer.write_boolean(variable.is_some());
            if let Some(variable) = variable {
                writer.write_text(variable.as_units());
            }
            writer.write_unsigned(content as u64);
            writer.write_value_as(value, super::ValueType::Register);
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
        let wire_of_content = &fields[12].wire.element()?.fields()?[2].wire;
        let mut contents = Vec::new();
        let registers = (0..loader.read_count()?)
            .map(|_| {
                let number = loader.read_index()? as usize;
                if loader.read_boolean()? {
                    loader.input.text()?;
                }
                let (name, _) = wire_of_content.choice(loader.read_index()?)?;
                contents.push(name);
                Ok((number, loader.read_value_as(super::ValueType::Register)?))
            })
            .collect::<Result<Vec<(usize, Value)>, Refusal>>()?;
        let arguments = (0..loader.read_count()?)
            .map(|_| loader.read_value())
            .collect::<Result<Vec<Value>, _>>()?;

        let cell = header(loader.cell_of_record().expect("a record is being read"));
        let code_of_head = loader.js().code.code_of_paused_function(cell);
        let shared = has_code.then(|| shared_data_of(function)).flatten();
        if code_of_head != Some(shared) || has_code != shared.is_some() {
            return Err(Refusal::damaged(
                "a paused function has another code than its cell says",
            ));
        }
        // NB: read_code() compiled the code.
        let executable = shared.and_then(|shared| shared.executable());
        if executable.is_none() && (has_code || !registers.is_empty() || !arguments.is_empty()) {
            return Err(Refusal::damaged("a function without code has registers or arguments"));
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
            let frame = FrameToCheck {
                function,
                executable: *executable,
                code: &code,
                instruction: instruction as usize,
                suspend_kind,
                registers: &registers,
                lexical_environment,
                variable_environment,
                argument_count: arguments.len(),
                passed_argument_count: passed_argument_count as usize,
            };
            let own = frame
                .check()
                .map_err(|why| Refusal::damaged(&format!("a paused function: {why}")))?;
            if let Some((name, own)) = contents.iter().zip(&own).find(|(name, own)| **name != own.name()) {
                return Err(Refusal::new(format!(
                    "a register of a paused function holds \"{name}\", and the code of this build has \"{}\" there",
                    own.name()
                )));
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
        if context.keeps_variable_environment() != variable_environment.is_some()
            || context.keeps_private_environment() != private_environment.is_some()
        {
            return Err(Refusal::new(
                "a paused function keeps other environments of its own than one of this build",
            ));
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
        answers: &[],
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
