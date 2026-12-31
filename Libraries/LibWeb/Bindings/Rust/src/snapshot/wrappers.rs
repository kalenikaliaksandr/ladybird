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
    CellHeader, DeferGc, Deferred, Gc, Object, PropertyKey, Realm, Vm, host_class_of, host_data_of,
    is_host_instance_of, wrappable_of,
};
use libweb_rust::dom::bindings::{self as dom_bindings, AttrNamePart, EventTargetCell};
use libweb_rust::dom::node_core::NodeType;
use libweb_rust::dom::node_ref::NodeRef;

use super::fields::{SavedCell, SavedElementRef, SavedNodeRef};
use super::page_writer;
use super::parts::EventTargetState;
use super::views::WayFromSheet;
use super::{
    Field, JsLoader, JsWriter, KindByHand, Loader, Refusal, Snapshot, SnapshotField, Stage,
    WINDOW_PROXY as WINDOW_PROXY_KIND, WRAPPER as WRAPPER_KIND, Wire, Writer, after_insertion, cells, interfaces,
    is_of_other_world, name_of_cell, new_realm_for, nodes, realm_of_document, views, web_fonts,
};
use crate::bindings::conversions::{window_proxy_cell, window_proxy_from_object, window_proxy_of_realm};
use crate::bindings::dom_node::{DomNode, wrap_node_in_realm};
use crate::bindings::global_object::{CppWindow, window_from_global_object};
use crate::bindings::interface::{implementation_if_wrapper, with_temporary_execution_context};
use crate::bindings::world::{on_main_thread, with_call_context};
use crate::bindings::wrapper::{preserve_wrapper_and_allow_cached_additions, wrapper_is_preserved};
use crate::bindings::wrapper_world::{main_world, wrappers_in_other_worlds};
use crate::dom::element::get_attribute_node_ns;
use crate::html::cross_origin::cross_origin_functions_of_scripts;
use crate::html::location::Location;
use crate::html::window_proxy::{
    WINDOW_PROXY_CLASS, origin_of_remote_window, window_in_this_process, window_proxy_core, window_proxy_for,
};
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

