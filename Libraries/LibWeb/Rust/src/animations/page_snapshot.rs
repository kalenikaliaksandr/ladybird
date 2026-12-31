/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a page snapshot has of the CSS animations and transitions of an element. The style of a loaded page makes its
//! CSS animations anew, and where they are then is no more than time that passed: one with an end is at its end, and
//! one without starts over. So a file only names those whose events are still to come, as pages wait for these, and those
//! that are paused, with their times.

use core::ptr::NonNull;
use libsnapshot_rust::Obstacle;

use ak::Utf16String;

use super::animated_style_updates::animations_of;
use super::animation::{
    AnimationHandle, AnimationKind, CSS_ANIMATION_PLAY_STATE_PAUSED, CssTransitionState, OwningElement, TransitionPhase,
};
use super::animation_frame::append_pending_animation_event;
use super::bindings_api::parse_pseudo_element_selector;
use super::compositor_update::set_needs_animated_style_update;
use super::css_events::FfiCssEventType;
use super::effect::{EffectFlag, resolve_effect_timing};
use super::ffi::{prepare_to_observe_css_animation_events, pseudo_element_serialization};
use super::host_effects::{AnimationRoots, PlaybackEventType, perform_host_effects};
use super::pending_animation_events::{
    FfiPendingAnimationEvent, PendingAnimationEvent, PendingAnimationEventKind, TimeEventType,
};
use super::procedures;
use super::timeline::TimelineUpdate;
use super::timeline_host::{default_document_timeline, task_generation, update_current_time_from_layout};
use super::timing::time_value::{max, min};
use super::timing::{
    self, AnimationEffectPhase, AnimationPlayState, FillMode, OptionalTimeValue, TimeValue, TimeValueType,
};
use crate::css::property_metadata::{property_id, property_id_from_name};
use crate::css::retained_fly_string::RetainedUtf16FlyString;
use crate::css::style_value::RetainedStyleValueData;
use crate::dom::bindings::main_thread_and_node;
use crate::dom::document::{current_high_resolution_time, request_rendering_update};
use crate::dom::node::NodeCell;
use crate::dom::node_ref::NodeRef;
use crate::stage::OnMainThread;
use libwebcommon_rust::high_resolution_time::clocks::unsafe_shared_current_time;

/// A CSS animation with an event still to come that time alone brings: it has an end and has not ended, or it has not
/// begun.
pub struct UnfinishedCssAnimation {
    /// The pseudo-element, or the empty string for the element itself.
    pub pseudo_element: Utf16String,
    pub name: Utf16String,
    /// Its position in the computed value of `animation-name`.
    pub position: u32,
    /// Whether its animationstart event was fired.
    pub has_begun: bool,
}

/// A CSS animation that `animation-play-state` holds.
pub struct PausedCssAnimation {
    pub pseudo_element: Utf16String,
    pub name: Utf16String,
    pub position: u32,
    /// In milliseconds, or in percent of a timeline that follows a scroll position.
    pub current_time: f64,
    pub is_percentage: bool,
    /// Whether it follows the scroll position again once it runs.
    pub auto_align_start_time: bool,
}

/// A CSS transition whose events were not all fired.
pub struct UnfinishedCssTransition {
    pub pseudo_element: Utf16String,
    pub property: Utf16String,
    /// The types of the events still to come, with their elapsed times in seconds.
    pub events_to_come: Vec<(&'static str, f64)>,
}

pub struct SavedCssAnimations {
    pub unfinished: Vec<UnfinishedCssAnimation>,
    pub paused: Vec<PausedCssAnimation>,
    pub transitions: Vec<UnfinishedCssTransition>,
}

const TRANSITION_EVENTS: [(FfiCssEventType, &str); 3] = [
    (FfiCssEventType::TransitionRun, "transitionrun"),
    (FfiCssEventType::TransitionStart, "transitionstart"),
    (FfiCssEventType::TransitionEnd, "transitionend"),
];

/// The type of an event of a transition by its name in a file.
pub fn transition_event_of_name(name: &str) -> Option<&'static str> {
    TRANSITION_EVENTS
        .iter()
        .find(|(_, other)| *other == name)
        .map(|(_, name)| *name)
}

