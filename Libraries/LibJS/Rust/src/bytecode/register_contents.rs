/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the registers of a paused function can hold where it goes on, which its code says.
//!
//! Most registers hold ECMAScript values, but a few instructions leave cells of the engine in one, such as an environment,
//! and later instructions take them for what they are without a look. So a frame that comes from a file is compared with
//! what the code puts where: each register has to hold what some instruction before the pause can have left in it, and an
//! environment has to be the one that the code makes there, inside of the ones that it makes that one in.

use std::collections::{BTreeMap, BTreeSet};

use super::canonical_text::DescribedCode;

macro_rules! contents {
    ($($(#[$attribute:meta])* $content:ident = $name:literal;)*) => {
        /// What an instruction can leave in a register, by the names that files have for it.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Content {
            $($(#[$attribute])* $content,)*
        }

        impl Content {
            pub const ALL: &'static [Self] = &[$(Self::$content),*];

            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$content => $name,)*
                }
            }
        }
    };
}

// NB: If the pair of registers of a loop goes on to hold something else, it needs a name of its own here, so that no build
//     goes on with what another one left in them.
contents! {
    /// An ECMAScript language value, or nothing.
    Value = "value";
    Environment = "environment";
    /// What ResolveBinding found: the environment that has the binding, or null.
    ResolvedBinding = "environment of a binding";
    /// The keys of a `for`-`in` loop.
    EnumeratedKeys = "keys of a for-in loop";
    DisposableResources = "disposable resources";
    /// The [[Iterator]] of an Iterator Record, or the next index into an array that is iterated without one.
    Iterator = "[[Iterator]] or index";
    /// The [[NextMethod]] of an Iterator Record, or that array.
    NextMethod = "[[NextMethod]] or array";
    IteratorIsDone = "[[Done]]";
}

fn content_written(instruction: &str, field: &str) -> Content {
    match (instruction, field) {
        ("ResolveBinding", "dst") => Content::ResolvedBinding,
        ("GetObjectPropertyIterator", "dst_keys") => Content::EnumeratedKeys,
        ("NewDisposableResourceStack", "dst") => Content::DisposableResources,
        ("GetIterator", "dst_iterator_object") | (_, "iterator_object") => Content::Iterator,
        ("GetIterator", "dst_iterator_next") => Content::NextMethod,
        ("GetIterator", "dst_iterator_done") | (_, "iterator_done") => Content::IteratorIsDone,
        _ => Content::Value,
    }
}

/// An environment by the instruction that makes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MadeEnvironment {
    /// The one that the function starts in.
    AtStart,
    /// One with the bindings of a layout of the code. Instructions with equal layouts make the same: a loop copies the
    /// environment of its head for each iteration.
    WithLayout(u32),
    /// The one of a `with` statement, by the instruction.
    OfObject(u32),
}

/// Which environment something is, as far as the code says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Which {
    #[default]
    None,
    One(MadeEnvironment),
    /// It depends on how the code got there.
    Several,
}

impl Which {
    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::None, which) | (which, Self::None) => which,
            _ if self == other => self,
            _ => Self::Several,
        }
    }
}

/// What a register can hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Held {
    contents: u8,
    pub environment: Which,
}

impl Held {
    fn only(content: Content) -> Self {
        Self {
            contents: 1 << content as u8,
            environment: Which::None,
        }
    }

    pub fn has(self, content: Content) -> bool {
        self.contents & 1 << content as u8 != 0
    }

    fn or(self, other: Self) -> Self {
        Self {
            contents: self.contents | other.contents,
            environment: self.environment.or(other.environment),
        }
    }
}

/// What a frame has where it goes on.
pub struct FrameContents {
    /// By register and local variable.
    pub registers: Vec<Held>,
    pub lexical_environment: Which,
    pub variable_environment: Which,
    /// What each environment is made in.
    pub outer: BTreeMap<MadeEnvironment, Which>,
}

