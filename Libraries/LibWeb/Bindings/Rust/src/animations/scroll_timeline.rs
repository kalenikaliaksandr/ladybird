/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! ScrollTimeline, https://drafts.csswg.org/scroll-animations-1/#scrolltimeline

use core::ptr::NonNull;

use libjs_rust::api::{Trace, Visitor, Vm};
use libweb_rust::dom::cssom_view;
use libweb_rust::dom::node::NodeCell;
use libweb_rust::web_animations::{SavedTimelineDescription, TimelineDescription, TimelineRecordRef};

use super::animation_timeline::{
    AnimationTimeline, did_create_timeline, element_of_wrapper, element_wrapper, finalize_timeline,
};
use crate::bindings::WebIdlResult;
use crate::bindings::conversions::CppInterface;
use crate::bindings::global_object::realm_window_associated_document;
use crate::bindings::interface::{Ref, Wrappable, allocate, cell_into_abi, inherits};
use crate::bindings::world::BrandedCallContext;
use crate::snapshot::prelude::*;

// https://drafts.csswg.org/scroll-animations-1/#enumdef-scrollaxis
// NB: The numeric values are those of the host's ScrollAxis.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ScrollAxis {
    Block,
    Inline,
    X,
    Y,
}

impl ScrollAxis {
    pub(super) fn from_host(axis: u8) -> Self {
        match axis {
            0 => Self::Block,
            1 => Self::Inline,
            2 => Self::X,
            3 => Self::Y,
            _ => unreachable!("a scroll axis is one of four"),
        }
    }
}

/// The dictionary ScrollTimelineOptions of Animations/ScrollTimeline.idl.
pub(crate) struct ScrollTimelineOptions {
    pub(crate) source: Option<Option<CppInterface>>,
    pub(crate) axis: ScrollAxis,
}

// https://drafts.csswg.org/scroll-animations-1/#scrolltimeline
#[repr(C)]
pub(crate) struct ScrollTimeline {
    timeline: AnimationTimeline,
}

// SAFETY: The timeline visits what it reaches.
unsafe impl Trace for ScrollTimeline {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        self.timeline.trace(visitor);
    }
}

inherits!(ScrollTimeline, AnimationTimeline, timeline);

impl Wrappable for ScrollTimeline {
    const TRACED_ON_OWNER_THREAD_ONLY: bool = true;
    const FINALIZES: bool = true;

    fn finalize(object: Ref<Self>) {
        finalize_timeline(&object.timeline);
    }
}

impl ScrollTimeline {
    pub(crate) fn from_timeline(timeline: AnimationTimeline) -> Self {
        Self { timeline }
    }

    pub(crate) fn timeline(&self) -> &AnimationTimeline {
        &self.timeline
    }

    // https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-scrolltimeline
    pub(crate) fn construct(cx: &BrandedCallContext<'_>, options: ScrollTimelineOptions) -> WebIdlResult<Ref<Self>> {
        let document = realm_window_associated_document(cx.realm());

        // 1. Let timeline be the new ScrollTimeline object.
        // 2. Set the source of timeline to:
        let source = match options.source {
            // If the source member of options is present,
            //     The source member of options.
            Some(source) => source.map(element_of_wrapper),
            // Otherwise,
            //     The scrollingElement of the Document associated with the Window that is the current global object.
            None => {
                cssom_view::scrolling_element(cx, document.cell()).map(|element| NonNull::from(element.cell()).cast())
            }
        };

        // 3. Set the axis property of timeline to the corresponding value from options.
        let record = TimelineRecordRef::new(
            document.cell(),
            TimelineDescription::Scroll {
                source,
                axis: options.axis as u8,
            },
        );
        Ok(Self::create(cx.vm(), record))
    }

    fn create(vm: &Vm, record: TimelineRecordRef) -> Ref<Self> {
        let object = allocate(vm, |_| Self::from_timeline(AnimationTimeline::new(record)));
        did_create_timeline(cell_into_abi(object));
        object
    }

    // https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-source
    pub(crate) fn source(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<Option<CppInterface>> {
        // NB: The host finds the scroll container element an anonymous source names from its target, and the source of a
        //     view timeline from its subject.
        let source = self.timeline.record().source_element();
        Ok(source.map(|source| element_wrapper(cx, source)))
    }

    // https://drafts.csswg.org/scroll-animations-1/#dom-scrolltimeline-axis
    pub(crate) fn axis(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<ScrollAxis> {
        Ok(ScrollAxis::from_host(self.timeline.record().axis()))
    }
}

named_values!(ScrollAxis {
    ScrollAxis::Block => "block",
    ScrollAxis::Inline => "inline",
    ScrollAxis::X => "x",
    ScrollAxis::Y => "y",
});

/// https://drafts.csswg.org/scroll-animations-1/#scrolltimeline
#[derive(Snapshot)]
pub(crate) struct SavedScrollTimeline {
    #[snapshot("source")]
    source: Option<SavedElementRef>,
    #[snapshot("axis")]
    axis: ScrollAxis,
}

/// The element that the host names in a timeline.
pub(super) fn saved_element(element: NonNull<core::ffi::c_void>) -> SavedElementRef {
    // SAFETY: The timeline keeps the element alive.
    let cell = unsafe { crate::snapshot::cell_of(element.cast::<NodeCell>().as_ref()) };
    crate::snapshot::as_node(cell).expect("an element is a node").into()
}

pub(super) fn host_pointer_of(element: SavedElementRef) -> NonNull<core::ffi::c_void> {
    NonNull::from(element.0.cell()).cast()
}

impl SavedInterface for ScrollTimeline {
    type Saved = SavedScrollTimeline;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        let Self { timeline } = self;
        let document = realm_window_associated_document(writer.realm());
        if !timeline.record().is_of_document(document.cell()) {
            writer.refuse("a ScrollTimeline of another document");
        }
        let Some(SavedTimelineDescription::Scroll { source, axis }) = timeline.record().description_for_snapshot()
        else {
            writer.refuse("a ScrollTimeline that a style sheet made");
            return SavedScrollTimeline {
                source: None,
                axis: ScrollAxis::Block,
            };
        };
        SavedScrollTimeline {
            source: source.map(saved_element),
            axis: ScrollAxis::from_host(axis),
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        let description = TimelineDescription::Scroll {
            source: saved.source.map(host_pointer_of),
            axis: saved.axis as u8,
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
