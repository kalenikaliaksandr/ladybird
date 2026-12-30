/*
 * Copyright (c) 2023, Luke Wilde <lukew@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! PerformanceMeasure, https://w3c.github.io/user-timing/#performancemeasure

use ak::Utf16String;
use libjs_rust::api::{Trace, Value, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable, allocate, inherits};
use crate::bindings::world::{self, BrandedCallContext, StoredValue};
use crate::performance_timeline::performance_entry::SavedPerformanceEntry;
use crate::performance_timeline::performance_entry::{AnyPerformanceEntry, PerformanceEntry};
use crate::snapshot::prelude::*;

// https://w3c.github.io/user-timing/#extensions-performance-interface
#[derive(Default)]
pub(crate) struct PerformanceMeasureOptions {
    pub(crate) detail: Option<StoredValue>,
    pub(crate) start: Option<DOMStringOrDouble>,
    pub(crate) duration: Option<f64>,
    pub(crate) end: Option<DOMStringOrDouble>,
}

/// (DOMString or DOMHighResTimeStamp)
pub(crate) enum DOMStringOrDouble {
    DOMString(Utf16String),
    Double(f64),
}

/// https://w3c.github.io/user-timing/#performancemeasure
#[derive(Trace)]
#[repr(C)]
pub(crate) struct PerformanceMeasure {
    entry: PerformanceEntry,
    /// https://w3c.github.io/user-timing/#dom-performancemeasure-detail
    detail: StoredValue,
}

impl Wrappable for PerformanceMeasure {}

inherits!(PerformanceMeasure, PerformanceEntry, entry);

impl PerformanceMeasure {
    // https://w3c.github.io/user-timing/#dom-performancemeasure-detail
    pub(crate) fn detail<'w>(&self, cx: &mut BrandedCallContext<'w>) -> WebIdlResult<world::Value<'w>> {
        // NB: The detail was structured-cloned when this entry was created, so it is returned as is to script of the
        //     world of its realm.
        Ok(self.detail.load(cx))
    }
}

impl PerformanceMeasure {
    pub(crate) fn create(
        vm: &Vm,
        measure_name: Utf16String,
        start_time: f64,
        duration: f64,
        detail: Value,
    ) -> Ref<Self> {
        let entry = allocate(vm, |_| Self {
            entry: PerformanceEntry::new(measure_name, Utf16String::from_utf8("measure"), start_time, duration),
            detail: detail.into(),
        });
        let any_entry = AnyPerformanceEntry::PerformanceMeasure(entry);
        any_entry.entry().set_object(any_entry);
        entry
    }
}

impl SavedInterface for PerformanceMeasure {
    /// The entry and its detail.
    type Saved = (SavedPerformanceEntry, StoredValue);

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self { entry, detail } = self;
        (entry.saved(), *detail)
    }

    fn from_saved((entry, detail): Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            entry: PerformanceEntry::of_saved(entry),
            detail,
        })
    }

    fn after_load(this: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: The performance timeline is restored with its window.
        this.entry.set_object(AnyPerformanceEntry::PerformanceMeasure(this));
        Ok(())
    }
}
