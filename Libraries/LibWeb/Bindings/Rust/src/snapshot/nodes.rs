/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The DOM in the file. The heads of the nodes are their trees: each node says what it is and how many children it has,
//! in tree order. Reaching a node is reaching its whole tree, as a node keeps its parent alive.

use core::ptr::NonNull;

use ak::Utf16FlyString;
use libjs_rust::api::snapshot::{self, EmbedderDecision};
use libjs_rust::api::{CellHeader, Gc};
use libweb_rust::animation_snapshot;
use libweb_rust::dom::bindings as dom_bindings;
use libweb_rust::dom::node::NodeCell;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedAttribute, SavedNode, SavedShadowRoot};
use libweb_rust::dom::slots::ShadowRootFlags;

use super::{
    Field, JsLoader, JsWriter, KindByHand, Loader, NODE as NODE_KIND, Refusal, SnapshotField, Wire, Writer,
    document_for, document_of_page, frame_with_realm, page_loader, parts, realm_of_document,
};
use crate::bindings::world::on_main_thread;
use crate::dom::document::CppDocument;
use crate::dom::dom_implementation::new_html_document_without_window;

const DOCUMENT: u8 = 0;
const ELEMENT: u8 = 1;
const TEXT: u8 = 2;
const COMMENT: u8 = 3;
const CDATA_SECTION: u8 = 4;
const PROCESSING_INSTRUCTION: u8 = 5;
const DOCUMENT_TYPE: u8 = 6;
const DOCUMENT_FRAGMENT: u8 = 7;
const SHADOW_ROOT: u8 = 8;
const TEMPLATE_CONTENTS: u8 = 9;
/// The document that has the contents of the templates of the page.
const DOCUMENT_OF_TEMPLATE_CONTENTS: u8 = 10;
/// An HTML document that nothing shows.
const DOCUMENT_WITHOUT_WINDOW: u8 = 11;
/// Before a root whose node document is not that of its window: a reference to the document.
const IN_DOCUMENT: u8 = 12;
/// Before an iframe element: the number of the realm of its window.
const FRAME: u8 = 13;
/// Before an iframe element whose document another process has: its name.
const FRAME_OF_ANOTHER_PROCESS: u8 = 14;

/// Every node, whatever its class: which one it is follows from the name of the element.
pub(super) struct NodeKind;

impl KindByHand for NodeKind {
    const NAME: &'static str = "node";
    const FIELD_COUNT: usize = 1;

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("state", parts::wire()));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let node = as_node(cell).expect("the kind is that of nodes");
        if !writer.is_searching() {
            let saved = dom_snapshot::describe_node(on_main_thread(writer.vm()), node.cell());
            writer.write_head(|writer| write_node(writer, node, saved));
        } else if node.host().is_some() {
            writer.enter_field("host");
            if let Some(host) = node.host() {
                reference_to(writer, host.cell());
            }
        }
        // NB: The record of the shadow root says which node is its host.
        if let Some(shadow_root) = dom_snapshot::shadow_root_of_page(node) {
            writer.enter_field("shadow root");
            if writer.is_searching() {
                writer.write_cell(cell_of(shadow_root.cell()));
            } else {
                writer.reference(cell_of(shadow_root.cell()));
            }
        }
        parts::write(writer, node);
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        make_node(loader)
    }

    fn read_field(cell: Gc<CellHeader>, _: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        parts::read(loader, as_node(cell).expect("the kind is that of nodes"), wire)
    }
}

pub(crate) fn cell_of(node: &NodeCell) -> Gc<CellHeader> {
    // SAFETY: The node is a live cell.
    unsafe { Gc::from_non_null(NonNull::from(node).cast()) }
}

/// The node whose cell it is, if it is one.
pub(crate) fn as_node(cell: Gc<CellHeader>) -> Option<NodeRef> {
    // SAFETY: The cell is live.
    unsafe {
        let foreign_type = snapshot::block_class_pointer_at(cell.as_ptr().cast());
        dom_snapshot::node_of_cell(cell.as_non_null().cast(), foreign_type.cast())
    }
}

/// Has the walk go on to the node, and its tree.
pub(super) fn reference_to(writer: &mut Writer<'_>, node: &NodeCell) {
    writer.reference(cell_of(node));
}

