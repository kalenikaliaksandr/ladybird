/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The state of nodes that is not in their attributes and children. Few nodes have any, so the record of a node is a
//! list of the parts it has, each by its name.

use ak::{Utf16FlyString, Utf16String};
use core::ptr::NonNull;
use libjs_rust::api::{EmbedderCell, Gc, Trace, Value, Vm};
use liburl_rust::Url;
use liburl_rust::url::ExcludeFragment;
use libweb_rust::animation_snapshot::update_document_timelines_to_now;
use libweb_rust::dom::bindings::{self as dom_bindings, EventTargetCell};
use libweb_rust::dom::element::CustomElementState;
use libweb_rust::dom::event_handlers::{SavedEventHandler, SavedEventHandlerValue};
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{
    self as dom_snapshot, LastScrollDirection, LazyLoadResumptionSteps, SavedDocumentMetadata, SavedEventTarget,
    SavedFocus, SavedScript, SavedSnappedAreas, SavedTextControl,
};

use super::animations::CssAnimations;
use super::fields::SavedUrl;
use super::fields::{SavedElementRef, SavedEventTargetRef, SavedFormRef, SavedNodeRef};
use super::groups::GROUPS;
use super::nodes;
use super::wrappers::preserved_wrappers_of_other_worlds;
use super::{
    Field, JsLoader, JsWriter, Loader, Refusal, Snapshot, SnapshotField, Stage, Wire, Writer, after_insertion,
};
use super::{
    as_document, before_first_layout_of_document_with, before_page_is_back, document_for, document_of_page,
    is_of_other_world, note_loss, once_loaded, page_loader, page_writer, realm_of_document,
    restore_css_animations_later,
};
use crate::bindings::callback::CallbackFunction;
use crate::bindings::cpp_cell::CppCell;
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::interface::Ref;
use crate::bindings::realm_data::wrapper_world_of;
use crate::bindings::world::{StoredPromise, StoredValue, on_main_thread};
use crate::bindings::wrapper::{main_world_wrapper, preserve_wrapper_and_allow_cached_additions, wrapper_is_preserved};
use crate::bindings::wrapper_world::WrapperWorld;
use crate::dom::document::CppDocument;
use crate::dom::dom_event_listener::{DomEventListener, DomEventListenerInit, event_listener_ref};
use crate::dom::event_handler_processing::{
    create_event_handler_listener_function, create_other_world_event_handler_listener_function,
};
use crate::dom::mutation_observer::MutationObserver;
use crate::html::custom_element_registry::CustomElementDefinition;
use crate::html::element_internals::ElementInternals;
use crate::html::navigable::{CppNavigable, replace_the_history_entry_of_a_loaded_frame};
use crate::html::navigable_scrolling::{owe_promises_of_ended_scrolls, owed_by_scrolls};
use crate::html::navigation_activation::SavedActivation;
use crate::navigation_timing::performance_timing::estimated_monotonic_time_of_the_unix_epoch;
use libweb_rust::dom::cssom_view::{self, PendingScrollEventType};
use libweb_rust::dom::mutation_observers::MutationObserverOptions;
use libweb_rust::dom::node_core::{DocumentLoadTimingInfo, DocumentUnloadTimingInfo};
use libweb_rust::dom::page_snapshot::{
    ContentVisibilityAutoFlags, SavedDocumentFlags, ScriptFlags, TextControlFlagsOf,
};

/// A part of the state of nodes.
pub(super) trait NodePart: SnapshotField + 'static {
    const NAME: &'static str;
    /// The class of the nodes that can have the part. Neither of() nor restore() sees another node.
    const CLASS: NodeClassId;
    /// Whether only the documents of windows can have the part.
    const IS_OF_WINDOWS: bool = false;
    /// Goes up when the part goes on to mean something else. Only pages that have the part are refused then.
    const MEANING: u32 = 1;
    /// Why nothing is lost in a file of a build that did not know the part, such as that it refused pages that needed it.
    /// Without a reason, all such files are refused.
    const ABSENT_BEFORE: Option<&'static str> = None;

    /// The part of the node, or None if the node has nothing to say, as a new one of its kind has not.
    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self>;

    /// Gives the part to a node that is not in its document yet.
    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal>;
}

pub(super) struct Part {
    name: &'static str,
    meaning: u32,
    absent_before: Option<&'static str>,
    wire: fn() -> Wire,
    write_if_any: fn(&mut Writer<'_>, NodeRef, u64) -> bool,
    read: fn(&mut Loader<'_>, NodeRef, &Wire) -> Result<(), Refusal>,
}

pub(super) const fn part<P: NodePart>() -> Part {
    Part {
        name: P::NAME,
        meaning: P::MEANING,
        absent_before: P::ABSENT_BEFORE,
        wire: P::wire,
        write_if_any: |writer, node, index| {
            let can_have_part =
                node.class_id().is_a(P::CLASS) && (!P::IS_OF_WINDOWS || is_document_of_window(writer, node));
            let Some(part) = can_have_part.then(|| P::of(writer, node)).flatten() else {
                return false;
            };
            writer.write_unsigned(index);
            part.write(writer);
            true
        },
        read: |loader, node, wire| {
            if !node.class_id().is_a(P::CLASS) || (P::IS_OF_WINDOWS && as_document(node).window().is_none()) {
                return Err(Refusal::damaged(&format!("a node cannot have the part {}", P::NAME)));
            }
            P::read(loader, wire)?.restore(loader, node)
        },
    }
}

/// The parts that belong to no group of their own.
pub(super) const PARTS: &[Part] = &[
    part::<ContentVisibility>(),
    part::<CustomElement>(),
    part::<DocumentMetadata>(),
    part::<DocumentState>(),
    part::<ElementsOfUserAgent>(),
    part::<EventTargetState>(),
    part::<FileOfUseElement>(),
    part::<KeptWrapper>(),
    part::<KeptWrappersOfOtherWorlds>(),
    part::<LazyFrame>(),
    part::<OtherDocumentState>(),
    part::<RegisteredObservers>(),
    part::<RememberedSize>(),
    part::<ScriptState>(),
    part::<ScrollOffset>(),
    part::<ScrollDirection>(),
    part::<SnappedScrollContainers>(),
    part::<PendingScrollEvents>(),
    part::<SmallThings>(),
    part::<TemplateContents>(),
    part::<TextControlState>(),
];

fn all_parts() -> impl Iterator<Item = &'static Part> {
    GROUPS.iter().flat_map(|group| group.node_parts)
}

pub(super) fn wire() -> Wire {
    let choices = all_parts().map(|part| {
        let meaning = Field::new(format!("meaning {}", part.meaning), Wire::NOTHING);
        Field::new(
            part.name,
            Wire::Record(vec![Field::new("state", (part.wire)()), meaning]),
        )
    });
    Wire::list(Wire::Choice(choices.collect()))
}

/// The parts that the build knows, which take no room in the records. A build that did not know a part may have left it
/// out without a word, and the choices of its file cannot tell.
pub(super) fn known_parts() -> Wire {
    let names = all_parts().map(|part| Field {
        absent_before: part.absent_before,
        ..Field::new(part.name, Wire::NOTHING)
    });
    Wire::RecordByName(names.collect())
}

pub(super) fn write(writer: &mut Writer<'_>, node: NodeRef) {
    writer.enter_field("state");
    for what in dom_snapshot::what_a_snapshot_lacks(on_main_thread(writer.vm()), node.cell()) {
        writer.refuse(what);
    }
    let mut count = 0;
    let parts = writer.write_apart(|writer| {
        for (index, part) in all_parts().enumerate() {
            writer.enter_field(part.name);
            count += u64::from((part.write_if_any)(writer, node, index as u64));
        }
    });
    writer.write_unsigned(count);
    writer.write_raw(&parts);
}

pub(super) fn read(loader: &mut Loader<'_>, node: NodeRef, wire: &Wire) -> Result<(), Refusal> {
    let choices = wire.element()?;
    for _ in 0..loader.read_count()? {
        let (name, fields) = choices.choice(loader.read_index()?)?;
        let part = all_parts()
            .find(|part| part.name == name)
            .ok_or_else(|| Refusal::unknown_choice("part of a node", name))?;
        let [Field { wire, .. }, _meaning] = fields else {
            return Err(Refusal::damaged("a part of a node has more than one state"));
        };
        (part.read)(loader, node, wire)?;
    }
    Ok(())
}

/// An entry of an event listener list. https://dom.spec.whatwg.org/#eventtarget-event-listener-list
#[derive(Snapshot, Trace)]
enum ListEntry {
    #[snapshot("listener")]
    Listener {
        listener: Gc<EmbedderCell<DomEventListener>>,
    },
    /// The one that calls an event handler, https://html.spec.whatwg.org/multipage/webappapis.html#event-handler-listener
    #[snapshot("event handler")]
    Handler { name: Utf16FlyString },
    /// The same for one that script of another world set, with its place among those.
    #[snapshot("event handler of another world")]
    HandlerOfOtherWorld { index: u32 },
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#event-handlers
#[derive(Snapshot, Trace)]
struct HandlerState {
    #[snapshot("name")]
    name: Utf16FlyString,
    #[snapshot("internal raw uncompiled handler")]
    uncompiled: Option<Utf16String>,
    #[snapshot("callback")]
    callback: Option<CallbackFunction>,
}

impl HandlerState {
    fn of(handler: &SavedEventHandler) -> Self {
        let (uncompiled, callback) = match &handler.value {
            SavedEventHandlerValue::Uncompiled(body) => (Some(body.clone()), None),
            SavedEventHandlerValue::Callback(callback) => {
                // SAFETY: The value of a handler is a live WebIDL::CallbackType.
                let callback = callback.map(|callback| unsafe { CallbackFunction::from_raw(callback.as_ptr()) });
                (None, callback)
            }
        };
        Self {
            name: handler.name.clone(),
            uncompiled,
            callback,
        }
    }

