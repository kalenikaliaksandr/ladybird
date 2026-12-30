/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Whether environments that are there already, because a file had them, are what the source has around a function.
//!
//! The build that wrote the file decided which variables get into environments, and in which. This build compiles the
//! function from what is in them, by name. So each environment says which scope of the source it is of, and what the
//! function needs has to be in the environment of the scope that declares it. Without that, a variable that is missing
//! would be found as another one of the same name further out, or as a global.

use super::ParseError;
use super::ParseOptions;
use super::ScriptData;
use super::with_parsed_tree;
use crate::ast::Name;
use crate::ast::ProgramType;
use crate::fast_hash::HashMap;
use ak::Utf16FlyString;
use libjs_parser::columns::NONE;
use libjs_parser::columns::function_flag;
use libjs_parser::scopes::RecordedScope;
use libjs_parser::scopes::ScopeKind;
use libjs_parser::scopes::SourceScope;
use libjs_parser::token::N_ARGUMENTS;
use libjs_parser::token::N_DOT_NEW_TARGET;
use libjs_parser::token::N_DOT_SUPER;
use libjs_parser::token::N_DOT_THIS;
use std::sync::Arc;

/// All scopes of a source, by the order in which they open.
pub struct SourceScopes {
    script: Arc<ScriptData>,
    scopes: Vec<RecordedScope>,
    /// What each scope declares, sorted.
    names: Vec<u32>,
    scope_around_function: Vec<u32>,
    by_place: HashMap<(u8, u32), u32>,
    by_text: HashMap<Utf16FlyString, u32>,
}

/// The names in an environment, which its scope declares.
pub struct NamesOfEnvironment {
    of: SourceScope,
    /// Sorted.
    names: Vec<u32>,
}

/// One of the environments around a function.
#[derive(Clone, Copy)]
pub enum Surrounding<'a> {
    Bindings(&'a NamesOfEnvironment),
    With,
    /// An environment that has no bindings and no `this`.
    Empty,
}

/// Why environments do not fit the source.
pub type Misfit = String;

impl NamesOfEnvironment {
    fn has(&self, name: u32) -> bool {
        self.names.binary_search(&name).is_ok()
    }

    fn is_of_function(&self, row: u32) -> bool {
        self.of.of == row && self.of.is_of_code_of_function()
    }
}

pub trait CodeOfFunction {
    fn is_of_code_of_function(&self) -> bool;
}

impl CodeOfFunction for SourceScope {
    fn is_of_code_of_function(&self) -> bool {
        matches!(self.kind, ScopeKind::Parameters | ScopeKind::Body | ScopeKind::Function)
    }
}

impl SourceScopes {
    pub fn parse(source: &ak::Utf16String, mut options: ParseOptions) -> Result<Self, Vec<ParseError>> {
        options.records_scopes = true;
        with_parsed_tree(source, &options, |tree, _| {
            let recorded = tree.recorded_scopes.expect("the parse was asked for the scopes");
            Self::new(
                tree.script.clone(),
                recorded.scopes.to_vec(),
                recorded.names.to_vec(),
                recorded.scope_around_function.to_vec(),
            )
        })
    }

    fn new(
        script: Arc<ScriptData>,
        scopes: Vec<RecordedScope>,
        mut names: Vec<u32>,
        scope_around_function: Vec<u32>,
    ) -> Self {
        let mut by_place = HashMap::default();
        for (id, scope) in scopes.iter().enumerate() {
            names[scope.names_start as usize..scope.names_end as usize].sort_unstable();
            by_place.insert((scope.scope.kind as u8, scope.scope.of), id as u32);
        }
        let mut declared = names.clone();
        declared.extend([N_ARGUMENTS, script.default_export_name.0]);
        // NB: The name that a function expression has for itself does not count as declared.
        declared.extend(script.index.name.iter().filter(|&&name| name != NONE));
        declared.sort_unstable();
        declared.dedup();
        let by_text = declared
            .into_iter()
            .map(|name| (script.names.text(Name(name)).to_utf16_fly_string(), name))
            .collect();
        Self {
            script,
            scopes,
            names,
            scope_around_function,
            by_place,
            by_text,
        }
    }

    /// The row of the function around the one at `row`, or NONE.
    fn function_around(&self, row: u32) -> u32 {
        self.find_outwards(self.scope_around_function[row as usize], |recorded| {
            recorded.scope.kind == ScopeKind::Parameters
        })
        .map_or(NONE, |scope| self.scopes[scope as usize].scope.of)
    }

    /// How many `with` statements are around the function at `row`.
    pub fn with_statements_around(&self, row: u32) -> usize {
        let mut count = 0;
        self.find_outwards(self.scope_around_function[row as usize], |recorded| {
            count += usize::from(recorded.scope.kind == ScopeKind::With);
            false
        });
        count
    }

