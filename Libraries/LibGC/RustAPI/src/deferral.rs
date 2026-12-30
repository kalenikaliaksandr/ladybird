/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Times in which nothing is collected.

/// A guard that keeps the heap from collecting garbage while it lives.
///
/// NB: The Rust GC lints (Meta/RustLints) find such guards by this trait, and let a function that takes a reference to
///     one hold cells where the collector does not look for them.
///
/// # Safety
///
/// Nothing may be collected while a value of the type lives.
pub unsafe trait DefersCollections {}
