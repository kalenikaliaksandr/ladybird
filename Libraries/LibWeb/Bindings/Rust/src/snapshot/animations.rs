/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! CSS animations and transitions, SVG animations, and what script animates.

use ak::{Utf16FlyString, Utf16String};
use libjs_rust::api::snapshot::GcCell;
use libjs_rust::api::{DeferGc, EmbedderCell, Realm, Vm};
use libweb_rust::animation_snapshot::{self, SavedCssAnimations};
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedSvgAnimation, SavedSvgTimeline};

use super::groups::{Group, NOTHING, RealmOfObjects, all_of, object};
use super::interfaces::{interface, wrappers_in_every_world};
use super::parts::{NodePart, fly_to_utf8, part};
use super::prelude::*;
use super::restore_css_animations_later;
use crate::animations::animation::Animation;
use crate::animations::animation_timeline::AnimationTimeline;
use crate::animations::document_timeline::DocumentTimeline;
use crate::animations::keyframe_effect::KeyframeEffect;
use crate::animations::scroll_timeline::ScrollTimeline;
use crate::animations::view_timeline::ViewTimeline;
use crate::bindings::interface::{Interface, Ref, Wrapped};
use crate::bindings::world::on_main_thread;
use crate::css::css_animation::CSSAnimation;
use crate::css::css_transition::CSSTransition;
use crate::dom::document::CppDocument;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<Animation>("Animation"),
        interface::<DocumentTimeline>("DocumentTimeline"),
        interface::<KeyframeEffect>("KeyframeEffect"),
        interface::<ScrollTimeline>("ScrollTimeline"),
        interface::<ViewTimeline>("ViewTimeline"),
    ],
    node_parts: &[part::<CssAnimations>(), part::<SvgAnimation>(), part::<SvgTimeline>()],
    kept_by_standards: &[
        // NB: One is alive for as long as it is in effect, or has something to tell script.
        all_of::<Animation>(),
    ],
    realms: &[
        RealmOfObjects {
            class: || <EmbedderCell<Wrapped<DocumentTimeline>> as GcCell>::CLASS,
            realm_of: |cell| Some(realm_of_timeline(object::<DocumentTimeline>(cell).timeline())),
        },
        RealmOfObjects {
            class: || <EmbedderCell<Wrapped<ScrollTimeline>> as GcCell>::CLASS,
            realm_of: |cell| Some(realm_of_timeline(object::<ScrollTimeline>(cell).timeline())),
        },
        RealmOfObjects {
            class: || <EmbedderCell<Wrapped<ViewTimeline>> as GcCell>::CLASS,
            realm_of: |cell| {
                Some(realm_of_timeline(
                    object::<ViewTimeline>(cell).scroll_timeline().timeline(),
                ))
            },
        },
    ],
    made_again: &[
        // NB: The style of an element makes its CSS animations again.
        "CSSAnimation",
        "CSSTransition",
        // NB: An animation has its timeline. No other one does anything.
        "DocumentTimeline",
        // NB: Those of other animations are written with them.
        "KeyframeEffect",
        "ScrollTimeline",
        "ViewTimeline",
    ],
    what_would_be_lost: &[
        ("CSSAnimation", |cell| {
            let animation = object::<CSSAnimation>(cell);
            let lost = animation.what_would_be_lost_with_css_animation();
            lost.or_else(|| properties_of_script(animation)).map(str::to_string)
        }),
        ("CSSTransition", |cell| {
            let transition = object::<CSSTransition>(cell);
            let lost = transition.what_would_be_lost_with_css_animation();
            lost.or_else(|| properties_of_script(transition)).map(str::to_string)
        }),
        ("KeyframeEffect", |cell| {
            let effect = object::<KeyframeEffect>(cell);
            let lost = (!effect.is_of_css()).then_some("a KeyframeEffect that nothing refers to");
            lost.or_else(|| properties_of_script(effect)).map(str::to_string)
        }),
    ],
    ..NOTHING
};

fn realm_of_timeline(timeline: &AnimationTimeline) -> Gc<Realm> {
    // SAFETY: A timeline keeps its document alive.
    unsafe { CppDocument::from_raw(timeline.record().document().as_ptr()) }
        .relevant_settings_object()
        .realm()
}

/// Whether script gave an object that goes with a CSS animation properties of its own, which it finds again by
/// getAnimations().
fn properties_of_script<T: Interface>(object: Ref<T>) -> Option<&'static str> {
    let vm = Vm::of_this_thread();
    let has_properties = DeferGc::scope(vm, |defer_gc| {
        let wrappers = wrappers_in_every_world(vm, defer_gc, object);
        wrappers.iter().any(|wrapper| wrapper.shape().property_count() > 0)
    });
    has_properties.then_some("own properties of the object of a CSS animation or transition")
}