    fn into_handler(self, other_world: Option<WrapperWorld>) -> SavedEventHandler {
        SavedEventHandler {
            other_world: other_world.map(WrapperWorld::cell),
            name: self.name,
            value: match (self.uncompiled, self.callback) {
                (Some(body), _) => SavedEventHandlerValue::Uncompiled(body),
                (None, callback) => {
                    SavedEventHandlerValue::Callback(callback.and_then(|callback| NonNull::new(callback.as_ptr())))
                }
            },
            listener: None,
        }
    }
}

/// What script added to an event target, whether it is a node or not.
#[derive(Snapshot, Trace)]
pub(crate) struct EventTargetState {
    #[snapshot("event listener list")]
    listeners: Vec<ListEntry>,
    #[snapshot("event handler map")]
    handlers: Vec<HandlerState>,
    /// Those that script of other worlds set. The realm of a callback says which world that is.
    #[snapshot(
        "event handlers of other worlds",
        absent_before = "no page with a script of another world was saved"
    )]
    handlers_of_other_worlds: Vec<HandlerState>,
}

impl EventTargetState {
    pub(crate) fn of_target(writer: &mut Writer<'_>, target: &EventTargetCell) -> Option<Self> {
        let saved = dom_snapshot::saved_event_target(on_main_thread(writer.vm()), target);
        // NB: The engine adds its own, such as those of media controls, again with what they are for.
        let is_of_script = |listener: &&_| !DomEventListener::of_ref(**listener).is_of_engine();
        let listeners: Vec<_> = saved.listeners.iter().filter(is_of_script).collect();
        if listeners.is_empty() && saved.handlers.is_empty() {
            return None;
        }
        let (handlers, handlers_of_other_worlds): (Vec<_>, Vec<_>) =
            saved.handlers.iter().partition(|handler| handler.other_world.is_none());
        let entry_of = |listener| {
            let calls = |handler: &&SavedEventHandler| handler.listener == Some(listener);
            if let Some(handler) = handlers.iter().copied().find(calls) {
                return ListEntry::Handler {
                    name: handler.name.clone(),
                };
            }
            match handlers_of_other_worlds.iter().position(calls) {
                Some(index) => ListEntry::HandlerOfOtherWorld { index: index as u32 },
                None => ListEntry::Listener {
                    listener: DomEventListener::of_ref(listener),
                },
            }
        };
        let listeners = listeners.into_iter().map(|listener| entry_of(*listener)).collect();
        Some(Self {
            listeners,
            handlers: handlers.into_iter().map(HandlerState::of).collect(),
            handlers_of_other_worlds: handlers_of_other_worlds.into_iter().map(HandlerState::of).collect(),
        })
    }

    pub(crate) fn restore_to(self, loader: &mut Loader<'_>, target: &EventTargetCell) -> Result<(), Refusal> {
        let (vm, realm) = (loader.vm(), loader.realm());
        let cx = on_main_thread(vm);
        let can_have_content_attributes =
            dom_bindings::event_target_is_node(cx, target) || dom_bindings::event_target_is_window(cx, target);
        Refusal::damaged_unless(
            can_have_content_attributes || self.handlers.iter().all(|handler| handler.uncompiled.is_none()),
            "the event handler of an attribute is where no attribute is",
        )?;
        let settings_object = settings_object_of_realm(vm, realm);
        let create_listener = |function, name: &Utf16FlyString| {
            let init = DomEventListenerInit {
                r#type: name.clone(),
                callback_cell: None,
                capture: false,
                passive: None,
                once: false,
            };
            event_listener_ref(DomEventListener::create(vm, function, &settings_object, init))
        };
        let mut handlers: Vec<_> = self
            .handlers
            .into_iter()
            .map(|handler| handler.into_handler(None))
            .collect();
        let mut handlers_of_other_worlds = Vec::new();
        for handler in self.handlers_of_other_worlds {
            // NB: Setting a handler to null removes it from the map of such a world.
            let callback = handler.callback.as_ref();
            let world_realm = callback.map(|callback| callback.callback_object().shape().realm());
            let world_realm = world_realm.filter(|realm| is_of_other_world(*realm));
            let world_realm = world_realm.ok_or_else(|| Refusal::damaged("an event handler is of no other world"))?;
            let world = wrapper_world_of(vm, world_realm);
            handlers_of_other_worlds.push((handler.into_handler(Some(world)), world_realm));
        }
        let mut listeners = Vec::new();
        for entry in self.listeners {
            listeners.push(match entry {
                ListEntry::Listener { listener } => event_listener_ref(listener),
                ListEntry::Handler { name } => {
                    let listener = create_listener(create_event_handler_listener_function(vm, realm), &name);
                    if let Some(handler) = handlers.iter_mut().find(|handler| handler.name == name) {
                        handler.listener = Some(listener);
                    }
                    listener
                }
                ListEntry::HandlerOfOtherWorld { index } => {
                    let (handler, world_realm) = handlers_of_other_worlds
                        .get_mut(index as usize)
                        .ok_or_else(|| Refusal::damaged("a listener is of no event handler"))?;
                    let function = create_other_world_event_handler_listener_function(vm, *world_realm);
                    let listener = create_listener(function, &handler.name);
                    handler.listener = Some(listener);
                    listener
                }
            });
        }
        handlers.extend(handlers_of_other_worlds.into_iter().map(|(handler, _)| handler));
        // NB: The engine has added its own to the new one, such as those of media controls.
        let of_new_one = dom_snapshot::saved_event_target(on_main_thread(vm), target).listeners;
        let of_engine = of_new_one
            .into_iter()
            .filter(|listener| DomEventListener::of_ref(*listener).is_of_engine());
        let listeners = of_engine.chain(listeners).collect();
        dom_snapshot::restore_event_target(on_main_thread(vm), target, SavedEventTarget { listeners, handlers });
        Ok(())
    }
}

/// Whether the page listens at the node, or at one that an event from there bubbles to, for events of the type.
pub(super) fn page_listens_for(writer: &Writer<'_>, node: NodeRef, event_type: &str) -> bool {
    let cx = on_main_thread(writer.vm());
    let event_type = Utf16FlyString::from_utf8(event_type);
    let window = window_from_global_object(writer.realm().global_object());
    window.is_some_and(|window| dom_bindings::has_event_listener(cx, window.event_target_cell(), &event_type))
        || core::iter::successors(Some(node), |node| node.parent().or_else(|| node.host()))
            .any(|node| dom_bindings::has_event_listener(cx, event_target_of(&node), &event_type))
}

/// A node as an event target.
fn event_target_of(node: &NodeRef) -> &EventTargetCell {
    // SAFETY: Every node starts with its event target.
    unsafe { NonNull::from(node.cell()).cast::<EventTargetCell>().as_ref() }
}