/// What the code has left in the registers of a function, and in its running environments, when it goes on at
/// `instruction`. `same_layout` gives the first of the layouts of the code that are equal to one.
pub fn contents_at(code: &DescribedCode, instruction: usize, same_layout: &dyn Fn(u32) -> u32) -> FrameContents {
    let slot_count = code.slot_count;
    let (lexical, variable) = (slot_count, slot_count + 1);
    let environment = |which| Held {
        environment: which,
        ..Held::only(Content::Environment)
    };
    let at_start = {
        let mut state = vec![Held::only(Content::Value); slot_count];
        state.extend([environment(Which::One(MadeEnvironment::AtStart)); 2]);
        state
    };
    // NB: What is known is only kept for where code that is not right before an instruction leads to it.
    let mut starts: BTreeSet<usize> = [0, instruction].into();
    starts.extend(code.jumps.iter().map(|(_, to)| *to));
    starts.extend(code.handlers.iter().map(|(_, _, handler)| *handler));
    let mut before: BTreeMap<usize, Vec<Held>> = BTreeMap::new();
    let mut outer: BTreeMap<MadeEnvironment, Which> = BTreeMap::new();
    before.insert(0, at_start);
    let mut waiting = vec![0];
    let mut running: Option<(usize, Vec<Held>)> = None;
    loop {
        let (at, state) = match running.take() {
            Some(running) => running,
            None => match waiting.pop() {
                Some(start) => (start, before[&start].clone()),
                None => break,
            },
        };
        let Some(described) = code.instructions.get(at) else {
            continue;
        };
        let accesses = code.accesses_of(at);
        let read = |field: &str| {
            let access = accesses.iter().find(|access| access.field == field && access.reads);
            access.map_or(Held::only(Content::Value), |access| state[access.slot])
        };
        let mut after = state.clone();
        let mut make = |environment, inside: Held| {
            let known = outer.entry(environment).or_default();
            *known = known.or(inside.environment);
            Which::One(environment)
        };
        let written = match described.name {
            "Mov" => Some(read("src")),
            "MovWide" => Some(read("src_slot")),
            "GetLexicalEnvironment" => Some(state[lexical]),
            "SetLexicalEnvironment" => {
                after[lexical] = read("environment");
                None
            }
            "CreateLexicalEnvironment" | "CreateVariableEnvironment" => {
                let layout = described.layout.expect("the instruction has a layout");
                let is_variable_environment = described.name == "CreateVariableEnvironment";
                let inside = if is_variable_environment {
                    state[lexical]
                } else {
                    read("parent")
                };
                let made = environment(make(MadeEnvironment::WithLayout(same_layout(layout)), inside));
                after[lexical] = made;
                if is_variable_environment {
                    after[variable] = made;
                }
                Some(made)
            }
            "EnterObjectEnvironment" => {
                let made = environment(make(MadeEnvironment::OfObject(at as u32), state[lexical]));
                after[lexical] = made;
                Some(made)
            }
            _ => None,
        };
        for access in accesses.iter().filter(|access| access.writes) {
            after[access.slot] = written.unwrap_or_else(|| Held::only(content_written(described.name, access.field)));
        }
        let mut lead_to = |to: usize, state: &[Held]| {
            let known = before.get(&to);
            let merged: Vec<Held> = match known {
                Some(known) => known.iter().zip(state).map(|(a, b)| a.or(*b)).collect(),
                None => state.to_vec(),
            };
            if known != Some(&merged) {
                before.insert(to, merged);
                waiting.push(to);
            }
        };
        for &(_, to) in code.jumps_from(at) {
            lead_to(to, &after);
        }
        for &(_, _, handler) in code.handlers.iter().filter(|(from, to, _)| (*from..*to).contains(&at)) {
            // NB: An instruction can throw before it wrote anything, and after.
            lead_to(handler, &state);
            lead_to(handler, &after);
        }
        if described.falls_through {
            match starts.contains(&(at + 1)) {
                true => lead_to(at + 1, &after),
                false => running = Some((at + 1, after)),
            }
        }
    }
    let mut state = before
        .remove(&instruction)
        .unwrap_or_else(|| vec![Held::default(); slot_count + 2]);
    let (lexical_environment, variable_environment) = (state[lexical].environment, state[variable].environment);
    state.truncate(slot_count);
    FrameContents {
        registers: state,
        lexical_environment,
        variable_environment,
        outer,
    }
}
