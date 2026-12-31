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
//! the file, which have their bindings by name, are laid out the way this build's code expects them. Each says which scope
//! of a source it is of, as one of another scope can have the same names.

use crate::snapshot::{Field, JsLoader, JsWriter};
use libsnapshot_rust::bits::{Bit, Flags, FlagsOf, Verdict, check};
use libsnapshot_rust::kind::no_head;
use libsnapshot_rust::loader::OwnTable;
use libsnapshot_rust::wire::write_table;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;

use ak::{Utf16FlyString, Utf16String};
use foldhash::fast::RandomState;
use libjs_parser::columns::function_flag;
use libjs_parser::scopes::{ScopeKind, SourceScope};

use super::Wire;
use super::kinds::{self, Kind, Part, embedder, header, make_cell};
use super::loader::check_class_of;
use super::stream::{ByteReader, ByteWriter};
use super::{Loader, Refusal, SnapshotField, SnapshotState, Writer};
use crate::ast::ProgramType;
use crate::bytecode::codegen::EnclosingEnvironmentScope;
use crate::bytecode::executable::Executable;
use crate::bytecode::executable_data::EnvironmentLayout;
use crate::compile::{RecompiledSource, SourceContext, recompile_source, scopes_of_recompiled_source};
use crate::gc::class::class_of;
use crate::gc::defer_gc::{DeferGc, Deferred};
use crate::gc::gc_ref_cell::GcRefCell;
use crate::interpreter::vm::Vm;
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
use crate::parser::surroundings::{CodeOfFunction, SourceScopes, Surrounding};
use crate::runtime::array::Array;
use crate::runtime::declarative_environment::BindingDescription;
use crate::runtime::ecmascript_function_object::{
    ClassData, EcmascriptFunctionObject, LoadedFunctionFlags, as_ecmascript_function_object,
};
use crate::runtime::function_environment::FunctionEnvironment;
use crate::runtime::module::Module;
use crate::runtime::module_environment::ModuleEnvironment;
use crate::runtime::module_request::{LoadedModules, SavedModules};
use crate::runtime::object_environment::ObjectEnvironment;
use crate::runtime::private_environment::PrivateName;
use crate::runtime::source_text_module::{EvaluatedModule, SourceTextModule};
use crate::script::Script;
use crate::source_code::SourceCode;
use crate::utf16::Utf16View;

/// The flags of a binding that the specification knows.
pub const BINDING_FLAGS: u8 = BINDING_FLAG_MUTABLE | BINDING_FLAG_STRICT | BINDING_FLAG_CAN_BE_DELETED;

const fn saved(flag: u8, name: &'static str) -> Bit {
    Bit {
        mask: flag as u64,
        verdict: Verdict::Saved,
        text: name,
        absent_before: None,
    }
}

/// The words of flags in the head of a function and in a list of bindings, of which a file has each flag by its name.
pub(crate) struct BindingFlags;

impl Flags for BindingFlags {
    type Word = u8;
    const BITS: &'static [Bit] = &[
        saved(BINDING_FLAG_STRICT, "strict"),
        saved(BINDING_FLAG_MUTABLE, "mutable"),
        saved(BINDING_FLAG_CAN_BE_DELETED, "can be deleted"),
        Bit {
            verdict: Verdict::MadeAgain,
            ..saved(BINDING_FLAG_INITIALIZED_TO_UNDEFINED, "the binding has its value")
        },
    ];
}

impl BindingFlags {
    pub fn write(writer: &mut Writer<'_>, flags: u8) {
        FlagsOf::<Self>::new(flags).write(writer);
    }
}

struct FunctionFlags;

impl Flags for FunctionFlags {
    type Word = u8;
    const BITS: &'static [Bit] = &[
        saved(
            ecmascript_function_flags::MAY_NEED_LAZY_PROTOTYPE_INSTANTIATION,
            "nothing asked for its prototype property",
        ),
        saved(ecmascript_function_flags::IS_METHOD, "is a method"),
        saved(
            ecmascript_function_flags::HAS_LAZY_LENGTH_AND_NAME,
            "nothing asked for its length and name",
        ),
        saved(
            ecmascript_function_flags::HAS_RARE_DATA,
            "has a private environment, home object or class",
        ),
        saved(ecmascript_function_flags::HAS_CUSTOM_NAME, "was given a name"),
    ];
}

const _: () = {
    check(BindingFlags::BITS);
    check(FunctionFlags::BITS);
};

/// What code is a function, as the specification has them: more than one can have the same text.
mod role {
    pub const FUNCTION: u8 = 0;
    pub const FIELD_INITIALIZER: u8 = 1;
    pub const STATIC_BLOCK: u8 = 2;
    pub const DEFAULT_CONSTRUCTOR: u8 = 3;