impl NodePart for EventTargetState {
    const NAME: &'static str = "event target";
    const CLASS: NodeClassId = NodeClassId::Node;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        Self::of_target(writer, event_target_of(&node))
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        // NB: What a list keeps of its listeners it reads from their records, which may still be to come.
        after_insertion(loader, Stage::Listeners, move |loader| {
            self.restore_to(loader, event_target_of(&node))
        });
        Ok(())
    }
}

/// The object that script knows the node by, if script gave it something to keep.
#[derive(Snapshot)]
struct KeptWrapper {
    #[snapshot("object")]
    object: StoredValue,
}

impl NodePart for KeptWrapper {
    const NAME: &'static str = "object of script";
    const CLASS: NodeClassId = NodeClassId::Node;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        // SAFETY: The node is live.
        let object = unsafe { main_world_wrapper(NonNull::from(node.cell()).cast()) }?;
        wrapper_is_preserved(writer.vm(), object).then(|| Self {
            object: Value::from_object(object).into(),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, _: NodeRef) -> Result<(), Refusal> {
        preserve_object_of_script(loader, &self.object)
    }
}

/// The objects that the scripts of worlds other than the main one know the node by, likewise.
#[derive(Snapshot, Trace)]
struct KeptWrappersOfOtherWorlds {
    #[snapshot("objects")]
    objects: Vec<StoredValue>,
}

impl NodePart for KeptWrappersOfOtherWorlds {
    const NAME: &'static str = "objects of script of other worlds";
    const CLASS: NodeClassId = NodeClassId::Node;
    const ABSENT_BEFORE: Option<&'static str> = Some("no page with a script of another world was saved");

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let objects = preserved_wrappers_of_other_worlds(writer, nodes::cell_of(node.cell()));
        let values = objects.into_iter().map(|object| Value::from_object(object).into());
        let objects: Vec<StoredValue> = values.collect();
        (!objects.is_empty()).then_some(Self { objects })
    }

    fn restore(self, loader: &mut Loader<'_>, _: NodeRef) -> Result<(), Refusal> {
        self.objects
            .iter()
            .try_for_each(|object| preserve_object_of_script(loader, object))
    }
}

fn preserve_object_of_script(loader: &mut Loader<'_>, object: &StoredValue) -> Result<(), Refusal> {
    let object = object.raw_for_snapshot();
    if !object.is_object() {
        return Err(Refusal::damaged("what script knows a node by is not an object"));
    }
    preserve_wrapper_and_allow_cached_additions(loader.vm(), object.as_object());
    Ok(())
}

/// https://html.spec.whatwg.org/multipage/scripting.html#script-processing-model
#[derive(Snapshot)]
struct ScriptState {
    #[snapshot("flags")]
    flags: ScriptFlags,
    #[snapshot("had a duplicate attribute")]
    had_duplicate_attribute: bool,
    #[snapshot("type")]
    script_type: Utf16String,
    #[snapshot("line")]
    source_line_number: u32,
    #[snapshot("[[ScriptText]]")]
    script_text: Utf16String,
}

impl NodePart for ScriptState {
    const NAME: &'static str = "script";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let saved = match dom_snapshot::saved_script(on_main_thread(writer.vm()), node.cell())? {
            Ok(saved) => saved,
            Err(what) => {
                writer.refuse(what);
                return None;
            }
        };
        let SavedScript {
            flags,
            had_duplicate_attribute,
            script_type,
            source_line_number,
            script_text,
        } = saved;
        Some(Self {
            flags,
            had_duplicate_attribute,
            script_type: Utf16String::from_utf8(script_type),
            source_line_number,
            script_text,
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        const TYPES: [&str; 4] = ["null", "classic", "module", "importmap"];
        let script_type = self.script_type.to_utf8();
        let Some(script_type) = TYPES.into_iter().find(|name| *name == script_type) else {
            return Err(Refusal::unknown_choice("type of a script", &script_type));
        };
        let saved = SavedScript {
            flags: self.flags,
            had_duplicate_attribute: self.had_duplicate_attribute,
            script_type,
            source_line_number: self.source_line_number,
            script_text: self.script_text,
        };
        if !dom_snapshot::restore_script(on_main_thread(loader.vm()), node.cell(), saved) {
            return Err(Refusal::new("the state of a script for something that is no script"));
        }
        Ok(())
    }
}

/// https://html.spec.whatwg.org/multipage/form-control-infrastructure.html
#[derive(Snapshot, Clone)]
struct TextControlState {
    #[snapshot("value")]
    value: Utf16String,
    #[snapshot("text beside the value")]
    text_beside_value: Option<Utf16String>,
    #[snapshot("flags")]
    flags: TextControlFlagsOf,
    #[snapshot("value before the first user edit")]
    value_before_first_user_edit: Option<Utf16String>,
    #[snapshot("selection direction")]
    selection_direction: Utf16String,
    #[snapshot("selection anchor")]
    selection_anchor: u32,
    #[snapshot("selection focus")]
    selection_focus: u32,
}

const SELECTION_DIRECTIONS: [&str; 3] = ["forward", "backward", "none"];

impl TextControlState {
    fn put_into(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let direction = self.selection_direction.to_utf8();
        let selection_direction = SELECTION_DIRECTIONS
            .iter()
            .position(|name| *name == direction)
            .ok_or_else(|| Refusal::unknown_choice("selection direction", &direction))?;
        let saved = SavedTextControl {
            value: self.value,
            text_beside_value: None,
            flags: self.flags,
            value_before_first_user_edit: self.value_before_first_user_edit,
            selection_direction: selection_direction as u8,
            selection_anchor: self.selection_anchor,
            selection_focus: self.selection_focus,
        };
        dom_snapshot::restore_text_control(on_main_thread(loader.vm()), node.cell(), saved)
            .then_some(())
            .ok_or_else(|| Refusal::damaged("the state of another text control"))
    }
}

impl NodePart for TextControlState {
    const NAME: &'static str = "input or textarea";
    const CLASS: NodeClassId = NodeClassId::FormAssociatedTextControlElement;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let SavedTextControl {
            value,
            text_beside_value,
            flags,
            value_before_first_user_edit,
            selection_direction,
            selection_anchor,
            selection_focus,
        } = dom_snapshot::saved_text_control(on_main_thread(writer.vm()), node.cell())?;
        Some(Self {
            value,
            text_beside_value,
            flags,
            value_before_first_user_edit,
            selection_direction: Utf16String::from_utf8(SELECTION_DIRECTIONS[usize::from(selection_direction)]),
            selection_anchor,
            selection_focus,
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        // NB: The shadow tree of the control is made from its value as it is inserted, which can move the selection.
        self.clone().put_into(loader, node)?;
        after_insertion(loader, Stage::Elements, move |loader| {
            if let Some(text) = &self.text_beside_value {
                dom_snapshot::restore_text_beside_value(on_main_thread(loader.vm()), node.cell(), text);
            }
            self.put_into(loader, node)
        });
        Ok(())
    }
}

/// What an iframe element that was not seen yet does once it is.
/// https://html.spec.whatwg.org/multipage/urls-and-fetching.html#lazy-load-resumption-steps
#[derive(Snapshot)]
enum LazyFrame {
    #[snapshot("navigate to the srcdoc resource")]
    Srcdoc,
    #[snapshot("navigate")]
    Url {
        url: SavedUrl,
        #[snapshot("referrerPolicy")]
        referrer_policy: u8,
        #[snapshot("initialInsertion")]
        is_initial_insertion: bool,
    },
}

impl NodePart for LazyFrame {
    const NAME: &'static str = "lazy load resumption steps";
    const CLASS: NodeClassId = NodeClassId::HTMLIFrameElement;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        match dom_snapshot::lazy_load_resumption_steps(on_main_thread(writer.vm()), node.cell())? {
            LazyLoadResumptionSteps::NavigateToTheSrcdocResource => Some(Self::Srcdoc),
            LazyLoadResumptionSteps::Navigate {
                url,
                referrer_policy,
                is_initial_insertion,
            } => {
                // NB: The URL has the object that it stood for when it was parsed, even if it is revoked since.
                if url.scheme() == "blob" {
                    writer.refuse("a frame that waits to load an object URL lazily");
                }
                Some(Self::Url {
                    url: SavedUrl(url),
                    referrer_policy: referrer_policy as u8,
                    is_initial_insertion,
                })
            }
        }
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Elements, move |loader| {
            let steps = match self {
                Self::Srcdoc => LazyLoadResumptionSteps::NavigateToTheSrcdocResource,
                Self::Url {
                    url,
                    referrer_policy,
                    is_initial_insertion,
                } => LazyLoadResumptionSteps::Navigate {
                    url: url.0,
                    referrer_policy: referrer_policy.into(),
                    is_initial_insertion,
                },
            };
            dom_snapshot::restore_lazy_load_resumption_steps(on_main_thread(loader.vm()), node.cell(), steps)
                .then_some(())
                .ok_or_else(|| Refusal::damaged("something that is no frame loads lazily"))
        });
        Ok(())
    }
}