fn css_animations(element: NodeRef) -> Vec<AnimationHandle> {
    let mut all = Vec::new();
    if let Some(animations) = element.element_animations() {
        let mut slot = None;
        while let Some((next, of_owner)) = animations.css_animations_after(slot) {
            slot = Some(next);
            all.extend(of_owner);
        }
    }
    all
}

fn to_utf16_string(string: &RetainedUtf16FlyString) -> Utf16String {
    Utf16String::from_utf16(&string.to_utf16())
}

fn pseudo_element_of(animation: &AnimationHandle) -> Utf16String {
    let owner = animation.borrow().owning_element();
    let serialization = pseudo_element_serialization(owner.and_then(|owner| owner.pseudo_element));
    if serialization.raw() == 0 {
        Utf16String::default()
    } else {
        to_utf16_string(&serialization)
    }
}

fn follows_document_timeline(element: NodeRef, animation: &AnimationHandle) -> bool {
    let document = NonNull::from(element.document().cell()).cast();
    animation
        .borrow()
        .timeline()
        .is_none_or(|timeline| timeline.ptr_eq(&default_document_timeline(document)))
}

fn has_timeline(animation: &AnimationHandle) -> bool {
    animation.borrow().timeline().is_some()
}

/// Whether the animation was ready while its timeline had a time, which it no longer has. A new animation stays pending on
/// such a timeline.
fn is_ready_on_inactive_timeline(animation: &AnimationHandle) -> bool {
    let record = animation.borrow();
    !record.playback().pending()
        && !record.playback().is_idle_at_any_timeline_time()
        && record
            .timeline()
            .is_some_and(|timeline| timeline.current_time().is_none())
}

fn is_endless(animation: &AnimationHandle) -> bool {
    let effect = animation.borrow().effect().cloned();
    effect.is_some_and(|effect| timing::end_time(&effect.borrow().timing()).value.is_infinite())
}

/// The phase and the iteration that the animation is in now.
fn phase_and_iteration_of_now(animation: &AnimationHandle) -> (AnimationEffectPhase, f64) {
    let (effect, local_time) = {
        let record = animation.borrow();
        (record.effect().cloned(), record.current_time())
    };
    let Some(effect) = effect else {
        return (AnimationEffectPhase::Idle, 0.0);
    };
    let fill_mode = effect.borrow().timing().fill_mode;
    let resolved = resolve_effect_timing(&effect, local_time, fill_mode, Some(animation), false);
    (resolved.phase, resolved.current_iteration.unwrap_or(0.0))
}

/// The phase that the page knows of by the events it was sent.
fn phase_by_events(animation: &AnimationHandle) -> AnimationEffectPhase {
    let effect = animation.borrow().effect().cloned();
    let Some(effect) = effect else {
        return AnimationEffectPhase::Idle;
    };
    // NB: Without listeners, frames do not look at what events there would be.
    if effect.borrow().has_flag(EffectFlag::PerFrameAnimationTickWasSkipped) {
        return phase_and_iteration_of_now(animation).0;
    }
    effect.borrow().previous_phase
}