/// The objects that the scripts of worlds other than the main one know a cell of C++ by, and that script gave something to
/// keep.
pub(super) fn preserved_wrappers_of_other_worlds(writer: &Writer<'_>, cell: Gc<CellHeader>) -> Vec<Gc<Object>> {
    let mut wrappers = wrappers_in_other_worlds(writer.vm(), writer.defer_gc(), cell);
    wrappers.retain(|wrapper| wrapper_is_preserved(writer.vm(), *wrapper));
    wrappers
}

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
    let refused = |what: String| Err(EmbedderDecision::Refused(what.into()));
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
    if snapshot::class_of(object).id == ClassId::HostArray {
        let node = nodes::as_node(cell).expect("the only arrays of the embedder are adopted style sheets");
        return Ok(Subject::WayFromNode(node, "adoptedStyleSheets"));
    }
    let name = name_of_cell(cell);
    let realm = object.shape().realm();
    if let Some(way) = way_from_window(writer, realm, cell, name) {
        return Ok(Subject::WayFromWindow(way));
    }
    if let Some((node, attribute)) = views::way_from_node(writer, realm, cell, name) {
        return Ok(Subject::WayFromNode(node, attribute));
    }
    if let Some(way) = views::way_from_sheet(writer.vm(), cell, name) {
        return Ok(Subject::WayFromSheet(way));
    }
    if interfaces::interface_of(cell).is_some() {
        return Ok(Subject::Interface(cell));
    }
    if views::is_css_rule(name) {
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

/// The objects of the realm that script may have changed and that are about something, and what that is.
fn objects_that_may_have_changes(writer: &mut Writer<'_>, realm: Gc<Realm>) -> Vec<(Gc<Object>, Option<Subject>)> {
    let mut objects: Vec<_> = cells::known_cells(writer).host_objects_of(realm).collect();
    objects.retain(|object| {
        let is_of_window_of_another_process = implementation_if_wrapper::<Location>(*object)
            .is_some_and(|location| location.is_of_window_of_another_process());
        // NB: Script cannot change a WindowProxy. What it does to one goes to the window, or fails.
        cell_behind(*object).is_some()
            && !is_host_instance_of(object, &WINDOW_PROXY_CLASS)
            && !is_of_window_of_another_process
            && snapshot::may_have_changes(writer, *object)
    });
    let with_subject = |object| match subject_of(writer, object) {
        Ok(subject) => Some((object, Some(subject))),
        Err(EmbedderDecision::Refused(_)) => Some((object, None)),
        Err(_) => None,
    };
    objects.into_iter().filter_map(with_subject).collect()
}

/// The objects that only show something of the window, a node or a style sheet, and the font faces of rules, that script
/// changed. The page finds them again by an attribute, so nothing has to refer to them.
pub(super) fn changed_views(writer: &mut Writer<'_>) -> Vec<Gc<Object>> {
    let new_realm = new_realm_for(writer, writer.realm());
    let mut objects = objects_that_may_have_changes(writer, writer.realm());
    objects.retain(|(object, subject)| match subject {
        Some(Subject::Interface(cell)) if !web_fonts::is_face_of_rule(*cell) => false,
        Some(Subject::Node(_)) | None => false,
        Some(subject) => {
            counterpart(writer.vm(), new_realm, subject).is_some_and(|new| snapshot::has_changes(writer, *object, new))
        }
    });
    objects.into_iter().map(|(object, _)| object).collect()
}

/// Refuses objects that script changed, and that a loaded page would have without the change, as nothing in the file
/// refers to them.
pub(super) fn refuse_changed_objects_that_were_not_met(writer: &mut Writer<'_>) {
    let realms = writer.js().realms.clone();
    for realm in realms {
        for (object, subject) in objects_that_may_have_changes(writer, realm) {
            if writer.met(object.upcast()).is_some() || matches!(subject, Some(Subject::Node(_))) {
                continue;
            }
            let new_realm = new_realm_for(writer, realm);
            let new = subject.and_then(|subject| counterpart(writer.vm(), new_realm, &subject));
            if new.is_none_or(|new| snapshot::has_changes(writer, object, new)) {
                let name = cell_behind(object).map(name_of_cell).unwrap_or_default();
                writer.refuse(format!(
                    "{name}: one that script changed, and nothing in the page's file leads to it"
                ));
            }
        }
    }
}

/// Refuses functions of objects of another origin that script changed. A window keeps those that it gave out, and a loaded
/// one makes them anew.
pub(super) fn refuse_changed_functions_of_other_origins(writer: &mut Writer<'_>) {
    let mut realms = writer.js().realms.clone();
    realms.retain(|realm| window_from_global_object(realm.global_object()).is_some());
    for &realm in &realms {
        let is_location = |object: &Gc<Object>| implementation_if_wrapper::<Location>(*object).is_some();
        let mut platform_objects: Vec<_> = cells::known_cells(writer).host_objects_of(realm).collect();
        platform_objects.retain(is_location);
        platform_objects.push(realm.global_object());
        for &realm_of_scripts in &realms {
            let new_realm = new_realm_for(writer, realm_of_scripts);
            let vm = writer.vm();
            let is_changed = platform_objects.iter().any(|&object| {
                let functions = with_temporary_execution_context(new_realm, || {
                    cross_origin_functions_of_scripts(vm, realm_of_scripts, object)
                });
                let functions = functions.values();
                let mut functions = functions.iter();
                functions.any(|&(function, new_function)| snapshot::is_changed_function(writer, function, new_function))
            });
            if is_changed {
                writer.refuse("a function of a window of another origin that script changed");
            }
        }
    }
}

/// Whether script gets to the object from what the walk has met by an attribute, so that no record has to refer to it.
pub(super) fn is_led_to(writer: &mut Writer<'_>, object: Gc<Object>) -> bool {
    if is_host_instance_of(&object, &WINDOW_PROXY_CLASS) {
        return true;
    }
    let Ok(subject) = subject_of(writer, object) else {
        return false;
    };
    let is_met = |node: NodeRef| writer.met(nodes::cell_of(node.cell())).is_some();
    match subject {
        Subject::WayFromWindow(_) => true,
        Subject::Node(node)
        | Subject::WayFromNode(node, _)
        | Subject::Attribute(AttributeOfElement { element: node, .. }) => is_met(node),
        Subject::WayFromSheet(WayFromSheet { sheet, .. }) => {
            writer.met(sheet.upcast()).is_some() || sheet.owner_of_snapshot().is_some_and(is_met)
        }
        // NB: The fonts of the document lead to a font face of a rule.
        Subject::Interface(cell) => writer.met(cell).is_some() || web_fonts::is_face_of_rule(cell),
    }
}

pub(super) fn decide(writer: &mut Writer<'_>, object: Gc<Object>) -> EmbedderDecision {
    let class = host_class_of(&object);
    if snapshot::class_of(object).id == ClassId::HostFunction || class.is_none() {
        return EmbedderDecision::BuiltIn;
    }
    if is_host_instance_of(&object, &WINDOW_PROXY_CLASS) {
        if realm_of_window_proxy(object).is_some() {
            return EmbedderDecision::Kind(&WINDOW_PROXY_KIND);
        }
        return match place_of_window_of_another_process(object) {
            Some(PlaceOfRemoteWindow::Closed) => EmbedderDecision::Kind(&WINDOW_PROXY_KIND),
            _ if frame_of_window_proxy(writer, object).is_some() => EmbedderDecision::Kind(&WINDOW_PROXY_KIND),
            Some(PlaceOfRemoteWindow::InsideOfFrameOfAnotherProcess) => EmbedderDecision::Refused(
                "WindowProxy: the window of a frame inside of a frame of another process".into(),
            ),
            _ => EmbedderDecision::Refused(
                "WindowProxy: a window of another process that no frame of the page has".into(),
            ),
        };
    }
    if let Some(kind) = super::web_assembly::kind_of_object(object) {
        return EmbedderDecision::Kind(kind);
    }
    match subject_of(writer, object) {
        Err(decision) => decision,
        Ok(_) => EmbedderDecision::Kind(&WRAPPER_KIND),
    }
}

/// The window that a WindowProxy stands for now, if it is in this process.
fn window_of_window_proxy(object: Gc<Object>) -> Option<CppWindow> {
    if !is_host_instance_of(&object, &WINDOW_PROXY_CLASS) {
        return None;
    }
    let window = window_in_this_process(window_proxy_core(&window_proxy_from_object(object)?))?;
    // SAFETY: A WindowProxy keeps its window alive.
    Some(unsafe { CppWindow::from_raw(window.as_ptr()) })
}

/// The iframe element that has the window, if that is only there until the document of another process has loaded again.
fn frame_that_loads_again(window: &CppWindow) -> Option<NodeRef> {
    let cx = on_main_thread(Vm::of_this_thread());
    let frame = dom_snapshot::container_of_document(cx, window.associated_document().cell())?;
    dom_snapshot::url_of_frame_that_loads_again(frame).map(|_| frame)
}

/// The realm that the window that a WindowProxy stands for now has in the world of the WindowProxy, if the window is in
/// this process and is of the page.
pub(super) fn realm_of_window_proxy(object: Gc<Object>) -> Option<Gc<Realm>> {
    let window = window_of_window_proxy(object)?;
    if frame_that_loads_again(&window).is_some() {
        return None;
    }
    // NB: One of another world goes to the realm of its window in that world with it, see follow_window().
    let realm = object.shape().realm();
    if realm != Vm::of_this_thread().empty_realm() && is_of_other_world(realm) {
        return Some(realm);
    }
    Some(window.relevant_settings_object().realm())
}

/// The realm that has the frame of the WindowProxy, if the document of the frame is still to load again.
pub(super) fn realm_around_frame_that_loads_again(object: Gc<Object>) -> Option<Gc<Realm>> {
    let frame = frame_that_loads_again(&window_of_window_proxy(object)?)?;
    Some(realm_of_document(frame.document()))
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

/// Which object it is.
#[derive(Snapshot)]
enum WrapperHead {
    #[snapshot("of a node")]
    Node { node: SavedNodeRef },
    #[snapshot("of an object of its own kind")]
    Interface { cell: SavedCell },
    /// The attributes that lead to it.
    #[snapshot("found from the window")]
    WayFromWindow { way: Vec<Utf16String> },
    #[snapshot("found from a node")]
    WayFromNode { node: SavedNodeRef, attribute: Utf16String },
    /// Attributes, and indices in lists of rules.
    #[snapshot("found from a style sheet")]
    WayFromSheet { sheet: SavedCell, steps: Vec<Utf16String> },
    /// The Attr node of an element for one of its attributes.
    #[snapshot("attribute of an element")]
    Attribute {
        element: SavedElementRef,
        namespace: Option<Utf16String>,
        #[snapshot("local name")]
        local_name: Utf16String,
    },
}

pub(super) struct WrapperKind;

impl KindByHand for WrapperKind {
    const NAME: &'static str = "platform object";
    const FIELD_COUNT: usize = 2;

    fn head() -> Wire {
        WrapperHead::wire()
    }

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
            let head = match &subject {
                Subject::Node(node) => WrapperHead::Node {
                    node: SavedNodeRef(*node),
                },
                Subject::Interface(cell) => WrapperHead::Interface { cell: SavedCell(*cell) },
                Subject::WayFromWindow(way) => WrapperHead::WayFromWindow {
                    way: way.iter().map(|attribute| Utf16String::from_utf8(attribute)).collect(),
                },
                Subject::WayFromNode(node, attribute) => WrapperHead::WayFromNode {
                    node: SavedNodeRef(*node),
                    attribute: Utf16String::from_utf8(attribute),
                },
                Subject::Attribute(AttributeOfElement {
                    element,
                    namespace,
                    local_name,
                }) => WrapperHead::Attribute {
                    element: (*element).into(),
                    namespace: namespace.clone(),
                    local_name: local_name.clone(),
                },
                Subject::WayFromSheet(WayFromSheet { sheet, steps }) => WrapperHead::WayFromSheet {
                    sheet: SavedCell(sheet.upcast()),
                    steps: steps.iter().map(|step| Utf16String::from_utf8(step)).collect(),
                },
            };
            writer.write_head(|writer| head.write(writer));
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
        let wire = loader.head_wire();
        let object = match WrapperHead::read(loader, &wire)? {
            WrapperHead::Node { node } => Some(wrap_node_in_realm(realm, node.0.cell())),
            WrapperHead::Interface { cell } => interfaces::wrap_cell(vm, realm, cell.0),
            WrapperHead::WayFromWindow { way } => {
                let way: Vec<_> = way.iter().map(Utf16String::to_utf8).collect();
                let object = follow(vm, realm.global_object(), &way);
                if object.is_none() {
                    return Err(Refusal::new(format!("this build has no window.{}", way.join("."))));
                }
                object
            }
            WrapperHead::WayFromNode { node, attribute } => {
                follow(vm, wrap_node_in_realm(realm, node.0.cell()), &[attribute.to_utf8()])
            }
            WrapperHead::Attribute {
                element,
                namespace,
                local_name,
            } => {
                let attribute = AttributeOfElement {
                    element: element.0,
                    namespace,
                    local_name,
                };
                attribute.find_in_realm(vm, realm)
            }
            WrapperHead::WayFromSheet { sheet, steps } => {
                let steps: Vec<_> = steps.iter().map(Utf16String::to_utf8).collect();
                let sheet = interfaces::wrap_cell(vm, realm, sheet.0);
                sheet.and_then(|sheet| follow(vm, sheet, &steps))
            }
        };
        let object = object.ok_or_else(|| Refusal::damaged("an object is about nothing"))?;
        Ok(object.upcast())
    }

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        let object = cell.downcast::<Object>().expect("the kind is one of objects");
        if index == 0 {
            if snapshot::read_changes(loader, object)? {
                preserve_wrapper_and_allow_cached_additions(loader.vm(), object);
            }
        } else if let Some(state) = Option::<EventTargetState>::read(loader, wire)? {
            let target = event_target_of_object(&object)
                .ok_or_else(|| Refusal::damaged("listeners of something that has none"))?;
            after_insertion(loader, Stage::Listeners, move |loader| {
                // SAFETY: The object, which the loader has, keeps its event target alive.
                state.restore_to(loader, unsafe { target.as_ref() })
            });
        }
        Ok(())
    }
}