/// The file that the href attribute of a use element referred to when it was parsed.
///
/// NB: A reference to an element of the document itself is not such a file, and resolves to the same element again.
#[derive(Snapshot)]
struct FileOfUseElement {
    #[snapshot("URL")]
    url: SavedUrl,
}

impl NodePart for FileOfUseElement {
    const NAME: &'static str = "file of a use element";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let url = dom_snapshot::url_of_file_of_use_element(node)?;
        // NB: The URL has the object that it stood for when it was parsed, even if it is revoked since.
        if url.scheme() == "blob" {
            writer.refuse("a use element that refers to an object URL");
        }
        note_loss("the file of a use element, which loads again");
        Some(Self { url: SavedUrl(url) })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if !dom_snapshot::restore_url_of_file_of_use_element(node, self.url.0) {
            return Err(Refusal::damaged("something that is no use element refers to a file"));
        }
        once_loaded(loader, move |vm, _| {
            dom_snapshot::load_file_of_use_element_again(on_main_thread(vm), node.cell());
        });
        Ok(())
    }
}

/// https://dom.spec.whatwg.org/#registered-observer
#[derive(Snapshot, Trace)]
struct Registration {
    #[snapshot("observer")]
    observer: Ref<MutationObserver>,
    #[gc(untraced = "the options hold no cells")]
    #[snapshot("options")]
    options: MutationObserverOptions,
    #[snapshot("attributeFilter")]
    attribute_filter: Option<Vec<Utf16FlyString>>,
}

/// https://dom.spec.whatwg.org/#registered-observer-list
#[derive(Snapshot, Trace)]
struct RegisteredObservers {
    #[snapshot("registrations")]
    registrations: Vec<Registration>,
}

impl NodePart for RegisteredObservers {
    const NAME: &'static str = "registered observer list";
    const CLASS: NodeClassId = NodeClassId::Node;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let observers = match dom_snapshot::saved_registered_observers(on_main_thread(writer.vm()), node.cell()) {
            Ok(observers) => observers,
            Err(what) => {
                writer.refuse(what);
                return None;
            }
        };
        if observers.is_empty() {
            return None;
        }
        let registrations = observers.into_iter().map(|observer| Registration {
            // SAFETY: The list holds live MutationObserver cells.
            observer: unsafe { Gc::from_non_null(observer.observer.cast()) },
            options: observer.options,
            attribute_filter: observer.attribute_filter,
        });
        Some(Self {
            registrations: registrations.collect(),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        // NB: What inserts the nodes of the page is no mutation that an observer hears of.
        after_insertion(loader, Stage::Observers, move |loader| {
            for registration in self.registrations {
                let observer = registration.observer;
                let saved = dom_snapshot::SavedRegisteredObserver {
                    observer: observer.as_non_null().cast(),
                    options: registration.options,
                    attribute_filter: registration.attribute_filter,
                };
                dom_snapshot::restore_registered_observer(on_main_thread(loader.vm()), node.cell(), saved);
                observer.add_node_of_snapshot(loader.vm(), &CppCell::of_node(node.cell()));
            }
            Ok(())
        });
        Ok(())
    }
}

const CUSTOM_ELEMENT_STATES: [(CustomElementState, &str); 5] = [
    (CustomElementState::Undefined, "undefined"),
    (CustomElementState::Failed, "failed"),
    (CustomElementState::Uncustomized, "uncustomized"),
    (CustomElementState::Precustomized, "precustomized"),
    (CustomElementState::Custom, "custom"),
];

/// https://dom.spec.whatwg.org/#concept-element-custom-element-state, unless it is "uncustomized".
#[derive(Snapshot)]
struct CustomElement {
    #[snapshot("custom element state")]
    state: Utf16FlyString,
    #[snapshot("custom element definition")]
    definition: Option<Gc<EmbedderCell<CustomElementDefinition>>>,
    /// The insertion steps ask for it, and nothing is in the cell of the definition by then.
    #[snapshot("form-associated")]
    is_form_associated: bool,
    /// The argument of formDisabledCallback() last, false before the first call.
    #[snapshot("last reported disabled state")]
    is_disabled: bool,
}

impl NodePart for CustomElement {
    const NAME: &'static str = "custom element";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let cx = on_main_thread(writer.vm());
        let (state, uses_registry_of_document) = dom_snapshot::custom_element_state_of(cx, node.cell());
        if !uses_registry_of_document {
            writer.refuse("an element with a scoped custom element registry");
        }
        if state == CustomElementState::Uncustomized {
            return None;
        }
        if dom_snapshot::has_reactions(cx, node.cell()) {
            writer.refuse_for_now("a reaction of a custom element that is still to come");
        }
        let (_, name) = CUSTOM_ELEMENT_STATES.iter().find(|(value, _)| *value == state)?;
        let definition = dom_snapshot::custom_element_definition_of(cx, node.cell());
        Some(Self {
            state: Utf16FlyString::from_utf8(name),
            // SAFETY: The element keeps its definition alive.
            definition: definition.map(|definition| unsafe { Gc::from_non_null(definition.cast()) }),
            is_form_associated: dom_snapshot::is_form_associated_custom_element(node),
            is_disabled: dom_snapshot::last_reported_disabled_state(node),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let name = self.state.to_utf8();
        let (state, _) = CUSTOM_ELEMENT_STATES
            .iter()
            .find(|(_, other)| *other == name)
            .ok_or_else(|| Refusal::unknown_choice("custom element state", &name))?;
        Refusal::damaged_unless(
            *state != CustomElementState::Custom || self.definition.is_some(),
            "a custom element has no definition",
        )?;
        let definition = self.definition.map(|definition| definition.as_non_null().cast());
        dom_snapshot::restore_custom_element(
            on_main_thread(loader.vm()),
            node.cell(),
            *state,
            definition,
            self.is_form_associated,
        );
        if self.is_form_associated {
            after_insertion(loader, Stage::Elements, move |loader| {
                let cx = on_main_thread(loader.vm());
                dom_snapshot::restore_last_reported_disabled_state(cx, node.cell(), self.is_disabled);
                Ok(())
            });
        }
        Ok(())
    }
}

/// https://dom.spec.whatwg.org/#document, without what DocumentMetadata, the groups `interaction` and `restrictions`, and
/// the parts of its window have.
#[derive(Snapshot, Trace)]
struct DocumentState {
    #[snapshot("encoding")]
    encoding: Utf16String,
    #[snapshot("referrer")]
    referrer: Utf16String,
    /// In units of 1/64 CSS pixel.
    #[snapshot("scroll position")]
    scroll_position: (i32, i32),
    #[snapshot("focus")]
    focus: FocusState,
    /// Never set for the document of the tab, which has the keyboard unless a frame does.
    #[snapshot("is in the frame that has the keyboard")]
    is_in_frame_with_keyboard: bool,
    /// In milliseconds since the Unix epoch.
    #[snapshot("time origin")]
    time_origin: f64,
    /// When it was parsed and loaded, in milliseconds since the time origin.
    #[snapshot("load timing info")]
    load_timing: Vec<f64>,
    /// When the unload event of the document before it started and ended, in milliseconds since the time origin.
    #[snapshot("previous unload")]
    previous_unload: (f64, f64),
    /// https://html.spec.whatwg.org/multipage/nav-history-apis.html#navigation-activation
    #[snapshot("activation of the navigation API")]
    #[gc(untraced)]
    activation: Option<SavedActivation>,
    /// Whether script can still have a text fragment scroll the page once.
    #[snapshot("text directive user activation")]
    text_directive_user_activation: bool,
    #[snapshot("URL")]
    #[gc(untraced)]
    url: SavedUrl,
    #[snapshot("script opened the initial about:blank")]
    was_initial_about_blank_opened: bool,
    #[snapshot("flags")]
    #[gc(untraced)]
    flags: SavedDocumentFlags,
}

#[derive(Snapshot, Trace)]
struct FocusState {
    #[snapshot("focused area")]
    focused_area: Option<SavedNodeRef>,
    #[snapshot("what moved it last")]
    trigger: Utf16FlyString,
    #[snapshot("the user moved it with a pointer last")]
    last_user_focus_was_by_pointer: bool,
    #[snapshot("focusVisible option")]
    requested_focus_visibility: Option<bool>,
    #[snapshot("the container was focused itself")]
    focused_container_has_explicit_focus: bool,
    #[snapshot("autofocus processed flag")]
    autofocus_is_processed: bool,
    #[snapshot("autofocus candidates")]
    autofocus_candidates: Vec<SavedElementRef>,
}

impl FocusState {
    fn of(writer: &mut Writer<'_>, saved: SavedFocus) -> Self {
        let focused_area = saved.focused_area.filter(|area| {
            let is_of_user_agent = dom_snapshot::is_user_agent_shadow_root(area.root());
            if is_of_user_agent {
                writer.refuse("focus inside a shadow tree of the user agent");
            }
            !is_of_user_agent
        });
        Self {
            focused_area: focused_area.map(SavedNodeRef),
            trigger: Utf16FlyString::from_utf8(&saved.trigger),
            last_user_focus_was_by_pointer: saved.last_user_focus_was_by_pointer,
            requested_focus_visibility: saved.requested_focus_visibility,
            focused_container_has_explicit_focus: saved.focused_container_has_explicit_focus,
            autofocus_is_processed: saved.autofocus_is_processed,
            autofocus_candidates: saved.autofocus_candidates.into_iter().map(Into::into).collect(),
        }
    }