/// The CSS animations and transitions of `element`, if it has any, or what of them a file has no place for.
pub fn saved_css_animations(cx: impl OnMainThread, element: &NodeCell) -> Result<Option<SavedCssAnimations>, Obstacle> {
    let (_main_thread, element) = main_thread_and_node(cx, element);
    let animations = css_animations(element);
    let transitions = element
        .element_animations()
        .map(|animations| animations.transitions_of_all_owners())
        .unwrap_or_default();
    let mut saved = SavedCssAnimations {
        unfinished: Vec::new(),
        paused: Vec::new(),
        transitions: Vec::new(),
    };
    for animation in &animations {
        let (name, position, flags, playback_rate, is_paused, current_time) = {
            let record = animation.borrow();
            let state = record.css_animation();
            (
                to_utf16_string(&state.name),
                state.name_index,
                state.flags,
                record.playback().playback_rate,
                state.last_css_play_state == Some(CSS_ANIMATION_PLAY_STATE_PAUSED),
                record.current_time(),
            )
        };
        let effect_is_as_declared = animation
            .borrow()
            .effect()
            .is_some_and(|effect| effect.borrow().is_as_css_declares_it());
        if flags != 0 || playback_rate != 1.0 || !effect_is_as_declared {
            return Err("a CSS animation that script changed".into());
        }
        if !has_timeline(animation) {
            if animation.borrow().playback().is_idle_at_any_timeline_time() {
                continue;
            }
            return Err("a CSS animation with a time, but without a timeline".into());
        }
        let phase = phase_by_events(animation);
        if !follows_document_timeline(element, animation) {
            if is_ready_on_inactive_timeline(animation) {
                return Err("a CSS animation whose timeline is no longer active".into());
            }
            if phase != phase_and_iteration_of_now(animation).0 {
                return Err(Obstacle::that_passes(
                    "events of a CSS animation that are still to be delivered",
                ));
            }
        }
        if is_paused && let Some(current_time) = current_time {
            saved.paused.push(PausedCssAnimation {
                pseudo_element: pseudo_element_of(animation),
                name: name.clone(),
                position,
                current_time: current_time.value,
                is_percentage: current_time.r#type == TimeValueType::Percentage,
                auto_align_start_time: animation.borrow().auto_align_start_time,
            });
        }
        if !follows_document_timeline(element, animation) {
            // NB: The scroll position says where one is that is not paused, unless script gave it another time.
            let is_aligned = animation.borrow().auto_align_start_time;
            if !is_paused && !is_aligned && !animation.borrow().playback().is_idle_at_any_timeline_time() {
                return Err("a CSS animation that script changed".into());
            }
            continue;
        }
        let has_begun = matches!(phase, AnimationEffectPhase::Active | AnimationEffectPhase::After);
        if !has_begun || (!is_endless(animation) && phase != AnimationEffectPhase::After) {
            saved.unfinished.push(UnfinishedCssAnimation {
                pseudo_element: pseudo_element_of(animation),
                name,
                position,
                has_begun,
            });
        }
    }
    for transition in &transitions {
        if script_changed_transition(element, transition) {
            return Err("a CSS transition that script changed".into());
        }
        let events_to_come = events_to_come_of_transition(transition);
        if !events_to_come.is_empty() {
            saved.transitions.push(UnfinishedCssTransition {
                pseudo_element: pseudo_element_of(transition),
                property: Utf16String::from_utf16(&transition.borrow().css_transition().property_name()),
                events_to_come,
            });
        }
    }
    Ok((!animations.is_empty() || !saved.transitions.is_empty()).then_some(saved))
}

/// Whether time does not bring the transition to an end from which the element has the style that it led to.
fn script_changed_transition(element: NodeRef, transition: &AnimationHandle) -> bool {
    let record = transition.borrow();
    if record.playback().is_idle_at_any_timeline_time() {
        return false;
    }
    if !has_timeline(transition) || !follows_document_timeline(element, transition) {
        return true;
    }
    let ends_with_style_of_element = record.effect().is_none_or(|effect| {
        let effect = effect.borrow();
        let timing = effect.timing();
        matches!(timing.fill_mode, FillMode::Backwards) && timing::end_time(&timing).value.is_finite()
    });
    record.play_state() == AnimationPlayState::Paused
        || record.playback().playback_rate <= 0.0
        || !ends_with_style_of_element
}

/// https://drafts.csswg.org/css-transitions-2/#event-dispatch
/// The events that the transition still sends if it runs to its end.
fn events_to_come_of_transition(transition: &AnimationHandle) -> Vec<(&'static str, f64)> {
    let record = transition.borrow();
    let phase = record.css_transition().previous_phase;
    let is_canceled = record.playback().is_idle_at_any_timeline_time();
    if is_canceled || phase == TransitionPhase::After {
        return Vec::new();
    }
    let Some(effect_timing) = record.effect().map(|effect| effect.borrow().timing()) else {
        return Vec::new();
    };
    let zero = TimeValue::milliseconds(0.0);
    let active_duration = timing::active_duration(&effect_timing);
    let interval_start = max(min(-effect_timing.start_delay, active_duration), zero).value / 1000.0;
    let interval_end = max(
        min(
            timing::end_time(&effect_timing) - effect_timing.start_delay,
            active_duration,
        ),
        zero,
    )
    .value
        / 1000.0;
    let mut events = Vec::new();
    if phase == TransitionPhase::Idle {
        events.push(("transitionrun", interval_start));
    }
    if phase != TransitionPhase::Active {
        events.push(("transitionstart", interval_start));
    }
    events.push(("transitionend", interval_end));
    events
}

