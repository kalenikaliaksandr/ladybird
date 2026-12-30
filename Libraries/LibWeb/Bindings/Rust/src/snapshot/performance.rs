/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The performance timeline and its entries.
// FIXME: The loaded page has its own event timings and visibility state entries.

use libjs_rust::api::EmbedderCell;
use libjs_rust::api::snapshot::GcCell;

use super::groups::{Group, NOTHING};
use super::groups::{KeptByStandard, object};
use super::interfaces::interface;
use super::prelude::*;
use super::window::WindowPart;
use crate::bindings::interface::Wrapped;
use crate::performance_timeline::performance_observer::PerformanceObserver;
use crate::performance_timeline::performance_timeline::{PerformanceTimeline, SavedPerformanceEntries};

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<crate::largest_contentful_paint::largest_contentful_paint::LargestContentfulPaint>(
            "LargestContentfulPaint",
        ),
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
    ],
    window_parts: &[WindowPart {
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
                    );
                    Ok(())
                });
            }
            Ok(())
        },
    }],
    kept_by_standards: &[KeptByStandard {
        class: || <EmbedderCell<Wrapped<PerformanceObserver>> as GcCell>::CLASS,
        is_kept: |cell| PerformanceObserver::is_registered(object(cell)),
    }],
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
