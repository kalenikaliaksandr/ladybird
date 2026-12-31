/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! DocumentTimeline, https://drafts.csswg.org/web-animations-1/#the-documenttimeline-interface

use libjs_rust::api::{Trace, Visitor, Vm};
use libweb_rust::dom::node::NodeCell;
use libweb_rust::web_animations::{SavedTimelineDescription, TimelineDescription, TimelineRecordRef};

use super::animation_timeline::{AnimationTimeline, did_create_timeline, finalize_timeline};
use crate::bindings::WebIdlResult;
use crate::bindings::global_object::realm_window_associated_document;
use crate::bindings::interface::{Ref, Wrappable, allocate, cell_into_abi, inherits};
use crate::bindings::world::BrandedCallContext;
use crate::snapshot::prelude::*;

/// The dictionary DocumentTimelineOptions of Animations/DocumentTimeline.idl.
pub(crate) struct DocumentTimelineOptions {
    pub(crate) origin_time: f64,
}

// https://drafts.csswg.org/web-animations-1/#the-documenttimeline-interface
#[repr(C)]
pub(crate) struct DocumentTimeline {
    timeline: AnimationTimeline,
}

// SAFETY: The timeline visits what it reaches.
unsafe impl Trace for DocumentTimeline {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        self.timeline.trace(visitor);
    }
}

inherits!(DocumentTimeline, AnimationTimeline, timeline);

impl Wrappable for DocumentTimeline {
    const TRACED_ON_OWNER_THREAD_ONLY: bool = true;
    const FINALIZES: bool = true;

    fn finalize(object: Ref<Self>) {
        finalize_timeline(&object.timeline);
    }
}

impl DocumentTimeline {
    pub(crate) fn from_timeline(timeline: AnimationTimeline) -> Self {
        Self { timeline }
    }

    pub(crate) fn timeline(&self) -> &AnimationTimeline {
        &self.timeline
    }

    /// A new document timeline associated with `document`, with the origin time.
    pub(crate) fn create(vm: &Vm, document: &NodeCell, origin_time: f64) -> Ref<Self> {
        let record = TimelineRecordRef::new(document, TimelineDescription::Document { origin_time });
        let object = allocate(vm, |_| Self::from_timeline(AnimationTimeline::new(record)));
        did_create_timeline(cell_into_abi(object));
        object
    }

    // https://drafts.csswg.org/web-animations-1/#dom-documenttimeline-documenttimeline
    pub(crate) fn construct(cx: &BrandedCallContext<'_>, options: DocumentTimelineOptions) -> WebIdlResult<Ref<Self>> {
        // Creates a new DocumentTimeline. The Document with which the timeline is associated is the Document associated
        // with the Window that is the current global object.
        let document = realm_window_associated_document(cx.realm());
        Ok(Self::create(cx.vm(), document.cell(), options.origin_time))
    }
}

/// A DocumentTimeline that script made. The one of the document is `document.timeline`.
/// https://drafts.csswg.org/web-animations-1/#the-documenttimeline-interface
#[derive(Snapshot)]
pub(crate) struct SavedDocumentTimeline {
    #[snapshot("origin time")]
    origin_time: FiniteNumber,
}

impl SavedInterface for DocumentTimeline {
    type Saved = SavedDocumentTimeline;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        let Self { timeline } = self;
        let origin_time = match timeline.record().description_for_snapshot() {
            Some(SavedTimelineDescription::Document { origin_time }) => origin_time,
            _ => 0.0,
        };
        let document = realm_window_associated_document(writer.realm());
        if !timeline.record().is_of_document(document.cell()) {
            writer.refuse("a DocumentTimeline of another document");
        }
        SavedDocumentTimeline {
            origin_time: FiniteNumber(origin_time),
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        let description = TimelineDescription::Document {
            origin_time: saved.origin_time.0,
        };
        let document = realm_window_associated_document(loader.realm());
        let record = TimelineRecordRef::new(document.cell(), description);
        Ok(Self::from_timeline(AnimationTimeline::new(record)))
    }

    fn after_load(this: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        did_create_timeline(cell_into_abi(this));
        Ok(())
    }
}