    /// NB: Nothing collects the nodes in the lists while there is a loader.
    fn into_saved(self, _: &Loader<'_>) -> SavedFocus {
        SavedFocus {
            focused_area: self.focused_area.map(|area| area.0),
            trigger: self.trigger.to_utf8(),
            last_user_focus_was_by_pointer: self.last_user_focus_was_by_pointer,
            requested_focus_visibility: self.requested_focus_visibility,
            focused_container_has_explicit_focus: self.focused_container_has_explicit_focus,
            autofocus_is_processed: self.autofocus_is_processed,
            autofocus_candidates: self.autofocus_candidates.into_iter().map(|node| node.0).collect(),
        }
    }
}

fn is_same_document(node: NodeRef, document: Option<&CppDocument>) -> bool {
    document.is_some_and(|document| core::ptr::eq(node.cell(), document.cell()))
}

fn is_document_of_window(writer: &mut Writer<'_>, document: NodeRef) -> bool {
    is_same_document(document, document_for(writer, realm_of_document(document)).as_ref())
}

fn has_name_and_opaque_origin(document: &CppDocument) -> bool {
    let has_name = |navigable: CppNavigable| !navigable.target_name().is_empty();
    document.origin().is_opaque() && document.navigable().is_some_and(has_name)
}

/// The moments of the load timing info of a document after its navigation start time.
fn load_moments(info: &mut DocumentLoadTimingInfo) -> [&mut f64; 7] {
    let DocumentLoadTimingInfo {
        navigation_start_time: _,
        dom_interactive_time,
        dom_content_loaded_event_start_time,
        dom_content_loaded_event_end_time,
        dom_complete_time,
        load_event_start_time,
        load_event_end_time,
        dom_loading_time,
    } = info;
    [
        dom_interactive_time,
        dom_content_loaded_event_start_time,
        dom_content_loaded_event_end_time,
        dom_complete_time,
        load_event_start_time,
        load_event_end_time,
        dom_loading_time,
    ]
}

/// The origin, the storage and the history of the page are those of the URL that the browser navigated to.
fn refuse_page_of_another_url(saved: &Url, navigated_to: &Url) -> Result<(), Refusal> {
    if saved.serialize(ExcludeFragment::No) == navigated_to.serialize(ExcludeFragment::No) {
        return Ok(());
    }
    Err(Refusal::new(
        if !saved.origin().is_same_origin(&navigated_to.origin()) {
            "the page had a URL of another origin when it was saved"
        } else if saved.serialize(ExcludeFragment::Yes) == navigated_to.serialize(ExcludeFragment::Yes) {
            "the page had a URL with another fragment when it was saved"
        } else {
            "the page had another URL when it was saved"
        },
    ))
}

impl NodePart for DocumentState {
    const NAME: &'static str = "document";
    const CLASS: NodeClassId = NodeClassId::Document;
    const IS_OF_WINDOWS: bool = true;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let saved = dom_snapshot::saved_document(on_main_thread(writer.vm()), node.cell());
        // NB: Where the browser loads the page again, it has a new opaque origin, for which its window loses the name.
        let is_of_page = is_same_document(node, page_writer(writer).windows[0].document.as_ref());
        if is_of_page && has_name_and_opaque_origin(&as_document(node)) {
            writer.refuse("a window with a name, whose origin is opaque");
        }
        let was_initial_about_blank_opened = as_document(node).window().is_some_and(|window| {
            let navigation = window.state().navigation(writer.vm());
            navigation.was_initial_about_blank_opened()
        });
        if is_of_page && was_initial_about_blank_opened {
            writer.refuse("a page that script wrote into the initial about:blank of its tab");
        }
        let mut load_timing = dom_bindings::document_load_timing_info(on_main_thread(writer.vm()), node.cell());
        let previous_unload = as_document(node).previous_document_unload_timing();
        let activation = as_document(node)
            .window()
            .and_then(|window| window.state().navigation(writer.vm()).activation_to_save(writer.vm()));
        Some(Self {
            encoding: saved.encoding,
            referrer: saved.referrer,
            scroll_position: saved.viewport_scroll_offset,
            focus: FocusState::of(writer, saved.focus),
            is_in_frame_with_keyboard: saved.is_in_frame_with_keyboard,
            time_origin: load_timing.navigation_start_time - estimated_monotonic_time_of_the_unix_epoch(),
            load_timing: load_moments(&mut load_timing).map(|moment| *moment).to_vec(),
            previous_unload: (
                previous_unload.unload_event_start_time,
                previous_unload.unload_event_end_time,
            ),
            activation,
            text_directive_user_activation: dom_snapshot::has_text_directive_user_activation(node),
            url: SavedUrl((*dom_bindings::document_url(on_main_thread(writer.vm()), node.cell())).clone()),
            was_initial_about_blank_opened,
            flags: saved.flags,
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let cx = on_main_thread(loader.vm());
        dom_snapshot::restore_viewport_scroll_offset(cx, node.cell(), self.scroll_position);
        let mut load_timing = DocumentLoadTimingInfo {
            navigation_start_time: self.time_origin + estimated_monotonic_time_of_the_unix_epoch(),
            ..Default::default()
        };
        for (moment, saved) in load_moments(&mut load_timing).into_iter().zip(self.load_timing) {
            *moment = saved;
        }
        dom_bindings::set_document_load_timing_info(cx, node.cell(), load_timing);
        update_document_timelines_to_now(cx, node.cell());
        let (unload_event_start_time, unload_event_end_time) = self.previous_unload;
        dom_bindings::set_document_previous_document_unload_timing(
            cx,
            node.cell(),
            DocumentUnloadTimingInfo {
                unload_event_start_time,
                unload_event_end_time,
            },
        );
        let document = as_document(node);
        once_loaded(loader, move |vm, _| {
            if let Some(window) = document.window() {
                window.state().navigation(vm).restore_activation(vm, self.activation);
            }
            // NB: No rendering update tells the fonts of a hidden document that nothing holds them up.
            document.font_computer().fonts().did_change_environment(vm);
        });
        if self.text_directive_user_activation {
            dom_bindings::set_text_directive_user_activation(cx, node.cell());
        }
        dom_bindings::set_document_referrer(cx, node.cell(), self.referrer);
        let url = self.url.0;
        let is_what_the_browser_navigated_to = is_same_document(node, page_loader(loader).windows[0].document.as_ref());
        if is_what_the_browser_navigated_to {
            refuse_page_of_another_url(&url, &dom_bindings::document_url(cx, node.cell()))?;
        } else {
            // NB: An about: URL says nothing of the origin.
            let origin_of_url = url.origin();
            if !origin_of_url.is_opaque() && !origin_of_url.is_same_origin(&as_document(node).origin()) {
                return Err(Refusal::damaged("a frame has a URL of another origin than its own"));
            }
            dom_snapshot::restore_document_url(cx, node.cell(), url.clone());
            let document = as_document(node);
            before_page_is_back(loader, move |vm, _| {
                replace_the_history_entry_of_a_loaded_frame(vm, &document, &url, self.was_initial_about_blank_opened);
            });
        }
        dom_snapshot::restore_document_flags(cx, node.cell(), self.flags);
        dom_snapshot::restore_document_encoding(cx, node.cell(), &self.encoding);
        after_insertion(loader, Stage::Interaction, move |loader| {
            if self.is_in_frame_with_keyboard {
                dom_snapshot::give_keyboard_to_frame_of(on_main_thread(loader.vm()), node.cell());
            }
            let trigger = self.focus.trigger.clone();
            match dom_snapshot::restore_focus(on_main_thread(loader.vm()), node.cell(), self.focus.into_saved(loader)) {
                true => Ok(()),
                false => Err(Refusal::unknown_choice("reason for a focus", &trigger.to_utf8())),
            }
        });
        Ok(())
    }
}

/// What the response, the creator and the meta and base elements of a document said of it.
#[derive(Snapshot)]
struct DocumentMetadata {
    /// Of the response, as reports of violations of its Content Security Policy say it. 0 if it did not come over HTTP.
    #[snapshot("HTTP status", absent_before = "a report of a violation said 0 for every document")]
    http_status: u16,
    #[snapshot("content type")]
    content_type: Utf16FlyString,
    /// In milliseconds since the Unix epoch.
    #[snapshot("last modified")]
    last_modified: Option<i64>,
    #[snapshot("Content-Language")]
    http_content_language: Option<Utf16String>,
    #[snapshot("about base URL")]
    about_base_url: Option<SavedUrl>,
    #[snapshot("pragma-set default language")]
    pragma_set_default_language: Option<Utf16String>,
    #[snapshot("frozen base URL")]
    frozen_base_url: Option<SavedUrl>,
}

impl NodePart for DocumentMetadata {
    const NAME: &'static str = "document metadata";
    const CLASS: NodeClassId = NodeClassId::Document;

