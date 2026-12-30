/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The scopes of a source and what each of them declares, which a parse records only if it is asked to (see
//! `Parser::record_scopes()`): for telling whether environments that another build made fit the source.

use super::base::Parser;
use super::base::Scope;
use super::base::decl;
use super::base::scope_flag;
use super::columns::NONE;
use super::unit::Unit;
use ak::ZoneVec;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
#[repr(u8)]
pub enum ScopeKind {
    #[default]
    Program,
    /// The parameters of a function, without what its body declares if that is kept apart.
    Parameters,
    /// What the body of a function declares, without the parameters.
    Body,
    /// Only of environments: the parameters and the body of a function, which share one unless something can tell.
    Function,
    /// Only of environments: the name that a function expression has for itself.
    OwnName,
    Class,
    /// A block, the head of a loop, a catch clause, a switch or the like.
    Block,
    With,
}

/// A scope by its place in the source, which stays the same whatever build looks at the source.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub struct SourceScope {
    pub kind: ScopeKind,
    /// The row of the function, or where the scope starts if it is one inside a function or the top level.
    pub of: u32,
}

#[derive(Clone, Copy, Default)]
pub struct RecordedScope {
    pub scope: SourceScope,
    /// The scope around it, or 0. Scopes go by the order in which they open, from 1.
    pub parent: u32,
    /// Whether it is the outermost scope of a function expression, and declares nothing else of the function's name.
    pub sees_own_name: bool,
    pub names_start: u32,
    pub names_end: u32,
}

pub struct ScopeRecorder<'z> {
    pub scopes: ZoneVec<'z, RecordedScope>,
    /// What the scopes declare, as names of the source.
    pub names: ZoneVec<'z, u32>,
    /// The scope around each function, by row.
    pub scope_around_function: ZoneVec<'z, u32>,
}

impl<U: Unit> Parser<'_, '_, U> {
    /// Has the parse of the program leave a `ScopeRecorder` behind.
    pub fn record_scopes(&mut self) {
        self.scope_recorder = Some(ScopeRecorder {
            scopes: ZoneVec::new_in(self.zone),
            names: ZoneVec::new_in(self.zone),
            scope_around_function: ZoneVec::new_in(self.zone),
        });
    }

    /// Records `scope`, all of whose declarations are known.
    pub(crate) fn record_scope(&mut self, scope: Scope, parent: u32) {
        let row = self.function_rows[scope.func as usize];
        let (kind, of) = if scope.flags & scope_flag::TOP != 0 {
            (ScopeKind::Program, 0)
        } else if scope.flags & scope_flag::BODY_OF_PARAMETERS != 0 {
            (ScopeKind::Body, row)
        } else if scope.flags & (scope_flag::FUNCTION | scope_flag::STATIC_BLOCK | scope_flag::CLASS_FIELD) != 0 {
            (ScopeKind::Parameters, row)
        } else if scope.flags & scope_flag::CLASS != 0 {
            (ScopeKind::Class, self.class_start)
        } else if scope.flags & scope_flag::WITH != 0 {
            (ScopeKind::With, scope.start)
        } else {
            (ScopeKind::Block, scope.start)
        };
        let recorder = self.scope_recorder.as_mut().expect("something asked for the scopes");
        let names_start = recorder.names.len() as u32;
        let mut sees_own_name = false;
        let mut d = scope.decl_head;
        while d != NONE {
            let declaration = self.decls[d as usize];
            if declaration.flags & !decl::FUNCTION_NAME == 0 {
                sees_own_name = true;
            } else if !scope.is_passed_through_by(declaration.flags) {
                recorder.names.push(declaration.name);
            }
            d = declaration.next_in_scope;
        }
        // NB: An arrow function gets its row when the scope that turns out to be that of its parameters is open already.
        if kind == ScopeKind::Parameters
            && let Some(around) = recorder.scope_around_function.get_mut(row as usize)
            && *around == scope.id
        {
            *around = parent;
        }
        if recorder.scopes.len() <= scope.id as usize {
            recorder.scopes.resize(scope.id as usize + 1, RecordedScope::default());
        }
        recorder.scopes[scope.id as usize] = RecordedScope {
            scope: SourceScope { kind, of },
            parent: if parent == NONE { 0 } else { parent },
            sees_own_name,
            names_start,
            names_end: recorder.names.len() as u32,
        };
    }
}
