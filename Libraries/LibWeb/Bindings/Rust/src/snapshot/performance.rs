/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The performance timeline and its entries.

use libjs_rust::api::EmbedderCell;
use libjs_rust::api::snapshot::GcCell;

use super::groups::{Group, NOTHING};
use super::groups::{KeptByStandard, object};
use super::interfaces::{interface, internal_and_set_up};
use super::prelude::*;
use super::window::{WindowPart, window_of};
use crate::bindings::interface::Wrapped;
use crate::bindings::realm_data::realm_data;
use crate::event_timing::event_timing::WindowEventTimingState;
use crate::paint_timing::paint_timing::SavedPaintTiming;
use crate::performance_timeline::performance_observer::PerformanceObserver;
use crate::performance_timeline::performance_timeline::{PerformanceTimeline, SavedPerformanceEntries};

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<crate::largest_contentful_paint::largest_contentful_paint::LargestContentfulPaint>(
            "LargestContentfulPaint",
        ),
        interface::<crate::event_timing::performance_event_timing::PerformanceEventTiming>("PerformanceEventTiming"),
        interface::<crate::user_timing::performance_mark::PerformanceMark>("PerformanceMark"),
        interface::<crate::user_timing::performance_measure::PerformanceMeasure>("PerformanceMeasure"),
        interface::<crate::navigation_timing::performance_navigation_timing::PerformanceNavigationTiming>(
            "PerformanceNavigationTiming",
        ),
        interface::<PerformanceObserver>("PerformanceObserver"),
        interface::<crate::paint_timing::performance_paint_timing::PerformancePaintTiming>("PerformancePaintTiming"),
        interface::<crate::resource_timing::performance_resource_timing::PerformanceResourceTiming>(
            "PerformanceResourceTiming",
        ),
        interface::<crate::html::visibility_state_entry::VisibilityStateEntry>("VisibilityStateEntry"),
        internal_and_set_up::<WindowEventTimingState>("event timing"),
    ],
    window_parts: &[
        WindowPart {
            name: "event timing",
            wire: || Wire::optional(Wire::Reference),
            write: |writer, data| data.event_timing_state.get().write(writer),
            read: |loader, wire| {
                let state = Option::read(loader, wire)?;
                realm_data(loader.vm(), loader.realm()).event_timing_state.set(state);
                Ok(())
            },
        },
        WindowPart {
            name: "paint timing",
            wire: || Wire::optional(SavedPaintTiming::wire()),
            write: |writer, _| {
                let window = window_of(writer.realm());
                Some(SavedPaintTiming::of(writer, &window)).write(writer);
            },
            read: |loader, wire| {
                if let Some(saved) = Option::<SavedPaintTiming>::read(loader, wire)? {
                    after_insertion(loader, Stage::Observers, move |loader| {
                        saved.restore(loader.vm(), loader.defer_gc(), &window_of(loader.realm()));
                        Ok(())
                    });
                }
                Ok(())
            },
        },
        WindowPart {
            name: "performance entries",
            wire: || Wire::optional(SavedPerformanceEntries::wire()),
            write: |writer, data| {
                let entries = data
                    .performance_timeline
                    .get()
                    .map(|timeline| timeline.saved_entries(writer));
                entries.write(writer);
            },
            read: |loader, wire| {
                if let Some(saved) = Option::<SavedPerformanceEntries>::read(loader, wire)? {
                    after_insertion(loader, Stage::Elements, move |loader| {
                        PerformanceTimeline::of(loader.vm(), loader.realm()).restore_entries(
                            loader.vm(),
                            loader.defer_gc(),
                            saved,
                        )
                    });
                }
                Ok(())
            },
        },
    ],
    kept_by_standards: &[KeptByStandard {
        class: || <EmbedderCell<Wrapped<PerformanceObserver>> as GcCell>::CLASS,
        is_kept: |cell| PerformanceObserver::is_registered(object(cell)),
    }],
    // NB: The page's own are all in its timeline, and the others are of the empty document that was there before it.
    made_again: &[
        "DocumentPaintTimingState",
        "EventCounts",
        "LargestContentfulPaint",
        "Performance",
        "PerformanceNavigation",
        "PerformanceNavigationTiming",
        "PerformancePaintTiming",
        "PerformanceResourceTiming",
        "PerformanceServerTiming",
        "PerformanceTimeline",
        "PerformanceTiming",
        "VisibilityStateEntry",
        "WindowEventTimingState",
    ],
    ..NOTHING
};