/// The CSS animations and transitions of an element. Its style makes the animations again, one with an end at its end and
/// one without at its start, so this names only the ones with events that the page has still to be sent, and paused ones.
/// https://drafts.csswg.org/css-animations-2/#event-dispatch
#[derive(Snapshot)]
pub(super) struct CssAnimations {
    #[snapshot("animations with events to come")]
    animations: Vec<UnfinishedCssAnimation>,
    #[snapshot("paused animations")]
    paused: Vec<PausedCssAnimation>,
    #[snapshot("transitions with events to come")]
    transitions: Vec<UnfinishedCssTransition>,
}

/// https://drafts.csswg.org/css-animations-2/#the-CSSAnimation-interface
#[derive(Snapshot)]
struct UnfinishedCssAnimation {
    #[snapshot("pseudo-element")]
    pseudo_element: Utf16String,
    #[snapshot("animationName")]
    name: Utf16String,
    #[snapshot("position in animation-name")]
    position: u32,
    #[snapshot("animationstart was fired")]
    has_begun: bool,
}

/// https://drafts.csswg.org/css-animations/#animation-play-state
#[derive(Snapshot)]
struct PausedCssAnimation {
    #[snapshot("pseudo-element")]
    pseudo_element: Utf16String,
    #[snapshot("animationName")]
    name: Utf16String,
    #[snapshot("position in animation-name")]
    position: u32,
    #[snapshot("currentTime")]
    current_time: FiniteNumber,
    /// https://drafts.csswg.org/scroll-animations-1/#progress
    #[snapshot("currentTime is a percentage")]
    is_percentage: bool,
    /// https://drafts.csswg.org/web-animations-2/#auto-align-start-time
    #[snapshot("auto align start time")]
    auto_align_start_time: bool,
}

/// https://drafts.csswg.org/css-transitions-2/#the-CSSTransition-interface
#[derive(Snapshot)]
struct UnfinishedCssTransition {
    #[snapshot("pseudo-element")]
    pseudo_element: Utf16String,
    #[snapshot("propertyName")]
    property: Utf16String,
    #[snapshot("events to come")]
    events_to_come: Vec<TransitionEventToCome>,
}

/// https://drafts.csswg.org/css-transitions/#interface-transitionevent
#[derive(Snapshot)]
struct TransitionEventToCome {
    #[snapshot("type")]
    r#type: Utf16FlyString,
    #[snapshot("elapsedTime")]
    elapsed_time: NumberButNan,
}

