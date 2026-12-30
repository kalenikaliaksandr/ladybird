/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Where the CSS animations of an element are, for page snapshots. The style of the element makes the animations again.

use core::ptr::NonNull;

use ak::Utf16String;

use super::animation::{AnimationHandle, AnimationKind, AnimationRecord};
use super::ffi::{perform_host_effects, web_animation_perform_host_effect};
use super::procedures;
use super::timeline_host::default_document_timeline;
use super::timing::{AnimationEffectPhase, AnimationPlayState, TimeValue, TimeValueType};
use crate::dom::bindings::main_thread_and_node;
use crate::dom::node::NodeCell;
use crate::dom::node_ref::NodeRef;
use crate::stage::OnMainThread;

/// https://drafts.csswg.org/css-animations-2/#the-CSSAnimation-interface
/// The times are in milliseconds, and those of the timeline count from the time origin of the document.
pub struct SavedCssAnimation {
    /// The pseudo-element, or the empty string for the element itself.
    pub pseudo_element: Utf16String,
    pub name: Utf16String,
    pub start_time: Option<f64>,
    pub hold_time: Option<f64>,
    /// The phase and the iteration that events were last dispatched for: "before", "active", "after" or "idle".
    pub phase: &'static str,
    pub iteration: f64,
}

const PHASES: [(AnimationEffectPhase, &str); 4] = [
    (AnimationEffectPhase::Before, "before"),
    (AnimationEffectPhase::Active, "active"),
    (AnimationEffectPhase::After, "after"),
    (AnimationEffectPhase::Idle, "idle"),
];

pub fn animation_phase_of_name(name: &str) -> Option<&'static str> {
    PHASES.iter().find(|(_, other)| *other == name).map(|(_, name)| *name)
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

fn pseudo_element_and_name(record: &AnimationRecord) -> Option<(Utf16String, Utf16String)> {
    let AnimationKind::CssAnimation(state) = record.kind() else {
        return None;
    };
    let pseudo_element = record.effect().map(|effect| {
        let effect = effect.borrow();
        effect
            .pseudo_element()
            .map(|pseudo_element| Utf16String::from_utf16(&pseudo_element.serialization.to_utf16()))
    });
    Some((
        pseudo_element.flatten().unwrap_or_default(),
        Utf16String::from_utf16(&state.name.to_utf16()),
    ))
}

/// The CSS animations of `element` that have begun, or what of them a file has no place for.
pub fn saved_css_animations(cx: impl OnMainThread, element: &NodeCell) -> Result<Vec<SavedCssAnimation>, &'static str> {
    let (_main_thread, element) = main_thread_and_node(cx, element);
    if element
        .element_animations()
        .is_some_and(|animations| animations.has_running_transitions())
    {
        return Err("a CSS transition that is under way");
    }
    let mut saved = Vec::new();
    for animation in css_animations(element) {
        let record = animation.borrow();
        let (Some((pseudo_element, name)), AnimationKind::CssAnimation(state)) =
            (pseudo_element_and_name(&record), record.kind())
        else {
            continue;
        };
        if state.flags != 0 {
            return Err("a CSS animation that script changed");
        }
        let is_of_document_timeline = record.timeline().is_none_or(|timeline| {
            timeline.ptr_eq(&default_document_timeline(
                NonNull::from(element.document().cell()).cast(),
            ))
        });
        if !is_of_document_timeline {
            return Err("a CSS animation that follows a scroll or view timeline");
        }
        let playback = record.playback();
        let milliseconds = |time: Option<TimeValue>| {
            time.filter(|time| time.r#type == TimeValueType::Milliseconds)
                .map(|time| time.value)
        };
        let (start_time, hold_time) = (
            milliseconds(playback.start_time.get()),
            milliseconds(playback.hold_time.get()),
        );
        // NB: One that is still to begin begins in the loaded page.
        if start_time.is_none() && playback.has_pending_play_task {
            continue;
        }
        let Some(effect) = record.effect() else {
            continue;
        };
        let effect = effect.borrow();
        let (_, phase) = PHASES
            .iter()
            .find(|(phase, _)| *phase == effect.previous_phase)
            .expect("all phases have names");
        saved.push(SavedCssAnimation {
            pseudo_element,
            name,
            start_time,
            hold_time,
            phase,
            iteration: effect.previous_current_iteration,
        });
    }
    Ok(saved)
}

/// Puts the CSS animations that the style of `element` just made to where they were, without the events of beginning.
pub fn restore_css_animations(cx: impl OnMainThread, element: &NodeCell, saved: &[SavedCssAnimation]) {
    let (_main_thread, element) = main_thread_and_node(cx, element);
    let mut saved: Vec<_> = saved.iter().collect();
    for animation in css_animations(element) {
        let key = pseudo_element_and_name(&animation.borrow());
        let Some(index) = saved.iter().position(|saved| {
            key.as_ref()
                .is_some_and(|(pseudo_element, name)| *pseudo_element == saved.pseudo_element && *name == saved.name)
        }) else {
            continue;
        };
        let saved = saved.remove(index);
        let effect = animation.borrow().effect().cloned();
        if let Some(effect) = effect {
            let mut effect = effect.borrow_mut();
            if let Some((phase, _)) = PHASES.iter().find(|(_, name)| *name == saved.phase) {
                effect.previous_phase = *phase;
            }
            effect.previous_current_iteration = saved.iteration;
        }
        let result = procedures::run(&animation, |procedures| {
            procedures.restore_times(
                saved.start_time.map(TimeValue::milliseconds),
                saved.hold_time.map(TimeValue::milliseconds),
            );
            Ok(())
        });
        if let Ok(((), effects)) = result {
            perform_host_effects(effects, web_animation_perform_host_effect);
        }
    }
}

/// Whether the transition has neither ended nor been canceled.
pub(super) fn is_under_way(transition: &AnimationHandle) -> bool {
    let transition = transition.borrow();
    transition.play_state() != AnimationPlayState::Idle && !transition.playback().is_finished
}
