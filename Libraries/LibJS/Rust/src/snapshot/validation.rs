/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::collections::HashMap;

use foldhash::fast::RandomState;

use super::kinds::{self, Kind, header};
use super::{JsLoader, Loader, Refusal};
use crate::gc::class::{Extends, GcCell};
use crate::gc::defer_gc::DeferGc;
use crate::layout::cell::{CellHeader, Gc};
use crate::layout::environment::PrivateEnvironment;
use crate::layout::object::Object;
use crate::runtime::bound_function::BoundFunction;
use crate::runtime::promise_reaction::PromiseReaction;
use crate::runtime::proxy_object::ProxyObject;

fn cells<'a, T: GcCell + Extends<CellHeader> + 'a>(
    loader: &'a Loader<'_>,
    kind: &'static Kind,
) -> impl Iterator<Item = Gc<T>> + 'a {
    loader
        .cells_of(kind)
        .iter()
        .filter_map(|cell| header(*cell).downcast::<T>())
}

fn check<T>(
    _: &DeferGc<'_>,
    roots: impl Iterator<Item = Gc<T>>,
    next: impl Fn(Gc<T>) -> Option<Gc<T>>,
    reason: &str,
) -> Result<(), Refusal> {
    let mut marks: HashMap<Gc<T>, usize, RandomState> = HashMap::default();
    for (walk, root) in roots.enumerate() {
        let mut current = Some(root);
        while let Some(cell) = current {
            if let Some(previous) = marks.insert(cell, walk) {
                if previous == walk {
                    return Err(Refusal::damaged(reason));
                }
                break;
            }
            current = next(cell);
        }
    }
    Ok(())
}

pub fn check_prototype_chains(loader: &Loader<'_>) -> Result<(), Refusal> {
    // Every ordinary prototype edge ends at a prototype from a property list. Only built-ins have separate patches.
    let prototypes = loader
        .js()
        .property_lists
        .prototypes()
        .chain(cells::<Object>(loader, kinds::BUILTIN));
    check(
        loader.defer_gc(),
        prototypes,
        |object| object.prototype(),
        "a prototype chain contains a cycle",
    )
}

pub fn check_chains(loader: &Loader<'_>) -> Result<(), Refusal> {
    check_prototype_chains(loader)?;
    check(
        loader.defer_gc(),
        cells::<PrivateEnvironment>(loader, kinds::PRIVATE_ENVIRONMENT),
        |env| env.outer_environment(),
        "a private environment chain contains a cycle",
    )?;
    check(
        loader.defer_gc(),
        cells::<PromiseReaction>(loader, kinds::PROMISE_REACTION),
        |reaction| reaction.next(),
        "a reaction list contains a cycle",
    )?;
    let functions = cells::<Object>(loader, kinds::BOUND_FUNCTION).chain(cells::<Object>(loader, kinds::PROXY_OBJECT));
    check(
        loader.defer_gc(),
        functions,
        |object| {
            if let Some(bound) = object.downcast::<BoundFunction>() {
                return Some(bound.bound_target_function().upcast());
            }
            object.downcast::<ProxyObject>().map(|proxy| proxy.target())
        },
        "a bound function or proxy target chain contains a cycle",
    )
}