impl NodePart for CssAnimations {
    const NAME: &'static str = "CSS animations";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let saved = animation_snapshot::saved_css_animations(on_main_thread(writer.vm()), node.cell());
        let SavedCssAnimations {
            unfinished,
            paused,
            transitions,
        } = saved.unwrap_or_else(|what| {
            writer.refuse(what);
            None
        })?;
        Some(Self {
            animations: unfinished
                .into_iter()
                .map(|animation| UnfinishedCssAnimation {
                    pseudo_element: animation.pseudo_element,
                    name: animation.name,
                    position: animation.position,
                    has_begun: animation.has_begun,
                })
                .collect(),
            paused: paused
                .into_iter()
                .map(|animation| PausedCssAnimation {
                    pseudo_element: animation.pseudo_element,
                    name: animation.name,
                    position: animation.position,
                    current_time: FiniteNumber(animation.current_time),
                    is_percentage: animation.is_percentage,
                    auto_align_start_time: animation.auto_align_start_time,
                })
                .collect(),
            transitions: transitions
                .into_iter()
                .map(|transition| UnfinishedCssTransition {
                    pseudo_element: transition.pseudo_element,
                    property: transition.property,
                    events_to_come: transition
                        .events_to_come
                        .into_iter()
                        .map(|(name, elapsed_time)| TransitionEventToCome {
                            r#type: Utf16FlyString::from_utf8(name),
                            elapsed_time: NumberButNan(elapsed_time),
                        })
                        .collect(),
                })
                .collect(),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let saved = self.into_saved()?;
        restore_css_animations_later(loader, node, None, saved);
        Ok(())
    }
}

impl CssAnimations {
    pub(super) fn into_saved(self) -> Result<SavedCssAnimations, Refusal> {
        let mut transitions = Vec::with_capacity(self.transitions.len());
        for transition in self.transitions {
            let mut events_to_come = Vec::with_capacity(transition.events_to_come.len());
            for event in transition.events_to_come {
                let name = fly_to_utf8(&event.r#type);
                let name = animation_snapshot::transition_event_of_name(&name)
                    .ok_or_else(|| Refusal::unknown_choice("event of a transition", &name))?;
                events_to_come.push((name, event.elapsed_time.0));
            }
            transitions.push(animation_snapshot::UnfinishedCssTransition {
                pseudo_element: transition.pseudo_element,
                property: transition.property,
                events_to_come,
            });
        }
        let unfinished = self
            .animations
            .into_iter()
            .map(|animation| animation_snapshot::UnfinishedCssAnimation {
                pseudo_element: animation.pseudo_element,
                name: animation.name,
                position: animation.position,
                has_begun: animation.has_begun,
            });
        let paused = self
            .paused
            .into_iter()
            .map(|animation| animation_snapshot::PausedCssAnimation {
                pseudo_element: animation.pseudo_element,
                name: animation.name,
                position: animation.position,
                current_time: animation.current_time.0,
                is_percentage: animation.is_percentage,
                auto_align_start_time: animation.auto_align_start_time,
            });
        Ok(SavedCssAnimations {
            unfinished: unfinished.collect(),
            paused: paused.collect(),
            transitions,
        })
    }
}

/// The timeline of an SVG document fragment, which its outermost svg element defines.
/// https://svgwg.org/specs/animations/#SVGElementTimelinebeginAttribute
#[derive(Snapshot)]
struct SvgTimeline {
    #[snapshot("has begun")]
    has_begun: bool,
    #[snapshot("is paused")]
    is_paused: bool,
    #[snapshot("time to seek to once it has begun")]
    time_to_seek_to_once_begun: Option<FiniteNumber>,
    #[snapshot("current time while it is paused")]
    paused_time: FiniteNumber,
    /// On the timeline of the document, which counts from the time origin.
    #[snapshot("start time")]
    zero_time: FiniteNumber,
}

impl NodePart for SvgTimeline {
    const NAME: &'static str = "timeline of an SVG document fragment";
    const CLASS: NodeClassId = NodeClassId::SVGSVGElement;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let SavedSvgTimeline {
            has_begun,
            is_paused,
            time_to_seek_to_once_begun,
            paused_time,
            zero_time,
        } = dom_snapshot::saved_svg_timeline(on_main_thread(writer.vm()), node.cell())?;
        Some(Self {
            has_begun,
            is_paused,
            time_to_seek_to_once_begun: time_to_seek_to_once_begun.map(FiniteNumber),
            paused_time: FiniteNumber(paused_time),
            zero_time: FiniteNumber(zero_time),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Elements, move |loader| {
            let saved = SavedSvgTimeline {
                has_begun: self.has_begun,
                is_paused: self.is_paused,
                time_to_seek_to_once_begun: self.time_to_seek_to_once_begun.map(|time| time.0),
                paused_time: self.paused_time.0,
                zero_time: self.zero_time.0,
            };
            dom_snapshot::restore_svg_timeline(on_main_thread(loader.vm()), node.cell(), &saved);
            Ok(())
        });
        Ok(())
    }
}

/// https://svgwg.org/specs/animations/#InterfaceSVGAnimationElement
/// The times are in milliseconds on the timeline of the SVG document fragment.
#[derive(Snapshot)]
struct SvgAnimation {
    #[snapshot("begin instance time of beginElement()")]
    begin_instance_time_from_dom: Option<FiniteNumber>,
    #[snapshot("end instance time of endElement()")]
    end_instance_time_from_dom: Option<FiniteNumber>,
    #[snapshot("beginEvent was fired without an endEvent")]
    is_active_by_events: bool,
    #[snapshot("begin time of the last beginEvent")]
    begin_time_by_events: Option<NumberButNan>,
    #[snapshot("iteration of the last event")]
    iteration_by_events: NumberButNan,
    #[snapshot("time of the last look for events")]
    last_time_of_events: Option<FiniteNumber>,
}

impl NodePart for SvgAnimation {
    const NAME: &'static str = "SVG animation element";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !dom_snapshot::is_svg_animation_element(node) {
            return None;
        }
        let SavedSvgAnimation {
            begin_instance_time_from_dom,
            end_instance_time_from_dom,
            is_active_by_events,
            begin_time_by_events,
            iteration_by_events,
            last_time_of_events,
        } = dom_snapshot::saved_svg_animation(on_main_thread(writer.vm()), node.cell())?;
        Some(Self {
            begin_instance_time_from_dom: begin_instance_time_from_dom.map(FiniteNumber),
            end_instance_time_from_dom: end_instance_time_from_dom.map(FiniteNumber),
            is_active_by_events,
            begin_time_by_events: begin_time_by_events.map(NumberButNan),
            iteration_by_events: NumberButNan(iteration_by_events),
            last_time_of_events: last_time_of_events.map(FiniteNumber),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if !dom_snapshot::is_svg_animation_element(node) {
            return Err(Refusal::damaged("the state of an SVG animation is of something else"));
        }
        // NB: The timeline comes first, as the svg element is before the ones inside it in tree order.
        after_insertion(loader, Stage::Elements, move |loader| {
            let saved = SavedSvgAnimation {
                begin_instance_time_from_dom: self.begin_instance_time_from_dom.map(|time| time.0),
                end_instance_time_from_dom: self.end_instance_time_from_dom.map(|time| time.0),
                is_active_by_events: self.is_active_by_events,
                begin_time_by_events: self.begin_time_by_events.map(|time| time.0),
                iteration_by_events: self.iteration_by_events.0,
                last_time_of_events: self.last_time_of_events.map(|time| time.0),
            };
            dom_snapshot::restore_svg_animation(on_main_thread(loader.vm()), node.cell(), &saved);
            Ok(())
        });
        Ok(())
    }
}