#[expect(dead_code, reason = "C++ constructs the variants")]
#[repr(u8)]
#[derive(Clone, Copy)]
enum PlaceOfRemoteWindow {
    /// Its navigable is destroyed, and no other one takes its place.
    Closed,
    InsideOfFrameOfAnotherProcess,
    Elsewhere,
}

unsafe extern "C" {
    fn web_page_snapshot_place_of_remote_window(remote_window: NonNull<c_void>) -> PlaceOfRemoteWindow;
    /// The WindowProxy of a window that another process had, and that is closed. No origin is an opaque one.
    fn web_page_snapshot_make_closed_window(
        document: *mut c_void,
        origin: *const u8,
        origin_length: usize,
    ) -> *mut c_void;
}

fn remote_window_of(object: Gc<Object>) -> Option<NonNull<c_void>> {
    window_proxy_core(&window_proxy_from_object(object)?).remote_window()
}

fn place_of_window_of_another_process(object: Gc<Object>) -> Option<PlaceOfRemoteWindow> {
    // SAFETY: The WindowProxy keeps its RemoteWindow alive.
    remote_window_of(object).map(|remote_window| unsafe { web_page_snapshot_place_of_remote_window(remote_window) })
}

/// The origin that a closed window of another process had, or no text for an opaque one, if the object is that of such a
/// window.
fn origin_of_closed_window(object: Gc<Object>) -> Option<Utf16String> {
    let is_closed = matches!(
        place_of_window_of_another_process(object),
        Some(PlaceOfRemoteWindow::Closed)
    );
    // SAFETY: The WindowProxy keeps its RemoteWindow alive.
    let origin = unsafe { origin_of_remote_window(remote_window_of(object).filter(|_| is_closed)?) };
    Some(match origin.is_opaque() {
        true => Utf16String::default(),
        false => Utf16String::from_utf8(&origin.serialize()),
    })
}