fn seek_to(animation: &AnimationHandle, time: TimeValue) {
    if let Ok(((), effects)) = procedures::run(animation, |procedures| procedures.set_current_time(Some(time))) {
        perform_host_effects(effects);
    }
}

/// Brings an animation to its end, of which the page has heard. It tells the object of the animation at once, as nobody
/// can have asked for that yet.
fn finish_again(animation: &AnimationHandle) {
    if let Ok(((), effects)) = procedures::run(animation, |procedures| procedures.finish_an_animation()) {
        perform_host_effects(effects);
    }
}

fn set_phase_by_events(animation: &AnimationHandle, phase: AnimationEffectPhase, iteration: f64) {
    if let Some(effect) = animation.borrow().effect() {
        let mut effect = effect.borrow_mut();
        effect.previous_phase = phase;
        effect.previous_current_iteration = iteration;
        effect.set_flag(EffectFlag::PerFrameAnimationTickWasSkipped, false);
    }
}

/// Puts the CSS animations that the style of `element` just made to where time has brought them, and has the events that
/// are still to come sent. Those that the page was sent already are not sent again.
pub fn restore_css_animations(cx: impl OnMainThread, element: &NodeCell, saved: SavedCssAnimations) {
    let (_main_thread, element) = main_thread_and_node(cx, element);
    for animation in css_animations(element) {
        if !has_timeline(&animation) {
            continue;
        }
        let (name, position) = {
            let record = animation.borrow();
            let state = record.css_animation();
            (to_utf16_string(&state.name), state.name_index)
        };
        let pseudo_element = pseudo_element_of(&animation);
        let paused = saved
            .paused
            .iter()
            .find(|saved| saved.position == position && saved.name == name && saved.pseudo_element == pseudo_element);
        if !follows_document_timeline(element, &animation) {
            if let Some(paused) = paused.filter(|paused| paused.is_percentage) {
                seek_to(&animation, TimeValue::percentage(paused.current_time));
                animation.borrow_mut().auto_align_start_time = paused.auto_align_start_time;
            }
            if let Some(effect) = animation.borrow().effect() {
                effect
                    .borrow_mut()
                    .set_flag(EffectFlag::PerFrameAnimationTickWasSkipped, true);
            }
            continue;
        }
        let (start_delay, end) = {
            let record = animation.borrow();
            let Some(timing) = record.effect().map(|effect| effect.borrow().timing()) else {
                continue;
            };
            (timing.start_delay, timing::end_time(&timing))
        };
        if start_delay.r#type != TimeValueType::Milliseconds {
            continue;
        }
        let unfinished = saved
            .unfinished
            .iter()
            .find(|saved| saved.position == position && saved.name == name && saved.pseudo_element == pseudo_element);
        let is_endless = end.value.is_infinite();
        let has_begun = unfinished.is_none_or(|unfinished| unfinished.has_begun);
        let has_ended = !is_endless && unfinished.is_none();
        if let Some(paused) = paused.filter(|paused| !paused.is_percentage) {
            seek_to(&animation, TimeValue::milliseconds(paused.current_time));
        } else if has_ended {
            finish_again(&animation);
        } else if !is_endless {
            seek_to(&animation, end);
        } else if has_begun {
            seek_to(&animation, max(start_delay, TimeValue::milliseconds(0.0)));
        } else {
            continue;
        }
        let (phase, iteration) = phase_and_iteration_of_now(&animation);
        let was_told_of_phase_of_now = has_begun && phase != AnimationEffectPhase::After;
        if has_ended || was_told_of_phase_of_now {
            set_phase_by_events(&animation, phase, iteration);
        } else if has_begun {
            set_phase_by_events(&animation, AnimationEffectPhase::Active, 0.0);
        } else {
            set_phase_by_events(&animation, AnimationEffectPhase::Idle, 0.0);
        }
    }
    for transition in saved.transitions {
        send_events_of_transition(element, &transition);
    }
    request_rendering_update(element.document());
}

/// The CSS animations of a loaded document that follow a scroll position are at that position, and the page knows.
pub fn finish_restoring_css_animations(cx: impl OnMainThread, document: &NodeCell) {
    let (_main_thread, document) = main_thread_and_node(cx, document);
    prepare_to_observe_css_animation_events(document);
}

