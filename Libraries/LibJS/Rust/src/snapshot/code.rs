/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Sources, functions as positions in them, and the environments that functions close over.
//!
//! The file has the text of every source once. A function is the place of its text in a source, which this build has to
//! find a function at when it parses the source. What this build needs to compile the function when it is called comes
//! from compiling the code around it, from the outside in, as if that code had just run.
//!
//! Compiled code finds the variables of the code around it by counting environments and slots. So the environments of
//! the file, which have their bindings by name, are laid out the way this build's code expects them, and if that code
//! expects other bindings or other environments, the file is refused.

use crate::snapshot::{Field, JsLoader, JsWriter};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use ak::{Utf16FlyString, Utf16String};
use foldhash::fast::RandomState;
use libjs_parser::columns::function_flag;

use super::Wire;
use super::kinds::{self, Kind, Part, header, make_cell};
use super::stream::{ByteReader, ByteWriter};
use super::{Loader, Refusal, SnapshotField, SnapshotState, Writer};
use crate::ast::ProgramType;
use crate::bytecode::codegen::EnclosingEnvironmentScope;
use crate::bytecode::executable::Executable;
use crate::bytecode::executable_data::EnvironmentLayout;
use crate::compile::{SourceContext, recompile_source};
use crate::gc::class::class_of;
use crate::gc::defer_gc::{DeferGc, Deferred};
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::environment::{
    BINDING_FLAG_CAN_BE_DELETED, BINDING_FLAG_INITIALIZED_TO_UNDEFINED, BINDING_FLAG_MUTABLE, BINDING_FLAG_STRICT,
    DeclarativeEnvironment, Environment, EnvironmentShape, PrivateEnvironment,
};
use crate::layout::execution_context::ScriptOrModule;
use crate::layout::function_object::{SharedFunctionInstanceData, ecmascript_function_flags};
use crate::layout::value::Value;
use crate::layout_forward::ForeignCellSlot;
use crate::parser::ScriptData;
use crate::runtime::declarative_environment::BindingDescription;
use crate::runtime::ecmascript_function_object::{ClassData, EcmascriptFunctionObject, LoadedFunctionFlags};
use crate::runtime::function_environment::FunctionEnvironment;
use crate::runtime::module::Module;
use crate::runtime::module_environment::ModuleEnvironment;
use crate::runtime::module_request::SavedModules;
use crate::runtime::object_environment::ObjectEnvironment;
use crate::runtime::private_environment::PrivateName;
use crate::runtime::source_text_module::{EvaluatedModule, SourceTextModule};
use crate::script::Script;
use crate::source_code::SourceCode;
use crate::utf16::Utf16View;

/// The flags of a binding that the specification knows.
const BINDING_FLAGS: u8 = BINDING_FLAG_MUTABLE | BINDING_FLAG_STRICT | BINDING_FLAG_CAN_BE_DELETED;

// The format has these bits as they are. If the engine numbers them differently one day, write and read them through a
// table here, so that older files keep their meaning.
const _: () = {
    assert!(BINDING_FLAG_STRICT == 1 && BINDING_FLAG_MUTABLE == 2 && BINDING_FLAG_CAN_BE_DELETED == 4);
    assert!(BINDING_FLAG_INITIALIZED_TO_UNDEFINED == 8);
    assert!(ecmascript_function_flags::MAY_NEED_LAZY_PROTOTYPE_INSTANTIATION == 1);
    assert!(ecmascript_function_flags::IS_METHOD == 2);
    assert!(ecmascript_function_flags::HAS_LAZY_LENGTH_AND_NAME == 4);
    assert!(ecmascript_function_flags::HAS_RARE_DATA == 8);
    assert!(ecmascript_function_flags::HAS_CUSTOM_NAME == 16);
};

/// What code is a function, as the specification has them: more than one can have the same text.
mod role {
    pub const FUNCTION: u8 = 0;
    pub const FIELD_INITIALIZER: u8 = 1;
    pub const STATIC_BLOCK: u8 = 2;
    pub const DEFAULT_CONSTRUCTOR: u8 = 3;

    pub const NAMES: [&str; 4] = ["function", "field initializer", "static block", "default constructor"];
}

/// The place of a function: where its text starts and ends, and its role.
type Place = (u32, u32, u8);

pub fn place_of(script: &ScriptData, row: u32) -> Place {
    let index = &script.index;
    let flags = index.flags[row as usize];
    let role = if flags & function_flag::FIELD_INITIALIZER != 0 {
        role::FIELD_INITIALIZER
    } else if flags & function_flag::STATIC_BLOCK != 0 {
        role::STATIC_BLOCK
    } else if flags & function_flag::DEFAULT_CONSTRUCTOR != 0 {
        role::DEFAULT_CONSTRUCTOR
    } else {
        role::FUNCTION
    };
    (index.start[row as usize], index.end[row as usize], role)
}

// Writing.

pub struct CodeWriter<'a> {
    sources: ByteWriter,
    source_numbers: HashMap<*const SourceCode, u32, RandomState>,
    /// The sources keep their addresses for as long as they are in the table.
    kept_sources: Vec<Rc<SourceCode>>,
    functions: ByteWriter,
    function_numbers: HashMap<usize, u32, RandomState>,
    functions_met: Deferred<'a, Vec<Gc<SharedFunctionInstanceData>>>,
    binding_lists: ByteWriter,
    binding_list_numbers: HashMap<Vec<u8>, u32, RandomState>,
    of_layouts: HashMap<*const EnvironmentLayout, u32, RandomState>,
    templates: ByteWriter,
    template_count: u64,
    paused_codes: ByteWriter,
    paused_code_numbers: HashMap<String, u32, RandomState>,
}

impl<'a> CodeWriter<'a> {
    pub fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            sources: ByteWriter::default(),
            source_numbers: HashMap::default(),
            kept_sources: Vec::new(),
            functions: ByteWriter::default(),
            function_numbers: HashMap::default(),
            functions_met: defer_gc.cover(Vec::new()),
            binding_lists: ByteWriter::default(),
            binding_list_numbers: HashMap::default(),
            of_layouts: HashMap::default(),
            templates: ByteWriter::default(),
            template_count: 0,
            paused_codes: ByteWriter::default(),
            paused_code_numbers: HashMap::default(),
        }
    }

    /// The number of the text of code that a function is paused in, which the file has once.
    pub fn number_of_paused_code(&mut self, text: String) -> u32 {
        let next = self.paused_code_numbers.len() as u32;
        if let Some(&number) = self.paused_code_numbers.get(&text) {
            return number;
        }
        self.paused_codes.name(&text);
        self.paused_code_numbers.insert(text, next);
        next
    }

    pub fn finish(&self, file: &mut ByteWriter) {
        for (count, table) in [
            (self.kept_sources.len() as u64, &self.sources),
            (self.functions_met.len() as u64, &self.functions),
            (self.binding_list_numbers.len() as u64, &self.binding_lists),
            (self.template_count, &self.templates),
            (self.paused_code_numbers.len() as u64, &self.paused_codes),
        ] {
            file.unsigned(count);
            file.length_and_bytes(&table.bytes);
        }
    }
}

/// The number of a source. `script` is what its parse left, which only a script whose functions are all gone lacks.
fn number_of_source(
    writer: &mut Writer<'_>,
    source: &Rc<SourceCode>,
    script: Option<&ScriptData>,
    context_without_script: SourceContext,
) -> u32 {
    if let Some(&number) = writer.js_mut().code.source_numbers.get(&Rc::as_ptr(source)) {
        return number;
    }
    let number = writer.js_mut().code.kept_sources.len() as u32;
    writer.js_mut().code.source_numbers.insert(Rc::as_ptr(source), number);
    writer.js_mut().code.kept_sources.push(source.clone());
    let context = script.map_or(context_without_script, SourceContext::of);
    let entry = writer.write_apart(|writer| {
        context.write(writer);
        writer.write_unsigned(script.map_or(1, |script| u64::from(script.positions.initial_line_number())));
        writer.write_text(source.filename().as_units());
        writer.write_boolean(source.is_named_by_its_code());
        writer.write_boolean(source.has_muted_errors());
        writer.write_text(source.code().as_units());
    });
    writer.js_mut().code.sources.raw(&entry.bytes);
    number
}

