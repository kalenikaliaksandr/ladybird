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
use super::prelude::*;
use super::window::{WindowPart, window_of};
use crate::bindings::interface::Wrapped;
use crate::bindings::world::on_main_thread;
use crate::css::document_media_query_lists::{
    WeakMediaQueryList, live_media_query_lists, restore_order_of_media_query_lists,
};
use crate::css::media_query_list::MediaQueryList;
use crate::intersection_observer::document_intersection_observers::{
    WeakIntersectionObserver, registered_intersection_observers_of_script, restore_order_of_intersection_observers,
};
use crate::intersection_observer::intersection_observer::IntersectionObserver;
use crate::resize_observer::document_resize_observers::{
    WeakResizeObserver, live_registered_resize_observers, restore_order_of_resize_observers,
};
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
    window_parts: &[WindowPart {
        name: "order of observers",
        wire: OrderOfObservers::wire,
        write: |writer, _| {
            let document = window_of(writer.realm()).associated_document();
            let cx = on_main_thread(writer.vm());
            OrderOfObservers {
                intersection_observers: registered_intersection_observers_of_script(&document),
                media_query_lists: live_media_query_lists(cx, document.cell()),
                resize_observers: live_registered_resize_observers(&document),
            }
            .write(writer);
        },
        read: |loader, wire| {
            let order = OrderOfObservers::read(loader, wire)?;
            let document = window_of(loader.realm()).associated_document();
            once_loaded(loader, move |vm, _| {
                restore_order_of_intersection_observers(&document, &order.intersection_observers);
                restore_order_of_media_query_lists(on_main_thread(vm), document.cell(), &order.media_query_lists);
                restore_order_of_resize_observers(&document, &order.resize_observers);
            });
            Ok(())
        },
    }],
    what_would_be_lost: &[("IntersectionObserver", |cell| {
        let is_of_script = object::<IntersectionObserver>(cell).is_of_script();
        is_of_script.then(|| "an IntersectionObserver of script that was not met".to_string())
    })],
    ..NOTHING
};

/// Script is told of what several of them observe in the order in which they were made or began to observe.
#[derive(Snapshot)]
struct OrderOfObservers {
    #[snapshot("intersection observers")]
    intersection_observers: Vec<WeakIntersectionObserver>,
    #[snapshot("media query lists")]
    media_query_lists: Vec<WeakMediaQueryList>,
    #[snapshot("resize observers")]
    resize_observers: Vec<WeakResizeObserver>,
}