    // NB: The place of each is its number above.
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

// The tables. Their entries are written and read by hand, field by field in this order.

const SOURCES: &str = "sources";
const FUNCTIONS: &str = "functions";
const BINDING_LISTS: &str = "lists of bindings";
const SCOPES: &str = "scopes of the lists of bindings";
const TEMPLATES: &str = "template objects";
const PAUSED_CODES: &str = "codes of paused functions";

pub const TABLES: &[OwnTable] = &[
    (SOURCES, || {
        Wire::Record(vec![
            Field::new("context", SourceContext::wire()),
            Field::new("first line", Wire::Unsigned),
            Field::new("filename", Wire::Text),
            Field::new("the code named itself", Wire::Boolean),
            Field::new("has muted errors", Wire::Boolean),
            Field::new("text", Wire::Text),
        ])
    }),
    (FUNCTIONS, || {
        Wire::Record(vec![
            Field::new("source", Wire::Unsigned),
            Field::new("place", wire_of_place()),
            Field::new("[[ScriptOrModule]]", Wire::optional(Wire::Reference)),
        ])
    }),
    (BINDING_LISTS, || {
        Wire::Record(vec![
            Field::new("is of a catch clause", Wire::Boolean),
            Field::new(
                "bindings",
                Wire::list(Wire::Record(vec![
                    Field::new("name", Wire::Unsigned),
                    Field::new("flags", FlagsOf::<BindingFlags>::wire()),
                ])),
            ),
        ])
    }),
    (SCOPES, || Wire::optional(wire_of_scope())),
    (TEMPLATES, || {
        Wire::Record(vec![
            Field::new("function", Wire::Unsigned),
            Field::new("which of its template literals", Wire::Unsigned),
            Field::new("object", Wire::Reference),
        ])
    }),
    (PAUSED_CODES, || Wire::Bytes),
];

fn wire_of_place() -> Wire {
    let roles = role::NAMES.map(|name| Field::new(name, Wire::NOTHING));
    Wire::Record(vec![
        Field::new("start", Wire::Unsigned),
        Field::new("length", Wire::Unsigned),
        Field::new("role", Wire::Choice(roles.to_vec())),
    ])
}

fn write_place(writer: &mut Writer<'_>, (start, end, role): Place) {
    writer.write_unsigned(u64::from(start));
    writer.write_unsigned(u64::from(end - start));
    writer.write_unsigned(u64::from(role));
}

fn read_place(loader: &mut Loader<'_>, wire: &Wire) -> Result<Place, Refusal> {
    let start = loader.read_index()?;
    let length = loader.read_index()?;
    let (name, _) = wire.fields()?[2].wire.choice(loader.read_index()?)?;
    let role = role::NAMES.iter().position(|known| *known == name);
    let role = role.ok_or_else(|| Refusal::unknown_choice("role of a function", name))?;
    let end = start.checked_add(length);
    Ok((start, end.ok_or_else(Refusal::truncated)?, role as u8))
}

/// Which scope of which source an environment is of, see libjs_parser::scopes.
fn wire_of_scope() -> Wire {
    let of_function = |name: &str| Field::new(name, Wire::Record(vec![Field::new("function", wire_of_place())]));
    let of_code = |name: &str| Field::new(name, Wire::Record(vec![Field::new("start", Wire::Unsigned)]));
    Wire::Record(vec![
        Field::new("source", Wire::Unsigned),
        Field::new(
            "scope",
            // NB: write_scope() has the numbers.
            Wire::Choice(vec![
                Field::new("program", Wire::NOTHING),
                Field::new("program that waits", Wire::NOTHING),
                of_function("function"),
                of_function("parameters"),
                of_function("body"),
                of_function("own name"),
                of_code("class"),
                of_code("block"),
            ]),
        ),
    ])
}

fn write_scope(writer: &mut Writer<'_>, source: u32, script: &ScriptData, SourceScope { kind, of }: SourceScope) {
    let choice = match kind {
        ScopeKind::Program => 0,
        // NB: The code of a module with a top-level await runs as a function without a row.
        ScopeKind::Function if of == NO_ROW => 1,
        ScopeKind::Function => 2,
        ScopeKind::Parameters => 3,
        ScopeKind::Body => 4,
        ScopeKind::OwnName => 5,
        ScopeKind::Class => 6,
        ScopeKind::Block => 7,
        ScopeKind::With => return writer.refuse("the bindings of a with statement"),
    };
    writer.write_unsigned(u64::from(source));
    writer.write_unsigned(choice);
    match choice {
        2..6 => write_place(writer, place_of(script, of)),
        6.. => writer.write_unsigned(u64::from(of)),
        _ => {}
    }
}

/// Reads the scope of a list of bindings, and the number of its source.
fn read_scope(loader: &mut Loader<'_>, wire: &Wire) -> Result<(u32, SourceScope), Refusal> {
    let source = loader.read_index()?;
    let (name, fields) = wire.fields()?[1].wire.choice(loader.read_index()?)?;
    let of_function = |loader: &mut Loader<'_>| {
        let place = read_place(loader, &fields[0].wire)?;
        loader.js().code.source(source)?.row_at(place)
    };
    let (kind, of) = match name {
        "program" => (ScopeKind::Program, 0),
        "program that waits" => (ScopeKind::Function, NO_ROW),
        "function" => (ScopeKind::Function, of_function(loader)?),
        "parameters" => (ScopeKind::Parameters, of_function(loader)?),
        "body" => (ScopeKind::Body, of_function(loader)?),
        "own name" => (ScopeKind::OwnName, of_function(loader)?),
        "class" => (ScopeKind::Class, loader.read_index()?),
        "block" => (ScopeKind::Block, loader.read_index()?),
        name => return Err(Refusal::unknown_choice("scope", name)),
    };
    Ok((source, SourceScope { kind, of }))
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
    binding_list_numbers: HashMap<(Vec<u8>, ScopeOfScript), u32, RandomState>,
    /// The scope that each list is of, by the id of the script. Which source that is may only be known at the end.
    scopes: Vec<ScopeOfScript>,
    scripts: HashMap<u32, (u32, Arc<ScriptData>), RandomState>,
    of_layouts: HashMap<*const EnvironmentLayout, u32, RandomState>,
    templates: ByteWriter,
    template_count: usize,
    paused_codes: ByteWriter,
    paused_code_numbers: HashMap<String, u32, RandomState>,
}

type ScopeOfScript = Option<(u32, SourceScope)>;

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
            scopes: Vec::new(),
            scripts: HashMap::default(),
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

    /// How many bytes of what finish() writes are entries of tables, besides the scopes.
    pub fn size_of_entries(&self) -> usize {
        let tables = [
            &self.sources,
            &self.functions,
            &self.binding_lists,
            &self.templates,
            &self.paused_codes,
        ];
        tables.iter().map(|table| table.bytes.len()).sum()
    }

    pub fn finish(&self, scopes: &ByteWriter, file: &mut ByteWriter) {
        let tables = [
            (SOURCES, self.kept_sources.len(), &self.sources),
            (FUNCTIONS, self.functions_met.len(), &self.functions),
            (BINDING_LISTS, self.scopes.len(), &self.binding_lists),
            (SCOPES, self.scopes.len(), scopes),
            (TEMPLATES, self.template_count, &self.templates),
            (PAUSED_CODES, self.paused_code_numbers.len(), &self.paused_codes),
        ];
        for (name, count, entries) in tables {
            let (_, wire) = TABLES
                .iter()
                .find(|(known, _)| *known == name)
                .expect("the table is listed");
            write_table(file, name, &wire(), count, &entries.bytes);
        }
    }
}

