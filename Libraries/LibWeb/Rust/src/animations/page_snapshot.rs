/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a file has of animations and their effects.
//!
//! NB: All times are in milliseconds. Those of a timeline count from the time origin of the page, which goes on by the
//!     clock on the wall while the page is in its file, so an animation that runs is found where it would be in a tab that
//!     was hidden for as long. Those of an animation or an effect count from its own start, and are the same whenever the
//!     page is loaded.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::num::NonZeroU64;
use std::ptr::NonNull;
use std::sync::Arc;

use ak::Utf16String;
use libsnapshot_rust::{Loader, Refusal, SavedFlags, Snapshot, SnapshotInParts, StandsFor, Writer};

use super::animatable::associate_with_animation;
use super::animated_style_updates::animations_of;
use super::animation::{
    AnimationHandle, AnimationKind, AnimationRecord, AnimationRecordRef, CSS_ANIMATION_PLAY_STATE_PAUSED,
    CSS_ANIMATION_PLAY_STATE_RUNNING, CssAnimationFlag, CssTransitionState, GlobalAnimationListOrder, HostTaskId,
    OwningElement, TransitionPhase,
};
use super::animation_frame::update_animations_and_send_events;
use super::bindings_api::{
    EffectRecordRef, KeyframePropertyName, ParsedEasing, TimelineRecordRef, parse_easing_function,
    parse_pseudo_element_selector,
};
use super::easing::CompactEasing;
use super::effect::{AnimationEffectRecord, EffectFlag};
use super::element_animations::{AnimationOwnerSlot, TransitionProperty, ensure_element_animations};
use super::ffi::{invalidate_effect, new_css_animation, pseudo_element_serialization};
use super::keyframes::{KeyframeOrigin, KeyframeProperty, KeyframeSet};
use super::timeline_host::default_document_timeline;
use super::timing::{
    AnimationEffectPhase, AnimationPlayState, AnimationPlayback, AnimationReplaceState, FillMode, PlaybackDirection,
    SpecifiedEffectTiming, SpecifiedIterationDuration, TimeValue, TimeValueType,
};
use crate::css::absolutize::{Absolutized, absolutize_with_element_facts};
use crate::css::animation::{FfiCompositeOperation, IterationCompositeOperation};
use crate::css::media_features::FfiViewportSize;
use crate::css::property_metadata::{property_id, property_name};
use crate::css::retained_fly_string::RetainedUtf16FlyString;
use crate::css::serialize::SerializationMode;
use crate::css::style::document_style::raise_transition_generation;
use crate::css::style_compute::FfiLengthResolutionContext;
use crate::css::style_value::RetainedStyleValueData;
use crate::css::typed_om::{parse_declaration_value, property_from_name};
use crate::dom::bindings::{main_thread_and_node, may_run_script_and_node, node};
use crate::dom::document::{current_high_resolution_time, request_rendering_update};
use crate::dom::node::NodeCell;
use crate::dom::node_ref::NodeRef;
use crate::dom::page_snapshot::reference_to_node::ReferenceToNode;
use crate::stage::OnMainThread;

pub const ANIMATION_THAT_FOLLOWS_A_SCROLL_POSITION: &str = "an animation that follows a scroll position";

