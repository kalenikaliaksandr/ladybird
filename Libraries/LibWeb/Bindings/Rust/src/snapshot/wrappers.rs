/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The objects by which script knows nodes, objects of interfaces and windows. The file says what an object is about,
//! and what script did to the object itself: its own properties, its [[Prototype]], and whether it can be extended.
//!
//! Some objects are only a way to look at something else, like `navigator` or `element.classList`. They have the way that
//! script gets to them, and the loader goes that way, so that script which goes there again finds the same object.

use core::ffi::c_void;
use core::ptr::NonNull;

use ak::Utf16String;
use libjs_rust::api::snapshot::{self, ClassId, EmbedderDecision};
use libjs_rust::api::{
    CellHeader, Gc, Object, PropertyKey, Realm, Vm, host_class_of, host_data_of, is_host_instance_of, wrappable_of,
};
use libweb_rust::dom::bindings::{self as dom_bindings, AttrNamePart, EventTargetCell};
use libweb_rust::dom::node_core::NodeType;
use libweb_rust::dom::node_ref::NodeRef;

use super::page_writer;
use super::parts::EventTargetState;
use super::views::WayFromSheet;
use super::{
    Field, JsLoader, JsWriter, KindByHand, Loader, Refusal, SnapshotField, Stage, WINDOW_PROXY as WINDOW_PROXY_KIND,
    WRAPPER as WRAPPER_KIND, Wire, Writer, after_insertion, interfaces, leftovers, name_of_cell, new_realm_for, nodes,
    to_utf8, views,
};
use crate::bindings::conversions::{window_proxy_cell, window_proxy_from_object, window_proxy_of_realm};
use crate::bindings::dom_node::{DomNode, wrap_node_in_realm};
use crate::bindings::global_object::CppWindow;
use crate::bindings::world::{on_main_thread, with_call_context};
use crate::bindings::wrapper::preserve_wrapper;
use crate::dom::element::get_attribute_node_ns;
use crate::html::window_proxy::{WINDOW_PROXY_CLASS, window_in_this_process, window_proxy_core};
use libweb_rust::dom::page_snapshot as dom_snapshot;
use libweb_rust::html::navigable_container;

/// What an object is about.
enum Subject {
    Node(NodeRef),
    /// The object of an interface with a state of its own, which has a kind.
    Interface(Gc<CellHeader>),
    /// The attributes that lead to the object from the window.
    WayFromWindow(&'static [&'static str]),
    /// An attribute that leads to the object from a node.
    WayFromNode(NodeRef, &'static str),
    WayFromSheet(WayFromSheet),
    /// The Attr node of an element for one of its attributes.
    Attribute(AttributeOfElement),
}

struct AttributeOfElement {
    element: NodeRef,
    namespace: Option<Utf16String>,
    local_name: Utf16String,
}

impl AttributeOfElement {
    /// None if no element has the attribute.
    fn of(vm: &Vm, attribute: NodeRef) -> Option<Self> {
        let cx = on_main_thread(vm);
        let name_part = |part| dom_bindings::attr_name_part(cx, attribute.cell(), part).map(Utf16String::from);
        Some(Self {
            element: dom_bindings::attr_owner_element(cx, attribute.cell())?,
            namespace: name_part(AttrNamePart::Namespace),
            local_name: name_part(AttrNamePart::LocalName)?,
        })
    }

    fn find_in_realm(&self, vm: &Vm, realm: Gc<Realm>) -> Option<Gc<Object>> {
        let element = DomNode::from(self.element.cell());
        with_call_context(vm, realm, |cx| {
            let attribute = get_attribute_node_ns(&element, cx, self.namespace.clone(), self.local_name.clone());
            attribute
                .ok()
                .flatten()
                .map(|attribute| wrap_node_in_realm(realm, attribute.cell()))
        })
    }
}

const NODE: u8 = 0;
const INTERFACE: u8 = 1;
const WAY_FROM_WINDOW: u8 = 2;
const WAY_FROM_NODE: u8 = 3;
const WAY_FROM_SHEET: u8 = 4;
const ATTRIBUTE: u8 = 5;