    fn of(_: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let saved = dom_snapshot::saved_document_metadata(node);
        Some(Self {
            http_status: saved.http_status,
            content_type: saved.content_type,
            last_modified: saved.last_modified,
            http_content_language: saved.http_content_language,
            about_base_url: saved.about_base_url.map(SavedUrl),
            pragma_set_default_language: saved.pragma_set_default_language,
            frozen_base_url: saved.frozen_base_url.map(SavedUrl),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let saved = SavedDocumentMetadata {
            http_status: self.http_status,
            content_type: self.content_type,
            last_modified: self.last_modified,
            http_content_language: self.http_content_language,
            about_base_url: self.about_base_url.map(|url| url.0),
            pragma_set_default_language: self.pragma_set_default_language,
            frozen_base_url: self.frozen_base_url.map(|url| url.0),
        };
        dom_snapshot::restore_document_metadata(node, &saved);
        after_insertion(loader, Stage::Elements, move |loader| {
            dom_snapshot::restore_what_elements_said_of_document(on_main_thread(loader.vm()), node.cell(), saved);
            Ok(())
        });
        Ok(())
    }
}

/// A document that nothing shows. https://dom.spec.whatwg.org/#concept-document
#[derive(Snapshot)]
struct OtherDocumentState {
    #[snapshot("encoding")]
    encoding: Utf16String,
    #[snapshot("URL")]
    url: SavedUrl,
    /// Any other one is an opaque origin of its own, which nobody can tell from a new one.
    #[snapshot("has the origin of the document of the window")]
    has_origin_of_document_of_window: bool,
}

impl NodePart for OtherDocumentState {
    const NAME: &'static str = "document without a window";
    const CLASS: NodeClassId = NodeClassId::Document;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if is_document_of_window(writer, node) {
            return None;
        }
        let cx = on_main_thread(writer.vm());
        let saved = dom_snapshot::saved_document(cx, node.cell());
        let origin = as_document(node).origin();
        let has_origin_of_document_of_window = document_for(writer, realm_of_document(node))
            .is_some_and(|of_window| origin.is_same_origin(&of_window.origin()));
        if !has_origin_of_document_of_window && !origin.is_opaque() {
            writer.refuse("a document without a window that has the origin of another site");
        }
        Some(Self {
            encoding: saved.encoding,
            url: SavedUrl((*dom_bindings::document_url(cx, node.cell())).clone()),
            has_origin_of_document_of_window,
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let cx = on_main_thread(loader.vm());
        dom_snapshot::restore_document_encoding(cx, node.cell(), &self.encoding);
        dom_snapshot::restore_document_url(cx, node.cell(), self.url.0);
        if self.has_origin_of_document_of_window {
            as_document(node).set_origin(document_of_page(loader).origin());
        }
        Ok(())
    }
}

/// What an element has scrolled to, in units of 1/64 CSS pixel.
#[derive(Snapshot)]
struct ScrollOffset {
    #[snapshot("scroll position")]
    offset: (i32, i32),
}

impl NodePart for ScrollOffset {
    const NAME: &'static str = "scrolled element";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let offset = dom_snapshot::element_scroll_offset(on_main_thread(writer.vm()), node.cell());
        (offset != (0, 0)).then_some(Self { offset })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Interaction, move |loader| {
            dom_snapshot::restore_element_scroll_offset(on_main_thread(loader.vm()), node.cell(), self.offset);
            Ok(())
        });
        Ok(())
    }
}

/// https://drafts.csswg.org/css-sizing-4/#last-remembered
#[derive(Snapshot)]
struct RememberedSize {
    #[snapshot("last remembered inline and block size")]
    size: dom_snapshot::SavedRememberedSize,
}

impl NodePart for RememberedSize {
    const NAME: &'static str = "remembered size";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !node.is_connected() {
            return None;
        }
        layout_memory_around(writer, node)
            .remembered_size(node)
            .map(|size| Self { size })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let (inline_size, block_size) = self.size;
        if inline_size.is_some_and(i32::is_negative) || block_size.is_some_and(i32::is_negative) {
            return Err(Refusal::damaged("an element remembers a size below zero"));
        }
        before_first_layout_of_document_with(loader, node, Stage::RememberedSizes, move |loader| {
            dom_snapshot::restore_remembered_size(on_main_thread(loader.vm()), node.cell(), self.size);
            Ok(())
        });
        Ok(())
    }
}

fn layout_memory_around<'a>(writer: &'a mut Writer<'_>, node: NodeRef) -> &'a dom_snapshot::LayoutMemory {
    let cx = on_main_thread(writer.vm());
    let document = node.document();
    page_writer(writer)
        .layout_memories
        .entry(core::ptr::from_ref(document.cell()))
        .or_insert_with(|| dom_snapshot::LayoutMemory::of_document(cx, document.cell()))
}

/// What an element with content-visibility: auto knows of being seen, of which no event told the page yet.
/// https://drafts.csswg.org/css-contain-2/#relevant-to-the-user
#[derive(Snapshot)]
struct ContentVisibility {
    #[snapshot("whether it is close to the viewport")]
    is_close_to_the_viewport: Option<bool>,
    #[snapshot("whether its contents are laid out")]
    is_relevant_to_the_user: bool,
}

impl NodePart for ContentVisibility {
    const NAME: &'static str = "content visibility";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let this = Self {
            is_close_to_the_viewport: dom_snapshot::is_close_to_the_viewport(node),
            is_relevant_to_the_user: node.is_connected()
                && layout_memory_around(writer, node).is_relevant_to_the_user(node),
        };
        (this.is_close_to_the_viewport.is_some() || this.is_relevant_to_the_user).then_some(this)
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if let Some(is_close_to_the_viewport) = self.is_close_to_the_viewport {
            dom_snapshot::restore_proximity_to_the_viewport(node, is_close_to_the_viewport);
        }
        if self.is_relevant_to_the_user {
            before_first_layout_of_document_with(loader, node, Stage::RelevanceToTheUser, move |loader| {
                dom_snapshot::restore_relevance_to_the_user(on_main_thread(loader.vm()), node.cell());
                Ok(())
            });
        }
        Ok(())
    }
}

/// https://drafts.csswg.org/css-conditional-5/#scrolled
#[derive(Snapshot)]
struct ScrollDirection {
    #[snapshot("edges that the last scrolls went toward")]
    edges: LastScrollDirection,
}