/// The scopes of the lists of bindings. A script that the file does not have can only be one whose functions are all gone.
/// What is left of it can only be asked for by name, by a direct eval.
pub fn write_scopes(writer: &mut Writer<'_>) -> ByteWriter {
    let scopes = core::mem::take(&mut writer.js_mut().code.scopes);
    let written = writer.write_apart(|writer| {
        for scope in &scopes {
            let known = scope.and_then(|(script, scope)| Some((writer.js().code.scripts.get(&script)?.clone(), scope)));
            writer.write_boolean(known.is_some());
            if let Some(((source, script), scope)) = known {
                write_scope(writer, source, &script, scope);
            }
        }
    });
    writer.js_mut().code.scopes = scopes;
    written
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
    let scripts = &mut writer.js_mut().code.scripts;
    scripts
        .entry(payload.script.id)
        .or_insert_with(|| (source, payload.script.clone()));
    let place = place_of(&payload.script, payload.row.0);
    writer.enter_field("[[ScriptOrModule]]");
    let entry = writer.write_apart(|writer| {
        writer.write_unsigned(u64::from(source));
        write_place(writer, place);
        shared.script_or_module.get().write(writer);
    });
    if writer.is_searching() {
        return 0;
    }
    // NB: Also in a file that is refused already, or the template objects of the function would be one more reason.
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
    function: Option<Gc<SharedFunctionInstanceData>>,
) -> u32 {
    let shape = environment.shape.get();
    // NB: An environment without bindings has no layout. That of a function knows the function.
    let scope = match (shape, function.and_then(|function| function.payload())) {
        // NB: Only layouts that a file had without a scope are of no script.
        (Some(shape), _) => (shape.storage.script_id != 0).then_some((shape.storage.script_id, shape.storage.scope)),
        (None, Some(payload)) => {
            let scope = SourceScope {
                kind: ScopeKind::Function,
                of: payload.row.0,
            };
            Some((payload.script.id, scope))
        }
        (None, None) => None,
    };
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
            BindingFlags::write(writer, binding.flags);
        }
    });
    let code = &mut writer.js_mut().code;
    let next = code.scopes.len() as u32;
    let key = (entry.bytes.clone(), scope);
    let number = *code.binding_list_numbers.entry(key).or_insert(next);
    if number == next {
        code.binding_lists.raw(&entry.bytes);
        code.scopes.push(scope);
    }
    if let Some(layout) = layout {
        writer.js_mut().code.of_layouts.insert(layout, number);
    }
    number
}

pub struct TemplateObject {
    pub object: Gc<Array>,
    code: Gc<SharedFunctionInstanceData>,
    number: usize,
}

/// The template objects that the code of the functions in the file has made: the [[TemplateMap]] of the realm.
pub fn template_objects(writer: &Writer<'_>) -> Vec<TemplateObject> {
    let mut functions = writer.js().code.functions_met.clone();
    let mut seen: std::collections::HashSet<usize> = functions.iter().map(|shared| shared.as_ptr() as usize).collect();
    let mut objects = Vec::new();
    let mut index = 0;
    while index < functions.len() {
        let code = functions[index];
        index += 1;
        code.for_each_part_of_code_that_outlives_it(
            |function| {
                if seen.insert(function.as_ptr() as usize) {
                    functions.push(function);
                }
            },
            |number, object| objects.push(TemplateObject { object, code, number }),
        );
    }
    objects
}

/// Writes the template objects that the file has for other reasons, so that code that makes one again gets the same.
/// Nothing can tell whether another one was made before.
pub fn write_template_objects(writer: &mut Writer<'_>) {
    for TemplateObject { object, code, number } in template_objects(writer) {
        if writer.met(object.upcast()).is_none() {
            continue;
        }
        let entry = writer.write_apart(|writer| {
            write_function_code(writer, code);
            writer.write_unsigned(number as u64);
            writer.write_cell(object.upcast());
        });
        writer.js_mut().code.templates.raw(&entry.bytes);
        writer.js_mut().code.template_count += 1;
    }
}

// Loading.

struct LoadedSource<'a> {
    source: Rc<SourceCode>,
    script: Option<Arc<ScriptData>>,
    context: SourceContext,
    /// Made when a function closes over other environments than this build's code would have made.
    scopes: Option<Rc<SourceScopes>>,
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

impl LoadedSource<'_> {
    fn row_at(&self, place: Place) -> Result<u32, Refusal> {
        let (start, _, role) = place;
        let Some(&row) = self.rows.get(&place) else {
            let position = self.script.as_ref().map(|script| script.positions.position(start));
            return Err(Refusal::new(format!(
                "this build has no {} at {}:{}:{}",
                role::NAMES.get(role as usize).unwrap_or(&"function"),
                Utf16View::of_string(self.source.filename()).to_utf8(),
                position.map_or(0, |position| position.line),
                position.map_or(0, |position| position.column),
            )));
        };
        if self.ambiguous_places.contains(&place) {
            return Err(Refusal::new(
                "a source has two functions with the same text at the same place",
            ));
        }
        Ok(row)
    }

    /// Whether what a function in the source finds around the code of the source is only looked up by name.
    fn is_of_eval(&self) -> bool {
        matches!(self.context, SourceContext::Eval { .. })
    }
}

struct LoadedFunction {
    source: u32,
    row: u32,
    shared: Gc<SharedFunctionInstanceData>,
    /// Why some of the functions with this code do not close over what this build's code around it makes, and have shared
    /// data of their own.
    misfit: Option<Rc<str>>,
}

struct BindingList {
    is_catch_environment: bool,
    bindings: Vec<(Utf16FlyString, u8)>,
    /// The scope that environments with these bindings are of, and the number of its source.
    scope: Option<(u32, SourceScope)>,
    /// How this build's code has them, if it has them all. Else they are in the order that the file has them in.
    layout: Option<Arc<EnvironmentLayout>>,
}

