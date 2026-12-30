/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Native algorithms that wait for a promise, a signal, a timer or an answer from another process.

use crate::interpreter::vm::Vm;
use crate::layout::cell::Gc;
use crate::layout::object::Object;
use crate::layout::value::Value;
use crate::runtime::completion::ThrowCompletionOr;
use crate::runtime::function_object::FunctionObject;
use libgc_api::Trace;

/// What becomes of the steps when the page is saved.
pub enum Answer<'a> {
    Written,
    Lost(&'a dyn Lose),
    MadeAgain(&'static str),
    WaitedFor,
    Refused(&'static str),
}

/// Report the loss to the owner, which supplies the tasks to run after loading.
pub trait Lose {
    fn lose(&self, losses: &mut dyn Losses);
}

pub trait Losses {
    fn add(&mut self, algorithm: &'static str, owner: &dyn core::any::Any);
}

/// The part of the list that can be queried through a trait object.
pub trait Kept: Trace + 'static {
    fn name(&self) -> &'static str;
    fn answer(&self) -> Answer<'_>;

    fn captured_steps(&self) -> Option<&dyn Kept> {
        None
    }

    fn owner(&self) -> Option<&str> {
        None
    }
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` waits, but does not say what a snapshot of the page does with it",
    label = "steps that wait have to be listed",
    note = "add a line for `{Self}` to waiting_steps! in bindings/waiting_steps.rs: written, lost, made_again, waited_for or refused"
)]
pub trait Listed: Kept {
    type Id;
    const ID: Self::Id;
}

/// The embedder supplies the context and its value type, including the brand of a wrapper world.
pub trait PromiseContext<V> {
    fn rejected_promise(&self, reason: V) -> V;
}

/// https://webidl.spec.whatwg.org/#dfn-perform-steps-once-promise-is-settled
pub trait PromiseSteps<C: PromiseContext<V>, V, E>: Listed + Copy {
    fn fulfilled(self, _: &C, value: V) -> Result<V, E> {
        Ok(value)
    }

    fn rejected(self, cx: &C, reason: V) -> Result<V, E> {
        Ok(cx.rejected_promise(reason))
    }
}

pub trait OnceSteps: Listed + Clone {
    fn run(self, vm: &Vm);
}

/// The behaviour and the captures of a built-in function that script can retain.
pub trait NativeClosure: Listed {
    fn call(&self, vm: &Vm) -> ThrowCompletionOr<Value>;

    fn has_constructor(&self) -> bool {
        false
    }

    fn construct(&self, _: &Vm, _: Gc<FunctionObject>) -> ThrowCompletionOr<Gc<Object>> {
        unreachable!("this closure has no constructor")
    }
}

pub use NativeClosure as FunctionSteps;