/// The object itself, or the cell behind it, as an address that tells objects of any world apart.
pub(super) fn cell_behind(object: Gc<Object>) -> Option<Gc<CellHeader>> {
    let cell = host_data_of(&object).or_else(|| wrappable_of(&object))?;
    // SAFETY: The object keeps the cell alive.
    Some(unsafe { Gc::from_non_null(cell.cast()) })
}

/// Goes from an object to the one that its attributes lead to, with the getters of a realm that the page did not change.
pub(super) fn follow(vm: &Vm, mut object: Gc<Object>, way: &[impl AsRef<str>]) -> Option<Gc<Object>> {
    for attribute in way {
        let attribute = attribute.as_ref();
        let key = attribute
            .parse::<u32>()
            .map_or_else(|_| PropertyKey::from_utf8(attribute), PropertyKey::from);
        let value = object.get(vm, &key).ok()?;
        object = value.is_object().then(|| value.as_object())?;
    }
    Some(object)
}

fn subject_of(writer: &mut Writer<'_>, object: Gc<Object>) -> Result<Subject, EmbedderDecision> {
    let refused = |what: String| Err(EmbedderDecision::Refused(what));
    if let Some(node) = wrappable_of(&object).and_then(|wrappable| {
        // SAFETY: The object keeps what it wraps alive.
        nodes::as_node(unsafe { Gc::from_non_null(wrappable.cast()) })
    }) {
        if node.node_type() != NodeType::ATTRIBUTE_NODE {
            return Ok(Subject::Node(node));
        }
        let Some(attribute) = AttributeOfElement::of(writer.vm(), node) else {
            return refused("Attr: one that no element has".to_string());
        };
        return Ok(Subject::Attribute(attribute));
    }
    let Some(cell) = cell_behind(object) else {
        return Err(EmbedderDecision::BuiltIn);
    };
    let name = name_of_cell(cell);
    let realm = object.shape().realm();
    if let Some(way) = way_from_window(writer, realm, cell, &name) {
        return Ok(Subject::WayFromWindow(way));
    }
    if let Some((node, attribute)) = views::way_from_node(writer, realm, cell, &name) {
        return Ok(Subject::WayFromNode(node, attribute));
    }
    if let Some(way) = views::way_from_sheet(writer.vm(), cell, &name) {
        return Ok(Subject::WayFromSheet(way));
    }
    if interfaces::interface_of(cell).is_some() {
        return Ok(Subject::Interface(cell));
    }
    if views::is_css_rule(&name) {
        return refused(format!("{name}: a CSS rule that is in no style sheet"));
    }
    refused(format!("{name}: objects of this interface are not in snapshots yet"))
}

fn way_from_window(
    writer: &mut Writer<'_>,
    realm: Gc<Realm>,
    cell: Gc<CellHeader>,
    name: &str,
) -> Option<&'static [&'static str]> {
    let new_realm = new_realm_for(writer, realm);
    let vm = writer.vm();
    let way = views::WAYS_FROM_WINDOW.iter().find(|(class, way)| {
        *class == name && follow(vm, new_realm.global_object(), way).and_then(cell_behind) == Some(cell)
    });
    way.map(|(_, way)| *way)
}

/// The objects that only show something of the window, a node or a style sheet, and that script changed. The page finds
/// them again by an attribute, so nothing has to refer to them.
pub(super) fn changed_views(writer: &mut Writer<'_>) -> Vec<Gc<Object>> {
    let mut objects = Vec::new();
    leftovers::for_each_cell(&mut |cell| {
        if super::is_cpp_cell(cell) || nodes::as_node(cell).is_some() {
            return;
        }
        objects.extend(cell.downcast::<Object>().filter(|object| {
            host_class_of(object).is_some()
                && object.shape().realm() == writer.realm()
                && cell_behind(*object).is_some()
                && snapshot::may_have_changes(writer, *object)
        }));
    });
    let new_realm = new_realm_for(writer, writer.realm());
    objects.retain(|object| {
        let is_view = |subject: &Subject| !matches!(subject, Subject::Node(_) | Subject::Interface(_));
        let subject = subject_of(writer, *object).ok().filter(is_view);
        let new = subject.and_then(|subject| counterpart(writer.vm(), new_realm, &subject));
        new.is_some_and(|new| snapshot::has_changes(writer, *object, new))
    });
    objects
}