impl NodePart for ScrollDirection {
    const NAME: &'static str = "scroller with a direction";
    const CLASS: NodeClassId = NodeClassId::ParentNode;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !node.is_element() && !node.is_document() {
            return None;
        }
        let edges = dom_snapshot::last_scroll_direction(on_main_thread(writer.vm()), node.cell());
        (edges.0 != 0).then_some(Self { edges })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if !node.is_element() && !node.is_document() {
            return Err(Refusal::damaged(
                "a direction of scrolling of something that cannot scroll",
            ));
        }
        after_insertion(loader, Stage::Interaction, move |loader| {
            dom_snapshot::restore_last_scroll_direction(on_main_thread(loader.vm()), node.cell(), self.edges);
            Ok(())
        });
        Ok(())
    }
}

/// What scrolling, layout and time left in the elements that the user agent made for an element. They are not in the
/// file, as a loaded page makes them anew.
#[derive(Snapshot)]
struct ElementsOfUserAgent {
    #[snapshot("elements")]
    elements: Vec<ElementOfUserAgent>,
}

#[derive(Snapshot)]
struct ElementOfUserAgent {
    #[snapshot("place")]
    place: PlaceInTreeOfUserAgent,
    #[snapshot("scrolled element")]
    scroll_offset: Option<ScrollOffset>,
    #[snapshot("scroller with a direction")]
    scroll_direction: Option<ScrollDirection>,
    #[snapshot("remembered size")]
    remembered_size: Option<RememberedSize>,
    #[snapshot("content visibility")]
    content_visibility: Option<ContentVisibility>,
    #[snapshot("CSS animations")]
    css_animations: Option<CssAnimations>,
}

/// How a loaded page finds an element again that the user agent makes.
#[derive(Clone, Snapshot)]
pub(super) enum PlaceInTreeOfUserAgent {
    /// https://drafts.csswg.org/css-pseudo-4/#element-backed
    #[snapshot("pseudo-element")]
    PseudoElement { name: Utf16String },
    /// https://svgwg.org/svg2-draft/struct.html#UseShadowTree
    #[snapshot("element in the shadow tree of a use element")]
    CloneOfUseElement { position: u32 },
}

impl PlaceInTreeOfUserAgent {
    fn of(host: NodeRef, element: NodeRef, position: usize) -> Option<Self> {
        if dom_snapshot::is_use_element(host) {
            return u32::try_from(position)
                .ok()
                .map(|position| Self::CloneOfUseElement { position });
        }
        // NB: Such an element may have elements of its own that the user agent made.
        let is_of_host = element.root().host() == Some(host);
        let name = dom_snapshot::name_of_associated_shadow_host_pseudo_element(element).filter(|_| is_of_host)?;
        Some(Self::PseudoElement {
            name: Utf16String::from_utf8(name),
        })
    }

    /// The element, unless the host does not have it, as the user agent makes some only once they show something.
    pub(super) fn find(&self, vm: &Vm, host: NodeRef) -> Option<NodeRef> {
        match self {
            Self::PseudoElement { name } => {
                dom_snapshot::element_of_pseudo_element(on_main_thread(vm), host.cell(), &name.to_utf8())
            }
            Self::CloneOfUseElement { position } => {
                let elements = dom_snapshot::elements_of_user_agent(host);
                elements.get(usize::try_from(*position).ok()?).copied()
            }
        }
    }
}

impl NodePart for ElementsOfUserAgent {
    const NAME: &'static str = "elements that the user agent made";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let mut elements = Vec::new();
        for (position, element) in dom_snapshot::elements_of_user_agent(node).into_iter().enumerate() {
            let scroll_offset = ScrollOffset::of(writer, element);
            let scroll_direction = ScrollDirection::of(writer, element);
            let remembered_size = RememberedSize::of(writer, element);
            let content_visibility = ContentVisibility::of(writer, element);
            let css_animations = CssAnimations::of(writer, element);
            let has_any = scroll_offset.is_some()
                || scroll_direction.is_some()
                || remembered_size.is_some()
                || content_visibility.is_some()
                || css_animations.is_some();
            if !has_any {
                continue;
            }
            match PlaceInTreeOfUserAgent::of(node, element, position) {
                Some(place) => elements.push(ElementOfUserAgent {
                    place,
                    scroll_offset,
                    scroll_direction,
                    remembered_size,
                    content_visibility,
                    css_animations,
                }),
                // NB: The controls of a loaded page are those of media that was not used yet.
                None if dom_snapshot::is_media_element(node) => {}
                None => writer.refuse("an element that the user agent made, with a state that no new one has"),
            }
        }
        (!elements.is_empty()).then_some(Self { elements })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Elements, move |loader| {
            for saved in self.elements {
                if let Some(animations) = saved.css_animations {
                    let animations = animations.into_saved()?;
                    restore_css_animations_later(loader, node, Some(saved.place.clone()), animations);
                }
                let Some(element) = saved.place.find(loader.vm(), node) else {
                    continue;
                };
                if let Some(offset) = saved.scroll_offset {
                    offset.restore(loader, element)?;
                }
                if let Some(direction) = saved.scroll_direction {
                    direction.restore(loader, element)?;
                }
                if let Some(size) = saved.remembered_size {
                    size.restore(loader, element)?;
                }
                if let Some(visibility) = saved.content_visibility {
                    visibility.restore(loader, element)?;
                }
            }
            Ok(())
        });
        Ok(())
    }
}

/// The scroll containers of a document that follow the snap areas they are snapped to.
/// https://drafts.csswg.org/css-scroll-snap-1/#re-snap
#[derive(Snapshot, Trace)]
struct SnappedScrollContainers {
    #[snapshot("scroll containers")]
    containers: Vec<SnappedScrollContainer>,
}

#[derive(Snapshot, Trace)]
struct SnappedScrollContainer {
    #[snapshot("scroll container")]
    scroll_container: SavedNodeRef,
    #[snapshot("snap areas in x")]
    x: Vec<SavedElementRef>,
    #[snapshot("snap areas in y")]
    y: Vec<SavedElementRef>,
}

impl NodePart for SnappedScrollContainers {
    const NAME: &'static str = "snapped scroll containers";
    const CLASS: NodeClassId = NodeClassId::Document;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let saved = dom_snapshot::saved_snapped_areas(on_main_thread(writer.vm()), node.cell())
            .inspect_err(|what| writer.refuse(*what))
            .ok()?;
        let containers: Vec<_> = saved
            .into_iter()
            .filter(|container| container.scroll_container.is_connected())
            .map(|container| SnappedScrollContainer {
                scroll_container: SavedNodeRef(container.scroll_container),
                x: container.x.into_iter().map(Into::into).collect(),
                y: container.y.into_iter().map(Into::into).collect(),
            })
            .collect();
        (!containers.is_empty()).then_some(Self { containers })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Interaction, move |loader| {
            for container in self.containers {
                let areas = SavedSnappedAreas {
                    scroll_container: container.scroll_container.0,
                    x: container.x.into_iter().map(|area| area.0).collect(),
                    y: container.y.into_iter().map(|area| area.0).collect(),
                };
                dom_snapshot::restore_snapped_areas(on_main_thread(loader.vm()), node.cell(), areas);
            }
            Ok(())
        });
        Ok(())
    }
}

/// https://drafts.csswg.org/cssom-view-1/#document-pending-scroll-events
#[derive(Snapshot, Trace)]
struct PendingScrollEvents {
    #[snapshot("pending scroll events")]
    events: Vec<PendingScrollEvent>,
    #[snapshot("promises of scrolls")]
    promises: Vec<StoredPromise>,
    #[snapshot("end of a smooth scroll that nobody saw")]
    end_of_unseen_scroll: Option<ScrolledNode>,
}

#[derive(Snapshot, Trace)]
struct ScrolledNode {
    #[snapshot("the document, for its viewport, or an element")]
    node: SavedNodeRef,
    /// In units of 1/64 CSS pixel.
    #[snapshot("scroll position")]
    offset: (i32, i32),
}

#[derive(Snapshot, Trace)]
struct PendingScrollEvent {
    #[snapshot("target")]
    target: SavedEventTargetRef,
    #[snapshot("is a scrollend event")]
    is_scrollend: bool,
}