/// Has the timelines of a loaded document count from its time origin before its first frame, as they did when it was saved.
pub fn update_document_timelines_to_now(cx: impl OnMainThread, document: &NodeCell) {
    let (_main_thread, document) = main_thread_and_node(cx, document);
    let now = current_high_resolution_time(document);
    // SAFETY: The document is live, and the borrow ends here.
    unsafe { &mut *animations_of(document) }.last_frame_timestamp = Some(now);
    // NB: No animation is associated with the timeline yet.
    default_document_timeline(NonNull::from(document.cell()).cast()).update_current_time(
        TimelineUpdate::Timestamp(now),
        task_generation(),
        false,
        || {},
    );
}

/// Has the style of a loaded document show its animations that follow a scroll position. When its style was computed
/// first, there was no layout yet to tell the position from, and the next frame finds that the page saw it already.
pub fn sample_scroll_driven_animations(cx: impl OnMainThread, document: &NodeCell) {
    let (_main_thread, document) = main_thread_and_node(cx, document);
    // SAFETY: The document is live, and the borrow ends here.
    let timelines = unsafe { &*animations_of(document) }.timelines.clone();
    for timeline in timelines.iter().filter(|timeline| timeline.borrow().scroll().is_some()) {
        AnimationRoots::scope(|roots| update_current_time_from_layout(timeline, false, roots));
        let animations: Vec<_> = timeline.associated_animations().borrow().iter().collect();
        for animation in animations {
            if let Some(effect) = animation.borrow().effect() {
                set_needs_animated_style_update(effect);
            }
        }
    }
}

/// Whether the document has events of animations to dispatch in its next frame.
pub fn has_animation_events_to_dispatch(cx: impl OnMainThread, document: &NodeCell) -> bool {
    let (_main_thread, document) = main_thread_and_node(cx, document);
    // SAFETY: The document is live, and the borrow ends here.
    !unsafe { &*animations_of(document) }.pending_events.is_empty()
}

/// The transition itself is over: the element has the style that it led to.
fn send_events_of_transition(element: NodeRef, saved: &UnfinishedCssTransition) {
    let property_name = saved.property.to_utf16();
    let Some(property_id) = property_id_from_name(&property_name) else {
        return;
    };
    let is_custom = property_id == property_id::CUSTOM;
    let pseudo_element = if saved.pseudo_element.is_empty() {
        None
    } else {
        let Some(pseudo_element) = parse_pseudo_element_selector(&saved.pseudo_element) else {
            return;
        };
        Some(pseudo_element.kind())
    };
    let transition = AnimationHandle::new(AnimationKind::CssTransition(CssTransitionState {
        custom_property_name: if is_custom {
            RetainedUtf16FlyString::from_utf16(&property_name)
        } else {
            RetainedUtf16FlyString::none()
        },
        generation: 0,
        start_time: 0.0,
        start_value: RetainedStyleValueData::none(),
        end_value: RetainedStyleValueData::none(),
        reversing_adjusted_start_value: RetainedStyleValueData::none(),
        reversing_shortening_factor: 1.0,
        property_id,
        previous_phase: TransitionPhase::After,
        provisional: false,
        initial_ready_time: None,
        adopted_from_lane: false,
        dropped_by_style: false,
        revived_by_script: false,
        effect_started_with: None,
    }));
    transition.borrow_mut().set_owning_element(Some(OwningElement {
        element: NonNull::from(element.cell()).cast(),
        pseudo_element,
    }));
    for (name, elapsed_time) in &saved.events_to_come {
        let Some((css_event_type, _)) = TRANSITION_EVENTS.iter().find(|(_, other)| other == name) else {
            continue;
        };
        append_pending_animation_event(
            element.document(),
            PendingAnimationEvent {
                animation: transition.clone(),
                event: FfiPendingAnimationEvent {
                    kind: PendingAnimationEventKind::Css,
                    css_event_type: *css_event_type,
                    playback_event_type: PlaybackEventType::Finish,
                    time_event_type: TimeEventType::Begin,
                    detail: 0,
                    elapsed_time: *elapsed_time,
                    current_time: OptionalTimeValue::UNRESOLVED,
                    timeline_time: OptionalTimeValue::UNRESOLVED,
                    scheduled_event_time: None.into(),
                    unsafe_creation_time: unsafe_shared_current_time(),
                },
            },
        );
    }
}
