/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! EventCounts, https://w3c.github.io/event-timing/#sec-event-counts

use core::cell::RefCell;

use ak::Utf16String;
use libjs_rust::api::{Gc, Map, Trace, Value, Vm};
use libweb_rust::dom::bindings as dom_bindings;

use crate::bindings::conversions::ToJs;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::maplike::Maplike;
use crate::bindings::world::BrandedCallContext;
use crate::snapshot::prelude::*;

/// https://w3c.github.io/event-timing/#sec-event-counts
#[derive(Trace)]
pub(crate) struct EventCounts {
    #[gc(untraced)]
    entries: RefCell<Vec<(Utf16String, u64)>>,
}

impl Wrappable for EventCounts {}

impl EventCounts {
    // https://w3c.github.io/event-timing/#sec-modifications-HTML
    pub(crate) fn create(vm: &Vm) -> Ref<Self> {
        allocate(vm, |_| Self::new())
    }

    fn new() -> Self {
        // Upon construction of a Performance object whose relevant global object is a Window, its eventCounts must be
        // initialized to a map containing 0s for all event types that the user agent supports from the list described in
        // Events exposed.
        let entries = dom_bindings::EVENT_TYPES_CONSIDERED_FOR_EVENT_TIMING
            .iter()
            .map(|event_type| (Utf16String::from_ascii(event_type.as_bytes()), 0))
            .collect();
        Self {
            entries: RefCell::new(entries),
        }
    }

    pub(crate) fn has_event_type(event_type: &Utf16String) -> bool {
        dom_bindings::EVENT_TYPES_CONSIDERED_FOR_EVENT_TIMING
            .iter()
            .any(|considered| *event_type == Utf16String::from_ascii(considered.as_bytes()))
    }

    pub(crate) fn increment(&self, event_type: &Utf16String) {
        let mut entries = self.entries.borrow_mut();
        // OPTIMIZATION: An event's type of up to seven characters is stored inline, as the string of the list is, so
        //               look for the same string first, and compare characters only if that finds nothing.
        let identity = event_type.raw_identity();
        let index = entries
            .iter()
            .position(|entry| entry.0.raw_identity() == identity)
            .or_else(|| entries.iter().position(|entry| &entry.0 == event_type))
            .expect("eventCounts contains every event type considered for Event Timing");
        entries[index].1 += 1;
    }
}

impl Maplike for EventCounts {
    fn map_size(&self) -> usize {
        self.entries.borrow().len()
    }

    fn map_entries(&self, cx: &BrandedCallContext<'_>) -> Gc<Map> {
        let map_entries = Map::create(cx.vm(), cx.realm());
        for (key, value) in &*self.entries.borrow() {
            let key = key.clone().to_js(cx).expect("a string converts to a JS value");
            let value = value.to_js(cx).expect("an unsigned long long converts to a JS value");
            map_entries.map_set(cx.vm(), key, value);
        }
        map_entries
    }

    fn map_value(&self, cx: &BrandedCallContext<'_>, key: &Utf16String) -> Option<Value> {
        let entries = self.entries.borrow();
        let entry = entries.iter().find(|entry| &entry.0 == key)?;
        Some(entry.1.to_js(cx).expect("an unsigned long long converts to a JS value"))
    }
}

/// The number of events by type.
impl SnapshotField for EventCounts {
    fn wire() -> Wire {
        Vec::<(Utf16String, u64)>::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let Self { entries } = self;
        entries.write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        // NB: This build may time events of other types than the one that wrote the file.
        let this = Self::new();
        for (event_type, count) in Vec::<(Utf16String, u64)>::read(loader, wire)? {
            let mut entries = this.entries.borrow_mut();
            match entries.iter_mut().find(|entry| entry.0 == event_type) {
                Some(entry) => entry.1 = count,
                None => entries.push((event_type, count)),
            }
        }
        Ok(this)
    }
}
