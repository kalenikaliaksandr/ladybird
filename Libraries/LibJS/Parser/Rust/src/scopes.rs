/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The scopes of a source, as environments say which one they are of: one of another scope can have the same names.

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
#[repr(u8)]
pub enum ScopeKind {
    #[default]
    Program,
    /// The parameters of a function, without what its body declares if that is kept apart.
    Parameters,
    /// What the body of a function declares, without the parameters.
    Body,
    /// The parameters and the body of a function, which share an environment unless something can tell.
    Function,
    /// The name that a function expression has for itself.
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

impl SourceScope {
    pub fn is_of_code_of_function(&self) -> bool {
        matches!(self.kind, ScopeKind::Parameters | ScopeKind::Body | ScopeKind::Function)
    }
}
