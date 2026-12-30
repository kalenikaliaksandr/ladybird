/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the crates that define cells keep in a writer or a loader.

use core::any::TypeId;
use core::marker::PhantomData;

use libgc_api::DefersCollections;

/// Goes by the name of a type that has a lifetime, which is that of a deferral: `impl Context for Tables<'static>` with
/// `Tables<'a>` as `During<'a>`. So the values can hold cells that nothing else keeps alive.
pub trait Context: 'static {
    type During<'a>;
}

impl Context for () {
    type During<'a> = ();
}

/// A value of a type that only the crate which put it there knows.
///
/// NB: What core::any has for this only takes types that could outlive the deferral.
pub struct Kept<'a> {
    _deferral: &'a dyn DefersCollections,
    context: TypeId,
    value: Box<dyn Anything + 'a>,
    /// No other lifetime can take the place of the one that the value was made for.
    _during: PhantomData<fn(&'a ()) -> &'a ()>,
}

trait Anything {}

impl<T> Anything for T {}

impl<'a> Kept<'a> {
    pub fn new<C: Context>(deferral: &'a dyn DefersCollections, value: C::During<'a>) -> Self {
        Self {
            _deferral: deferral,
            context: TypeId::of::<C>(),
            value: Box::new(value),
            _during: PhantomData,
        }
    }

    pub fn nothing(deferral: &'a dyn DefersCollections) -> Self {
        Self::new::<()>(deferral, ())
    }

    #[inline]
    pub fn get<C: Context>(&self) -> Option<&C::During<'a>> {
        let value = (&raw const *self.value).cast::<C::During<'a>>();
        // SAFETY: new() made the value for the same context and lifetime, so it is of this type.
        (self.context == TypeId::of::<C>()).then(|| unsafe { &*value })
    }

    #[inline]
    pub fn get_mut<C: Context>(&mut self) -> Option<&mut C::During<'a>> {
        let value = (&raw mut *self.value).cast::<C::During<'a>>();
        // SAFETY: As in get().
        (self.context == TypeId::of::<C>()).then(|| unsafe { &mut *value })
    }
}