/// Writes a reference to a node as a field has it.
pub(crate) fn write_reference(writer: &mut Writer<'_>, node: &NodeCell) {
    writer.write_cell(cell_of(node));
}

pub(crate) fn read_reference(loader: &mut Loader<'_>) -> Result<NodeRef, Refusal> {
    let cell = loader.read_cell()?;
    as_node(cell).ok_or_else(|| Refusal::damaged("a field has something in place of a node"))
}

/// As reference_to(), without writing a number.
pub(super) fn meet(writer: &mut Writer<'_>, node: &NodeCell) {
    writer.reference(cell_of(node));
}

/// Gives all nodes of the tree that `node` is in their numbers.
pub(super) fn meet_tree_of(writer: &mut Writer<'_>, node: NodeRef) -> EmbedderDecision {
    let root = node.root();
    match dom_snapshot::describe_root(on_main_thread(writer.vm()), root.cell()) {
        SavedNode::Document => {
            let kind = kind_of_document(writer, root);
            if kind == Some(DOCUMENT_WITHOUT_WINDOW)
                && !dom_snapshot::is_html_document_without_window(on_main_thread(writer.vm()), root.cell())
            {
                return EmbedderDecision::Refused("another document: one of XML or with a window".to_string());
            }
        }
        SavedNode::Attribute => return EmbedderDecision::Refused("Attr: a node of its own".to_string()),
        SavedNode::ShadowRoot => {
            if dom_snapshot::is_user_agent_shadow_root(root) {
                return EmbedderDecision::Refused("a node of a shadow tree of the user agent".to_string());
            }
            let host = root.host().expect("a shadow root has a host");
            // NB: The loader makes the host before its shadow root.
            reference_to(writer, host.cell());
        }
        SavedNode::DocumentFragment if root.host().is_some() => {
            let template = root.host().expect("the contents of a template have it as their host");
            reference_to(writer, template.cell());
        }
        _ if kind_of_document(writer, root.document()).is_some() => reference_to(writer, root.document().cell()),
        _ => {}
    }
    for node in dom_snapshot::nodes_of_tree(on_main_thread(writer.vm()), root.cell()) {
        writer.reference_to(cell_of(node.cell()).as_non_null().cast(), Some(&NODE_KIND));
    }
    EmbedderDecision::Met
}

fn write_optional_name(writer: &mut Writer<'_>, name: Option<&Utf16FlyString>) {
    writer.write_boolean(name.is_some());
    if let Some(name) = name {
        writer.write_name(name);
    }
}

fn read_optional_name(loader: &mut Loader<'_>) -> Result<Option<Utf16FlyString>, Refusal> {
    loader.read_boolean()?.then(|| loader.read_name()).transpose()
}

/// What a document is besides that of a window, which is None.
fn kind_of_document(writer: &mut Writer<'_>, document: NodeRef) -> Option<u8> {
    let page = document_for(writer, realm_of_document(document))?;
    if core::ptr::eq(document.cell(), page.cell()) {
        return None;
    }
    let of_templates = dom_snapshot::document_of_template_contents(on_main_thread(writer.vm()), page.cell());
    Some(match core::ptr::eq(document.cell(), of_templates.cell()) {
        true => DOCUMENT_OF_TEMPLATE_CONTENTS,
        false => DOCUMENT_WITHOUT_WINDOW,
    })
}

