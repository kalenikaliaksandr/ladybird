/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! https://registry.khronos.org/webgl/specs/latest/1.0/#5.12

use libjs_rust::api::{Trace, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::BrandedCallContext;
use crate::snapshot::prelude::*;

#[derive(Trace)]
pub(crate) struct WebGLShaderPrecisionFormat {
    #[gc(untraced)]
    range_min: i32,
    #[gc(untraced)]
    range_max: i32,
    #[gc(untraced)]
    precision: i32,
}

impl Wrappable for WebGLShaderPrecisionFormat {}

impl WebGLShaderPrecisionFormat {
    pub(crate) fn create(vm: &Vm, range_min: i32, range_max: i32, precision: i32) -> Ref<Self> {
        allocate(vm, |_| Self {
            range_min,
            range_max,
            precision,
        })
    }

    pub(crate) fn range_min(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<i32> {
        Ok(self.range_min)
    }

    pub(crate) fn range_max(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<i32> {
        Ok(self.range_max)
    }

    pub(crate) fn precision(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<i32> {
        Ok(self.precision)
    }
}

/// https://registry.khronos.org/webgl/specs/latest/1.0/#5.12
#[derive(Snapshot)]
pub(crate) struct SavedShaderPrecisionFormat {
    #[snapshot("rangeMin")]
    range_min: i32,
    #[snapshot("rangeMax")]
    range_max: i32,
    #[snapshot("precision")]
    precision: i32,
}

impl SavedInterface for WebGLShaderPrecisionFormat {
    type Saved = SavedShaderPrecisionFormat;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self {
            range_min,
            range_max,
            precision,
        } = self;
        SavedShaderPrecisionFormat {
            range_min: *range_min,
            range_max: *range_max,
            precision: *precision,
        }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            range_min: saved.range_min,
            range_max: saved.range_max,
            precision: saved.precision,
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: Nothing else knows of a new one.
        Ok(())
    }
}