/// The iframe element whose document is in another process, and whose WindowProxy the object is.
fn frame_of_window_proxy(writer: &mut Writer<'_>, object: Gc<Object>) -> Option<NodeRef> {
    let cx = on_main_thread(writer.vm());
    let window_proxy = window_proxy_cell(window_proxy_from_object(object)?);
    // SAFETY: The object keeps its WindowProxy alive, and that keeps the one of the main world alive.
    let window_proxy = unsafe {
        window_proxy_for(
            NonNull::new(window_proxy).expect("the cell is not null"),
            main_world(writer.vm()),
        )
    }
    .as_ptr();
    let mut frames = frames_of_other_processes(writer).iter().copied();
    frames.find(|frame| navigable_container::content_window(cx, frame.cell()) == window_proxy)
}

/// The iframe elements of the page whose documents are in other processes.
pub(super) struct FramesOfOtherProcesses<'a> {
    frames: Deferred<'a, Vec<NodeRef>>,
    /// How many windows of the page they were looked for in. The trees do not change while the page is written.
    windows_searched: usize,
}

impl<'a> FramesOfOtherProcesses<'a> {
    pub(super) fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            frames: defer_gc.cover(Vec::new()),
            windows_searched: 0,
        }
    }
}

fn frames_of_other_processes<'a>(writer: &'a mut Writer<'_>) -> &'a [NodeRef] {
    let cx = on_main_thread(writer.vm());
    let page = page_writer(writer);
    let known = &mut page.frames_of_other_processes;
    let new_windows = page.windows.iter().skip(known.windows_searched);
    for document in new_windows.filter_map(|window| window.document.as_ref()) {
        let mut nodes = dom_snapshot::nodes_of_tree(cx, document.cell());
        nodes.retain(|node| dom_snapshot::is_frame_of_another_process(cx, node.cell()));
        known.frames.append(&mut nodes);
    }
    known.windows_searched = page.windows.len();
    &known.frames
}