fn write_node(writer: &mut Writer<'_>, node: NodeRef, saved: SavedNode) {
    let mut has_children = true;
    let is_root_that_says_its_document = node.parent().is_none()
        && match saved {
            SavedNode::Document | SavedNode::ShadowRoot => false,
            SavedNode::DocumentFragment => node.host().is_none(),
            _ => true,
        };
    if is_root_that_says_its_document && kind_of_document(writer, node.document()).is_some() {
        writer.write_byte(IN_DOCUMENT);
        write_reference(writer, node.document().cell());
    }
    match saved {
        SavedNode::Document => {
            let kind = kind_of_document(writer, node).unwrap_or(DOCUMENT);
            writer.write_byte(kind);
        }
        SavedNode::Element {
            namespace,
            prefix,
            local_name,
            is_value,
            attributes,
        } => {
            if let Some(content) = dom_snapshot::content_document_of_frame(on_main_thread(writer.vm()), node.cell())
                && let Some(number) = writer.number_of_realm(realm_of_document(content))
            {
                writer.write_byte(FRAME);
                writer.write_unsigned(u64::from(number));
            }
            // FIXME: Each process has to write a file, and Hub has to put them together. Until then, the document loads again.
            if dom_snapshot::is_frame_of_another_process(on_main_thread(writer.vm()), node.cell()) {
                super::note_loss("the state of a frame of another process, which loads again");
                writer.write_byte(FRAME_OF_ANOTHER_PROCESS);
                dom_snapshot::name_of_frame(node).write(writer);
            }
            writer.write_byte(ELEMENT);
            write_optional_name(writer, namespace.as_ref());
            write_optional_name(writer, prefix.as_ref());
            writer.write_name(&local_name);
            write_optional_name(writer, is_value.as_ref());
            writer.write_unsigned(attributes.len() as u64);
            for attribute in &attributes {
                write_optional_name(writer, attribute.namespace.as_ref());
                write_optional_name(writer, attribute.prefix.as_ref());
                writer.write_name(&attribute.local_name);
                writer.write_text(attribute.value.as_units());
            }
        }
        SavedNode::Text(data) => {
            writer.write_byte(TEXT);
            writer.write_text(data.as_units());
            has_children = false;
        }
        SavedNode::Comment(data) => {
            writer.write_byte(COMMENT);
            writer.write_text(data.as_units());
            has_children = false;
        }
        SavedNode::CDATASection(data) => {
            writer.write_byte(CDATA_SECTION);
            writer.write_text(data.as_units());
            has_children = false;
        }
        SavedNode::ProcessingInstruction { target, data } => {
            writer.write_byte(PROCESSING_INSTRUCTION);
            writer.write_name(&target);
            writer.write_text(data.as_units());
            has_children = false;
        }
        SavedNode::DocumentType {
            name,
            public_id,
            system_id,
        } => {
            writer.write_byte(DOCUMENT_TYPE);
            writer.write_name(&name);
            writer.write_text(public_id.as_units());
            writer.write_text(system_id.as_units());
            has_children = false;
        }
        SavedNode::DocumentFragment => match node.host() {
            Some(template) => {
                writer.write_byte(TEMPLATE_CONTENTS);
                write_reference(writer, template.cell());
            }
            None => writer.write_byte(DOCUMENT_FRAGMENT),
        },
        SavedNode::ShadowRoot => {
            writer.write_byte(SHADOW_ROOT);
            let host = node.host().expect("a shadow root has a host");
            write_reference(writer, host.cell());
            ShadowRootState::of(writer, node).write(writer);
        }
        SavedNode::Attribute => writer.refuse("Attr: a node of its own"),
    }
    if has_children {
        writer.write_unsigned(node.children().count() as u64);
    }
}

/// https://dom.spec.whatwg.org/#shadowroot
#[derive(super::Snapshot)]
struct ShadowRootState {
    #[snapshot("closed")]
    closed: bool,
    #[snapshot("slot assignment is manual")]
    slot_assignment_is_manual: bool,
    #[snapshot("flags")]
    flags: ShadowRootFlags,
}

impl ShadowRootState {
    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Self {
        let SavedShadowRoot {
            closed,
            slot_assignment_is_manual,
            flags,
            has_registry_of_its_own,
        } = dom_snapshot::saved_shadow_root(node);
        if has_registry_of_its_own {
            writer.refuse("a scoped custom element registry");
        }
        Self {
            closed,
            slot_assignment_is_manual,
            flags,
        }
    }

    fn into_saved(self) -> SavedShadowRoot {
        SavedShadowRoot {
            closed: self.closed,
            slot_assignment_is_manual: self.slot_assignment_is_manual,
            flags: self.flags,
            has_registry_of_its_own: false,
        }
    }
}

/// The nodes that are made but not linked to a root that is not of the loader: a document, a fragment or a shadow root,
/// whose children are inserted once all nodes have their state.
struct Tree {
    root: NodeRef,
    children: Vec<NodeRef>,
}

#[derive(Default)]
pub(super) struct NodeLoader {
    trees: Vec<Tree>,
    /// The nodes that wait for children, and how many. The first is the root of the tree.
    open: Vec<(NodeRef, u64)>,
    made_in_tree: Vec<NodeRef>,
}