/// Writes the number of a function's code: the place of its text in a source, and its [[ScriptOrModule]].
pub fn write_function_code(writer: &mut Writer<'_>, shared: Gc<SharedFunctionInstanceData>) {
    let number = number_of_function(writer, shared);
    writer.write_unsigned(u64::from(number));
}

fn number_of_function(writer: &mut Writer<'_>, shared: Gc<SharedFunctionInstanceData>) -> u32 {
    let key = shared.as_ptr() as usize;
    if let Some(&number) = writer.js_mut().code.function_numbers.get(&key) {
        return number;
    }
    let (Some(payload), Some(source)) = (shared.payload(), shared.source_code()) else {
        writer.refuse("a function whose source text is not known");
        return 0;
    };
    let source = number_of_source(writer, &source, Some(&payload.script), SourceContext::Script);
    let (start, end, role) = place_of(&payload.script, payload.row.0);
    writer.enter_field("[[ScriptOrModule]]");
    let entry = writer.write_apart(|writer| {
        writer.write_unsigned(u64::from(source));
        writer.write_unsigned(u64::from(start));
        writer.write_unsigned(u64::from(end - start));
        writer.write_byte(role);
        let script_or_module = match shared.script_or_module.get() {
            ScriptOrModule::Empty => None,
            ScriptOrModule::Script(script) => Some(script.upcast::<CellHeader>()),
            ScriptOrModule::Module(module) => Some(module.upcast()),
        };
        writer.write_optional_reference(script_or_module);
    });
    if writer.is_searching() || writer.is_refused() {
        return 0;
    }
    let number = writer.js_mut().code.functions_met.len() as u32;
    writer.js_mut().code.functions.raw(&entry.bytes);
    writer.js_mut().code.function_numbers.insert(key, number);
    writer.js_mut().code.functions_met.push(shared);
    number
}

fn number_of_bindings(
    writer: &mut Writer<'_>,
    environment: &DeclarativeEnvironment,
    bindings: &[BindingDescription],
) -> u32 {
    let shape = environment.shape.get();
    let layout = shape
        .filter(|shape| shape.size() == bindings.len())
        .map(|shape| Arc::as_ptr(&shape.storage));
    if let Some(layout) = layout
        && let Some(&number) = writer.js_mut().code.of_layouts.get(&layout)
    {
        return number;
    }
    let entry = writer.write_apart(|writer| {
        writer.write_boolean(shape.is_some_and(|shape| shape.is_catch_environment()));
        writer.write_unsigned(bindings.len() as u64);
        for binding in bindings {
            writer.write_name(&binding.name);
            writer.write_byte(binding.flags & BINDING_FLAGS);
        }
    });
    let next = writer.js_mut().code.binding_list_numbers.len() as u32;
    let number = *writer
        .js_mut()
        .code
        .binding_list_numbers
        .entry(entry.bytes.clone())
        .or_insert(next);
    if number == next {
        writer.js_mut().code.binding_lists.raw(&entry.bytes);
    }
    if let Some(layout) = layout {
        writer.js_mut().code.of_layouts.insert(layout, number);
    }
    number
}

/// Writes the template objects that the file has for other reasons, so that code that makes one again gets the same: the
/// [[TemplateMap]] of the realm. Nothing can tell whether another one was made before.
pub fn write_template_objects(writer: &mut Writer<'_>) {
    let mut functions = writer.js().code.functions_met.clone();
    let mut seen: std::collections::HashSet<usize> = functions.iter().map(|shared| shared.as_ptr() as usize).collect();
    let mut index = 0;
    while index < functions.len() {
        let shared = functions[index];
        index += 1;
        let mut objects = Vec::new();
        shared.for_each_part_of_code_that_outlives_it(
            |function| {
                if seen.insert(function.as_ptr() as usize) {
                    functions.push(function);
                }
            },
            |template, object| objects.push((template, object)),
        );
        for (template, object) in objects {
            if writer.met(object.upcast()).is_none() {
                continue;
            }
            let entry = writer.write_apart(|writer| {
                write_function_code(writer, shared);
                writer.write_unsigned(template as u64);
                writer.write_cell(object.upcast());
            });
            writer.js_mut().code.templates.raw(&entry.bytes);
            writer.js_mut().code.template_count += 1;
        }
    }
}

// Loading.

struct LoadedSource<'a> {
    source: Rc<SourceCode>,
    script: Option<Arc<ScriptData>>,
    /// The Script Record of a source that is a script.
    record: Option<Gc<Script>>,
    /// The Source Text Module Record of one that is a module.
    module: Option<Gc<SourceTextModule>>,
    rows: HashMap<Place, u32, RandomState>,
    /// Places that more than one function has, which nothing in a file tells apart.
    ambiguous_places: std::collections::HashSet<Place>,
    /// The shared data of the functions whose surrounding code was compiled, by row.
    functions: Deferred<'a, HashMap<u32, Gc<SharedFunctionInstanceData>, RandomState>>,
    /// The functions right inside the program (NO_ROW) or another function, by where they start.
    inside: HashMap<u32, Vec<(u32, u32, u32)>, RandomState>,
}

const NO_ROW: u32 = u32::MAX;

struct LoadedFunction {
    source: u32,
    row: u32,
    shared: Gc<SharedFunctionInstanceData>,
}

struct BindingList {
    is_catch_environment: bool,
    bindings: Vec<(Utf16FlyString, u8)>,
}