    /// The names of an environment that is of the scope `of`, unless it has one that this scope does not declare.
    pub fn check_environment<'a>(
        &self,
        of: SourceScope,
        names: impl Iterator<Item = &'a Utf16FlyString>,
    ) -> Result<NamesOfEnvironment, Misfit> {
        let recorded = |kind| {
            self.by_place
                .get(&(kind as u8, of.of))
                .map(|&id| &self.scopes[id as usize])
        };
        let scopes = match of.kind {
            // NB: The code of a module with a top-level await runs as a function, but declares in the module environment.
            ScopeKind::Function => [recorded(ScopeKind::Parameters), recorded(ScopeKind::Body)],
            ScopeKind::Body if self.has_simple_parameters(of.of) => {
                [recorded(ScopeKind::Body), recorded(ScopeKind::Parameters)]
            }
            ScopeKind::OwnName => [None, None],
            kind => [recorded(kind), None],
        };
        let implicit = match of.kind {
            ScopeKind::Parameters | ScopeKind::Function if self.has_arguments_object(of.of) => N_ARGUMENTS,
            ScopeKind::Program => self.script.default_export_name.0,
            ScopeKind::OwnName => self.own_name(of.of),
            _ => NONE,
        };
        let mut ids = Vec::new();
        for text in names {
            let name = self.by_text.get(text).copied();
            let is_declared = name.is_some_and(|name| {
                name == implicit || scopes.iter().flatten().any(|scope| self.declares(scope, name))
            });
            let Some(name) = name.filter(|_| is_declared) else {
                return Err(format!(
                    "{} is in an environment whose scope does not declare it",
                    text_of(text)
                ));
            };
            ids.push(name);
        }
        ids.sort_unstable();
        Ok(NamesOfEnvironment { of, names: ids })
    }

    /// Whether the function at `row` can run in `environments`, which are those around it from the inside out.
    pub fn check_function(&self, row: u32, environments: &[Surrounding<'_>]) -> Result<(), Misfit> {
        self.check_order(row, environments)?;
        // NB: That a function uses its own name is no capture.
        let flags = self.flags(row);
        if flags & function_flag::NAMED_EXPRESSION != 0 && flags & function_flag::NAME_UNUSED == 0 {
            self.check_own_name(row, environments)?;
        }
        let mut function = row;
        while function != NONE {
            self.check_captures(function, environments)?;
            function = self.function_around(function);
        }
        if flags & function_flag::CONTAINS_EVAL != 0 {
            self.check_for_eval(row, environments)?;
        }
        Ok(())
    }

    /// Whether what a direct eval declares can end up in environments of the scope, so that nothing further out is
    /// known to be what a name means.
    pub fn can_get_bindings_from_eval(&self, of: SourceScope) -> bool {
        of.is_of_code_of_function()
            && self.flags(of.of) & (function_flag::DIRECT_EVAL | function_flag::STRICT) == function_flag::DIRECT_EVAL
    }

    /// The environments have to be those of scopes around the function, in their order.
    fn check_order(&self, row: u32, environments: &[Surrounding<'_>]) -> Result<(), Misfit> {
        let mut scope = self.scope_around_function[row as usize];
        for (depth, environment) in environments.iter().enumerate() {
            let environment = match environment {
                Surrounding::Empty => continue,
                Surrounding::With => {
                    scope = self
                        .find_outwards(scope, |recorded| recorded.scope.kind == ScopeKind::With)
                        .ok_or("no with statement is where an environment says")?;
                    scope = self.scopes[scope as usize].parent;
                    continue;
                }
                Surrounding::Bindings(environment) => environment,
            };
            let of = environment.of;
            if depth == 0 && of.kind == ScopeKind::OwnName && of.of == row {
                continue;
            }
            scope = self
                .find_outwards(scope, |recorded| {
                    self.goes_into(recorded.scope, of) || is_function_of_own_name(recorded, of)
                })
                .ok_or_else(|| format!("no {:?} around the function is where an environment says", of.kind))?;
            let recorded = &self.scopes[scope as usize];
            if of.kind == ScopeKind::Function && recorded.scope.kind == ScopeKind::Parameters {
                self.check_seen_from_parameters(recorded, environment)?;
            }
            if of.kind == ScopeKind::Program {
                scope = 0;
            }
            for inner in environments[..depth].iter().rev() {
                let Surrounding::Bindings(inner) = inner else {
                    continue;
                };
                if inner.of.of != of.of || !(inner.of.is_of_code_of_function() || inner.of.kind == ScopeKind::OwnName) {
                    break;
                }
                if order_in_function(inner.of.kind) > order_in_function(of.kind) {
                    return Err("the environments of a function are in another order".to_string());
                }
                // NB: Two environments can be of the same scope, but each binding is in one of them.
                if self.share_a_scope(inner.of, of)
                    && let Some(&name) = environment.names.iter().find(|&&name| inner.has(name))
                {
                    return Err(format!("two environments have the same {}", self.text(name)));
                }
            }
        }
        Ok(())
    }

    /// Functions in the parameters do not see what the body declares, so that has to be in another environment.
    fn check_seen_from_parameters(
        &self,
        parameters: &RecordedScope,
        environment: &NamesOfEnvironment,
    ) -> Result<(), Misfit> {
        if self.has_simple_parameters(parameters.scope.of) {
            return Ok(());
        }
        let is_seen = |name| name == N_ARGUMENTS || self.declares(parameters, name);
        match environment.names.iter().find(|&&name| !is_seen(name)) {
            Some(&name) => Err(format!(
                "{} of the body of a function is where its parameters see it",
                self.text(name)
            )),
            None => Ok(()),
        }
    }

    /// What the function at `row` captures, or a function in it, has to be there.
    fn check_captures(&self, row: u32, environments: &[Surrounding<'_>]) -> Result<(), Misfit> {
        let index = &self.script.index;
        let start = index.capture_start[row as usize] as usize;
        for capture in &index.capture_names[start..start + index.capture_count[row as usize] as usize] {
            let name = capture & !libjs_parser::base::USE_IN_WITH;
            if matches!(name, N_DOT_THIS | N_DOT_NEW_TARGET | N_DOT_SUPER) {
                self.check_this(self.scope_around_function[row as usize], environments)?;
                continue;
            }
            if self.flags(row) & function_flag::NAMED_EXPRESSION != 0 && name == self.own_name(row) {
                self.check_own_name(row, environments)?;
                continue;
            }
            let declaring = self.find_outwards(self.scope_around_function[row as usize], |recorded| {
                self.declares(recorded, name)
                    || self.sees_own_name(recorded, name)
                    || (name == N_ARGUMENTS && self.has_implicit_arguments(recorded))
            });
            if let Some(declaring) = declaring {
                self.check_name(&self.scopes[declaring as usize], name, environments)?;
            }
        }
        Ok(())
    }

    /// A direct eval in the function at `row` can ask for everything that is declared around it.
    fn check_for_eval(&self, row: u32, environments: &[Surrounding<'_>]) -> Result<(), Misfit> {
        let flags = self.flags(row);
        // NB: The closest function that is no arrow function hides the `this` and `arguments` of those further out.
        let asks_for_this = flags & function_flag::ARROW != 0
            && flags & (function_flag::DIRECT_EVAL | function_flag::ARGUMENTS_ACCESS) != 0;
        let around = self.scope_around_function[row as usize];
        if asks_for_this
            && let Some(function) = self.check_this(around, environments)?
            && self.has_arguments_object(function)
        {
            Self::check_arguments(function, environments)?;
        }
        let mut with_statements = 0;
        let mut scope = around;
        while scope != 0 {
            let recorded = &self.scopes[scope as usize];
            with_statements += usize::from(recorded.scope.kind == ScopeKind::With);
            for &name in self.names_of(recorded) {
                self.check_name(recorded, name, environments)?;
            }
            if recorded.sees_own_name {
                self.check_own_name(recorded.scope.of, environments)?;
            }
            scope = recorded.parent;
        }
        let environments_of_with = environments
            .iter()
            .filter(|environment| matches!(environment, Surrounding::With));
        if with_statements != environments_of_with.count() {
            return Err("an eval could ask for the object of a with statement, which no environment has".to_string());
        }
        Ok(())
    }

    fn check_name(&self, declaring: &RecordedScope, name: u32, environments: &[Surrounding<'_>]) -> Result<(), Misfit> {
        if !self.declares(declaring, name) {
            return if name == N_ARGUMENTS && self.has_implicit_arguments(declaring) {
                Self::check_arguments(declaring.scope.of, environments)
            } else {
                self.check_own_name(declaring.scope.of, environments)
            };
        }
        if declaring.scope.kind == ScopeKind::Program && self.script.program_type != ProgramType::Module {
            // NB: The global environment is looked up by name, and is checked by itself.
            return Ok(());
        }
        let is_there = bindings(environments)
            .any(|environment| self.goes_into(declaring.scope, environment.of) && environment.has(name));
        if is_there {
            return Ok(());
        }
        Err(format!(
            "no environment has the {} that the function uses",
            self.text(name)
        ))
    }

    fn check_arguments(function: u32, environments: &[Surrounding<'_>]) -> Result<(), Misfit> {
        if bindings(environments)
            .any(|environment| environment.is_of_function(function) && environment.has(N_ARGUMENTS))
        {
            return Ok(());
        }
        Err("no environment has the arguments object that the function uses".to_string())
    }

    fn check_own_name(&self, row: u32, environments: &[Surrounding<'_>]) -> Result<(), Misfit> {
        let name = self.own_name(row);
        let is_there = bindings(environments).any(|environment| {
            environment.of
                == SourceScope {
                    kind: ScopeKind::OwnName,
                    of: row,
                }
                && environment.has(name)
        });
        if is_there {
            return Ok(());
        }
        Err(format!(
            "no environment has {}, the own name of a function",
            self.text(name)
        ))
    }

    /// The function whose `this` code in `scope` sees, which has to have an environment for it.
    fn check_this(&self, scope: u32, environments: &[Surrounding<'_>]) -> Result<Option<u32>, Misfit> {
        let function = self.find_outwards(scope, |recorded| {
            recorded.scope.kind == ScopeKind::Parameters && self.flags(recorded.scope.of) & function_flag::ARROW == 0
        });
        let Some(function) = function.map(|scope| self.scopes[scope as usize].scope.of) else {
            return Ok(None);
        };
        if bindings(environments).any(|environment| environment.is_of_function(function)) {
            return Ok(Some(function));
        }
        Err("no environment has the this value that the function uses".to_string())
    }

    fn find_outwards(&self, mut scope: u32, mut is_it: impl FnMut(&RecordedScope) -> bool) -> Option<u32> {
        while scope != 0 {
            let recorded = &self.scopes[scope as usize];
            if is_it(recorded) {
                return Some(scope);
            }
            scope = recorded.parent;
        }
        None
    }

    /// Whether environments of `of` have what `scope` declares.
    fn goes_into(&self, scope: SourceScope, of: SourceScope) -> bool {
        match of.kind {
            ScopeKind::Function if of.of == NONE => scope.kind == ScopeKind::Program,
            ScopeKind::Function => scope.is_of_code_of_function() && scope.of == of.of,
            // NB: Parameters that are just names are in one scope with the body.
            ScopeKind::Body => {
                scope == of
                    || (scope.kind == ScopeKind::Parameters && scope.of == of.of && self.has_simple_parameters(of.of))
            }
            _ => scope == of,
        }
    }

    fn share_a_scope(&self, a: SourceScope, b: SourceScope) -> bool {
        self.goes_into(a, b)
            || self.goes_into(b, a)
            || (a.kind == ScopeKind::Function && b.is_of_code_of_function())
            || (b.kind == ScopeKind::Function && a.is_of_code_of_function())
    }

    fn names_of(&self, scope: &RecordedScope) -> &[u32] {
        &self.names[scope.names_start as usize..scope.names_end as usize]
    }

    fn declares(&self, scope: &RecordedScope, name: u32) -> bool {
        self.names_of(scope).binary_search(&name).is_ok()
    }

    fn sees_own_name(&self, scope: &RecordedScope, name: u32) -> bool {
        scope.sees_own_name && self.own_name(scope.scope.of) == name
    }

    fn flags(&self, row: u32) -> u32 {
        // NB: The code of a module with a top-level await runs as a function without a row.
        self.script
            .index
            .flags
            .get(row as usize)
            .copied()
            .unwrap_or(function_flag::STRICT | function_flag::ARROW)
    }

    fn own_name(&self, row: u32) -> u32 {
        self.script.index.name.get(row as usize).copied().unwrap_or(NONE)
    }

    fn has_simple_parameters(&self, row: u32) -> bool {
        self.flags(row) & function_flag::SIMPLE_PARAMETERS != 0
    }

    fn has_implicit_arguments(&self, scope: &RecordedScope) -> bool {
        scope.scope.kind == ScopeKind::Parameters && self.has_arguments_object(scope.scope.of)
    }

    fn has_arguments_object(&self, row: u32) -> bool {
        self.flags(row) & (function_flag::ARROW | function_flag::FIELD_INITIALIZER) == 0
    }

    fn text(&self, name: u32) -> String {
        self.script.names.text(Name(name)).to_utf8()
    }
}

fn bindings<'a>(environments: &'a [Surrounding<'_>]) -> impl Iterator<Item = &'a NamesOfEnvironment> {
    environments.iter().filter_map(|environment| match environment {
        Surrounding::Bindings(environment) => Some(*environment),
        _ => None,
    })
}

/// The name that a function expression has for itself is bound right outside of the function.
fn is_function_of_own_name(scope: &RecordedScope, of: SourceScope) -> bool {
    of.kind == ScopeKind::OwnName
        && scope.scope
            == SourceScope {
                kind: ScopeKind::Parameters,
                ..of
            }
}

/// The environments that one function can have are in this order, from the inside out.
fn order_in_function(kind: ScopeKind) -> u8 {
    match kind {
        ScopeKind::Body => 0,
        ScopeKind::Parameters | ScopeKind::Function => 1,
        _ => 2,
    }
}

fn text_of(name: &Utf16FlyString) -> String {
    String::from_utf16_lossy(&name.to_utf16())
}