fn make_node(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
    let cx = on_main_thread(loader.vm());
    let document = document_of_page(loader);
    // NB: The nodes of a tree have the node document of its root, which for template contents is an inert one.
    let mut node_document = match page_loader(loader).nodes.open.first() {
        Some((root, _)) => root.document(),
        None => as_node(cell_of(document.cell())).expect("a document is a node"),
    };
    let mut has_children = true;
    let mut collects_children = false;
    let mut tag = loader.read_byte()?;
    if tag == IN_DOCUMENT {
        node_document = read_reference(loader)?;
        if !node_document.is_document() {
            return Err(Refusal::damaged("the node document of a node is none"));
        }
        tag = loader.read_byte()?;
    }
    let mut frame = None;
    if tag == FRAME {
        let realm = loader.read_index()?;
        frame = frame_with_realm(loader, realm);
        if frame.is_none() {
            return Err(Refusal::damaged("an iframe element has the window of another"));
        }
        tag = loader.read_byte()?;
    }
    if tag == FRAME_OF_ANOTHER_PROCESS {
        let name = Option::<ak::Utf16String>::read(loader, &Option::<ak::Utf16String>::wire())?;
        let (element, _) = dom_snapshot::make_frame(cx, node_document.cell(), name.as_ref(), false);
        dom_snapshot::load_frame_again_later(element);
        frame = Some(element);
        tag = loader.read_byte()?;
    }
    let node = match tag {
        DOCUMENT_OF_TEMPLATE_CONTENTS => {
            collects_children = true;
            dom_snapshot::document_of_template_contents(cx, document.cell())
        }
        DOCUMENT_WITHOUT_WINDOW => {
            collects_children = true;
            let other = new_html_document_without_window(&document);
            as_node(cell_of(other.cell())).expect("a document is a node")
        }
        DOCUMENT => {
            collects_children = true;
            as_node(cell_of(document.cell())).expect("a document is a node")
        }
        TEMPLATE_CONTENTS => {
            collects_children = true;
            let template = read_reference(loader)?;
            if !dom_snapshot::is_template(template) {
                return Err(Refusal::damaged("the contents of something that is no template"));
            }
            dom_snapshot::template_contents(cx, template.cell())
        }
        SHADOW_ROOT => {
            collects_children = true;
            let host = read_reference(loader)?;
            let state = ShadowRootState::read(loader, &ShadowRootState::wire())?;
            dom_snapshot::make_shadow_root(cx, host.cell(), &state.into_saved())
                .ok_or_else(|| Refusal::new("this build cannot attach a shadow root to an element of the file"))?
        }
        _ => {
            let saved = match tag {
                ELEMENT => {
                    let namespace = read_optional_name(loader)?;
                    let prefix = read_optional_name(loader)?;
                    let local_name = loader.read_name()?;
                    let is_value = read_optional_name(loader)?;
                    let attributes = (0..loader.read_count()?)
                        .map(|_| {
                            Ok(SavedAttribute {
                                namespace: read_optional_name(loader)?,
                                prefix: read_optional_name(loader)?,
                                local_name: loader.read_name()?,
                                value: loader.read_text()?,
                            })
                        })
                        .collect::<Result<_, Refusal>>()?;
                    SavedNode::Element {
                        namespace,
                        prefix,
                        local_name,
                        is_value,
                        attributes,
                    }
                }
                DOCUMENT_FRAGMENT => {
                    collects_children = true;
                    SavedNode::DocumentFragment
                }
                _ => {
                    has_children = false;
                    match tag {
                        TEXT => SavedNode::Text(loader.read_text()?),
                        COMMENT => SavedNode::Comment(loader.read_text()?),
                        CDATA_SECTION => SavedNode::CDATASection(loader.read_text()?),
                        PROCESSING_INSTRUCTION => SavedNode::ProcessingInstruction {
                            target: loader.read_name()?,
                            data: loader.read_text()?,
                        },
                        DOCUMENT_TYPE => SavedNode::DocumentType {
                            name: loader.read_name()?,
                            public_id: loader.read_text()?,
                            system_id: loader.read_text()?,
                        },
                        _ => return Err(Refusal::damaged("a node is of an unknown type")),
                    }
                }
            };
            dom_snapshot::make_node(cx, node_document.cell(), saved, frame)
                .ok_or_else(|| Refusal::new("this build cannot make a node of the file"))?
        }
    };
    let child_count = if has_children { loader.read_unsigned()? } else { 0 };

    let nodes = &mut page_loader(loader).nodes;
    if nodes.open.is_empty() {
        if collects_children {
            nodes.trees.push(Tree {
                root: node,
                children: Vec::new(),
            });
        }
    } else {
        if collects_children {
            return Err(Refusal::damaged("the root of a tree has a parent"));
        }
        let is_child_of_collecting_root =
            nodes.open.len() == 1 && nodes.trees.last().is_some_and(|tree| tree.root == nodes.open[0].0);
        let (parent, waiting_for) = nodes.open.last_mut().expect("a node waits for children");
        *waiting_for -= 1;
        if is_child_of_collecting_root {
            nodes.trees.last_mut().expect("the tree has a root").children.push(node);
        } else {
            dom_snapshot::append_child(cx, parent.cell(), node.cell());
        }
    }
    nodes.made_in_tree.push(node);
    nodes.open.push((node, child_count));
    while nodes.open.last().is_some_and(|(_, waiting_for)| *waiting_for == 0) {
        nodes.open.pop();
    }
    if nodes.open.is_empty() {
        dom_snapshot::finish_elements(&nodes.made_in_tree);
        nodes.made_in_tree.clear();
    }
    Ok(cell_of(node.cell()))
}