/// Gives the variants of an enum of LibCompositing their names in files.
macro_rules! names_in_files {
    ($($saved:ident of $choices:ident { $($variant:ident: $name:literal),* $(,)? })*) => {
        $(
            #[derive(Clone, Copy, Snapshot)]
            pub(super) enum $saved {
                $(#[snapshot($name)] $variant),*
            }

            impl From<$choices> for $saved {
                fn from(choice: $choices) -> Self {
                    match choice {
                        $($choices::$variant => Self::$variant),*
                    }
                }
            }

            impl From<$saved> for $choices {
                fn from(saved: $saved) -> Self {
                    match saved {
                        $($saved::$variant => Self::$variant),*
                    }
                }
            }
        )*
    };
}

names_in_files! {
    SavedFillMode of FillMode {
        None: "none", Forwards: "forwards", Backwards: "backwards", Both: "both", Auto: "auto",
    }
    SavedPlaybackDirection of PlaybackDirection {
        Normal: "normal", Reverse: "reverse", Alternate: "alternate", AlternateReverse: "alternate-reverse",
    }
    SavedReplaceState of AnimationReplaceState {
        Active: "active", Removed: "removed", Persisted: "persisted",
    }
    SavedPlayState of AnimationPlayState {
        Idle: "idle", Running: "running", Paused: "paused", Finished: "finished",
    }
    SavedPhase of AnimationEffectPhase {
        Before: "before", Active: "active", After: "after", Idle: "idle",
    }
}

/// The state of an animation but for its associated effect and its timeline, which are objects of their own.
#[derive(Snapshot)]
pub struct SavedAnimation {
    #[snapshot("kind")]
    pub(super) kind: SavedKind,
    #[snapshot("id")]
    pub(super) id: Utf16String,
    #[snapshot("place in the global animation list")]
    pub(super) place_in_global_animation_list: u64,
    #[snapshot("owning element")]
    pub(super) owning_element: Option<ReferenceToNode>,
    #[snapshot("owning pseudo-element")]
    pub(super) owning_pseudo_element: Option<Utf16String>,
    #[snapshot("playback")]
    pub(super) playback: SavedPlayback,
    /// Of the animation, as is the next one.
    #[snapshot("previous current time")]
    pub(super) previous_current_time: Option<f64>,
    #[snapshot("time of cancellation")]
    pub(super) time_of_cancellation: Option<f64>,
    #[snapshot("play state in which it left its target")]
    pub(super) play_state_in_which_it_left_its_target: Option<SavedPlayState>,
    #[snapshot("leaves its target if inert")]
    pub(super) leaves_its_target_if_inert: bool,
    #[snapshot("had a finish notification task")]
    pub(super) had_finish_notification_task: bool,
}

/// https://drafts.csswg.org/web-animations-1/#animations
#[derive(Snapshot)]
pub(super) struct SavedPlayback {
    /// On the timeline of the animation.
    #[snapshot("start time")]
    start_time: Option<f64>,
    /// Of the animation.
    #[snapshot("hold time")]
    hold_time: Option<f64>,
    #[snapshot("playback rate")]
    playback_rate: f64,
    #[snapshot("pending playback rate")]
    pending_playback_rate: Option<f64>,
    #[snapshot("has a pending play task")]
    has_pending_play_task: bool,
    #[snapshot("has a pending pause task")]
    has_pending_pause_task: bool,
    #[snapshot("was found finished")]
    is_finished: bool,
    #[snapshot("replace state")]
    replace_state: SavedReplaceState,
}

#[derive(Snapshot)]
pub(super) enum SavedKind {
    #[snapshot("animation of script")]
    Script,
    #[snapshot("CSS animation")]
    CssAnimation(SavedCssAnimation),
    #[snapshot("CSS transition")]
    CssTransition(SavedCssTransition),
}

/// The style of the owning element gives the animation its definition and the keyframes of its rule again.
#[derive(Snapshot)]
pub(super) struct SavedCssAnimation {
    #[snapshot("name")]
    pub(super) name: Utf16String,
    /// What `animation-play-state` last said.
    #[snapshot("is paused by its style")]
    pub(super) is_paused_by_style: Option<bool>,
    #[snapshot("flags")]
    pub(super) flags: SavedFlags<CssAnimationFlag>,
}

#[derive(Snapshot)]
pub(super) struct SavedCssTransition {
    #[snapshot("property")]
    pub(super) property: Utf16String,
    #[snapshot("generation")]
    pub(super) generation: u64,
    /// On the timeline of the document, as is the initial ready time.
    #[snapshot("start time")]
    pub(super) start_time: f64,
    #[snapshot("start value")]
    pub(super) start_value: Utf16String,
    #[snapshot("end value")]
    pub(super) end_value: Utf16String,
    #[snapshot("reversing-adjusted start value")]
    pub(super) reversing_adjusted_start_value: Utf16String,
    #[snapshot("reversing shortening factor")]
    pub(super) reversing_shortening_factor: f64,
    #[snapshot("phase by its events")]
    pub(super) previous_phase: TransitionPhase,
    #[snapshot("initial ready time")]
    pub(super) initial_ready_time: Option<f64>,
    #[snapshot("dropped by the style of its element")]
    pub(super) is_dropped_by_style: bool,
    #[snapshot("revived by script")]
    pub(super) is_revived_by_script: bool,
    /// The zoom that the values of its keyframes were computed at. None if script gave it other keyframes.
    #[snapshot("zoom of its keyframes")]
    zoom_of_keyframes: Option<f32>,
}

/// The state of a KeyframeEffect but for the keyframes that script gave it.
#[derive(Snapshot)]
pub struct SavedEffect {
    #[snapshot("target element")]
    pub(super) target: Option<ReferenceToNode>,
    #[snapshot("target pseudo-selector")]
    pub(super) pseudo_element: Option<Utf16String>,
    #[snapshot("specified timing")]
    pub(super) timing: SavedTiming,
    #[snapshot("easing")]
    pub(super) easing: SavedEasing,
    #[snapshot("composite operation")]
    composite: FfiCompositeOperation,
    #[snapshot("iteration composite operation")]
    iteration_composite: IterationCompositeOperation,
    #[snapshot("phase by its events")]
    pub(super) previous_phase: SavedPhase,
    #[snapshot("iteration by its events")]
    pub(super) previous_current_iteration: f64,
    #[snapshot("a frame skipped it")]
    pub(super) was_skipped_by_frame: bool,
    #[snapshot("ignores the keyframes of CSS")]
    pub(super) ignores_css_keyframes: bool,
    #[snapshot("runs keyframes of CSS")]
    runs_css_keyframes: bool,
}

/// https://drafts.csswg.org/web-animations-1/#the-effecttiming-dictionaries
#[derive(Snapshot)]
pub(super) struct SavedTiming {
    #[snapshot("start delay")]
    start_delay: f64,
    #[snapshot("end delay")]
    end_delay: f64,
    /// None is auto.
    #[snapshot("iteration duration")]
    iteration_duration: Option<f64>,
    #[snapshot("iteration start")]
    iteration_start: f64,
    #[snapshot("iteration count")]
    iteration_count: f64,
    #[snapshot("fill mode")]
    fill_mode: SavedFillMode,
    #[snapshot("playback direction")]
    playback_direction: SavedPlaybackDirection,
}

/// The serialization of an easing function.
#[derive(Snapshot)]
pub struct SavedEasing {
    #[snapshot("text")]
    text: Utf16String,
}

/// The values that a keyframe declares, by the names of their properties.
#[derive(Snapshot)]
pub struct SavedPropertyValues {
    #[snapshot("values")]
    values: Vec<(Utf16String, Utf16String)>,
}

/// What a loaded animation still needs once its effect and its timeline have their state.
pub struct AnimationToLink {
    animation: AnimationHandle,
    zoom_of_transition_keyframes: Option<f32>,
}

impl SavedAnimation {
    pub fn of(animation: &AnimationRecordRef, writer: &mut Writer<'_>) -> Self {
        let record = animation.handle().borrow();
        record.refuse_what_files_lack(writer);
        if !record.has_normal_range() {
            writer.refuse("an animation with an attachment range");
        }
        let owner = record.owning_element();
        Self {
            kind: SavedKind::of(&record, writer),
            id: text_of(&record.dom_id),
            place_in_global_animation_list: record.global_animation_list_order().0,
            owning_element: owner.map(|owner| reference_to_element(owner.element)),
            owning_pseudo_element: owner
                .and_then(|owner| owner.pseudo_element)
                .map(|kind| name_of_pseudo_element(kind, &pseudo_element_serialization(Some(kind)), writer)),
            playback: SavedPlayback::of(record.playback(), writer),
            previous_current_time: in_milliseconds(record.previous_current_time, writer),
            time_of_cancellation: in_milliseconds(record.saved_cancel_time, writer),
            play_state_in_which_it_left_its_target: record
                .play_state_when_disassociated_from_target
                .map(SavedPlayState::from),
            leaves_its_target_if_inert: record.disassociation_from_target_pending,
            had_finish_notification_task: record.finish_notification_task.is_some(),
        }
    }

    pub fn make(self) -> Result<(AnimationRecordRef, AnimationToLink), Refusal> {
        let zoom_of_transition_keyframes = match &self.kind {
            SavedKind::CssTransition(transition) => transition.zoom_of_keyframes,
            SavedKind::Script | SavedKind::CssAnimation(_) => None,
        };
        let animation = self.kind.make()?;
        {
            let mut record = animation.borrow_mut();
            record.global_animation_list_order =
                GlobalAnimationListOrder::of_loaded_animation(self.place_in_global_animation_list)
                    .ok_or_else(|| Refusal::damaged("an animation is after all others"))?;
            if !self.id.is_empty() {
                record.dom_id = RetainedUtf16FlyString::from_utf16(&self.id.to_utf16());
            }
            let pseudo_element = self.owning_pseudo_element.as_ref().map(kind_of_pseudo_element);
            let pseudo_element = pseudo_element.transpose()?;
            if let Some(ReferenceToNode(element)) = self.owning_element {
                expect_element(element)?;
                record.set_owning_element(Some(OwningElement {
                    element: NonNull::from(element.cell()).cast(),
                    pseudo_element,
                }));
            }
            *record.playback_mut() = self.playback.make();
            record.previous_current_time = self.previous_current_time.map(TimeValue::milliseconds);
            record.saved_cancel_time = self.time_of_cancellation.map(TimeValue::milliseconds);
            record.play_state_when_disassociated_from_target = self
                .play_state_in_which_it_left_its_target
                .map(AnimationPlayState::from);
            record.disassociation_from_target_pending = self.leaves_its_target_if_inert;
            // NB: The task has run, or the page would not have been saved, and no task has this number.
            record.finish_notification_task = self.had_finish_notification_task.then_some(HostTaskId(NonZeroU64::MAX));
        }
        let to_link = AnimationToLink {
            animation: animation.clone(),
            zoom_of_transition_keyframes,
        };
        Ok((AnimationRecordRef::from_handle(animation), to_link))
    }
}

impl AnimationToLink {
    /// Gives the animation, whose object exists, its associated effect and its timeline. Tells nobody of them.
    pub fn link(
        self,
        cx: impl OnMainThread,
        effect: Option<&EffectRecordRef>,
        timeline: Option<&TimelineRecordRef>,
    ) -> Result<(), Refusal> {
        let Self {
            animation,
            zoom_of_transition_keyframes,
        } = self;
        if let Some(TimelineRecordRef(timeline)) = timeline {
            // NB: See set_replace_state().
            if animation.borrow().playback().replace_state != AnimationReplaceState::Removed {
                timeline.associated_animations().borrow_mut().insert(&animation);
            }
            timeline.animations_needing_update().borrow_mut().insert(&animation);
            animation.borrow_mut().replace_timeline(Some(timeline.clone()));
        }
        let is_transition = matches!(animation.borrow().kind(), AnimationKind::CssTransition(_));
        let Some(EffectRecordRef(effect)) = effect else {
            return match is_transition {
                true => Err(Refusal::damaged("a transition without an effect")),
                false => Ok(()),
            };
        };
        if effect.borrow().associated_animation().is_some() {
            return Err(Refusal::damaged("two animations with the same effect"));
        }
        if is_transition {
            let mut record = animation.borrow_mut();
            let state = record.css_transition_mut();
            state.effect_started_with = Some(effect.clone());
            if let Some(zoom) = zoom_of_transition_keyframes {
                let property = match state.custom_property_name.raw() {
                    0 => KeyframeProperty::Id(state.property_id),
                    _ => KeyframeProperty::Custom(state.custom_property_name.clone()),
                };
                let (start, end) = (state.start_value.clone(), state.end_value.clone());
                let keyframes = KeyframeSet::for_transition(property, start, end, zoom);
                effect.borrow_mut().set_keyframes(Some(Arc::new(keyframes)));
            }
        }
        let timeline = animation.borrow().timeline_state();
        effect
            .borrow_mut()
            .set_associated_animation(Some(&animation), timeline.as_ref());
        animation.borrow_mut().set_effect(Some(effect.clone()));
        let target = effect.borrow().target_element();
        if let Some(target) = target {
            let ReferenceToNode(target) = reference_to_element(target);
            let (_main_thread, target) = main_thread_and_node(cx, target.cell());
            // SAFETY: The element is live, and the borrow ends here.
            unsafe { ensure_element_animations(target).as_mut() }.note_target_of_disassociated(&animation);
        }
        Ok(())
    }
}

impl SavedKind {
    fn of(record: &AnimationRecord, writer: &mut Writer<'_>) -> Self {
        match record.kind() {
            AnimationKind::Script => Self::Script,
            AnimationKind::CssAnimation(state) => {
                state.refuse_what_files_lack(writer);
                if state.named_timeline.raw() != 0 {
                    writer.refuse(ANIMATION_THAT_FOLLOWS_A_SCROLL_POSITION);
                }
                Self::CssAnimation(SavedCssAnimation {
                    name: text_of(&state.name),
                    is_paused_by_style: state
                        .last_css_play_state
                        .map(|play_state| play_state == CSS_ANIMATION_PLAY_STATE_PAUSED),
                    flags: SavedFlags::new(state.flags),
                })
            }
            AnimationKind::CssTransition(state) => {
                state.refuse_what_files_lack(writer);
                Self::CssTransition(SavedCssTransition::of(record, state, writer))
            }
            AnimationKind::Smil { .. } => unreachable!("script never sees the animation of an SVG animation element"),
        }
    }

    fn make(self) -> Result<AnimationHandle, Refusal> {
        match self {
            Self::Script => Ok(AnimationHandle::new(AnimationKind::Script)),
            Self::CssAnimation(saved) => {
                let animation = new_css_animation(RetainedUtf16FlyString::from_utf16(&saved.name.to_utf16()));
                let flags = Cell::new(0);
                saved.flags.put_into(&flags);
                let mut record = animation.borrow_mut();
                let state = record.css_animation_mut();
                state.flags = flags.get();
                state.last_css_play_state = saved.is_paused_by_style.map(|is_paused| match is_paused {
                    true => CSS_ANIMATION_PLAY_STATE_PAUSED,
                    false => CSS_ANIMATION_PLAY_STATE_RUNNING,
                });
                drop(record);
                Ok(animation)
            }
            Self::CssTransition(saved) => {
                let state = saved.make()?;
                Ok(AnimationHandle::new(AnimationKind::CssTransition(state)))
            }
        }
    }
}

impl SavedCssTransition {
    fn of(record: &AnimationRecord, state: &CssTransitionState, writer: &mut Writer<'_>) -> Self {
        let has_effect_that_it_started_with = record
            .effect()
            .zip(state.effect_started_with.as_ref())
            .is_some_and(|(effect, other)| effect.ptr_eq(other));
        if !has_effect_that_it_started_with {
            writer.refuse("a CSS transition with another effect than it started with");
        }
        let effect = record.effect().map(|effect| effect.borrow());
        let keyframes = effect.as_ref().and_then(|effect| effect.keyframes());
        let property = Utf16String::from_utf16(&state.property_name());
        let mut text_of_value = |value| text_of_value(&property, value, computed_value_with_text, writer);
        Self {
            generation: state.generation,
            start_time: state.start_time,
            start_value: text_of_value(&state.start_value),
            end_value: text_of_value(&state.end_value),
            reversing_adjusted_start_value: text_of_value(&state.reversing_adjusted_start_value),
            reversing_shortening_factor: state.reversing_shortening_factor,
            previous_phase: state.previous_phase,
            initial_ready_time: state.initial_ready_time,
            is_dropped_by_style: state.dropped_by_style,
            is_revived_by_script: state.revived_by_script,
            zoom_of_keyframes: keyframes
                .filter(|keyframes| keyframes.origin() == KeyframeOrigin::Transition)
                .map(|keyframes| keyframes.computed_value_zoom()),
            property,
        }
    }

    fn make(self) -> Result<CssTransitionState, Refusal> {
        let value = |text| {
            let value = computed_value_with_text(&self.property, text);
            value
                .map(|(_, value)| value)
                .ok_or_else(|| unknown_value(&self.property, text))
        };
        let (name, id) =
            property_from_name(&self.property).ok_or_else(|| unknown_value(&self.property, &self.start_value))?;
        let custom_property_name = match id {
            property_id::CUSTOM => RetainedUtf16FlyString::from_utf16(&name.to_utf16()),
            _ => RetainedUtf16FlyString::none(),
        };
        Ok(CssTransitionState {
            custom_property_name,
            generation: self.generation,
            start_time: self.start_time,
            start_value: value(&self.start_value)?,
            end_value: value(&self.end_value)?,
            reversing_adjusted_start_value: value(&self.reversing_adjusted_start_value)?,
            reversing_shortening_factor: self.reversing_shortening_factor,
            property_id: id,
            previous_phase: self.previous_phase,
            provisional: false,
            initial_ready_time: self.initial_ready_time,
            adopted_from_lane: false,
            dropped_by_style: self.is_dropped_by_style,
            revived_by_script: self.is_revived_by_script,
            effect_started_with: None,
        })
    }
}

impl SavedPlayback {
    fn of(playback: &AnimationPlayback, writer: &mut Writer<'_>) -> Self {
        let AnimationPlayback {
            start_time,
            hold_time,
            playback_rate,
            pending_playback_rate,
            has_pending_play_task,
            has_pending_pause_task,
            is_finished,
            replace_state,
        } = *playback;
        Self {
            start_time: in_milliseconds(start_time.get(), writer),
            hold_time: in_milliseconds(hold_time.get(), writer),
            playback_rate,
            pending_playback_rate: pending_playback_rate.get(),
            has_pending_play_task,
            has_pending_pause_task,
            is_finished,
            replace_state: replace_state.into(),
        }
    }

    fn make(self) -> AnimationPlayback {
        AnimationPlayback {
            start_time: self.start_time.map(TimeValue::milliseconds).into(),
            hold_time: self.hold_time.map(TimeValue::milliseconds).into(),
            playback_rate: self.playback_rate,
            pending_playback_rate: self.pending_playback_rate.into(),
            has_pending_play_task: self.has_pending_play_task,
            has_pending_pause_task: self.has_pending_pause_task,
            is_finished: self.is_finished,
            replace_state: self.replace_state.into(),
        }
    }
}

impl SavedEffect {
    pub fn of(effect: &EffectRecordRef, writer: &mut Writer<'_>) -> Self {
        let record = effect.0.borrow();
        record.refuse_what_files_lack(writer);
        let keyframes = record.given_keyframes();
        let origin = keyframes.map_or(KeyframeOrigin::Script, |keyframes| keyframes.origin());
        if origin == KeyframeOrigin::Script && keyframes.is_some_and(|keyframes| keyframes.resource_context().is_some())
        {
            writer.refuse("keyframes that script copied from a style sheet");
        }
        if !gets_keyframes_again(&record, origin) {
            writer.refuse("keyframes of CSS that the style of their element no longer has");
        }
        Self {
            target: record.target_element().map(reference_to_element),
            pseudo_element: record.pseudo_element().map(|pseudo_element| {
                name_of_pseudo_element(pseudo_element.kind, pseudo_element.serialization, writer)
            }),
            timing: SavedTiming::of(record.specified_timing()),
            easing: SavedEasing::of_effect(&record, writer),
            composite: record.composite(),
            iteration_composite: record.iteration_composite(),
            previous_phase: record.previous_phase.into(),
            previous_current_iteration: record.previous_current_iteration,
            was_skipped_by_frame: record.has_flag(EffectFlag::PerFrameAnimationTickWasSkipped),
            ignores_css_keyframes: record.ignores_css_keyframes(),
            runs_css_keyframes: origin != KeyframeOrigin::Script,
        }
    }

    /// Whether the style of the target or a transition gives the effect its keyframes, which its object doesn't have.
    pub fn runs_css_keyframes(&self) -> bool {
        self.runs_css_keyframes
    }

    pub fn make(self) -> Result<EffectRecordRef, Refusal> {
        let effect = EffectRecordRef::new();
        {
            let mut record = effect.0.borrow_mut();
            if let Some(pseudo_element) = &self.pseudo_element {
                record.set_pseudo_element(
                    kind_of_pseudo_element(pseudo_element)?,
                    RetainedUtf16FlyString::from_utf16(&pseudo_element.to_utf16()),
                );
            }
            if let Some(ReferenceToNode(target)) = self.target {
                expect_element(target)?;
                record.set_target_element(Some(NonNull::from(target.cell()).cast()));
            }
            record.set_specified_timing(self.timing.make());
            record.normalize_specified_timing(None);
            let (easing, serialization) = self.easing.make()?.into_parts();
            record.set_timing_function(
                CompactEasing::of(easing),
                RetainedUtf16FlyString::from_utf16(&serialization.to_utf16()),
            );
            record.set_composite(self.composite);
            record.set_iteration_composite(self.iteration_composite);
            record.previous_phase = self.previous_phase.into();
            record.previous_current_iteration = self.previous_current_iteration;
            record.set_flag(EffectFlag::PerFrameAnimationTickWasSkipped, self.was_skipped_by_frame);
            record.ignores_css_keyframes = self.ignores_css_keyframes;
        }
        Ok(effect)
    }
}

/// Whether a loaded page finds the keyframes of the effect again.
fn gets_keyframes_again(effect: &AnimationEffectRecord, origin: KeyframeOrigin) -> bool {
    let animation = effect.associated_animation();
    let animation = animation.as_ref().map(|animation| animation.borrow());
    let kind = animation.as_ref().map(|animation| animation.kind());
    match (origin, kind) {
        (KeyframeOrigin::Script, _) | (KeyframeOrigin::Transition, Some(AnimationKind::CssTransition(_))) => true,
        (KeyframeOrigin::KeyframesRule, Some(AnimationKind::CssAnimation(state))) => {
            // NB: Script can give an animation the effect of another one, which runs the keyframes of another rule.
            let definition = state.applied_definition.as_ref().zip(effect.given_keyframes());
            !state.has_flag(CssAnimationFlag::DroppedByStyle)
                && definition.is_some_and(|(definition, keyframes)| definition.gives_keyframes(keyframes))
        }
        (KeyframeOrigin::Transition | KeyframeOrigin::KeyframesRule, _) => false,
    }
}

impl SavedTiming {
    fn of(timing: &SpecifiedEffectTiming) -> Self {
        let SpecifiedEffectTiming {
            start_delay,
            end_delay,
            iteration_duration,
            iteration_start,
            iteration_count,
            fill_mode,
            playback_direction,
        } = *timing;
        Self {
            start_delay,
            end_delay,
            iteration_duration: (!iteration_duration.is_auto).then_some(iteration_duration.milliseconds),
            iteration_start,
            iteration_count,
            fill_mode: fill_mode.into(),
            playback_direction: playback_direction.into(),
        }
    }

    fn make(self) -> SpecifiedEffectTiming {
        SpecifiedEffectTiming {
            start_delay: self.start_delay,
            end_delay: self.end_delay,
            iteration_duration: self.iteration_duration.map_or(
                SpecifiedIterationDuration::AUTO,
                SpecifiedIterationDuration::milliseconds,
            ),
            iteration_start: self.iteration_start,
            iteration_count: self.iteration_count,
            fill_mode: self.fill_mode.into(),
            playback_direction: self.playback_direction.into(),
        }
    }
}

impl SavedEasing {
    fn of_effect(effect: &AnimationEffectRecord, writer: &mut Writer<'_>) -> Self {
        let easing = ParsedEasing::from_parts(
            effect.timing_function().as_easing().clone(),
            text_of(effect.timing_function_serialization()),
        );
        <Self as StandsFor<ParsedEasing>>::of(&easing, writer)
    }

    fn make(self) -> Result<ParsedEasing, Refusal> {
        parse_easing_function(&self.text)
            .ok_or_else(|| Refusal::damaged("an animation has an easing that this build does not know"))
    }
}

impl StandsFor<ParsedEasing> for SavedEasing {
    fn of(easing: &ParsedEasing, writer: &mut Writer<'_>) -> Self {
        let text = easing.serialization().clone();
        if !parse_easing_function(&text).is_some_and(|parsed| parsed.is_same_function_as(easing)) {
            writer.refuse(format!("an easing that its text does not say: {}", text.to_utf8()));
        }
        Self { text }
    }

    fn into_field(self, _: &mut Loader<'_>) -> Result<ParsedEasing, Refusal> {
        self.make()
    }
}

impl StandsFor<Vec<(KeyframePropertyName, RetainedStyleValueData)>> for SavedPropertyValues {
    fn of(values: &Vec<(KeyframePropertyName, RetainedStyleValueData)>, writer: &mut Writer<'_>) -> Self {
        let values = values.iter().map(|(property, value)| {
            let property = match property {
                KeyframePropertyName::Id(id) => Utf16String::from_utf8(property_name(*id)),
                KeyframePropertyName::Custom(name) => name.clone(),
            };
            let text = text_of_value(&property, value, value_with_text, writer);
            (property, text)
        });
        Self {
            values: values.collect(),
        }
    }

    fn into_field(self, _: &mut Loader<'_>) -> Result<Vec<(KeyframePropertyName, RetainedStyleValueData)>, Refusal> {
        let values = self.values.into_iter().map(|(property, text)| {
            let (id, value) = value_with_text(&property, &text).ok_or_else(|| unknown_value(&property, &text))?;
            let property = match id {
                property_id::CUSTOM => KeyframePropertyName::Custom(property),
                id => KeyframePropertyName::Id(id),
            };
            Ok((property, value))
        });
        values.collect()
    }
}

/// The text that gives a value of the property back. NB: A transition compares its end value with the one that the style
/// of its element has, so a value that is only nearly the same would start another one.
fn text_of_value(
    property: &Utf16String,
    value: &RetainedStyleValueData,
    value_with_text: fn(&Utf16String, &Utf16String) -> Option<(u16, RetainedStyleValueData)>,
    writer: &mut Writer<'_>,
) -> Utf16String {
    let mut text = value.serialize(SerializationMode::AsWritten);
    if text.is_empty() {
        // NB: A custom property can be empty, and no text at all parses as no value.
        text = Utf16String::from_utf8(" ");
    }
    if !value_with_text(property, &text).is_some_and(|(_, parsed)| parsed == *value) {
        let property = property.to_utf8();
        let text: String = text.to_utf8().chars().take(80).collect();
        writer.refuse(format!(
            "an animated value that its text does not say: {property}: {text}"
        ));
    }
    text
}

fn value_with_text(property: &Utf16String, text: &Utf16String) -> Option<(u16, RetainedStyleValueData)> {
    let (name, id) = property_from_name(property)?;
    parse_declaration_value(id, &name, text, false).map(|value| (id, value))
}

/// As value_with_text(), for the text of a computed value, which has no lengths but absolute ones.
fn computed_value_with_text(property: &Utf16String, text: &Utf16String) -> Option<(u16, RetainedStyleValueData)> {
    let (id, value) = value_with_text(property, text)?;
    let length = FfiLengthResolutionContext::outside_an_element(FfiViewportSize {
        width: 0.0,
        height: 0.0,
    });
    match absolutize_with_element_facts(value.data(), &length, None, &[], None) {
        Some(Absolutized::Changed(computed)) => Some((id, computed)),
        Some(Absolutized::Unchanged) | None => Some((id, value)),
    }
}

fn unknown_value(property: &Utf16String, text: &Utf16String) -> Refusal {
    Refusal::new(format!(
        "this build does not know {}: {} for animations",
        property.to_utf8(),
        text.to_utf8()
    ))
}

fn text_of(text: &RetainedUtf16FlyString) -> Utf16String {
    Utf16String::from_utf16(&text.to_utf16())
}

fn in_milliseconds(time: Option<TimeValue>, writer: &mut Writer<'_>) -> Option<f64> {
    time.map(|time| {
        if time.r#type != TimeValueType::Milliseconds {
            writer.refuse(ANIMATION_THAT_FOLLOWS_A_SCROLL_POSITION);
        }
        time.value
    })
}