/// What is known of an environment before its cell is made.
struct EnvironmentHead {
    walk: usize,
    outer: Option<(&'static Kind, u32)>,
    bindings: u32,
    /// What the code of this build that makes the environment has in it, once a function that closes over it told.
    layout: Option<Arc<EnvironmentLayout>>,
    scope: *const EnclosingEnvironmentScope,
}

struct FunctionHead {
    code: u32,
    environment: Option<(&'static Kind, u32)>,
    flags: LoadedFunctionFlags,
}

/// The kinds of environments that functions and paused code close over.
const ENVIRONMENT_KINDS: [&Kind; 4] = [
    kinds::DECLARATIVE_ENVIRONMENT,
    kinds::FUNCTION_ENVIRONMENT,
    kinds::OBJECT_ENVIRONMENT,
    kinds::MODULE_ENVIRONMENT,
];

pub struct CodeLoader<'a> {
    _defer_gc: &'a DeferGc<'a>,
    sources: Vec<LoadedSource<'a>>,
    functions: Vec<LoadedFunction>,
    binding_lists: Vec<BindingList>,
    environments: HashMap<&'static Kind, Vec<EnvironmentHead>, RandomState>,
    executables: HashMap<(u32, u32), Gc<Executable>, RandomState>,
    /// The code that paused functions go on in.
    kept_executables: std::collections::HashSet<(u32, u32)>,
    shapes: HashMap<*const EnvironmentLayout, Gc<EnvironmentShape>, RandomState>,
    made_layouts: HashMap<u32, Arc<EnvironmentLayout>, RandomState>,
    paused_codes: Vec<String>,
    private_scopes: HashMap<Gc<SharedFunctionInstanceData>, Rc<PrivateScope>, RandomState>,
    /// The sources of evals, by their addresses. A class around a direct eval is in another source.
    sources_of_evals: std::collections::HashSet<*const SourceCode>,
}

impl<'a> CodeLoader<'a> {
    pub fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            _defer_gc: defer_gc,
            sources: Vec::new(),
            functions: Vec::new(),
            binding_lists: Vec::new(),
            environments: HashMap::default(),
            executables: HashMap::default(),
            kept_executables: std::collections::HashSet::new(),
            shapes: HashMap::default(),
            made_layouts: HashMap::default(),
            paused_codes: Vec::new(),
            private_scopes: HashMap::default(),
            sources_of_evals: std::collections::HashSet::new(),
        }
    }

    /// Reads the tables of the code, compiles the code around the functions, and finds the functions in it.
    pub fn read(loader: &mut Loader<'a>) -> Result<(usize, ByteReader<'a>), Refusal> {
        fn table<'a>(loader: &mut Loader<'a>) -> Result<(usize, ByteReader<'a>), Refusal> {
            let count = loader.input.count()?;
            Ok((count, ByteReader::new(loader.input.length_and_bytes()?)))
        }
        let (source_count, sources) = table(loader)?;
        let (function_count, functions) = table(loader)?;
        let (binding_list_count, binding_lists) = table(loader)?;
        let templates = table(loader)?;
        let (paused_code_count, mut paused_codes) = table(loader)?;
        for _ in 0..paused_code_count {
            loader.js_mut().code.paused_codes.push(paused_codes.name()?.to_owned());
        }

        let modules = read_heads(loader, kinds::SOURCE_TEXT_MODULE, |loader| {
            Ok((loader.read_index()?, loader.read_text()?))
        })?;
        loader.read_apart(sources, |loader| {
            for number in 0..source_count {
                let module = modules.iter().position(|(source, _)| *source as usize == number);
                if let Some(index) = module {
                    loader.enter_context_of(kinds::SOURCE_TEXT_MODULE, index)?;
                }
                let source = read_source(loader, module.map(|index| &modules[index].1))?;
                loader.js_mut().code.sources.push(source);
                loader.leave_context()?;
            }
            Ok(())
        })?;
        make_scripts(loader)?;
        let modules = modules
            .iter()
            .map(|(source, _)| {
                let source = loader
                    .js()
                    .code
                    .sources
                    .get(*source as usize)
                    .and_then(|source| source.module);
                Ok(source
                    .ok_or_else(|| Refusal::damaged("a module has the source of a script"))?
                    .upcast())
            })
            .collect::<Result<_, Refusal>>()?;
        loader.install(kinds::SOURCE_TEXT_MODULE, modules)?;
        loader.read_apart(functions, |loader| {
            for _ in 0..function_count {
                let function = read_function(loader)?;
                loader.js_mut().code.functions.push(function);
            }
            Ok(())
        })?;
        loader.read_apart(binding_lists, |loader| {
            for _ in 0..binding_list_count {
                let is_catch_environment = loader.read_boolean()?;
                let mut bindings = Vec::new();
                let mut names = std::collections::HashSet::new();
                for _ in 0..loader.read_count()? {
                    let name = loader.read_name()?;
                    if !names.insert(name.clone()) {
                        return Err(Refusal::damaged("an environment has a binding twice"));
                    }
                    let flags = loader.read_byte()?;
                    if flags & !BINDING_FLAGS != 0 {
                        return Err(Refusal::damaged("a binding has unknown flags"));
                    }
                    bindings.push((name, flags));
                }
                loader.js_mut().code.binding_lists.push(BindingList {
                    is_catch_environment,
                    bindings,
                });
            }
            Ok(())
        })?;
        Ok(templates)
    }

    pub fn paused_code(&self, number: u32) -> Result<&str, Refusal> {
        self.paused_codes
            .get(number as usize)
            .map(String::as_str)
            .ok_or_else(|| Refusal::damaged("the code of a paused function is out of bounds"))
    }

    pub fn function(&self, number: u32) -> Result<Gc<SharedFunctionInstanceData>, Refusal> {
        Ok(self
            .functions
            .get(number as usize)
            .ok_or_else(|| Refusal::damaged("a function is out of bounds"))?
            .shared)
    }

    /// Makes the cells of all environments and functions, laid out for the code of this build.
    pub fn make_functions_and_environments(loader: &mut Loader<'_>) -> Result<(), Refusal> {
        for kind in ENVIRONMENT_KINDS {
            let heads = read_heads(loader, kind, |loader| {
                let outer = read_raw_reference(loader)?;
                let bindings = if kind == kinds::OBJECT_ENVIRONMENT {
                    0
                } else {
                    loader.read_index()?
                };
                Ok(EnvironmentHead {
                    walk: 0,
                    outer,
                    bindings,
                    layout: None,
                    scope: core::ptr::null(),
                })
            })?;
            loader.js_mut().code.environments.insert(kind, heads);
        }
        let mut walk = 0;
        let environments = &mut loader.js_mut().code.environments;
        for kind in ENVIRONMENT_KINDS {
            for index in 0..environments[&kind].len() {
                walk += 1;
                let head = &mut environments.get_mut(&kind).expect("all environment kinds have heads")[index];
                if head.walk != 0 {
                    continue;
                }
                head.walk = walk;
                let mut next = head.outer;
                while let Some((kind, index)) = next {
                    if kind == kinds::GLOBAL_ENVIRONMENT {
                        break;
                    }
                    let head = environments
                        .get_mut(&kind)
                        .and_then(|heads| heads.get_mut(index as usize))
                        .ok_or_else(|| Refusal::damaged("an outer environment is missing"))?;
                    if head.walk == walk {
                        return Err(Refusal::damaged("an outer environment chain contains a cycle"));
                    }
                    if head.walk != 0 {
                        break;
                    }
                    head.walk = walk;
                    next = head.outer;
                }
            }
        }
        let functions = read_heads(loader, kinds::FUNCTION, |loader| {
            Ok(FunctionHead {
                code: loader.read_index()?,
                environment: read_raw_reference(loader)?,
                flags: LoadedFunctionFlags(loader.read_byte()?),
            })
        })?;
        for function in &functions {
            if function.flags.0 & !31 != 0 {
                return Err(Refusal::damaged("a function has unknown flags"));
            }
            compare_environments(loader, function)?;
        }
        make_environments(loader)?;
        let mut cells = Vec::with_capacity(functions.len());
        for (index, function) in functions.iter().enumerate() {
            loader.enter_context_of(kinds::FUNCTION, index)?;
            let shared = loader.js().code.function(function.code)?;
            let environment = function
                .environment
                .map(|(kind, index)| environment_cell(loader, kind, index))
                .transpose()?;
            cells.push(
                EcmascriptFunctionObject::create_loaded(
                    loader.vm(),
                    loader.realm(),
                    shared,
                    environment,
                    function.flags,
                )
                .upcast(),
            );
        }
        loader.leave_context()?;
        loader.install(kinds::FUNCTION, cells)?;
        Ok(())
    }

    /// The code that a paused function goes on in, compiled by this build.
    pub fn executable_to_go_on_in(loader: &mut Loader<'_>, function: u32) -> Result<Gc<Executable>, Refusal> {
        let function = loader
            .js()
            .code
            .functions
            .get(function as usize)
            .ok_or_else(|| Refusal::damaged("a function is out of bounds"))?;
        let (source, row) = (function.source, function.row);
        let shared = function.shared;
        loader.js_mut().code.kept_executables.insert((source, row));
        let executable = compile(loader, source, row)?;
        shared.set_executable(Some(executable));
        Ok(executable)
    }

    /// The shared data of a function after its body was looked at, which happens when it is compiled.
    pub fn analyzed_function(
        loader: &mut Loader<'_>,
        function: u32,
    ) -> Result<Gc<SharedFunctionInstanceData>, Refusal> {
        let function = loader
            .js()
            .code
            .functions
            .get(function as usize)
            .ok_or_else(|| Refusal::damaged("a function is out of bounds"))?;
        let (source, row, shared) = (function.source, function.row, function.shared);
        compile(loader, source, row)?;
        Ok(shared)
    }

    /// Lets go of the code that was only compiled to find functions in it. What the next compile has to take over from
    /// it stays, as when code is flushed.
    pub fn release_code(loader: &mut Loader<'a>, (count, templates): (usize, ByteReader<'a>)) -> Result<(), Refusal> {
        {
            loader.read_apart(templates, |loader| {
                for _ in 0..count {
                    read_template_object(loader)?;
                }
                Ok(())
            })?;
        }
        for (&(source, row), &executable) in &loader.js().code.executables {
            let shared = loader.js().code.sources[source as usize].functions[&row];
            if !loader.js().code.kept_executables.contains(&(source, row)) {
                shared.keep_what_outlives(executable);
            }
        }
        Ok(())
    }
}