impl NodePart for PendingScrollEvents {
    const NAME: &'static str = "pending scroll events";
    const CLASS: NodeClassId = NodeClassId::Document;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let owed = match owed_by_scrolls(writer.vm(), &as_document(node)) {
            Ok(owed) => owed,
            Err(why) => {
                writer.refuse(why);
                return None;
            }
        };
        let unseen = owed.end_of_unseen_scroll.as_ref();
        let moved = unseen.filter(|end| end.moves_the_box).map(|end| end.node.as_ptr());
        let pending = cssom_view::pending_scroll_events(on_main_thread(writer.vm()), node.cell());
        let pending = pending
            .into_iter()
            .map(|(target, event_type)| (target.as_ptr(), event_type == PendingScrollEventType::ScrollEnd));
        let owed_scrollend_events = owed.scrollend_events.values();
        let owed_scrollend_events = owed_scrollend_events.iter().map(|target| (target.as_ptr(), true));
        let events: Vec<_> = pending
            .chain(moved.map(|target| (target, false)))
            .chain(owed_scrollend_events)
            .chain(moved.map(|target| (target, true)))
            .map(|(target, is_scrollend)| PendingScrollEvent {
                // SAFETY: The document and the scrolls of its navigable keep the targets of their events alive.
                target: SavedEventTargetRef(unsafe { CppEventTarget::from_raw(target) }),
                is_scrollend,
            })
            .collect();
        let promises = owed.promises.to_vec();
        let end_of_unseen_scroll = unseen.map(|end| {
            note_loss("the rest of the way of a smooth scroll in a hidden page");
            ScrolledNode {
                // SAFETY: The scrolls of the navigable keep the node alive.
                node: SavedNodeRef::of_node(unsafe { &*end.node.as_ptr().cast() }),
                offset: (end.offset.x.raw_value(), end.offset.y.raw_value()),
            }
        });
        let is_something = !events.is_empty() || !promises.is_empty() || end_of_unseen_scroll.is_some();
        is_something.then_some(Self {
            events,
            promises,
            end_of_unseen_scroll,
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Listeners, move |loader| {
            if let Some(ScrolledNode { node, offset }) = &self.end_of_unseen_scroll {
                let cx = on_main_thread(loader.vm());
                if node.0.is_document() {
                    dom_snapshot::restore_viewport_scroll_offset(cx, node.0.cell(), *offset);
                } else {
                    dom_snapshot::restore_element_scroll_offset(cx, node.0.cell(), *offset);
                }
            }
            for event in &self.events {
                let event_type = if event.is_scrollend {
                    PendingScrollEventType::ScrollEnd
                } else {
                    PendingScrollEventType::Scroll
                };
                cssom_view::append_pending_scroll_event(
                    on_main_thread(loader.vm()),
                    node.cell(),
                    event.target.0.cell(),
                    event_type,
                );
            }
            owe_promises_of_ended_scrolls(loader.vm(), &as_document(node), &self.promises);
            Ok(())
        });
        Ok(())
    }
}

/// The contents of a template element. https://html.spec.whatwg.org/multipage/scripting.html#template-contents
#[derive(Snapshot)]
struct TemplateContents {
    #[snapshot("template contents")]
    contents: SavedNodeRef,
}

impl NodePart for TemplateContents {
    const NAME: &'static str = "template";
    const CLASS: NodeClassId = NodeClassId::HTMLTemplateElement;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !dom_snapshot::is_template(node) {
            return None;
        }
        let contents = dom_snapshot::template_contents(on_main_thread(writer.vm()), node.cell());
        Some(Self {
            contents: SavedNodeRef(contents),
        })
    }

    fn restore(self, _: &mut Loader<'_>, _: NodeRef) -> Result<(), Refusal> {
        // NB: The fragment is that of the template already: nodes::make_node() asks the template for it.
        Ok(())
    }
}

/// What a few elements have besides, each with its own way into the element.
#[derive(Snapshot)]
struct SmallThings {
    /// https://html.spec.whatwg.org/multipage/urls-and-fetching.html#cryptographicnonce, unless the attribute says it.
    #[snapshot("[[CryptographicNonce]]")]
    nonce: Option<Utf16String>,
    #[snapshot("custom validity error message")]
    custom_validity_message: Option<Utf16String>,
    /// Whether the page has had the load or error event for the image, for img elements.
    #[snapshot("image has had its event")]
    image_has_had_its_event: Option<bool>,
    /// None inside is null.
    #[snapshot("form owner given by the parser")]
    form_owner: Option<Option<SavedFormRef>>,
    #[snapshot("states set")]
    custom_states: Vec<Utf16FlyString>,
    #[snapshot("attached internals")]
    attached_internals: Option<Ref<ElementInternals>>,
    /// Because a policy blocked it, or because nothing in it is valid.
    #[snapshot("style attribute has no declarations")]
    has_style_attribute_without_effect: bool,
    #[snapshot("style attribute is exempt from policies when the element is inserted")]
    is_detached_with_exempt_style_attribute: bool,
    /// What an event told last. https://drafts.csswg.org/css-contain-2/#content-visibility-auto-state-change
    #[snapshot("content-visibility: auto state")]
    content_visibility_auto_state: Option<ContentVisibilityAutoFlags>,
}

impl NodePart for SmallThings {
    const NAME: &'static str = "element";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let cx = on_main_thread(writer.vm());
        if dom_snapshot::has_scrolled_pseudo_element(node) {
            note_loss("the scroll position of a pseudo-element");
        }
        let image_has_had_its_event = match dom_snapshot::saved_image(cx, node.cell()) {
            Some(Err(what)) => {
                writer.refuse(what);
                None
            }
            Some(Ok(has_had_its_event)) => Some(has_had_its_event),
            None => None,
        };
        let this = Self {
            nonce: dom_snapshot::nonce_to_save(cx, node.cell()),
            custom_validity_message: dom_snapshot::custom_validity_message(cx, node.cell()),
            image_has_had_its_event,
            form_owner: dom_snapshot::form_owner_to_save(cx, node.cell()).map(|owner| owner.map(Into::into)),
            custom_states: libweb_rust::html::custom_states::custom_states(cx, node.cell()),
            attached_internals: dom_snapshot::attached_internals(cx, node.cell())
                // SAFETY: The element keeps its ElementInternals alive.
                .map(|internals| unsafe { Gc::from_non_null(internals.cast()) }),
            has_style_attribute_without_effect: dom_snapshot::has_style_attribute_without_effect(cx, node.cell()),
            is_detached_with_exempt_style_attribute: dom_snapshot::is_detached_with_exempt_style_attribute(
                cx,
                node.cell(),
            ),
            content_visibility_auto_state: dom_snapshot::saved_content_visibility_auto_state(node),
        };
        let has_any = this.nonce.is_some()
            || this.custom_validity_message.is_some()
            || this.image_has_had_its_event.is_some()
            || this.form_owner.is_some()
            || !this.custom_states.is_empty()
            || this.attached_internals.is_some()
            || this.has_style_attribute_without_effect
            || this.is_detached_with_exempt_style_attribute
            || this.content_visibility_auto_state.is_some();
        has_any.then_some(this)
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let cx = on_main_thread(loader.vm());
        if let Some(has_had_its_event) = self.image_has_had_its_event {
            dom_snapshot::restore_image(cx, node.cell(), has_had_its_event);
        }
        if self.has_style_attribute_without_effect {
            dom_snapshot::drop_declarations_of_style_attribute(cx, node.cell());
        }
        if self.is_detached_with_exempt_style_attribute {
            dom_snapshot::exempt_style_attribute_from_policies(cx, node.cell());
        }
        after_insertion(loader, Stage::Elements, move |loader| {
            let cx = on_main_thread(loader.vm());
            if let Some(nonce) = self.nonce {
                dom_snapshot::restore_nonce(cx, node.cell(), nonce);
            }
            if let Some(state) = self.content_visibility_auto_state {
                dom_snapshot::restore_content_visibility_auto_state(cx, node.cell(), state);
            }
            if let Some(message) = &self.custom_validity_message {
                dom_snapshot::restore_custom_validity_message(cx, node.cell(), message);
            }
            if let Some(owner) = self.form_owner {
                dom_snapshot::restore_form_owner(cx, node.cell(), owner.map(|owner| owner.0));
            }
            for state in self.custom_states {
                libweb_rust::html::custom_states::add_custom_state(cx, node.cell(), state);
            }
            if let Some(internals) = self.attached_internals {
                dom_snapshot::restore_attached_internals(cx, node.cell(), internals.as_non_null().cast());
            }
            Ok(())
        });
        Ok(())
    }
}