fn name_of_pseudo_element(kind: u8, serialization: &RetainedUtf16FlyString, writer: &mut Writer<'_>) -> Utf16String {
    let name = text_of(serialization);
    if !kind_of_pseudo_element(&name).is_ok_and(|parsed| parsed == kind) {
        writer.refuse(format!("an animation of the pseudo-element {}", name.to_utf8()));
    }
    name
}

fn kind_of_pseudo_element(name: &Utf16String) -> Result<u8, Refusal> {
    parse_pseudo_element_selector(name)
        .map(|pseudo_element| pseudo_element.kind())
        .ok_or_else(|| Refusal::damaged("an animation of a pseudo-element that this build does not know"))
}

fn reference_to_element(element: NonNull<c_void>) -> ReferenceToNode {
    // SAFETY: An animation that is alive keeps its owning element and the target of its effect alive.
    ReferenceToNode(unsafe { NodeRef::from_cell_unchecked(element.cast()) })
}

fn expect_element(element: NodeRef) -> Result<(), Refusal> {
    match element.is_element() {
        true => Ok(()),
        false => Err(Refusal::damaged("an animation of a node that is no element")),
    }
}

/// The animations in the lists of an element.
pub struct AnimationsOfElement {
    /// Those whose effects target the element or one of its pseudo-elements.
    pub associated: Vec<AnimationRecordRef>,
    /// Those that the element and its pseudo-elements own, each in the order of its `animation-name`.
    pub css_animations: Vec<AnimationRecordRef>,
    /// The running and completed ones that the element and its pseudo-elements own.
    pub transitions: Vec<AnimationRecordRef>,
}