fn read_heads<'a, T>(
    loader: &mut Loader<'a>,
    kind: &'static Kind,
    mut read: impl FnMut(&mut Loader<'a>) -> Result<T, Refusal>,
) -> Result<Vec<T>, Refusal> {
    let Some((count, heads)) = loader.heads(kind) else {
        return Ok(Vec::new());
    };
    loader.read_apart(heads, |loader| (0..count).map(|_| read(loader)).collect())
}

/// A reference to a cell that is not made yet.
fn read_raw_reference(loader: &mut Loader<'_>) -> Result<Option<(&'static Kind, u32)>, Refusal> {
    loader
        .read_boolean()?
        .then(|| {
            let kind = loader.read_index()?;
            Ok((loader.kind_of_number(kind)?, loader.read_index()?))
        })
        .transpose()
}

/// Reads a source and compiles its top-level code. `module_filename` is what a Module Record of it is known by.
fn read_source<'a>(
    loader: &mut Loader<'a>,
    module_filename: Option<&Utf16String>,
) -> Result<LoadedSource<'a>, Refusal> {
    let vm = loader.vm();
    let context = SourceContext::read(loader, &SourceContext::wire())?;
    let initial_line_number = loader.read_index()?;
    let filename = loader.read_text()?;
    let is_named_by_its_code = loader.read_boolean()?;
    let has_muted_errors = loader.read_boolean()?;
    let text = loader.read_text()?;
    let name = Utf16View::of_string(&filename).to_utf8();
    let source = if is_named_by_its_code || !matches!(context, SourceContext::Script | SourceContext::Module) {
        SourceCode::create_for_dynamic_code((!filename.is_empty()).then_some(filename), &text)
    } else {
        SourceCode::create(filename, text.clone())
    };
    source.set_has_muted_errors(has_muted_errors);
    if matches!(context, SourceContext::Eval { .. }) {
        loader.js_mut().code.sources_of_evals.insert(Rc::as_ptr(&source));
    }
    let recompiled = recompile_source(&text, context, initial_line_number)
        .map_err(|error| Refusal::new(format!("this build finds an error in the source of {name:?}: {error}")))?;
    let module = recompiled.module.map(|compiled| {
        let filename = Utf16View::of_string(module_filename.unwrap_or(source.filename())).to_utf8();
        SourceTextModule::create(
            vm,
            loader.realm(),
            &filename,
            compiled,
            source.clone(),
            ForeignCellSlot::empty(),
        )
    });
    let mut loaded = LoadedSource {
        source: source.clone(),
        script: recompiled.script.clone(),
        record: None,
        module,
        rows: HashMap::default(),
        ambiguous_places: std::collections::HashSet::default(),
        functions: loader.defer_gc().cover(HashMap::default()),
        inside: HashMap::default(),
    };
    if let Some(script) = &recompiled.script {
        for row in 0..script.index.start.len() as u32 {
            let place = place_of(script, row);
            if loaded.rows.insert(place, row).is_some() {
                loaded.ambiguous_places.insert(place);
            }
        }
    }
    let executable = recompiled
        .executable
        .map(|executable| Executable::create_with_source_code(vm, executable, Some(&source)));
    let functions: Vec<_> = recompiled
        .functions_to_initialize
        .iter()
        .map(|function| SharedFunctionInstanceData::create(vm, function, recompiled.is_strict, Some(&source)))
        .collect();
    if matches!(context, SourceContext::DynamicFunction) {
        for function in &functions {
            function.set_source_text_owner(text.clone());
        }
    }
    for code in executable
        .into_iter()
        .chain(module.and_then(|module| module.top_level_executable()))
    {
        loader.js_mut().code.remember_private_scopes(code, None);
    }
    let nested = executable
        .iter()
        .flat_map(|executable| executable.shared_function_data_slice())
        .copied();
    let of_module = module
        .iter()
        .flat_map(|module| module.functions_of_top_level_code(loader.defer_gc()));
    add_functions(&mut loaded, NO_ROW, nested.chain(functions).chain(of_module));
    Ok(loaded)
}

fn add_functions(
    source: &mut LoadedSource<'_>,
    around: u32,
    functions: impl Iterator<Item = Gc<SharedFunctionInstanceData>>,
) {
    let mut inside = Vec::new();
    for shared in functions {
        let Some(payload) = shared.payload() else {
            continue;
        };
        let row = payload.row.0;
        let (start, end, _) = place_of(&payload.script, row);
        source.functions.entry(row).or_insert(shared);
        inside.push((start, end, row));
    }
    inside.sort_unstable();
    source.inside.insert(around, inside);
}

fn compile(loader: &mut Loader<'_>, source: u32, row: u32) -> Result<Gc<Executable>, Refusal> {
    if let Some(&executable) = loader.js().code.executables.get(&(source, row)) {
        return Ok(executable);
    }
    let shared = loader.js().code.sources[source as usize].functions[&row];
    let executable = SharedFunctionInstanceData::compile_function(loader.vm(), shared, false)
        .map_err(|_| Refusal::new("this build runs out of stack where it compiles a function"))?;
    let enclosing = loader.js().code.private_scopes.get(&shared).cloned();
    loader.js_mut().code.remember_private_scopes(executable, enclosing);
    let nested: Vec<_> = executable.shared_function_data_slice().to_vec();
    add_functions(
        &mut loader.js_mut().code.sources[source as usize],
        row,
        nested.into_iter(),
    );
    loader.js_mut().code.executables.insert((source, row), executable);
    Ok(executable)
}

/// The shared data of the function at a row, for which the code around it is compiled from the outside in.
fn find_function(loader: &mut Loader<'_>, source: u32, row: u32) -> Result<Gc<SharedFunctionInstanceData>, Refusal> {
    let script = loader.js().code.sources[source as usize]
        .script
        .clone()
        .expect("a source with rows has a script");
    if !find_function_inside(loader, source, &script, row, NO_ROW)? {
        return Err(Refusal::new(format!(
            "this build compiles no function at {}",
            name_of_place(&loader.js().code.sources[source as usize].source, &script, row)
        )));
    }
    Ok(loader.js().code.sources[source as usize].functions[&row])
}

