/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! https://registry.khronos.org/webgl/specs/latest/1.0/#5.11

use ak::Utf16String;
use libjs_rust::api::{Trace, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::BrandedCallContext;
use crate::snapshot::prelude::*;

#[derive(Trace)]
pub(crate) struct WebGLActiveInfo {
    #[gc(untraced)]
    name: Utf16String,
    #[gc(untraced)]
    r#type: u32,
    #[gc(untraced)]
    size: i32,
}

impl Wrappable for WebGLActiveInfo {}

impl WebGLActiveInfo {
    pub(crate) fn create(vm: &Vm, name: Utf16String, r#type: u32, size: i32) -> Ref<Self> {
        allocate(vm, |_| Self { name, r#type, size })
    }

    pub(crate) fn size(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<i32> {
        Ok(self.size)
    }

    pub(crate) fn r#type(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u32> {
        Ok(self.r#type)
    }

    pub(crate) fn name(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        Ok(self.name.clone())
    }
}

/// https://registry.khronos.org/webgl/specs/latest/1.0/#5.11
#[derive(Snapshot)]
pub(crate) struct SavedActiveInfo {
    #[snapshot("size")]
    size: i32,
    #[snapshot("type")]
    r#type: u32,
    #[snapshot("name")]
    name: Utf16String,
}

impl SavedInterface for WebGLActiveInfo {
    type Saved = SavedActiveInfo;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self { name, r#type, size } = self;
        SavedActiveInfo {
            size: *size,
            r#type: *r#type,
            name: name.clone(),
        }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            name: saved.name,
            r#type: saved.r#type,
            size: saved.size,
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: Nothing else knows of a new one.
        Ok(())
    }
}