pub(super) fn decide(writer: &mut Writer<'_>, object: Gc<Object>) -> EmbedderDecision {
    let class = host_class_of(&object);
    if snapshot::class_of(object).id == ClassId::HostFunction || class.is_none() {
        return EmbedderDecision::BuiltIn;
    }
    if is_host_instance_of(&object, &WINDOW_PROXY_CLASS) {
        return match realm_of_window_proxy(object).is_some() || frame_of_window_proxy(writer, object).is_some() {
            true => EmbedderDecision::Kind(&WINDOW_PROXY_KIND),
            false => EmbedderDecision::Refused(
                "WindowProxy: a window of another process that no frame of the page has".to_string(),
            ),
        };
    }
    match subject_of(writer, object) {
        Err(decision) => decision,
        Ok(_) => EmbedderDecision::Kind(&WRAPPER_KIND),
    }
}

/// The realm of the window that a WindowProxy stands for now, if it is in this process.
pub(super) fn realm_of_window_proxy(object: Gc<Object>) -> Option<Gc<Realm>> {
    if !is_host_instance_of(&object, &WINDOW_PROXY_CLASS) {
        return None;
    }
    let window_proxy = window_proxy_from_object(object)?;
    let window = window_in_this_process(window_proxy_core(&window_proxy))?;
    // SAFETY: A WindowProxy keeps its window alive.
    Some(
        unsafe { CppWindow::from_raw(window.as_ptr()) }
            .relevant_settings_object()
            .realm(),
    )
}

/// The object of the new realm that script did nothing to.
fn counterpart(vm: &Vm, new_realm: Gc<Realm>, subject: &Subject) -> Option<Gc<Object>> {
    match subject {
        Subject::Node(node) => Some(wrap_node_in_realm(new_realm, node.cell())),
        Subject::Interface(cell) => interfaces::wrap_cell(vm, new_realm, *cell),
        Subject::WayFromWindow(way) => follow(vm, new_realm.global_object(), way),
        Subject::WayFromNode(node, attribute) => follow(vm, wrap_node_in_realm(new_realm, node.cell()), &[attribute]),
        Subject::WayFromSheet(WayFromSheet { sheet, steps }) => {
            let sheet: Gc<CellHeader> = sheet.upcast();
            follow(vm, interfaces::wrap_cell(vm, new_realm, sheet)?, steps)
        }
        Subject::Attribute(attribute) => attribute.find_in_realm(vm, new_realm),
    }
}

/// The event target behind an object that is no node, if it is one.
pub(super) fn event_target_of_object(object: &Object) -> Option<NonNull<EventTargetCell>> {
    // NB: The objects of interfaces implemented in Rust have the C++ EventTarget that they own as their wrappable.
    wrappable_of(object).map(NonNull::cast)
}

pub(super) struct WrapperKind;