/// What is known of an environment before its cell is made.
struct EnvironmentHead {
    walk: usize,
    outer: Option<(&'static Kind, u32)>,
    bindings: u32,
    compared: Option<Comparison>,
    /// What functions that do not fit this build's code are compiled in.
    as_scope: Option<Arc<EnclosingEnvironmentScope>>,
}

/// What an environment was compared with, and why it or one around it is another, if it is.
struct Comparison {
    expected: *const EnclosingEnvironmentScope,
    misfit: Option<Rc<str>>,
}

/// An environment of the file, before its cell is made.
type EnvironmentNumber = (&'static Kind, u32);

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

/// What a page shares the code of its scripts and modules by: the URL without its fragment, the text, whether it is a
/// module, and the number of the first line.
type SharedCodeKey = (Utf16String, Utf16String, bool, u32);

pub struct CodeLoader<'a> {
    _defer_gc: &'a DeferGc<'a>,
    sources: Vec<LoadedSource<'a>>,
    recompiled: HashMap<SharedCodeKey, RecompiledSource, RandomState>,
    functions: Vec<LoadedFunction>,
    binding_lists: Vec<BindingList>,
    environments: HashMap<&'static Kind, Vec<EnvironmentHead>, RandomState>,
    executables: HashMap<(u32, u32), Gc<Executable>, RandomState>,
    /// The code that paused functions go on in.
    kept_executables: std::collections::HashSet<(u32, u32)>,
    shapes: HashMap<*const EnvironmentLayout, Gc<EnvironmentShape>, RandomState>,
    paused_codes: Vec<String>,
    /// The code of each cell that has a paused function, which its head says, or None for one that has no code.
    code_of_paused_functions: HashMap<Gc<CellHeader>, Option<Gc<SharedFunctionInstanceData>>, RandomState>,
    private_scopes: HashMap<Gc<SharedFunctionInstanceData>, Rc<PrivateScope>, RandomState>,
    /// The sources of evals, by their addresses. A class around a direct eval is in another source.
    sources_of_evals: std::collections::HashSet<*const SourceCode>,
    /// The shared data of functions that do not fit this build's code: by the number of the function, and what it is in.
    misfits: HashMap<(u32, *const EnclosingEnvironmentScope), Gc<SharedFunctionInstanceData>, RandomState>,
}

impl<'a> CodeLoader<'a> {
    pub fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            _defer_gc: defer_gc,
            sources: Vec::new(),
            recompiled: HashMap::default(),
            functions: Vec::new(),
            binding_lists: Vec::new(),
            environments: HashMap::default(),
            executables: HashMap::default(),
            kept_executables: std::collections::HashSet::new(),
            shapes: HashMap::default(),
            paused_codes: Vec::new(),
            code_of_paused_functions: HashMap::default(),
            private_scopes: HashMap::default(),
            sources_of_evals: std::collections::HashSet::new(),
            misfits: HashMap::default(),
        }
    }

    /// Reads the tables of the code, compiles the code around the functions, and finds the functions in it.
    pub fn read(loader: &mut Loader<'a>) -> Result<(usize, ByteReader<'a>), Refusal> {
        let [sources, functions, binding_lists, scopes, templates, paused_codes] =
            [SOURCES, FUNCTIONS, BINDING_LISTS, SCOPES, TEMPLATES, PAUSED_CODES].map(|name| loader.take_table(name));
        let mut codes = paused_codes.entries;
        for _ in 0..paused_codes.count {
            loader.js_mut().code.paused_codes.push(codes.name()?.to_owned());
        }

        let modules = read_heads(loader, kinds::SOURCE_TEXT_MODULE, |loader, _| {
            Ok((loader.read_index()?, loader.read_text()?))
        })?;
        loader.read_apart(sources.entries, |loader| {
            for number in 0..sources.count {
                let module = modules.iter().position(|(source, _)| *source as usize == number);
                if let Some(index) = module {
                    loader.enter_context_of(kinds::SOURCE_TEXT_MODULE, index)?;
                }
                let source = read_source(loader, &sources.wire, module.map(|index| &modules[index].1))?;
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
        loader.read_apart(functions.entries, |loader| {
            for _ in 0..functions.count {
                let function = read_function(loader, &functions.wire)?;
                loader.js_mut().code.functions.push(function);
            }
            Ok(())
        })?;
        if scopes.count != binding_lists.count {
            return Err(Refusal::damaged("a list of bindings has no scope"));
        }
        let wire_of_flags = &binding_lists.wire.fields()?[1].wire.element()?.fields()?[1].wire;
        loader.read_apart(binding_lists.entries, |loader| {
            for _ in 0..binding_lists.count {
                let is_catch_environment = loader.read_boolean()?;
                let mut bindings = Vec::new();
                let mut names = std::collections::HashSet::new();
                for _ in 0..loader.read_count()? {
                    let name = loader.read_name()?;
                    if !names.insert(name.clone()) {
                        return Err(Refusal::damaged("an environment has a binding twice"));
                    }
                    let flags = FlagsOf::<BindingFlags>::read(loader, wire_of_flags)?.word;
                    bindings.push((name, flags));
                }
                loader.js_mut().code.binding_lists.push(BindingList {
                    is_catch_environment,
                    bindings,
                    scope: None,
                    layout: None,
                });
            }
            Ok(())
        })?;
        loader.read_apart(scopes.entries, |loader| {
            for list in 0..scopes.count {
                if loader.read_boolean()? {
                    let scope = read_scope(loader, scopes.wire.element()?)?;
                    loader.js_mut().code.binding_lists[list].scope = Some(scope);
                }
            }
            Ok(())
        })?;
        Ok((templates.count, templates.entries))
    }

    pub fn paused_code(&self, number: u32) -> Result<&str, Refusal> {
        self.paused_codes
            .get(number as usize)
            .map(String::as_str)
            .ok_or_else(|| Refusal::damaged("the code of a paused function is out of bounds"))
    }

    pub fn set_code_of_paused_function(&mut self, cell: Gc<CellHeader>, code: Option<Gc<SharedFunctionInstanceData>>) {
        self.code_of_paused_functions.insert(cell, code);
    }

    /// What the head of a cell says that its paused function has for code, if the cell is one that can have such a
    /// function.
    pub fn code_of_paused_function(&self, cell: Gc<CellHeader>) -> Option<Option<Gc<SharedFunctionInstanceData>>> {
        self.code_of_paused_functions.get(&cell).copied()
    }

    fn source(&self, number: u32) -> Result<&LoadedSource<'a>, Refusal> {
        self.sources
            .get(number as usize)
            .ok_or_else(|| Refusal::damaged("a source is out of bounds"))
    }

    fn binding_list(&self, number: u32) -> Result<&BindingList, Refusal> {
        self.binding_lists
            .get(number as usize)
            .ok_or_else(|| Refusal::damaged("a list of bindings is out of bounds"))
    }

    fn environment(&self, (kind, index): EnvironmentNumber) -> Result<&EnvironmentHead, Refusal> {
        self.environments
            .get(&kind)
            .and_then(|heads| heads.get(index as usize))
            .ok_or_else(|| Refusal::damaged("an environment is out of bounds, or something else"))
    }

    fn environment_mut(&mut self, (kind, index): EnvironmentNumber) -> &mut EnvironmentHead {
        &mut self.environments.get_mut(&kind).expect("the environment was there")[index as usize]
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
            let heads = read_heads(loader, kind, |loader, _| {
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
                    compared: None,
                    as_scope: None,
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
        let functions = read_heads(loader, kinds::FUNCTION, |loader, wire| {
            Ok(FunctionHead {
                code: loader.read_index()?,
                environment: Some(
                    read_raw_reference(loader)?.ok_or_else(|| Refusal::damaged("a function has no [[Environment]]"))?,
                ),
                flags: LoadedFunctionFlags(FlagsOf::<FunctionFlags>::read(loader, &wire.fields()?[2].wire)?.word),
            })
        })?;
        let mut misfits = Vec::new();
        for (index, function) in functions.iter().enumerate() {
            if let Some(misfit) = compare_environments(loader, function)? {
                misfits.push((index, misfit));
            }
        }
        // NB: These come second, as an environment that some function fits has the layout of this build's code.
        let mut shared_of_misfits: HashMap<_, _, RandomState> = HashMap::default();
        for (index, misfit) in misfits {
            let shared = compile_in_loaded_environments(loader, &functions[index], misfit)?;
            shared_of_misfits.insert(index, shared);
        }
        make_environments(loader)?;
        let mut cells = Vec::with_capacity(functions.len());
        for (index, function) in functions.iter().enumerate() {
            loader.enter_context_of(kinds::FUNCTION, index)?;
            let shared = match shared_of_misfits.get(&index) {
                Some(&shared) => shared,
                None => loader.js().code.function(function.code)?,
            };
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
        let function = function_that_fits(loader, function, "is paused")?;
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
        let function = function_that_fits(loader, function, "has an arguments object")?;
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
    mut read: impl FnMut(&mut Loader<'a>, &Wire) -> Result<T, Refusal>,
) -> Result<Vec<T>, Refusal> {
    let Some((count, wire, heads)) = loader.heads(kind) else {
        return Ok(Vec::new());
    };
    loader.read_apart(heads, |loader| (0..count).map(|_| read(loader, &wire)).collect())
}

/// A function whose code this build compiled as it always does. What a function does that closes over other environments
/// than that code makes cannot go on in it.
fn function_that_fits<'a>(loader: &'a Loader<'_>, number: u32, does: &str) -> Result<&'a LoadedFunction, Refusal> {
    let functions = &loader.js().code.functions;
    let function = functions
        .get(number as usize)
        .ok_or_else(|| Refusal::damaged("a function is out of bounds"))?;
    match &function.misfit {
        None => Ok(function),
        Some(misfit) => Err(Refusal::new(format!(
            "{misfit}, for {}, which {does}",
            name_of_function(function.shared)
        ))),
    }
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

/// Compiles the top-level code of a source. A script that a page has loaded twice has one code, which is all that the
/// environments of its functions know of where they are from.
fn recompile_once(
    loader: &mut Loader<'_>,
    source: &SourceCode,
    text: &Utf16String,
    context: SourceContext,
    initial_line_number: u32,
) -> Result<RecompiledSource, String> {
    if !matches!(context, SourceContext::Script | SourceContext::Module) {
        return recompile_source(text, context, initial_line_number);
    }
    let url = Utf16View::of_string(source.filename()).to_utf8();
    let url_without_fragment = url.split_once('#').map_or(url.as_str(), |(url, _)| url);
    let key = (
        Utf16String::from_utf8(url_without_fragment),
        text.clone(),
        context == SourceContext::Module,
        initial_line_number,
    );
    if let Some(recompiled) = loader.js().code.recompiled.get(&key) {
        return Ok(recompiled.clone());
    }
    let recompiled = recompile_source(text, context, initial_line_number)?;
    loader.js_mut().code.recompiled.insert(key, recompiled.clone());
    Ok(recompiled)
}

/// Reads a source and compiles its top-level code. `module_filename` is what a Module Record of it is known by.
fn read_source<'a>(
    loader: &mut Loader<'a>,
    wire: &Wire,
    module_filename: Option<&Utf16String>,
) -> Result<LoadedSource<'a>, Refusal> {
    let vm = loader.vm();
    let context = SourceContext::read(loader, &wire.fields()?[0].wire)?;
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
    let recompiled = recompile_once(loader, &source, &text, context, initial_line_number)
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
        context,
        scopes: None,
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

fn script_or_module_in(cell: Gc<CellHeader>) -> Result<ScriptOrModule, Refusal> {
    check_class_of(cell)?;
    match (cell.downcast::<Script>(), cell.downcast::<Module>()) {
        (Some(script), _) => Ok(ScriptOrModule::Script(script)),
        (_, Some(module)) => Ok(ScriptOrModule::Module(module)),
        _ => Err(Refusal::damaged("a [[ScriptOrModule]] is neither")),
    }
}

impl SnapshotField for ScriptOrModule {
    fn wire() -> Wire {
        Wire::optional(Wire::Reference)
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_optional_reference(match self {
            Self::Empty => None,
            Self::Script(script) => Some(script.upcast()),
            Self::Module(module) => Some(module.upcast()),
        });
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader
            .read_optional_reference()?
            .map_or(Ok(Self::Empty), script_or_module_in)
    }
}

fn read_function(loader: &mut Loader<'_>, wire: &Wire) -> Result<LoadedFunction, Refusal> {
    let source = loader.read_index()?;
    let place = read_place(loader, &wire.fields()?[1].wire)?;
    let script_or_module = read_raw_reference(loader)?;
    let row = loader.js().code.source(source)?.row_at(place)?;
    let shared = find_function(loader, source, row)?;
    let script_or_module = script_or_module
        .map(|(kind, index)| loader.cell(kind, index))
        .transpose()?;
    if let Some(cell) = script_or_module {
        shared.script_or_module.set(script_or_module_in(cell)?);
    }
    Ok(LoadedFunction {
        source,
        row,
        shared,
        misfit: None,
    })
}

fn read_template_object(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    let function = loader.read_index()?;
    let template = loader.read_index()? as usize;
    let object = loader.read_gc()?;
    let function = function_that_fits(loader, function, "has a template object")?;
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

/// Why the environments that a function closes over are not those that this build's code around it makes, if they are not.
/// Walks both next to each other, from the inside out. A list of bindings that this build's code has as well gets the
/// layout from there.
fn compare_environments(loader: &mut Loader<'_>, function: &FunctionHead) -> Result<Option<Rc<str>>, Refusal> {
    let code = &loader.js().code;
    let source = code
        .functions
        .get(function.code as usize)
        .map(|function| function.source);
    let source = source.ok_or_else(|| Refusal::damaged("a function is out of bounds"))?;
    let shared = code.function(function.code)?;
    let payload = shared
        .payload()
        .ok_or_else(|| Refusal::damaged("a function has no source"))?;
    let mut expected = payload.enclosing_environment_scope.clone();
    let mut environment = function.environment;
    let mut walked = Vec::new();
    let misfit = loop {
        let (scope, number) = match (&expected, environment) {
            (Some(scope), Some(number)) if number.0 != kinds::GLOBAL_ENVIRONMENT => (scope.clone(), number),
            (Some(_), _) => break Some("this build expects one more environment".into()),
            (None, _) => break what_is_left_over(loader, source, environment)?.map(Rc::from),
        };
        let head = loader.js().code.environment(number)?;
        if let Some(Comparison { expected, misfit }) = &head.compared {
            // NB: The rest of the way was compared for another function already.
            break match core::ptr::eq(*expected, Arc::as_ptr(&scope)) {
                true => misfit.clone(),
                false => Some("this build expects two different environments in place of one".into()),
            };
        }
        let (outer, list) = (head.outer, head.bindings);
        walked.push((number, Arc::as_ptr(&scope)));
        if let Some(misfit) = misfit_of_environment(&loader.js().code, number.0, list, &scope)? {
            break Some(misfit.into());
        }
        if number.0 != kinds::OBJECT_ENVIRONMENT {
            loader.js_mut().code.binding_lists[list as usize].layout = scope.layout().cloned();
        }
        environment = outer;
        expected = scope.parent().cloned();
    };
    for (number, expected) in walked {
        let misfit = misfit.clone();
        loader.js_mut().code.environment_mut(number).compared = Some(Comparison { expected, misfit });
    }
    Ok(misfit)
}

/// Why an environment is not the one that this build has in its place.
fn misfit_of_environment(
    code: &CodeLoader,
    kind: &'static Kind,
    list: u32,
    expected: &EnclosingEnvironmentScope,
) -> Result<Option<String>, Refusal> {
    let (script_id, expected_scope) = expected.scope();
    let is_of_object = kind == kinds::OBJECT_ENVIRONMENT;
    if is_of_object != (expected_scope.kind == ScopeKind::With) {
        return Ok(Some("this build expects an environment of another kind".to_string()));
    }
    if is_of_object {
        return Ok(None);
    }
    let list = code.binding_list(list)?;
    let expected_count = expected.layout().map_or(0, |layout| layout.names.len());
    let is_of_scope = match list.scope {
        Some((source, scope)) => {
            code.source(source)?
                .script
                .as_ref()
                .is_some_and(|script| script.id == script_id)
                && (scope == expected_scope
                    // NB: Nothing says of an environment without bindings whether the function has others.
                    || (expected_count == 0
                        && scope.of == expected_scope.of
                        && scope.is_of_code_of_function()
                        && expected_scope.is_of_code_of_function()))
        }
        // NB: What an eval declares is found by name, and so are the namespaces that a module imports. A module that
        //     declares nothing else has no layout.
        None => {
            let is_of_eval = |(_, flags): &(Utf16FlyString, u8)| flags & BINDING_FLAG_CAN_BE_DELETED != 0;
            expected_count == 0
                && (list.bindings.is_empty()
                    || expected.stops_unresolved_lookups() && list.bindings.iter().all(is_of_eval)
                    || list
                        .bindings
                        .iter()
                        .all(|binding| !is_of_eval(binding) && expected.imports().contains_key(&binding.0)))
        }
    };
    if !is_of_scope {
        return Ok(Some("this build expects an environment of another scope".to_string()));
    }
    let find = |name: &Utf16FlyString| list.bindings.iter().find(|(other, _)| other == name);
    for index in 0..expected_count {
        let layout = expected.layout().expect("an environment with bindings has a layout");
        let name = &layout.names[index];
        let flags = layout.flags[index] & BINDING_FLAGS;
        if find(name).is_none_or(|(_, other_flags)| *other_flags != flags) {
            return Ok(Some(format!(
                "this build expects a binding {} in an environment that has none like it",
                Utf16View::of_fly_string(name).to_utf8()
            )));
        }
    }
    let is_expected = |name| {
        expected.layout().is_some_and(|layout| layout.names.contains(name)) || expected.imports().contains_key(name)
    };
    if list.bindings.len() != expected_count
        && !expected.stops_unresolved_lookups()
        && let Some((extra, _)) = list.bindings.iter().find(|(name, _)| !is_expected(name))
    {
        return Ok(Some(format!(
            "this build expects no binding {} in an environment that has it",
            Utf16View::of_fly_string(extra).to_utf8()
        )));
    }
    Ok(None)
}

/// Why there is more around a function than its source has, if there is. `environment` is what comes after the last one
/// that the source makes.
fn what_is_left_over(
    loader: &Loader<'_>,
    source: u32,
    mut environment: Option<EnvironmentNumber>,
) -> Result<Option<String>, Refusal> {
    let source = loader.js().code.source(source)?;
    // NB: An event handler that is an attribute runs in the environments of the element, its form and the document.
    if source.context == SourceContext::DynamicFunction {
        while let Some((kind, index)) = environment.filter(|(kind, _)| *kind == kinds::OBJECT_ENVIRONMENT) {
            environment = loader.js().code.environment((kind, index))?.outer;
        }
    }
    Ok(match environment {
        None => None,
        Some((kind, _)) if kind == kinds::GLOBAL_ENVIRONMENT => None,
        // NB: An eval makes an environment of its own, which its code finds everything further out through by name.
        Some(number) if source.is_of_eval() => {
            let list = loader.js().code.environment(number)?.bindings;
            let is_made_by_eval =
                number.0 == kinds::DECLARATIVE_ENVIRONMENT && loader.js().code.binding_list(list)?.scope.is_none();
            (!is_made_by_eval).then(|| "this build expects the environment of an eval".to_string())
        }
        Some(_) => Some("this build expects fewer environments".to_string()),
    })
}

/// Shared data for a function that closes over other environments than this build's code around it makes, as the build that
/// wrote the file decided otherwise about which variables get into them. If these are environments that the source has
/// around the function, with everything that it needs, the function is compiled for what they have. If not, the file is
/// refused: a variable that is missing would be found as another one of the same name.
fn compile_in_loaded_environments(
    loader: &mut Loader<'_>,
    head: &FunctionHead,
    misfit: Rc<str>,
) -> Result<Gc<SharedFunctionInstanceData>, Refusal> {
    let vm = loader.vm();
    let &LoadedFunction {
        source: source_number,
        row,
        shared,
        ..
    } = &loader.js().code.functions[head.code as usize];
    let payload = shared
        .payload()
        .expect("the environments of the function were compared");
    let refuse = |why: String| Refusal::new(format!("{misfit}, and {why}, for {}", name_of_function(shared)));
    let scopes = scopes_of_source(loader, source_number)?;

    let is_of_same_code = |code: &CodeLoader, source: u32| {
        let script = code.source(source).ok().and_then(|source| source.script.as_ref());
        script.is_some_and(|script| script.id == payload.script.id)
    };

    // The environments that the source makes, from the inside out, and what is around them.
    let mut around = Vec::new();
    let mut statements = scopes.with_statements_around(row);
    let mut next = head.environment;
    while let Some(number) = next.filter(|(kind, _)| *kind != kinds::GLOBAL_ENVIRONMENT) {
        let environment = loader.js().code.environment(number)?;
        if number.0 == kinds::OBJECT_ENVIRONMENT {
            if statements == 0 {
                break;
            }
            statements -= 1;
        } else {
            let list = loader.js().code.binding_list(environment.bindings)?;
            match list.scope {
                Some((source, _)) if !is_of_same_code(&loader.js().code, source) => break,
                None if loader.js().code.source(source_number)?.is_of_eval() => break,
                None if !list.bindings.is_empty() => {
                    return Err(refuse("an environment does not say what it is of".to_string()));
                }
                _ => {}
            }
        }
        around.push(number);
        next = environment.outer;
    }
    if let Some(why) = what_is_left_over(loader, source_number, next)? {
        return Err(refuse(why));
    }

    let code = &loader.js().code;
    let mut names = Vec::new();
    for &number in &around {
        if number.0 == kinds::OBJECT_ENVIRONMENT {
            names.push(None);
            continue;
        }
        let list = code.binding_list(code.environment(number)?.bindings)?;
        let declared = list
            .bindings
            .iter()
            .filter(|(_, flags)| flags & BINDING_FLAG_CAN_BE_DELETED == 0);
        names.push(match list.scope {
            Some((_, scope)) => Some(
                scopes
                    .check_environment(scope, declared.map(|(name, _)| name))
                    .map(Some)
                    .map_err(refuse)?,
            ),
            None => Some(None),
        });
    }
    let surroundings: Vec<_> = names
        .iter()
        .map(|names| match names {
            None => Surrounding::With,
            Some(None) => Surrounding::Empty,
            Some(Some(names)) => Surrounding::Bindings(names),
        })
        .collect();
    scopes.check_function(row, &surroundings).map_err(refuse)?;

    // The function is compiled for these, laid out as their cells will be.
    let imports = {
        let mut outermost = payload.enclosing_environment_scope.as_ref();
        while let Some(parent) = outermost.and_then(|scope| scope.parent()) {
            outermost = Some(parent);
        }
        outermost.map(|scope| scope.imports().clone()).unwrap_or_default()
    };
    let mut enclosing: Option<Arc<EnclosingEnvironmentScope>> = None;
    for &number in around.iter().rev() {
        let environment = loader.js().code.environment(number)?;
        if let Some(scope) = &environment.as_scope {
            enclosing = Some(scope.clone());
            continue;
        }
        let list = environment.bindings;
        let is_of_object = number.0 == kinds::OBJECT_ENVIRONMENT;
        let layout = match is_of_object {
            true => None,
            false => layout_of_list(&mut loader.js_mut().code, list)?,
        };
        let scope = match is_of_object {
            true => None,
            false => loader.js().code.binding_list(list)?.scope.map(|(_, scope)| scope),
        };
        let stops_unresolved_lookups =
            is_of_object || scope.is_some_and(|scope| scopes.can_get_bindings_from_eval(scope));
        let is_of_module = number.0 == kinds::MODULE_ENVIRONMENT;
        let imports = if is_of_module {
            imports.clone()
        } else {
            Default::default()
        };
        let scope = EnclosingEnvironmentScope::for_loaded_environment(
            layout,
            (payload.script.id, scope.unwrap_or_default()),
            imports,
            stops_unresolved_lookups,
            enclosing,
        );
        loader.js_mut().code.environment_mut(number).as_scope = Some(scope.clone());
        enclosing = Some(scope);
    }
    let key = (head.code, enclosing.as_ref().map_or(core::ptr::null(), Arc::as_ptr));
    if let Some(&known) = loader.js().code.misfits.get(&key) {
        return Ok(known);
    }
    let own = shared.in_other_environments(vm, enclosing);
    let code = &mut loader.js_mut().code;
    if let Some(private_scope) = code.private_scopes.get(&shared).cloned() {
        code.private_scopes.insert(own, private_scope);
    }
    code.misfits.insert(key, own);
    code.functions[head.code as usize].misfit = Some(misfit);
    Ok(own)
}

/// The scopes of a source, and what each of them declares.
fn scopes_of_source(loader: &mut Loader<'_>, number: u32) -> Result<Rc<SourceScopes>, Refusal> {
    let source = loader.js().code.source(number)?;
    if let Some(scopes) = &source.scopes {
        return Ok(scopes.clone());
    }
    let first_line = source
        .script
        .as_ref()
        .map_or(1, |script| script.positions.initial_line_number());
    let scopes = scopes_of_recompiled_source(&source.source.code(), source.context, first_line);
    let scopes = Rc::new(scopes.map_err(|error| Refusal::new(format!("a source parses differently: {error}")))?);
    loader.js_mut().code.sources[number as usize].scopes = Some(scopes.clone());
    Ok(scopes)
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
            let list = head.bindings;
            let layout = layout_of_list(&mut loader.js_mut().code, list)?;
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

/// How the environments with a list of bindings are laid out: as this build's code expects them, or as the file has them,
/// if no function that fits this build's code closes over one.
fn layout_of_list(code: &mut CodeLoader<'_>, number: u32) -> Result<Option<Arc<EnvironmentLayout>>, Refusal> {
    let list = code.binding_list(number)?;
    if let Some(layout) = &list.layout {
        return Ok(Some(layout.clone()));
    }
    // NB: Bindings that can go away again are not part of a layout. The environment gets them one by one.
    let mut bindings = list
        .bindings
        .iter()
        .filter(|(_, flags)| flags & BINDING_FLAG_CAN_BE_DELETED == 0)
        .peekable();
    if bindings.peek().is_none() && !list.is_catch_environment {
        return Ok(None);
    }
    let (script_id, scope) = match list.scope {
        Some((source, scope)) => (
            code.source(source)?.script.as_ref().map_or(0, |script| script.id),
            scope,
        ),
        None => (0, SourceScope::default()),
    };
    let mut layout = EnvironmentLayout::new(script_id, scope);
    layout.is_catch_environment = list.is_catch_environment;
    for (name, flags) in bindings {
        layout.add_binding(name.clone(), *flags);
    }
    let layout = Arc::new(layout);
    code.binding_lists[number as usize].layout = Some(layout.clone());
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

/// `function` is the one that the environment is of, for a function environment.
fn write_bindings(
    writer: &mut Writer<'_>,
    kind: &'static Kind,
    environment: &DeclarativeEnvironment,
    function: Option<Gc<SharedFunctionInstanceData>>,
) {
    let bindings = environment.describe_bindings(writer.defer_gc());
    let number = number_of_bindings(writer, environment, &bindings, function);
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
    head: || {
        Wire::Record(vec![
            Field::new("[[OuterEnv]]", Wire::optional(Wire::Reference)),
            Field::new("list of bindings", Wire::Unsigned),
        ])
    },
    retired: &[],
    parts: &[Part {
        answers: &[],
        count: 3,
        fields: |fields| {
            fields.push(Field::new(VALUES.0, VALUES.1()));
            crate::runtime::declarative_environment::fields_of_rare_state(fields);
        },
        write: |cell, writer| {
            let cell = header(cell);
            let environment: Gc<DeclarativeEnvironment> = cell.downcast().expect("the kind is one of environments");
            write_bindings(writer, kinds::DECLARATIVE_ENVIRONMENT, &environment, None);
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
    head: DECLARATIVE_ENVIRONMENT.head,
    retired: &[],
    parts: &[Part {
        answers: &[],
        count: 7,
        fields: |fields| {
            (DECLARATIVE_ENVIRONMENT.parts[0].fields)(fields);
            crate::runtime::function_environment::fields_of_function_state(fields);
        },
        write: |cell, writer| {
            let cell = header(cell);
            let environment: Gc<FunctionEnvironment> = cell.downcast().expect("the kind is one of environments");
            let function = as_ecmascript_function_object(environment.function_object());
            let function = function.map(|function| function.shared_data());
            write_bindings(writer, kinds::FUNCTION_ENVIRONMENT, &environment, function);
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
            write_bindings(writer, kinds::MODULE_ENVIRONMENT, &environment, None);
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
    head: || {
        Wire::Record(vec![
            Field::new("source", Wire::Unsigned),
            Field::new("filename", Wire::Text),
        ])
    },
    retired: &[],
    parts: &[Part {
        answers: &[],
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
            refuse_imports_of_other_modules_by_now(writer, module.host_defined(), module.loaded_modules());
            writer.enter_field("[[HostDefined]]");
            writer.write_optional_reference(cell_kept_for_embedder(module.host_defined()));
        },
        read_field: |cell, index, loader, wire| {
            let cell = header(cell);
            let module: Gc<SourceTextModule> = cell.downcast().expect("the kind is that of modules");
            if index == 1 {
                if let Some(host_defined) = loader.read_host_defined(|kinds| kinds.module)? {
                    module.set_loaded_host_defined(host_defined);
                }
                return Ok(());
            }
            let state = EvaluatedModule::read(loader, wire)?;
            module.set_evaluated_state(loader.vm(), loader.defer_gc(), state);
            // NB: Finding an import goes on through the modules that export it from others.
            Refusal::damaged_unless(
                module.has_loaded_every_requested_module(),
                "a module that did not load all that it imports",
            )
        },
        set_initial: |_, _, _| {},
    }],
    make: kinds::with_code,
    after_load: |cell, loader| {
        let cell = header(cell);
        let module: Gc<SourceTextModule> = cell.downcast().expect("the kind is that of modules");
        check_loaded_modules(loader, module.host_defined(), module.loaded_modules())?;
        module.find_imports_again(loader.vm(), loader.defer_gc())
    },
};

/// The environment of a `with` statement.
pub const OBJECT_ENVIRONMENT: Kind = Kind {
    head: || Wire::Record(vec![Field::new("[[OuterEnv]]", Wire::optional(Wire::Reference))]),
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
    head: no_head,
    retired: &[],
    parts: &[Part {
        answers: &[],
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
    head: || {
        Wire::Record(vec![
            Field::new("function", Wire::Unsigned),
            Field::new("[[Environment]]", Wire::optional(Wire::Reference)),
            Field::new("flags", FlagsOf::<FunctionFlags>::wire()),
        ])
    },
    retired: &[],
    parts: &[Part {
        answers: &[],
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
            if function.environment().is_none() {
                writer.refuse("a function without an [[Environment]]");
            }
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
                    let flags = function.flags_to_load().0;
                    if FunctionFlags::BITS
                        .iter()
                        .fold(flags, |rest, flag| rest & !flag.mask as u8)
                        != 0
                    {
                        writer.refuse("a function has a flag that no file has a name for");
                    }
                    FlagsOf::<FunctionFlags>::new(flags).write(writer);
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
    head: || Wire::Record(vec![Field::new("source", Wire::Unsigned)]),
    retired: &[],
    parts: &[Part {
        answers: &[],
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
            refuse_imports_of_other_modules_by_now(writer, script.host_defined(), script.loaded_modules());
            writer.enter_field("[[HostDefined]]");
            writer.write_optional_reference(cell_kept_for_embedder(script.host_defined()));
        },
        read_field: |cell, index, loader, wire| {
            let cell = header(cell);
            let script: Gc<Script> = cell.downcast().expect("the kind is that of scripts");
            if index == 0 {
                script.loaded_modules().replace(SavedModules::read(loader, wire)?.0);
            } else if let Some(host_defined) = loader.read_host_defined(|kinds| kinds.script)? {
                script.set_loaded_host_defined(host_defined);
            }
            Ok(())
        },
        set_initial: |_, _, _| {},
    }],
    make: kinds::with_code,
    after_load: |cell, loader| {
        let cell = header(cell);
        let script: Gc<Script> = cell.downcast().expect("the kind is that of scripts");
        check_loaded_modules(loader, script.host_defined(), script.loaded_modules())
    },
};

/// Importing a module again asserts that the host loads the one of the first import.
fn every_import_gives_its_module_again(
    vm: &Vm,
    host_defined: Option<NonNull<c_void>>,
    loaded_modules: &GcRefCell<LoadedModules>,
) -> bool {
    let loaded_modules = loaded_modules.borrow();
    embedder().is_none_or(|embedder| {
        loaded_modules
            .iter()
            .all(|(request, module)| (embedder.loads_module_again)(vm, host_defined, request, *module))
    })
}

fn check_loaded_modules(
    loader: &Loader<'_>,
    host_defined: Option<NonNull<c_void>>,
    loaded_modules: &GcRefCell<LoadedModules>,
) -> Result<(), Refusal> {
    Refusal::damaged_unless(
        every_import_gives_its_module_again(loader.vm(), host_defined, loaded_modules),
        "a script imported another module than the module map has",
    )
}

/// An import map that the page got after an import can change what the specifier leads to.
fn refuse_imports_of_other_modules_by_now(
    writer: &mut Writer<'_>,
    host_defined: Option<NonNull<c_void>>,
    loaded_modules: &GcRefCell<LoadedModules>,
) {
    if !every_import_gives_its_module_again(writer.vm(), host_defined, loaded_modules) {
        writer.refuse("an import that would give another module by now");
    }
}

/// The cell in the [[HostDefined]] of a cell of the language.
pub fn cell_kept_for_embedder(cell: Option<core::ptr::NonNull<core::ffi::c_void>>) -> Option<Gc<CellHeader>> {
    // SAFETY: What a [[HostDefined]] holds is a live cell.
    cell.map(|cell| unsafe { Gc::from_non_null(cell.cast()) })
}

fn make_scripts(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    let sources = read_heads(loader, kinds::SCRIPT, |loader, _| loader.read_index())?;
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
