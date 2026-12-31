/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! https://registry.khronos.org/webgl/specs/latest/1.0/#5.10

use libjs_rust::api::{Gc, Realm, Trace, Vm};

use super::web_gl_object::InvalidOperation;
use super::web_gl_program::WebGLProgram;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::snapshot::prelude::*;

#[derive(Trace)]
pub(crate) struct WebGLUniformLocation {
    #[gc(untraced)]
    handle: i32,
    program: Ref<WebGLProgram>,
    /// The link of the program that the location is from.
    #[gc(untraced)]
    link_count: u32,
}

impl Wrappable for WebGLUniformLocation {
    fn relevant_realm(&self) -> Option<Gc<Realm>> {
        self.program.relevant_realm()
    }
}

impl WebGLUniformLocation {
    pub(crate) fn create(vm: &Vm, handle: i32, program: Ref<WebGLProgram>) -> Ref<Self> {
        allocate(vm, |_| Self {
            handle,
            program,
            link_count: program.link_count(),
        })
    }

    /// The location, if it's a location in `program`.
    pub(crate) fn handle_in(&self, program: Ref<WebGLProgram>) -> Option<i32> {
        (program.as_ptr() == self.program.as_ptr() && self.is_from_last_link()).then_some(self.handle)
    }

    fn is_from_last_link(&self) -> bool {
        self.link_count == self.program.link_count()
    }

    pub(crate) fn handle(&self, current_program: Option<Ref<WebGLProgram>>) -> Result<i32, InvalidOperation> {
        match current_program {
            Some(current_program) if current_program.as_ptr() == self.program.as_ptr() && self.is_from_last_link() => {
                Ok(self.handle)
            }
            _ => Err(InvalidOperation),
        }
    }
}

/// The location in a program of a context that is lost, which names nothing any more.
#[derive(Snapshot)]
pub(crate) struct SavedUniformLocation {
    #[snapshot("program")]
    program: Ref<WebGLProgram>,
}

impl SavedInterface for WebGLUniformLocation {
    type Saved = SavedUniformLocation;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self {
            handle: lost!("with the context that the object is of"),
            program,
            link_count: lost!("with the context that the object is of"),
        } = self;
        SavedUniformLocation { program: *program }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            handle: 0,
            program: saved.program,
            // NB: No program was linked as often, so this is never a location of the last link.
            link_count: u32::MAX,
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: Nothing else knows of a new one.
        Ok(())
    }
}