impl KindByHand for WrapperKind {
    const NAME: &'static str = "platform object";
    const FIELD_COUNT: usize = 2;

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("changes by script", snapshot::wire_of_changes()));
        fields.push(Field::new("event target", Wire::optional(EventTargetState::wire())));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let object = cell.downcast::<Object>().expect("the kind is one of objects");
        let Ok(subject) = subject_of(writer, object) else {
            return writer.refuse("an object whose subject is gone");
        };
        if writer.is_searching() {
            match &subject {
                Subject::Node(node)
                | Subject::WayFromNode(node, _)
                | Subject::Attribute(AttributeOfElement { element: node, .. }) => {
                    writer.enter_field("node");
                    nodes::reference_to(writer, node.cell());
                }
                Subject::Interface(cell) => {
                    writer.enter_field("");
                    writer.reference(*cell);
                }
                Subject::WayFromSheet(way) => {
                    writer.enter_field("style sheet");
                    writer.reference(way.sheet.upcast());
                }
                Subject::WayFromWindow(_) => {}
            }
        } else {
            writer.write_head(|writer| match &subject {
                Subject::Node(node) => {
                    writer.write_byte(NODE);
                    nodes::write_reference(writer, node.cell());
                }
                Subject::Interface(cell) => {
                    writer.write_byte(INTERFACE);
                    writer.write_cell(*cell);
                }
                Subject::WayFromWindow(way) => {
                    writer.write_byte(WAY_FROM_WINDOW);
                    writer.write_unsigned(way.len() as u64);
                    for attribute in *way {
                        writer.write_text(Utf16String::from_utf8(attribute).as_units());
                    }
                }
                Subject::WayFromNode(node, attribute) => {
                    writer.write_byte(WAY_FROM_NODE);
                    nodes::write_reference(writer, node.cell());
                    writer.write_text(Utf16String::from_utf8(attribute).as_units());
                }
                Subject::Attribute(AttributeOfElement {
                    element,
                    namespace,
                    local_name,
                }) => {
                    writer.write_byte(ATTRIBUTE);
                    nodes::write_reference(writer, element.cell());
                    namespace.write(writer);
                    local_name.write(writer);
                }
                Subject::WayFromSheet(WayFromSheet { sheet, steps }) => {
                    writer.write_byte(WAY_FROM_SHEET);
                    writer.write_cell(sheet.upcast());
                    writer.write_unsigned(steps.len() as u64);
                    for step in steps {
                        writer.write_text(Utf16String::from_utf8(step).as_units());
                    }
                }
            });
        }
        writer.enter_field("changes by script");
        let (vm, new_realm) = (writer.vm(), new_realm_for(writer, object.shape().realm()));
        match counterpart(vm, new_realm, &subject) {
            Some(new) if matches!(subject, Subject::WayFromSheet(_)) && cell_behind(new) != cell_behind(object) => {
                writer.refuse("an object of a style sheet that its attributes do not lead to");
            }
            Some(new) => snapshot::write_changes(writer, object, new),
            None => writer.refuse("an object that a new realm does not have"),
        }
        writer.enter_field("event target");
        let event_target = match &subject {
            // NB: The record of the window has those of its objects.
            Subject::Attribute(_) => event_target_of_object(&object),
            _ => None,
        };
        // SAFETY: The object keeps its event target alive.
        let state = event_target.and_then(|target| EventTargetState::of_target(writer, unsafe { target.as_ref() }));
        state.write(writer);
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let (vm, realm) = (loader.vm(), loader.realm());
        let object = match loader.read_byte()? {
            NODE => Some(wrap_node_in_realm(realm, nodes::read_reference(loader)?.cell())),
            INTERFACE => {
                let cell = loader.read_cell()?;
                interfaces::wrap_cell(vm, realm, cell)
            }
            WAY_FROM_WINDOW => {
                let way = (0..loader.read_count()?)
                    .map(|_| Ok(to_utf8(&loader.read_text()?)))
                    .collect::<Result<Vec<_>, Refusal>>()?;
                let object = follow(vm, realm.global_object(), &way);
                if object.is_none() {
                    return Err(Refusal::new(format!("this build has no window.{}", way.join("."))));
                }
                object
            }
            WAY_FROM_NODE => {
                let node = nodes::read_reference(loader)?;
                let attribute = to_utf8(&loader.read_text()?);
                follow(vm, wrap_node_in_realm(realm, node.cell()), &[attribute])
            }
            ATTRIBUTE => {
                let attribute = AttributeOfElement {
                    element: nodes::read_reference(loader)?,
                    namespace: loader.read_boolean()?.then(|| loader.read_text()).transpose()?,
                    local_name: loader.read_text()?,
                };
                attribute.find_in_realm(vm, realm)
            }
            WAY_FROM_SHEET => {
                let sheet = loader.read_cell()?;
                let steps = (0..loader.read_count()?)
                    .map(|_| Ok(to_utf8(&loader.read_text()?)))
                    .collect::<Result<Vec<_>, Refusal>>()?;
                let sheet = interfaces::wrap_cell(vm, realm, sheet);
                sheet.and_then(|sheet| follow(vm, sheet, &steps))
            }
            _ => None,
        };
        let object = object.ok_or_else(|| Refusal::damaged("an object is about nothing"))?;
        Ok(object.upcast())
    }

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        let object = cell.downcast::<Object>().expect("the kind is one of objects");
        if index == 0 {
            if snapshot::read_changes(loader, object)? {
                preserve_wrapper(loader.vm(), object);
            }
        } else if let Some(state) = Option::<EventTargetState>::read(loader, wire)? {
            let target = event_target_of_object(&object)
                .ok_or_else(|| Refusal::damaged("listeners of something that has none"))?;
            after_insertion(loader, Stage::Listeners, move |loader| {
                // SAFETY: The object, which the loader has, keeps its event target alive.
                state.restore_to(loader, unsafe { target.as_ref() });
                Ok(())
            });
        }
        Ok(())
    }
}

