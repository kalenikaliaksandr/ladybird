/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Observers, and media query lists.

use libjs_rust::api::EmbedderCell;
use libjs_rust::api::snapshot::GcCell;

use super::groups::{Group, NOTHING};
use super::groups::{KeptByStandard, RealmOfObjects, all_of, object};
use super::interfaces::interface;
use crate::bindings::interface::Wrapped;
use crate::css::media_query_list::MediaQueryList;
use crate::intersection_observer::intersection_observer::IntersectionObserver;
use crate::resize_observer::resize_observer::ResizeObserver;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<IntersectionObserver>("IntersectionObserver"),
        interface::<crate::intersection_observer::intersection_observer_entry::IntersectionObserverEntry>(
            "IntersectionObserverEntry",
        ),
        interface::<MediaQueryList>("MediaQueryList"),
        interface::<crate::dom::mutation_observer::MutationObserver>("MutationObserver"),
        interface::<ResizeObserver>("ResizeObserver"),
    ],
    realms: &[
        RealmOfObjects {
            class: || <EmbedderCell<Wrapped<IntersectionObserver>> as GcCell>::CLASS,
            realm_of: |cell| object::<IntersectionObserver>(cell).realm_for_snapshot(),
        },
        RealmOfObjects {
            class: || <EmbedderCell<Wrapped<ResizeObserver>> as GcCell>::CLASS,
            realm_of: |cell| object::<ResizeObserver>(cell).realm_for_snapshot(),
        },
    ],
    kept_by_standards: &[
        KeptByStandard {
            class: || <EmbedderCell<Wrapped<IntersectionObserver>> as GcCell>::CLASS,
            is_kept: |cell| object::<IntersectionObserver>(cell).is_of_script(),
        },
        all_of::<MediaQueryList>(),
        all_of::<ResizeObserver>(),
    ],
    made_again: &[
        "DocumentIntersectionObservers",
        "DocumentMediaQueryLists",
        "DocumentResizeObservers",
        "ElementIntersectionObserverRegistrations",
        "ElementResizeObserverRegistrations",
        "IntersectionObserver",
    ],
    what_would_be_lost: &[("IntersectionObserver", |cell| {
        let is_of_script = object::<IntersectionObserver>(cell).is_of_script();
        is_of_script.then(|| "an IntersectionObserver of script that was not met".to_string())
    })],
    ..NOTHING
};