/// Which window it is.
#[derive(Snapshot)]
enum WindowProxyHead {
    #[snapshot("window of the page")]
    OfPage {},
    #[snapshot("window of a frame")]
    OfFrame { frame: SavedNodeRef },
    #[snapshot("closed window of another process")]
    Closed { origin: Utf16String },
}

/// The WindowProxy of a window of the page, of a frame whose document another process has, or of one that another process
/// had until it was closed.
pub(super) struct WindowProxyKind;

impl KindByHand for WindowProxyKind {
    const NAME: &'static str = "WindowProxy";
    const FIELD_COUNT: usize = 0;

    fn head() -> Wire {
        WindowProxyHead::wire()
    }

    fn fields(_: &mut Vec<Field>) {}

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let object = cell.downcast::<Object>().expect("the kind is one of objects");
        let head = if realm_of_window_proxy(object).is_some() {
            WindowProxyHead::OfPage {}
        } else if let Some(origin) = origin_of_closed_window(object) {
            WindowProxyHead::Closed { origin }
        } else if let Some(frame) = frame_of_window_proxy(writer, object) {
            WindowProxyHead::OfFrame {
                frame: SavedNodeRef(frame),
            }
        } else {
            return writer.refuse("WindowProxy: a window whose frame is gone");
        };
        if !writer.is_searching() {
            writer.write_head(|writer| head.write(writer));
        } else if let WindowProxyHead::OfFrame { frame } = &head {
            nodes::reference_to(writer, frame.0.cell());
        }
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let wire = loader.head_wire();
        let window_proxy = match WindowProxyHead::read(loader, &wire)? {
            WindowProxyHead::OfPage {} => {
                return Ok(loader.realm().global_environment().global_this_value().upcast());
            }
            WindowProxyHead::OfFrame { frame } => {
                navigable_container::content_window(on_main_thread(loader.vm()), frame.0.cell())
            }
            WindowProxyHead::Closed { origin } => {
                let origin = origin.to_utf8();
                let document = super::document_of_page(loader);
                // SAFETY: The document is live, and the text outlives the call.
                unsafe { web_page_snapshot_make_closed_window(document.as_ptr(), origin.as_ptr(), origin.len()) }
            }
        };
        // SAFETY: The navigable of the frame keeps its WindowProxy alive, and one that was just made is on the stack.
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
