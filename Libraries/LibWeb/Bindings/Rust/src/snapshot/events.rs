/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Events, the targets of script that are nothing else, and small objects of the DOM that script holds.

use core::ptr::NonNull;

use libjs_rust::api::snapshot::GcCell;
use libjs_rust::api::{EmbedderCell, Object};
use libweb_rust::dom::bindings::EventTargetCell;

use super::groups::{Group, KeptByStandard, NOTHING, object};
use super::interfaces::{InterfaceKind, cpp_interface, interface, interface_by_fields};
use super::parts::EventTargetState;
use super::prelude::*;
use super::wrappers::preserved_wrappers_of_other_worlds;
use crate::bindings::interface::Wrapped;
use crate::bindings::wrapper::{main_world_wrapper, preserve_wrapper_and_allow_cached_additions, wrapper_is_preserved};
use crate::dom::event::read_event;
use crate::dom::event_target::create_event_target;
use crate::permissions_api::permission_status::PermissionStatus;

pub(super) const GROUP: Group = Group {
    kinds: &[
        cpp_interface::<EventTargetKind>(),
        interface::<crate::dom::node_iterator::NodeIterator>("NodeIterator"),
        interface::<PermissionStatus>("PermissionStatus"),
        interface::<crate::dom::static_range::StaticRange>("StaticRange"),
    ],
    kept_by_standards: &[KeptByStandard {
        class: || <EmbedderCell<Wrapped<PermissionStatus>> as GcCell>::CLASS,
        is_kept: |cell| object::<PermissionStatus>(cell).has_change_listener(),
    }],
    made_again: &["FragmentDirective"],
    ..NOTHING
};

/// Interfaces whose objects are what is in their fields: nothing else knows of a new one.
macro_rules! interfaces_by_fields {
    ($kinds:ident, $read:expr; $($type:path => $name:literal $(with meaning $meaning:literal)?,)+) => {
        $(
            impl SnapshotField for Wrapped<$type> {
                fn wire() -> Wire {
                    <$type>::wire()
                }

                fn write(&self, writer: &mut Writer<'_>) {
                    <$type as SnapshotField>::write(self, writer);
                }

                fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
                    let object: $type = $read(loader, wire)?;
                    Ok(Self::of_snapshot(object))
                }
            }
        )+

        const $kinds: &[InterfaceKind] =
            &[$(interface_by_fields::<$type>($name)$(.with_meaning($meaning))?),+];
    };
}

interfaces_by_fields! {
    KINDS_OF_SMALL_OBJECTS, SnapshotField::read;
    crate::css::css_style_properties::CSSStyleProperties => "CSSStyleProperties",
    crate::webidl::dom_exception::DOMException => "DOMException",
    crate::geometry::dom_matrix::DOMMatrix => "DOMMatrix",
    crate::geometry::dom_matrix_read_only::DOMMatrixReadOnly => "DOMMatrixReadOnly",
    crate::html::dom_parser::DOMParser => "DOMParser",
    crate::geometry::dom_point::DOMPoint => "DOMPoint",
    crate::geometry::dom_point_read_only::DOMPointReadOnly => "DOMPointReadOnly",
    crate::geometry::dom_quad::DOMQuad => "DOMQuad",
    crate::geometry::dom_rect_list::DOMRectList => "DOMRectList",
    crate::html::dom_string_list::DOMStringList => "DOMStringList",
    crate::event_timing::event_counts::EventCounts => "EventCounts",
    crate::dom::html_collection::HTMLCollection => "HTMLCollection",
    crate::request_idle_callback::idle_deadline::IdleDeadline => "IdleDeadline",
    crate::dom::mutation_record::MutationRecord => "MutationRecord",
    crate::dom::node_list::NodeList => "NodeList",
    crate::webidl::quota_exceeded_error::QuotaExceededError => "QuotaExceededError",
    crate::html::radio_node_list::RadioNodeList => "RadioNodeList",
    crate::performance_timeline::performance_observer_entry_list::PerformanceObserverEntryList => "PerformanceObserverEntryList",
    crate::server_timing::performance_server_timing::PerformanceServerTiming => "PerformanceServerTiming",
    crate::resize_observer::resize_observer_entry::ResizeObserverEntry => "ResizeObserverEntry",
    crate::resize_observer::resize_observer_size::ResizeObserverSize => "ResizeObserverSize",
    crate::url_pattern::url_pattern::URLPattern => "URLPattern",
    crate::html::validity_state::ValidityState => "ValidityState",
    crate::html::xml_serializer::XMLSerializer => "XMLSerializer",
    crate::x_path::x_path_evaluator::XPathEvaluator => "XPathEvaluator",
}

pub(super) const SMALL_OBJECTS: Group = Group {
    kinds: KINDS_OF_SMALL_OBJECTS,
    ..NOTHING
};

/// Interfaces without any state.
macro_rules! objects_without_state {
    ($($type:path),+ $(,)?) => {
        $(
            impl SnapshotField for $type {
                fn wire() -> Wire {
                    <()>::wire()
                }

                fn write(&self, _: &mut Writer<'_>) {
                    // NB: A field that is added later does not compile here.
                    let Self {} = self;
                }

                fn read(_: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
                    Ok(Self {})
                }
            }
        )+
    };
}

objects_without_state!(
    crate::html::dom_parser::DOMParser,
    crate::html::xml_serializer::XMLSerializer,
    crate::x_path::x_path_evaluator::XPathEvaluator,
);

