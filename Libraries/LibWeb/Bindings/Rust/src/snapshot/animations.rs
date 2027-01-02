/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The animations of elements, and what links them to their effects and timelines.

use core::ptr::NonNull;

use libsnapshot_rust::{Loader, Refusal, Snapshot, StandsFor, Writer};
use libweb_rust::AnimationRecordRef;
use libweb_rust::dom::node::NodeCell;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::web_animations::page_snapshot::{
    ANIMATION_THAT_FOLLOWS_A_SCROLL_POSITION, AnimationsOfElement, SavedAnimation, SavedEffect,
    origin_time_of_document_timeline, timelines_of,
};
use libweb_rust::web_animations::{EffectRecordRef, TimelineDescription, TimelineRecordRef};

use super::{PageLoader, PageWriter, Stage};
use crate::animations::animation::{Animation, AnyAnimation, animation_object};
use crate::animations::animation_effect::{AnyAnimationEffect, effect_object};
use crate::animations::animation_timeline::{AnyAnimationTimeline, timeline_object_of_record};
use crate::animations::document_timeline::DocumentTimeline;
use crate::animations::keyframe_effect::KeyframeEffect;
use crate::bindings::interface::Ref;
use crate::bindings::world::on_main_thread;

/// NB: The references also take those animations to the file that script has forgotten.
#[derive(Snapshot)]
pub(super) struct SavedAnimationsOfElement {
    #[snapshot("associated animations")]
    associated: Vec<AnyAnimation>,
}

impl SavedAnimationsOfElement {
    pub(super) fn of(page: &PageWriter<'_>, element: &NodeCell) -> Option<Self> {
        let AnimationsOfElement { associated } = AnimationsOfElement::of(on_main_thread(page.vm), element)?;
        let objects = associated.iter().map(|animation| animation_object(page.vm, animation));
        Some(Self {
            associated: objects.collect(),
        })
    }

    pub(super) fn restore(self, page: &PageLoader<'_>, element: NodeRef) {
        page.in_stage(Stage::OnceLoaded, move |page| {
            let records = self.associated.iter().map(|animation| animation.record().clone());
            let animations = AnimationsOfElement {
                associated: records.collect(),
            };
            animations.restore(on_main_thread(page.vm), element.cell())
        });
    }
}

/// The timelines of the document that script has seen, which the document keeps.
#[derive(Snapshot)]
pub(super) struct SavedTimelines {
    #[snapshot("document timelines")]
    timelines: Vec<Ref<DocumentTimeline>>,
}

impl SavedTimelines {
    pub(super) fn of(page: &PageWriter<'_>) -> Self {
        let timelines = timelines_of(on_main_thread(page.vm), page.document.cell()).into_iter();
        let timelines = timelines.filter(|timeline| timeline.object_cell().is_some());
        Self {
            timelines: timelines
                .filter_map(|timeline| match timeline_object_of_record(page.vm, &timeline) {
                    AnyAnimationTimeline::DocumentTimeline(timeline) => Some(timeline),
                    // NB: No file has the objects of other ones, so they refuse the page.
                    _ => None,
                })
                .collect(),
        }
    }
}

#[derive(Snapshot)]
pub(crate) struct SavedAnimationRecord {
    #[snapshot("state")]
    state: SavedAnimation,
    #[snapshot("effect")]
    effect: Option<Ref<KeyframeEffect>>,
    #[snapshot("timeline")]
    timeline: Option<Ref<DocumentTimeline>>,
}

impl StandsFor<AnimationRecordRef> for SavedAnimationRecord {
    fn of(animation: &AnimationRecordRef, writer: &mut Writer<'_>) -> Self {
        let vm = PageWriter::of(writer).vm;
        let effect = animation.effect().map(|effect| match effect_object(vm, &effect) {
            AnyAnimationEffect::KeyframeEffect(effect) => effect,
            AnyAnimationEffect::AnimationEffect(_) => unreachable!("every effect is a KeyframeEffect"),
        });
        let timeline = animation.timeline();
        let timeline = timeline.map(|timeline| timeline_object_of_record(vm, &timeline));
        let timeline = timeline.and_then(|timeline| match timeline {
            AnyAnimationTimeline::DocumentTimeline(timeline) => Some(timeline),
            _ => {
                writer.refuse(ANIMATION_THAT_FOLLOWS_A_SCROLL_POSITION);
                None
            }
        });
        Self {
            state: SavedAnimation::of(animation, writer),
            effect,
            timeline,
        }
    }

    fn into_field(self, loader: &mut Loader<'_>) -> Result<AnimationRecordRef, Refusal> {
        let page = PageLoader::of(loader);
        let (animation, to_link) = self.state.make()?;
        let object = page.object_being_read::<Animation>();
        animation.set_object_cell(Some(object.as_non_null().cast()));
        // NB: By then the effect and the timeline have been read, and no element has its animations yet.
        page.in_stage(Stage::Listeners, move |page| {
            to_link.link(
                on_main_thread(page.vm),
                self.effect.as_ref().map(|effect| effect.effect().record()),
                self.timeline.as_ref().map(|timeline| timeline.timeline().record()),
            )
        });
        Ok(animation)
    }
}

#[derive(Snapshot)]
pub(crate) struct SavedEffectRecord {
    #[snapshot("state")]
    state: SavedEffect,
}

impl StandsFor<EffectRecordRef> for SavedEffectRecord {
    fn of(effect: &EffectRecordRef, writer: &mut Writer<'_>) -> Self {
        Self {
            state: SavedEffect::of(effect, writer),
        }
    }

    fn into_field(self, loader: &mut Loader<'_>) -> Result<EffectRecordRef, Refusal> {
        let page = PageLoader::of(loader);
        let object = page.object_being_read::<KeyframeEffect>();
        let effect = self.state.make()?;
        effect.set_object_cell(Some(object.as_non_null().cast()));
        // NB: The style of its target can ask for what the keyframes read, so the target has to be in its tree.
        page.in_stage(Stage::OnceLoaded, move |page| {
            object.run_keyframes_of_loaded_page(on_main_thread(page.vm));
            Ok(())
        });
        Ok(effect)
    }
}

#[derive(Snapshot)]
pub(crate) struct SavedTimeline {
    /// In milliseconds from the time origin of the page. None for the default timeline of the document.
    #[snapshot("origin time")]
    origin_time: Option<f64>,
}

impl StandsFor<TimelineRecordRef> for SavedTimeline {
    fn of(timeline: &TimelineRecordRef, writer: &mut Writer<'_>) -> Self {
        if timeline.document() != NonNull::from(PageWriter::of(writer).document.cell()).cast() {
            writer.refuse("a timeline of another document");
        }
        Self {
            origin_time: origin_time_of_document_timeline(timeline),
        }
    }

    fn into_field(self, loader: &mut Loader<'_>) -> Result<TimelineRecordRef, Refusal> {
        let page = PageLoader::of(loader);
        let document = page.document.cell();
        let timeline = match self.origin_time {
            Some(origin_time) => TimelineRecordRef::new(document, TimelineDescription::Document { origin_time }),
            None => TimelineRecordRef::default_of_document(document),
        };
        if timeline.object_cell().is_some() {
            return Err(Refusal::damaged("a document has two default timelines"));
        }
        let object = page.object_being_read::<DocumentTimeline>();
        timeline.set_object_cell(Some(object.as_non_null().cast()));
        Ok(timeline)
    }
}