/// Puts the children of documents, fragments and shadow roots into them, the ones of the document last, so that whole
/// trees connect.
pub(super) fn insert_all(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    let cx = on_main_thread(loader.vm());
    let Some(page) = page_loader(loader).windows[0].document.clone() else {
        return Ok(());
    };
    let nodes = &mut page_loader(loader).nodes;
    if !nodes.open.is_empty() {
        return Err(Refusal::damaged("a node has fewer children than it says"));
    }
    let (documents, others): (Vec<_>, Vec<_>) = core::mem::take(&mut nodes.trees)
        .into_iter()
        .partition(|tree| tree.root.is_document());
    // NB: The document of the page comes last, so that the frames in it have what they show. A new document of a frame is
    //     not empty.
    let page = as_node(cell_of(page.cell())).expect("a document is a node");
    let (of_page, of_frames): (Vec<_>, Vec<_>) = documents.into_iter().partition(|tree| tree.root == page);
    let documents_of_frames = page_loader(loader).windows[1..]
        .iter()
        .filter_map(|window| window.document.as_ref());
    for document in documents_of_frames {
        dom_snapshot::remove_all_children(cx, document.cell());
    }
    for tree in others.iter().chain(&of_frames).chain(&of_page) {
        dom_snapshot::insert_children(cx, tree.root.cell(), &tree.children);
    }
    Ok(())
}

/// Refuses a document that has something to do that a file could not say.
pub(super) fn check_document(writer: &mut Writer<'_>, document: &CppDocument) {
    let cx = on_main_thread(writer.vm());
    writer.enter_field("the document");
    if !dom_bindings::document_is_completely_loaded(cx, document.cell()) {
        writer.refuse("DocumentLoads");
    }
    if let Some(reason) = dom_snapshot::what_keeps_document_from_a_snapshot(cx, document.cell()) {
        writer.refuse(reason);
    }
    if animation_snapshot::has_animation_events_to_dispatch(cx, document.cell()) {
        writer.refuse("events of animations that are still to be delivered");
    }
}

/// Why a node that the walk did not meet is lost, if it is: only nodes that the user agent made for itself, and those that
/// nothing of the page leads to any more, may be missing.
pub(super) fn what_an_unmet_node_is(writer: &Writer<'_>, node: NodeRef) -> Option<String> {
    let is_met = |node: NodeRef| writer.met(cell_of(node.cell())).is_some();
    let root = node.root();
    if dom_snapshot::is_user_agent_shadow_root(root) {
        return None;
    }
    if is_met(root) || root.host().is_some_and(is_met) {
        return Some(format!(
            "{}: a node of the page that was not met",
            super::name_of_cell(cell_of(node.cell()))
        ));
    }
    None
}