impl AnimationsOfElement {
    /// None if there are none.
    pub fn of(cx: impl OnMainThread, element: &NodeCell) -> Option<Self> {
        let element = node(cx, element);
        let lists = element.element_animations()?;
        let references = |animations: Vec<AnimationHandle>| {
            let animations = animations.into_iter();
            animations.map(AnimationRecordRef::from_handle).collect::<Vec<_>>()
        };
        let (css_animations, transitions) = lists.css_animations_and_transitions_of_all_owners();
        // NB: No object is ever made for the animation of an SVG animation element, which refuses the page.
        let has_object =
            |animation: &&AnimationHandle| !matches!(animation.borrow().kind(), AnimationKind::Smil { .. });
        let animations = Self {
            associated: references(lists.associated().iter().filter(has_object).cloned().collect()),
            css_animations: references(css_animations),
            transitions: references(transitions),
        };
        let is_empty = animations.associated.is_empty()
            && animations.css_animations.is_empty()
            && animations.transitions.is_empty();
        (!is_empty).then_some(animations)
    }

    /// Gives `element`, which has no style yet, the animations, which have their effects.
    pub fn restore(self, cx: impl OnMainThread, element: &NodeCell) -> Result<(), Refusal> {
        let (mut main_thread, element) = main_thread_and_node(cx, element);
        let cell: NonNull<c_void> = NonNull::from(element.cell()).cast();
        let damaged = || Refusal::damaged("an element has an animation of another one");
        let slot_of = |animation: &AnimationHandle| {
            let owner = animation.borrow().owning_element();
            let owner = owner.filter(|owner| owner.element == cell);
            owner.and_then(|owner| AnimationOwnerSlot::of(owner.pseudo_element))
        };
        let handles = |animations: Vec<AnimationRecordRef>| animations.into_iter().map(AnimationRecordRef::into_handle);

        for animation in handles(self.associated) {
            let effect = animation.borrow().effect().cloned();
            if let Some(effect) = effect {
                if effect.borrow().target_element() != Some(cell) {
                    return Err(damaged());
                }
                associate_with_animation(&mut main_thread, element, &animation);
                invalidate_effect(&effect);
            } else {
                associate_with_animation(&mut main_thread, element, &animation);
            }
        }

        let mut lists = ensure_element_animations(element);
        // SAFETY: The element is live, and nothing else reads its lists until the end of this function.
        let lists = unsafe { lists.as_mut() };
        let mut css_animations_by_slot = BTreeMap::<u8, Vec<AnimationHandle>>::new();
        for animation in handles(self.css_animations) {
            let AnimationOwnerSlot(slot) = slot_of(&animation).ok_or_else(damaged)?;
            animation
                .borrow_mut()
                .css_animation_mut()
                .set_flag(CssAnimationFlag::WaitsForItsDefinition);
            css_animations_by_slot.entry(slot).or_default().push(animation);
        }
        for (slot, animations) in css_animations_by_slot {
            // NB: The style engine hears of them once the style of the element claims them.
            lists.set_css_animations(AnimationOwnerSlot(slot), animations.into_iter(), None);
        }
        for transition in handles(self.transitions) {
            let slot = slot_of(&transition).ok_or_else(damaged)?;
            let (property, generation) = {
                let record = transition.borrow();
                (TransitionProperty::of(&record), record.css_transition().generation)
            };
            if lists.transition(slot, property).is_some() {
                return Err(Refusal::damaged("an element has two transitions of a property"));
            }
            lists.add_transition(slot, transition);
            raise_transition_generation(element.document(), generation);
        }
        request_rendering_update(element.document());
        Ok(())
    }
}