/// The iframe element whose document is in another process, and whose WindowProxy the object is.
fn frame_of_window_proxy(writer: &mut Writer<'_>, object: Gc<Object>) -> Option<NodeRef> {
    let cx = on_main_thread(writer.vm());
    let window_proxy = window_proxy_cell(window_proxy_from_object(object)?);
    let documents: Vec<_> = page_writer(writer)
        .windows
        .iter()
        .filter_map(|window| window.document.clone())
        .collect();
    documents.iter().find_map(|document| {
        dom_snapshot::nodes_of_tree(cx, document.cell())
            .into_iter()
            .find(|node| {
                dom_snapshot::is_frame_of_another_process(cx, node.cell())
                    && navigable_container::content_window(cx, node.cell()) == window_proxy
            })
    })
}

/// The WindowProxy of a window of the page, or of a frame whose document another process has.
pub(super) struct WindowProxyKind;

impl KindByHand for WindowProxyKind {
    const NAME: &'static str = "WindowProxy";
    const FIELD_COUNT: usize = 0;

    fn fields(_: &mut Vec<Field>) {}

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let object = cell.downcast::<Object>().expect("the kind is one of objects");
        let is_of_this_process = realm_of_window_proxy(object).is_some();
        let frame = if is_of_this_process {
            None
        } else {
            frame_of_window_proxy(writer, object)
        };
        let frame = frame.map(|frame| super::cell_of(frame.cell()));
        if writer.is_searching() {
            writer.write_optional_reference(frame);
        } else {
            writer.write_head(|writer| writer.write_optional_reference(frame));
        }
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let Some(frame) = loader.read_optional_reference()? else {
            return Ok(loader.realm().global_environment().global_this_value().upcast());
        };
        let frame = nodes::as_node(frame).ok_or_else(|| Refusal::damaged("a window is that of no frame"))?;
        let window_proxy = navigable_container::content_window(on_main_thread(loader.vm()), frame.cell());
        // SAFETY: The navigable of the frame keeps its WindowProxy alive.
        let object = unsafe { window_proxy_of_realm(window_proxy, loader.realm()) };
        Ok(object
            .ok_or_else(|| Refusal::damaged("a frame has no window"))?
            .wrapper()
            .upcast())
    }

    fn read_field(_: Gc<CellHeader>, _: usize, _: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        Ok(())
    }
}

#[expect(dead_code, reason = "for what holds cells of C++")]
fn as_cell(cell: NonNull<c_void>) -> Gc<CellHeader> {
    // SAFETY: The caller has a live cell.
    unsafe { Gc::from_non_null(cell.cast()) }
}
