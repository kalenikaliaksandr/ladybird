/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! CSS animations, and what of animations a file has no place for yet: those of script, and transitions.

use ak::{Utf16FlyString, Utf16String};
use libweb_rust::animation_snapshot::{SavedCssAnimation, animation_phase_of_name, saved_css_animations};
use libweb_rust::dom::node_ref::NodeRef;

use super::groups::{Group, NOTHING};
use super::parts::{NodePart, fly_to_utf8, part};
use super::prelude::*;
use super::restore_css_animations_later;
use crate::bindings::world::on_main_thread;

pub(super) const GROUP: Group = Group {
    node_parts: &[part::<CssAnimations>()],
    made_again: &["DocumentTimeline"],
    ..NOTHING
};

/// https://drafts.csswg.org/css-animations-2/#the-CSSAnimation-interface
#[derive(Snapshot)]
struct CssAnimation {
    #[snapshot("pseudo-element")]
    pseudo_element: Utf16String,
    #[snapshot("animationName")]
    name: Utf16String,
    /// In milliseconds since the time origin of the document.
    #[snapshot("start time")]
    start_time: Option<f64>,
    #[snapshot("hold time")]
    hold_time: Option<f64>,
    #[snapshot("phase of the last event")]
    phase: Utf16FlyString,
    #[snapshot("iteration of the last event")]
    iteration: f64,
}

#[derive(Snapshot)]
struct CssAnimations {
    #[snapshot("animations")]
    animations: Vec<CssAnimation>,
}

impl NodePart for CssAnimations {
    const NAME: &'static str = "CSS animations";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !node.is_element() {
            return None;
        }
        let saved = saved_css_animations(on_main_thread(writer.vm()), node.cell()).unwrap_or_else(|what| {
            writer.refuse(what);
            Vec::new()
        });
        let animations = saved.into_iter().map(|animation| CssAnimation {
            pseudo_element: animation.pseudo_element,
            name: animation.name,
            start_time: animation.start_time,
            hold_time: animation.hold_time,
            phase: Utf16FlyString::from_utf8(animation.phase),
            iteration: animation.iteration,
        });
        let animations: Vec<_> = animations.collect();
        (!animations.is_empty()).then_some(Self { animations })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let mut saved = Vec::with_capacity(self.animations.len());
        for animation in self.animations {
            let phase = fly_to_utf8(&animation.phase);
            saved.push(SavedCssAnimation {
                pseudo_element: animation.pseudo_element,
                name: animation.name,
                start_time: animation.start_time,
                hold_time: animation.hold_time,
                phase: animation_phase_of_name(&phase)
                    .ok_or_else(|| Refusal::unknown_choice("phase of an animation", &phase))?,
                iteration: animation.iteration,
            });
        }
        restore_css_animations_later(loader, node, saved);
        Ok(())
    }
}