// NB: Once an event was dispatched, nothing else knows of it.
interfaces_by_fields! {
    KINDS_OF_EVENTS, read_event;
    crate::css::animation_event::AnimationEvent => "AnimationEvent",
    crate::html::before_unload_event::BeforeUnloadEvent => "BeforeUnloadEvent",
    crate::clipboard::clipboard_event::ClipboardEvent => "ClipboardEvent",
    crate::html::close_event::CloseEvent => "CloseEvent",
    crate::html::command_event::CommandEvent => "CommandEvent",
    crate::ui_events::composition_event::CompositionEvent => "CompositionEvent",
    crate::css::content_visibility_auto_state_change_event::ContentVisibilityAutoStateChangeEvent => "ContentVisibilityAutoStateChangeEvent",
    crate::dom::custom_event::CustomEvent => "CustomEvent",
    crate::html::drag_event::DragEvent => "DragEvent",
    crate::html::error_event::ErrorEvent => "ErrorEvent",
    crate::dom::event::Event => "Event",
    crate::ui_events::focus_event::FocusEvent => "FocusEvent",
    crate::css::font_face_set_load_event::FontFaceSetLoadEvent => "FontFaceSetLoadEvent",
    crate::html::form_data_event::FormDataEvent => "FormDataEvent",
    crate::html::hash_change_event::HashChangeEvent => "HashChangeEvent",
    crate::indexed_db::idb_version_change_event::IDBVersionChangeEvent => "IDBVersionChangeEvent",
    crate::ui_events::input_event::InputEvent => "InputEvent",
    crate::ui_events::keyboard_event::KeyboardEvent => "KeyboardEvent",
    crate::css::media_query_list_event::MediaQueryListEvent => "MediaQueryListEvent",
    crate::html::message_event::MessageEvent => "MessageEvent",
    crate::ui_events::mouse_event::MouseEvent => "MouseEvent",
    crate::html::navigation_current_entry_change_event::NavigationCurrentEntryChangeEvent => "NavigationCurrentEntryChangeEvent",
    crate::html::page_transition_event::PageTransitionEvent => "PageTransitionEvent",
    crate::ui_events::pointer_event::PointerEvent => "PointerEvent",
    crate::html::pop_state_event::PopStateEvent => "PopStateEvent",
    crate::xhr::progress_event::ProgressEvent => "ProgressEvent",
    crate::html::promise_rejection_event::PromiseRejectionEvent => "PromiseRejectionEvent",
    crate::content_security_policy::security_policy_violation_event::SecurityPolicyViolationEvent => "SecurityPolicyViolationEvent",
    crate::html::storage_event::StorageEvent => "StorageEvent",
    crate::html::submit_event::SubmitEvent => "SubmitEvent",
    crate::ui_events::text_event::TextEvent => "TextEvent",
    crate::svg::time_event::TimeEvent => "TimeEvent",
    crate::html::toggle_event::ToggleEvent => "ToggleEvent",
    crate::html::track_event::TrackEvent => "TrackEvent",
    crate::css::transition_event::TransitionEvent => "TransitionEvent",
    crate::ui_events::ui_event::UIEvent => "UIEvent",
    crate::web_gl::web_gl_context_event::WebGLContextEvent => "WebGLContextEvent",
    crate::ui_events::wheel_event::WheelEvent => "WheelEvent",
}

pub(super) const EVENTS: Group = Group {
    kinds: KINDS_OF_EVENTS,
    ..NOTHING
};

/// An EventTarget that script made, or an object of a class of script that extends EventTarget.
pub(super) struct EventTargetKind;

impl KindByHand for EventTargetKind {
    const NAME: &'static str = "EventTarget";
    const FIELD_COUNT: usize = 3;

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("event target", Wire::optional(EventTargetState::wire())));
        fields.push(Field::new("object of script", Wire::optional(Wire::Reference)));
        fields.push(
            Field::new("objects of script of other worlds", Vec::<Gc<Object>>::wire())
                .absent_before("no page with a script of another world was saved"),
        );
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        // SAFETY: The kind has event targets only, and the walk keeps them alive.
        let target: &EventTargetCell = unsafe { cell.as_non_null().cast().as_ref() };
        writer.enter_field("event target");
        EventTargetState::of_target(writer, target).write(writer);
        writer.enter_field("object of script");
        // SAFETY: As above.
        let object = unsafe { main_world_wrapper(cell.as_non_null().cast()) };
        object
            .filter(|object| wrapper_is_preserved(writer.vm(), *object))
            .write(writer);
        writer.enter_field("objects of script of other worlds");
        preserved_wrappers_of_other_worlds(writer, cell).write(writer);
    }

    fn make(_: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        // SAFETY: LibWeb returns a live cell.
        Ok(unsafe { Gc::from_non_null(create_event_target().cast()) })
    }

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        if index != 0 {
            let objects = match index {
                1 => Option::<Gc<Object>>::read(loader, wire)?.into_iter().collect(),
                _ => Vec::<Gc<Object>>::read(loader, wire)?,
            };
            for object in objects {
                preserve_wrapper_and_allow_cached_additions(loader.vm(), object);
            }
            return Ok(());
        }
        if let Some(state) = Option::<EventTargetState>::read(loader, wire)? {
            let target: NonNull<EventTargetCell> = cell.as_non_null().cast();
            after_insertion(loader, Stage::Listeners, move |loader| {
                // SAFETY: The loader keeps the cells that it made alive.
                state.restore_to(loader, unsafe { target.as_ref() })
            });
        }
        Ok(())
    }
}