/// Whether the function at `row` is in the code of the one at `around`, or of one inside of that.
fn find_function_inside(
    loader: &mut Loader<'_>,
    source: u32,
    script: &ScriptData,
    row: u32,
    around: u32,
) -> Result<bool, Refusal> {
    let loaded = &loader.js().code.sources[source as usize];
    if loaded.functions.contains_key(&row) {
        return Ok(true);
    }
    let (start, end, _) = place_of(script, row);
    let inside = &loaded.inside[&around];
    let before = inside.partition_point(|&(other_start, _, _)| other_start <= start);
    let mut enclosing: Vec<_> = inside[..before]
        .iter()
        .filter(|&&(_, other_end, _)| end <= other_end)
        .map(|&(other_start, other_end, other)| (other_end - other_start, other))
        .collect();
    // NB: The text of the initializer of a field starts where its class does, so it can have text of other functions in it.
    enclosing.sort_unstable();
    for (_, next) in enclosing {
        compile(loader, source, next)?;
        if find_function_inside(loader, source, script, row, next)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn name_of_place(source: &SourceCode, script: &ScriptData, row: u32) -> String {
    let position = script.positions.position(script.index.start[row as usize]);
    format!(
        "{}:{}:{}",
        Utf16View::of_string(source.filename()).to_utf8(),
        position.line,
        position.column
    )
}

/// Where a function is, for messages.
pub fn name_of_function(shared: Gc<SharedFunctionInstanceData>) -> String {
    let name = Utf16View::of_fly_string(&shared.name()).to_utf8();
    let name = if name.is_empty() {
        "(anonymous)".to_string()
    } else {
        name
    };
    match (shared.payload(), shared.source_code()) {
        (Some(payload), Some(source)) => {
            format!("{name} ({})", name_of_place(&source, &payload.script, payload.row.0))
        }
        _ => name,
    }
}

fn read_function(loader: &mut Loader<'_>) -> Result<LoadedFunction, Refusal> {
    let source = loader.read_index()?;
    let start = loader.read_index()?;
    let length = loader.read_index()?;
    let role = loader.read_byte()?;
    let script_or_module = read_raw_reference(loader)?;
    let loaded = loader
        .js()
        .code
        .sources
        .get(source as usize)
        .ok_or_else(|| Refusal::damaged("a source is out of bounds"))?;
    let place = (start, start.wrapping_add(length), role);
    let Some(&row) = loaded.rows.get(&place) else {
        let position = loaded.script.as_ref().map(|script| script.positions.position(start));
        return Err(Refusal::new(format!(
            "this build has no {} at {}:{}:{}",
            role::NAMES.get(role as usize).unwrap_or(&"function"),
            Utf16View::of_string(loaded.source.filename()).to_utf8(),
            position.map_or(0, |position| position.line),
            position.map_or(0, |position| position.column),
        )));
    };
    if loaded.ambiguous_places.contains(&place) {
        return Err(Refusal::new(
            "a source has two functions with the same text at the same place",
        ));
    }
    let shared = find_function(loader, source, row)?;
    let script_or_module = script_or_module
        .map(|(kind, index)| loader.cell(kind, index))
        .transpose()?;
    if let Some(cell) = script_or_module {
        shared
            .script_or_module
            .set(if let Some(script) = cell.downcast::<Script>() {
                ScriptOrModule::Script(script)
            } else if let Some(module) = cell.downcast::<Module>() {
                ScriptOrModule::Module(module)
            } else {
                return Err(Refusal::damaged("a function has a [[ScriptOrModule]] that is neither"));
            });
    }
    Ok(LoadedFunction { source, row, shared })
}

fn read_template_object(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    let function = loader.read_index()?;
    let template = loader.read_index()? as usize;
    let object = loader.read_gc()?;
    let function = loader
        .js()
        .code
        .functions
        .get(function as usize)
        .ok_or_else(|| Refusal::damaged("a function is out of bounds"))?;
    let (source, row, shared) = (function.source, function.row, function.shared);
    let executable = compile(loader, source, row)?;
    let Some(cache) = executable.template_object_caches_slice().get(template) else {
        return Err(Refusal::new(format!(
            "this build finds fewer template literals in {}",
            name_of_function(shared)
        )));
    };
    cache.set_cached_template_object(object);
    Ok(())
}

// Environments.

fn environment_cell(loader: &Loader<'_>, kind: &'static Kind, index: u32) -> Result<Gc<Environment>, Refusal> {
    loader
        .cell(kind, index)?
        .downcast::<Environment>()
        .ok_or_else(|| Refusal::damaged("an environment is something else"))
}

/// Walks the environments that a function closes over next to those that this build's code expects there. Each gets the
/// layout that the code expects, if it has the same bindings.
fn compare_environments(loader: &mut Loader<'_>, function: &FunctionHead) -> Result<(), Refusal> {
    let shared = loader.js().code.function(function.code)?;
    let payload = shared
        .payload()
        .ok_or_else(|| Refusal::damaged("a function has no source"))?;
    let refuse = |why: String| Err(Refusal::new(format!("{why}, for {}", name_of_function(shared))));
    let mut scope = payload.enclosing_environment_scope.as_ref();
    let mut environment = function.environment;
    while let Some(expected) = scope {
        let Some((kind, index)) = environment else {
            return refuse("this build expects one more environment".to_string());
        };
        let code = &mut loader.js_mut().code;
        let Some(heads) = code.environments.get_mut(&kind) else {
            return refuse("this build expects one more environment".to_string());
        };
        let head = heads
            .get_mut(index as usize)
            .ok_or_else(|| Refusal::damaged("an environment is out of bounds"))?;
        if core::ptr::eq(head.scope, Arc::as_ptr(expected)) {
            // NB: The rest of the way was compared for another function already.
            return Ok(());
        }
        if !head.scope.is_null() {
            return refuse("this build expects two different environments in place of one".to_string());
        }
        let bindings = if kind == kinds::OBJECT_ENVIRONMENT {
            &[][..]
        } else {
            &code
                .binding_lists
                .get(head.bindings as usize)
                .ok_or_else(|| Refusal::damaged("a list of bindings is out of bounds"))?
                .bindings
        };
        let layout = expected.layout();
        let expected_count = layout.map_or(0, |layout| layout.names.len());
        let find = |name: &Utf16FlyString| bindings.iter().find(|(other, _)| other == name);
        for index in 0..expected_count {
            let layout = layout.expect("an environment with bindings has a layout");
            let name = &layout.names[index];
            let flags = layout.flags[index] & BINDING_FLAGS;
            if find(name).is_none_or(|(_, other_flags)| *other_flags != flags) {
                return refuse(format!(
                    "this build expects a binding {} in an environment that has none like it",
                    Utf16View::of_fly_string(name).to_utf8()
                ));
            }
        }
        let is_expected =
            |name| layout.is_some_and(|layout| layout.names.contains(name)) || expected.imports().contains_key(name);
        if bindings.len() != expected_count
            && !expected.stops_unresolved_lookups()
            && let Some((extra, _)) = bindings.iter().find(|(name, _)| !is_expected(name))
        {
            return refuse(format!(
                "this build expects no binding {} in an environment that has it",
                Utf16View::of_fly_string(extra).to_utf8()
            ));
        }
        head.scope = Arc::as_ptr(expected);
        head.layout = layout.cloned();
        environment = head.outer;
        scope = expected.parent();
    }
    Ok(())
}

fn make_environments(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    let vm = loader.vm();
    for kind in ENVIRONMENT_KINDS {
        let count = loader.js().code.environments[&kind].len();
        let mut cells = Vec::with_capacity(count);
        for index in 0..count {
            let head = &loader.js().code.environments[&kind][index];
            if kind == kinds::OBJECT_ENVIRONMENT {
                cells.push(make_cell::<ObjectEnvironment>(loader).upcast());
                continue;
            }
            let (list, layout) = (head.bindings, head.layout.clone());
            let layout = match layout {
                Some(layout) => Some(layout),
                None => layout_of_list(&mut loader.js_mut().code, list)?,
            };
            let shape = layout.map(|layout| {
                *loader
                    .js_mut()
                    .code
                    .shapes
                    .entry(Arc::as_ptr(&layout))
                    .or_insert_with(|| EnvironmentShape::create(vm, &layout))
            });
            cells.push(match kind {
                k if k == kinds::FUNCTION_ENVIRONMENT => FunctionEnvironment::create(vm, None, shape).upcast(),
                k if k == kinds::MODULE_ENVIRONMENT => ModuleEnvironment::create_with_shape(vm, None, shape).upcast(),
                _ => DeclarativeEnvironment::create_with_shape(vm, None, shape).upcast(),
            });
        }
        loader.install(kind, cells)?;
    }
    for kind in ENVIRONMENT_KINDS {
        let heads = &loader.js().code.environments[&kind];
        for (head, &cell) in heads.iter().zip(loader.cells_of(kind)) {
            if let Some((outer_kind, outer)) = head.outer {
                let outer = environment_cell(loader, outer_kind, outer)?;
                header(cell)
                    .downcast::<Environment>()
                    .ok_or_else(|| Refusal::damaged("invalid environment"))?
                    .outer
                    .set(Some(outer));
            }
        }
    }
    Ok(())
}

/// A layout for an environment that no function closes over by slots, or that only code that looks for names knows.
fn layout_of_list(code: &mut CodeLoader<'_>, list: u32) -> Result<Option<Arc<EnvironmentLayout>>, Refusal> {
    if let Some(layout) = code.made_layouts.get(&list) {
        return Ok(Some(layout.clone()));
    }
    let bindings = code
        .binding_lists
        .get(list as usize)
        .ok_or_else(|| Refusal::damaged("a list of bindings is out of bounds"))?;
    let deletable = bindings
        .bindings
        .iter()
        .any(|(_, flags)| flags & BINDING_FLAG_CAN_BE_DELETED != 0);
    if deletable || (bindings.bindings.is_empty() && !bindings.is_catch_environment) {
        // NB: Bindings that can go away again are not part of a layout. The environment gets them one by one.
        return Ok(None);
    }
    let mut layout = EnvironmentLayout::default();
    layout.is_catch_environment = bindings.is_catch_environment;
    for (name, flags) in &bindings.bindings {
        layout.add_binding(name.clone(), *flags);
    }
    let layout = Arc::new(layout);
    code.made_layouts.insert(list, layout.clone());
    Ok(Some(layout))
}

fn write_environment_head(
    writer: &mut Writer<'_>,
    _kind: &'static Kind,
    environment: &Environment,
    bindings: Option<u32>,
) {
    if writer.is_searching() {
        writer.enter_field("[[OuterEnv]]");
        return writer.write_optional_reference(environment.outer.get().map(Gc::upcast));
    }
    writer.enter_field("[[OuterEnv]]");
    writer.write_head(|writer| {
        writer.write_optional_reference(environment.outer.get().map(Gc::upcast));
        if let Some(bindings) = bindings {
            writer.write_unsigned(u64::from(bindings));
        }
    });
}

fn write_bindings(writer: &mut Writer<'_>, kind: &'static Kind, environment: &DeclarativeEnvironment) {
    let bindings = environment.describe_bindings(writer.defer_gc());
    let number = number_of_bindings(writer, environment, &bindings);
    write_environment_head(writer, kind, environment, Some(number));
    writer.write_unsigned(bindings.len() as u64);
    for binding in &bindings {
        if writer.is_searching() {
            writer.property(Some(&binding.name.clone().into()));
        }
        writer.write_binding_value(binding.value);
    }
    writer.property(None);
}

fn read_bindings(
    loader: &mut Loader<'_>,
    kind: &'static Kind,
    index_of_cell: usize,
    environment: &DeclarativeEnvironment,
) -> Result<(), Refusal> {
    let vm = loader.vm();
    let count = loader.read_count()?;
    let list = loader.js().code.environments[&kind][index_of_cell].bindings as usize;
    if loader
        .js()
        .code
        .binding_lists
        .get(list)
        .is_none_or(|list| list.bindings.len() != count)
    {
        return Err(Refusal::damaged(
            "an environment has another number of values than of names",
        ));
    }
    for position in 0..count {
        let value = loader.read_binding_value()?;
        let (name, flags) = &loader.js().code.binding_lists[list].bindings[position];
        environment.set_loaded_binding(vm, position, name, *flags, value);
    }
    Ok(())
}

const VALUES: (&str, fn() -> Wire) = ("bindings", || Wire::list(Wire::optional(Wire::Value)));

/// An environment whose bindings are variables. Its head has the [[OuterEnv]] and the names.
pub const DECLARATIVE_ENVIRONMENT: Kind = Kind {
    name: "DeclarativeEnvironment",
    meaning: 1,
    retired: &[],
    parts: &[Part {
        count: 3,
        fields: |fields| {
            fields.push(Field::new(VALUES.0, VALUES.1()));
            crate::runtime::declarative_environment::fields_of_rare_state(fields);
        },
        write: |cell, writer| {
            let cell = header(cell);
            let environment: Gc<DeclarativeEnvironment> = cell.downcast().expect("the kind is one of environments");
            write_bindings(writer, kinds::DECLARATIVE_ENVIRONMENT, &environment);
            environment.write_rare_state(writer);
        },
        read_field: |cell, index, loader, wire| {
            let cell = header(cell);
            let environment: Gc<DeclarativeEnvironment> = cell.downcast().expect("the kind is one of environments");
            match index {
                0 => {
                    let position = loader.index_of_record();
                    read_bindings(loader, kinds::DECLARATIVE_ENVIRONMENT, position, &environment)
                }
                _ => environment.read_rare_state(index - 1, loader, wire),
            }
        },
        set_initial: |_, _, _| {},
    }],
    make: kinds::with_code,
    after_load: |_, _| Ok(()),
};

pub const FUNCTION_ENVIRONMENT: Kind = Kind {
    name: "FunctionEnvironment",
    meaning: 1,
    retired: &[],
    parts: &[Part {
        count: 7,
        fields: |fields| {
            (DECLARATIVE_ENVIRONMENT.parts[0].fields)(fields);
            crate::runtime::function_environment::fields_of_function_state(fields);
        },
        write: |cell, writer| {
            let cell = header(cell);
            let environment: Gc<FunctionEnvironment> = cell.downcast().expect("the kind is one of environments");
            write_bindings(writer, kinds::FUNCTION_ENVIRONMENT, &environment);
            environment.write_rare_state(writer);
            environment.write_function_state(writer);
        },
        read_field: |cell, index, loader, wire| {
            let cell = header(cell);
            let environment: Gc<FunctionEnvironment> = cell.downcast().expect("the kind is one of environments");
            let rare_fields = crate::runtime::declarative_environment::RARE_STATE_FIELD_COUNT;
            match index {
                0 => {
                    let position = loader.index_of_record();
                    read_bindings(loader, kinds::FUNCTION_ENVIRONMENT, position, &environment)
                }
                _ if index <= rare_fields => environment.read_rare_state(index - 1, loader, wire),
                _ => environment.read_function_state(index - 1 - rare_fields, loader, wire),
            }
        },
        set_initial: |_, _, _| {},
    }],
    make: kinds::with_code,
    after_load: |_, _| Ok(()),
};

/// The environment of a module. What it imports is found again from the [[LoadedModules]] of the module.
pub const MODULE_ENVIRONMENT: Kind = Kind {
    name: "ModuleEnvironment",
    parts: &[Part {
        count: 3,
        write: |cell, writer| {
            let cell = header(cell);
            let environment: Gc<ModuleEnvironment> = cell.downcast().expect("the kind is one of environments");
            write_bindings(writer, kinds::MODULE_ENVIRONMENT, &environment);
            environment.write_rare_state(writer);
        },
        read_field: |cell, index, loader, wire| {
            let cell = header(cell);
            let environment: Gc<ModuleEnvironment> = cell.downcast().expect("the kind is one of environments");
            match index {
                0 => {
                    let position = loader.index_of_record();
                    read_bindings(loader, kinds::MODULE_ENVIRONMENT, position, &environment)
                }
                _ => environment.read_rare_state(index - 1, loader, wire),
            }
        },
        ..DECLARATIVE_ENVIRONMENT.parts[0]
    }],
    make: kinds::with_code,
    ..DECLARATIVE_ENVIRONMENT
};

/// A Source Text Module Record that finished evaluating. Its head has its source and the name it was loaded by.
pub const SOURCE_TEXT_MODULE: Kind = Kind {
    name: "SourceTextModule",
    meaning: 1,
    retired: &[],
    parts: &[Part {
        count: 2,
        fields: |fields| {
            fields.push(Field::new("evaluated module", EvaluatedModule::wire()));
            fields.push(Field::new("[[HostDefined]]", Wire::optional(Wire::Reference)));
        },
        write: |cell, writer| {
            let cell = header(cell);
            let module: Gc<SourceTextModule> = cell.downcast().expect("the kind is that of modules");
            let source = number_of_source(writer, module.source_code(), None, SourceContext::Module);
            if !writer.is_searching() {
                let filename = Utf16String::from_utf8(module.filename());
                writer.write_head(|writer| {
                    writer.write_unsigned(u64::from(source));
                    writer.write_text(filename.as_units());
                });
            }
            match module.evaluated_state(writer.defer_gc()) {
                Ok(state) => state.write(writer),
                Err(why) => writer.refuse(why),
            }
            writer.enter_field("[[HostDefined]]");
            writer.write_optional_reference(cell_kept_for_embedder(module.host_defined()));
        },
        read_field: |cell, index, loader, wire| {
            let cell = header(cell);
            let module: Gc<SourceTextModule> = cell.downcast().expect("the kind is that of modules");
            if index == 1 {
                if let Some(host_defined) = loader.read_optional_reference()? {
                    module.set_loaded_host_defined(host_defined.as_non_null().cast());
                }
                return Ok(());
            }
            let state = EvaluatedModule::read(loader, wire)?;
            module.set_evaluated_state(loader.vm(), loader.defer_gc(), state);
            Ok(())
        },
        set_initial: |_, _, _| {},
    }],
    make: kinds::with_code,
    after_load: |cell, loader| {
        let cell = header(cell);
        let module: Gc<SourceTextModule> = cell.downcast().expect("the kind is that of modules");
        module.find_imports_again(loader.vm(), loader.defer_gc())
    },
};

/// The environment of a `with` statement.
pub const OBJECT_ENVIRONMENT: Kind = Kind {
    parts: &[Part {
        write: |cell, writer| {
            let cell = header(cell);
            let environment: Gc<ObjectEnvironment> = cell.downcast().expect("the kind is one of environments");
            write_environment_head(writer, kinds::OBJECT_ENVIRONMENT, &environment, None);
            environment.write_state(writer);
        },
        ..kinds::of::<ObjectEnvironment>().parts[0]
    }],
    make: kinds::with_code,
    ..kinds::of::<ObjectEnvironment>()
};

/// The Private Names of a class.
pub const PRIVATE_ENVIRONMENT: Kind = Kind {
    name: "PrivateEnvironment",
    meaning: 1,
    retired: &[],
    parts: &[Part {
        count: 2,
        fields: |fields| {
            fields.push(Field::new(
                "[[OuterPrivateEnvironment]]",
                Wire::optional(Wire::Reference),
            ));
            fields.push(Field::new("[[Names]]", Vec::<PrivateName>::wire()));
        },
        write: |cell, writer| {
            let cell = header(cell);
            let environment: Gc<PrivateEnvironment> =
                cell.downcast().expect("the kind is that of private environments");
            writer.enter_field("[[OuterPrivateEnvironment]]");
            environment.outer.get().write(writer);
            writer.enter_field("[[Names]]");
            environment.private_names(writer.defer_gc()).write(writer);
        },
        read_field: |cell, index, loader, wire| {
            let cell = header(cell);
            let environment: Gc<PrivateEnvironment> =
                cell.downcast().expect("the kind is that of private environments");
            match index {
                0 => environment.outer.set(Option::read(loader, wire)?),
                _ => {
                    let names = Vec::<PrivateName>::read(loader, wire)?;
                    environment.set_private_names(loader.defer_gc(), names);
                }
            }
            Ok(())
        },
        set_initial: |_, _, _| {},
    }],
    make: |loader| Ok(PrivateEnvironment::create(loader.vm(), None).as_non_null().cast()),
    after_load: |_, _| Ok(()),
};

/// An ECMAScript function object. Its head has its code, its [[Environment]], and flags.
pub const FUNCTION: Kind = Kind {
    name: "Function",
    meaning: 1,
    retired: &[],
    parts: &[Part {
        count: 4,
        fields: |fields| {
            fields.push(Field::new("[[PrivateEnvironment]]", Wire::optional(Wire::Reference)));
            fields.push(Field::new("[[HomeObject]]", Wire::optional(Wire::Reference)));
            fields.push(Field::new("class", Wire::optional(ClassData::wire())));
            fields.push(Field::new("object", Wire::Object));
        },
        write: |cell, writer| {
            let cell = header(cell);
            let function: Gc<EcmascriptFunctionObject> = cell.downcast().expect("the kind is that of functions");
            if writer.is_searching() {
                let _ = number_of_function(writer, function.shared_data());
                writer.enter_field("[[Environment]]");
                writer.write_optional_reference(function.environment().map(Gc::upcast));
            } else {
                let number = number_of_function(writer, function.shared_data());
                writer.enter_field("[[Environment]]");
                writer.write_head(|writer| {
                    writer.write_unsigned(u64::from(number));
                    writer.write_optional_reference(function.environment().map(Gc::upcast));
                    writer.write_byte(function.flags_to_load().0);
                });
            }
            writer.enter_field("[[PrivateEnvironment]]");
            function.private_environment().write(writer);
            writer.enter_field("[[HomeObject]]");
            function.home_object().write(writer);
            writer.enter_field("[[Fields]] and [[PrivateMethods]]");
            function.write_class_data(writer);
            function.base.base.write_state(writer);
        },
        read_field: |cell, index, loader, wire| {
            let cell = header(cell);
            let function: Gc<EcmascriptFunctionObject> = cell.downcast().expect("the kind is that of functions");
            if index < 3 && function.flags_to_load().0 & ecmascript_function_flags::HAS_RARE_DATA == 0 {
                if loader.read_boolean()? {
                    return Err(Refusal::damaged(
                        "a function lacks storage for its private environment, home object or class",
                    ));
                }
                return Ok(());
            }
            match index {
                0 => function.set_loaded_private_environment(Option::read(loader, wire)?),
                1 => function.set_loaded_home_object(Option::read(loader, wire)?),
                2 => {
                    let class_data = Option::read(loader, wire)?;
                    function.set_loaded_class_data(loader.defer_gc(), class_data);
                }
                _ => {
                    return super::object::read_object_from_root(
                        loader,
                        function.upcast(),
                        Some(EcmascriptFunctionObject::root_shape_for_loading),
                    );
                }
            }
            Ok(())
        },
        set_initial: |_, _, _| {},
    }],
    make: kinds::with_code,
    after_load: |cell, _| {
        let cell = header(cell);
        let function: Gc<EcmascriptFunctionObject> = cell.downcast().expect("the kind is that of functions");
        // NB: Code gets the name of the function that is first called with it, which call stacks show.
        if let Some(executable) = function.shared_data().executable() {
            executable.set_name(function.name());
        }
        Ok(())
    },
};

/// A Script Record, for functions that say which script they are of.
pub const SCRIPT: Kind = Kind {
    name: "Script",
    meaning: 1,
    retired: &[],
    parts: &[Part {
        count: 2,
        fields: |fields| {
            fields.push(Field::new("[[LoadedModules]]", SavedModules::wire()));
            fields.push(Field::new("[[HostDefined]]", Wire::optional(Wire::Reference)));
        },
        write: |cell, writer| {
            let cell = header(cell);
            let script: Gc<Script> = cell.downcast().expect("the kind is that of scripts");
            let source = number_of_source(writer, script.source_code(), None, SourceContext::Script);
            if !writer.is_searching() {
                writer.write_head(|writer| writer.write_unsigned(u64::from(source)));
            }
            writer.enter_field("[[LoadedModules]]");
            SavedModules(script.loaded_modules().borrow().clone()).write(writer);
            writer.enter_field("[[HostDefined]]");
            writer.write_optional_reference(cell_kept_for_embedder(script.host_defined()));
        },
        read_field: |cell, index, loader, wire| {
            let cell = header(cell);
            let script: Gc<Script> = cell.downcast().expect("the kind is that of scripts");
            if index == 0 {
                script.loaded_modules().replace(SavedModules::read(loader, wire)?.0);
            } else if let Some(host_defined) = loader.read_optional_reference()? {
                script.set_loaded_host_defined(host_defined.as_non_null().cast());
            }
            Ok(())
        },
        set_initial: |_, _, _| {},
    }],
    make: kinds::with_code,
    after_load: |_, _| Ok(()),
};

/// The cell in the [[HostDefined]] of a cell of the language.
pub fn cell_kept_for_embedder(cell: Option<core::ptr::NonNull<core::ffi::c_void>>) -> Option<Gc<CellHeader>> {
    // SAFETY: What a [[HostDefined]] holds is a live cell.
    cell.map(|cell| unsafe { Gc::from_non_null(cell.cast()) })
}

fn make_scripts(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    let sources = read_heads(loader, kinds::SCRIPT, |loader| loader.read_index())?;
    let mut cells = Vec::with_capacity(sources.len());
    for (index, source) in sources.into_iter().enumerate() {
        loader.enter_context_of(kinds::SCRIPT, index)?;
        let (vm, realm) = (loader.vm(), loader.realm());
        let source = loader
            .js_mut()
            .code
            .sources
            .get_mut(source as usize)
            .ok_or_else(|| Refusal::damaged("a source is out of bounds"))?;
        let of_realm = source.record.filter(|script| script.realm() == realm);
        let script = of_realm.unwrap_or_else(|| {
            let filename = Utf16View::of_string(source.source.filename()).to_utf8();
            Script::create_loaded(vm, realm, source.source.clone(), filename)
        });
        source.record.get_or_insert(script);
        cells.push(script.upcast());
    }
    loader.leave_context()?;
    loader.install(kinds::SCRIPT, cells)?;
    Ok(())
}

// SAFETY: initialize() writes the whole environment. Its [[OuterEnv]] is part of the head.
unsafe impl SnapshotState for Environment {
    const KIND: &'static str = "Environment";
    const FIELD_COUNT: usize = 0;

    fn fields(_: &mut Vec<Field>) {}

    fn write_state(&self, _: &mut Writer<'_>) {}

    unsafe fn initialize(this: *mut Self, class: *const core::ffi::c_void, _: &mut Loader<'_>) {
        let class: &'static crate::gc::class::Class = unsafe { &*class.cast() };
        // SAFETY: The caller passes the storage of an environment.
        unsafe { this.write(Environment::new(class, None, false)) };
    }

    unsafe fn read_field(_: *mut Self, _: usize, _: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        unreachable!("an environment has no fields but those of its kinds")
    }
}

/// Whether a value in a register is an environment.
pub fn is_environment(value: Value) -> bool {
    value.is_cell() && class_of(value.as_cell()).is_class_of::<Environment>()
}

const _: () = assert!(matches!(ProgramType::Script, ProgramType::Script));

struct PrivateScope {
    names: Vec<Utf16FlyString>,
    outer: Option<Rc<PrivateScope>>,
}

impl CodeLoader<'_> {
    fn remember_private_scopes(&mut self, executable: Gc<Executable>, enclosing: Option<Rc<PrivateScope>>) {
        if let Some(scope) = &enclosing {
            for &shared in executable.shared_function_data_slice() {
                self.private_scopes.insert(shared, scope.clone());
            }
        }
        for class in executable.class_blueprints() {
            let mut names = Vec::new();
            for element in &class.elements {
                if element.is_private
                    && let Some(name) = &element.identifier
                    && !names.contains(name)
                {
                    names.push(name.clone());
                }
            }
            if names.is_empty() {
                continue;
            }
            let scope = Rc::new(PrivateScope {
                names,
                outer: enclosing.clone(),
            });
            let functions = class
                .elements
                .iter()
                .filter_map(|element| element.shared_function_data_index);
            for index in functions.chain([class.constructor_shared_function_data_index]) {
                self.private_scopes
                    .insert(executable.shared_function_data(index), scope.clone());
            }
        }
    }

    pub fn check_private_names(&self, loader: &Loader<'_>) -> Result<(), Refusal> {
        use crate::runtime::class_field_definition::ClassElementName;

        let mut checked = std::collections::HashSet::new();
        let mut identities = std::collections::HashSet::new();
        // The environments that were compared with the class that made them, and those of a class around a direct eval,
        // whose source does not have the class.
        let mut compared = std::collections::HashSet::new();
        let mut around_direct_evals = Vec::new();
        for &cell in loader.cells_of(kinds::PRIVATE_ENVIRONMENT) {
            let environment = header(cell)
                .downcast::<PrivateEnvironment>()
                .ok_or_else(|| Refusal::damaged("invalid private environment"))?;
            let mut names = std::collections::HashSet::new();
            for name in environment.private_names(loader.defer_gc()) {
                if !names.insert(name.description) || !identities.insert(name.symbol) {
                    return Err(Refusal::damaged("a private name or its identity occurs twice"));
                }
            }
        }
        if identities.is_empty()
            && self.private_scopes.is_empty()
            && loader.cells_of(kinds::PRIVATE_ENVIRONMENT).is_empty()
        {
            return Ok(());
        }
        for &cell in loader.cells_of(kinds::FUNCTION) {
            let function = header(cell)
                .downcast::<EcmascriptFunctionObject>()
                .ok_or_else(|| Refusal::damaged("invalid function"))?;
            let mut expected = self.private_scopes.get(&function.shared_data());
            let mut actual = function.private_environment();
            while let (Some(scope), Some(environment)) = (expected, actual) {
                if checked.insert((environment, Rc::as_ptr(scope))) {
                    let names = environment.private_names(loader.defer_gc());
                    if names.len() != scope.names.len()
                        || !names
                            .iter()
                            .zip(&scope.names)
                            .all(|(name, declared)| name.description == *declared)
                    {
                        return Err(Refusal::damaged("private names differ from the class in the source"));
                    }
                }
                compared.insert(environment);
                actual = environment.outer_environment();
                expected = scope.outer.as_ref();
            }
            let source = function.shared_data().source_code();
            if expected.is_none() && source.is_some_and(|source| self.sources_of_evals.contains(&Rc::as_ptr(&source))) {
                while let Some(environment) = actual {
                    around_direct_evals.push(environment);
                    actual = environment.outer_environment();
                }
            }
            if actual.is_some() || expected.is_some() {
                return Err(Refusal::damaged(
                    "the private environment differs from the class in the source",
                ));
            }
            if function.fields_count() == 0 && function.private_methods_count() == 0 {
                continue;
            }
            let names = function
                .private_environment()
                .map(|environment| environment.private_names(loader.defer_gc()))
                .unwrap_or_default();
            let mut used = std::collections::HashSet::new();
            let mut check = |name: &PrivateName| {
                if !names
                    .iter()
                    .any(|entry| entry.symbol == name.symbol && entry.description == name.description)
                    || !used.insert(name.symbol)
                {
                    return Err(Refusal::damaged(
                        "a class repeats or does not declare a private element",
                    ));
                }
                Ok(())
            };
            for index in 0..function.fields_count() {
                if let ClassElementName::PrivateName(name) = &function.field(index).name {
                    check(name)?;
                }
            }
            for index in 0..function.private_methods_count() {
                check(&function.private_method(index).key)?;
            }
        }
        if around_direct_evals
            .iter()
            .any(|environment| !compared.contains(environment))
        {
            return Err(Refusal::new(
                "a function of a direct eval inside a class that no other function of the page is of",
            ));
        }
        Ok(())
    }
}