/// Has the animations end that are over, and sends the events that are owed, which no file has.
pub fn update_animations_before_saving(cx: impl OnMainThread, document: &NodeCell) {
    let (mut main_thread, document) = may_run_script_and_node(cx, document);
    update_animations_and_send_events(&mut main_thread, document, current_high_resolution_time(document));
}

/// Refuses the page for the animations of an element that the browser makes again for a loaded page. A CSS animation that
/// is over would run once more, but the style of the new element starts no transition again.
pub(crate) fn refuse_animations_of_element_that_user_agent_makes_again(element: NodeRef, writer: &mut Writer<'_>) {
    let has_animations = element.element_animations().is_some_and(|lists| {
        let (css_animations, _) = lists.css_animations_and_transitions_of_all_owners();
        !lists.associated().is_empty() || !css_animations.is_empty()
    });
    if has_animations {
        writer.refuse("an animation in a part of an element that the browser has made for it");
    }
}

/// The timelines that the document keeps.
pub fn timelines_of(cx: impl OnMainThread, document: &NodeCell) -> Vec<TimelineRecordRef> {
    let (_main_thread, document) = main_thread_and_node(cx, document);
    // SAFETY: The document is live, and the borrow ends here.
    let timelines = unsafe { &*animations_of(document) }.timelines.clone();
    timelines.into_iter().map(TimelineRecordRef).collect()
}

/// The origin time of a document timeline, or none for the default one of its document.
pub fn origin_time_of_document_timeline(timeline: &TimelineRecordRef) -> Option<f64> {
    let TimelineRecordRef(timeline) = timeline;
    let is_default = timeline.ptr_eq(&default_document_timeline(timeline.document()));
    timeline.origin_time().filter(|_| !is_default)
}
