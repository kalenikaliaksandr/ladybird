/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The DOM in the file. The heads of the nodes are their trees: each node says what it is and how many children it has,
//! in tree order. Reaching a node is reaching its whole tree, as a node keeps its parent alive.

use core::ptr::NonNull;

use ak::{Utf16FlyString, Utf16String};
use libjs_rust::api::snapshot::{self, EmbedderDecision};
use libjs_rust::api::{CellHeader, DeferGc, Gc, Vm};
use libweb_rust::animation_snapshot;
use libweb_rust::dom::bindings as dom_bindings;
use libweb_rust::dom::node::NodeCell;
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_core::DocumentReadyState;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{
    self as dom_snapshot, FrameOfSavedPage, SavedAttribute, SavedNode, SavedShadowRoot,
};
use libweb_rust::dom::slots::ShadowRootFlags;

use super::fields::{SavedDocumentRef, SavedElementRef, SavedName, SavedTemplateRef, SavedUrl};
use super::{
    Field, JsLoader, JsWriter, KindByHand, Loader, NODE as NODE_KIND, Refusal, Snapshot, SnapshotField, Wire, Writer,
    document_for, document_of_page, frame_with_realm, navigations, page_loader, page_writer, parts, realm_of_document,
};
use crate::bindings::world::on_main_thread;
use crate::dom::document::{CppDocument, create_document_for_parse_html};
use crate::dom::dom_implementation::new_html_document_without_window;
use crate::html::window;

/// What a node is made from.
#[derive(Snapshot)]
struct NodeHead {
    /// Of a root whose node document is not that of its window.
    #[snapshot("node document")]
    document: Option<SavedDocumentRef>,
    #[snapshot("content navigable")]
    frame: Option<FrameHead>,
    #[snapshot("node")]
    node: NodeToMake,
    #[snapshot("number of children")]
    child_count: u64,
}

/// What an iframe element shows.
#[derive(Snapshot)]
enum FrameHead {
    /// The window of a realm of the file.
    #[snapshot("of this process")]
    Realm { realm: u32 },
    #[snapshot("of another process")]
    Elsewhere { url: SavedUrl },
}

#[derive(Snapshot)]
enum NodeToMake {
    #[snapshot("document of the window")]
    Document {
        mode: Utf16FlyString,
    },
    /// The document that has the contents of the templates of the page.
    #[snapshot("document of template contents")]
    DocumentOfTemplateContents {
        mode: Utf16FlyString,
    },
    /// An HTML document that nothing shows. One that Document.parseHTMLUnsafe() made is no HTMLDocument object.
    #[snapshot("document without a window")]
    DocumentWithoutWindow {
        mode: Utf16FlyString,
        #[snapshot("is an HTMLDocument object")]
        is_html_document_object: bool,
    },
    #[snapshot("element")]
    Element {
        namespace: Option<SavedName>,
        prefix: Option<SavedName>,
        #[snapshot("local name")]
        local_name: SavedName,
        #[snapshot("is value")]
        is_value: Option<SavedName>,
        attributes: Vec<AttributeHead>,
    },
    Text {
        data: Utf16String,
    },
    Comment {
        data: Utf16String,
    },
    CDATASection {
        data: Utf16String,
    },
    ProcessingInstruction {
        target: SavedName,
        data: Utf16String,
    },
    DocumentType {
        name: SavedName,
        #[snapshot("public ID")]
        public_id: Utf16String,
        #[snapshot("system ID")]
        system_id: Utf16String,
    },
    DocumentFragment,
    #[snapshot("template contents")]
    TemplateContents {
        template: SavedTemplateRef,
    },
    ShadowRoot {
        host: SavedElementRef,
        state: ShadowRootState,
    },
}

#[derive(Snapshot)]
pub(super) struct AttributeHead {
    #[snapshot("namespace")]
    namespace: Option<SavedName>,
    #[snapshot("prefix")]
    prefix: Option<SavedName>,
    #[snapshot("local name")]
    local_name: SavedName,
    #[snapshot("value")]
    value: Utf16String,
}

impl From<SavedAttribute> for AttributeHead {
    fn from(attribute: SavedAttribute) -> Self {
        Self {
            namespace: attribute.namespace.map(SavedName),
            prefix: attribute.prefix.map(SavedName),
            local_name: SavedName(attribute.local_name),
            value: attribute.value,
        }
    }
}

impl From<AttributeHead> for SavedAttribute {
    fn from(attribute: AttributeHead) -> Self {
        Self {
            namespace: attribute.namespace.map(|name| name.0),
            prefix: attribute.prefix.map(|name| name.0),
            local_name: attribute.local_name.0,
            value: attribute.value,
        }
    }
}

/// Every node, whatever its class: which one it is follows from the name of the element.
pub(super) struct NodeKind;

impl KindByHand for NodeKind {
    const NAME: &'static str = "node";
    const FIELD_COUNT: usize = 2;

    fn head() -> Wire {
        NodeHead::wire()
    }

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("state", parts::wire()));
        fields.push(Field::new("known parts", parts::known_parts()));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let node = as_node(cell).expect("the kind is that of nodes");
        if !writer.is_searching() {
            let saved = dom_snapshot::describe_node(on_main_thread(writer.vm()), node.cell());
            writer.write_head(|writer| {
                if let Some(head) = NodeHead::of(writer, node, saved) {
                    head.write(writer);
                }
            });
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

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        match index {
            0 => parts::read(loader, as_node(cell).expect("the kind is that of nodes"), wire),
            _ => Ok(()),
        }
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
            if matches!(kind, Some(NodeToMake::DocumentWithoutWindow { .. }))
                && !dom_snapshot::is_html_document_without_window(on_main_thread(writer.vm()), root.cell())
            {
                return EmbedderDecision::Refused("another document: one of XML or with a window".into());
            }
        }
        SavedNode::Attribute => return EmbedderDecision::Refused("Attr: a node of its own".into()),
        SavedNode::ShadowRoot => {
            if dom_snapshot::is_user_agent_shadow_root(root) {
                return EmbedderDecision::Refused("a node of a shadow tree of the user agent".into());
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

/// What a document is besides that of a window, which is None.
fn kind_of_document(writer: &mut Writer<'_>, document: NodeRef) -> Option<NodeToMake> {
    let page = document_for(writer, realm_of_document(document))?;
    if core::ptr::eq(document.cell(), page.cell()) {
        return None;
    }
    let of_templates = dom_snapshot::document_of_template_contents(on_main_thread(writer.vm()), page.cell());
    let mode = mode_of_document(writer, document);
    Some(match core::ptr::eq(document.cell(), of_templates.cell()) {
        true => NodeToMake::DocumentOfTemplateContents { mode },
        false => NodeToMake::DocumentWithoutWindow {
            mode,
            is_html_document_object: document.class_id().is_a(NodeClassId::HTMLDocument),
        },
    })
}

fn mode_of_document(writer: &Writer<'_>, document: NodeRef) -> Utf16FlyString {
    Utf16FlyString::from_utf8(dom_snapshot::mode_of_document(
        on_main_thread(writer.vm()),
        document.cell(),
    ))
}

impl NodeHead {
    /// What `node`, which is `saved`, is made from. None if it cannot be saved, which refuses the page.
    fn of(writer: &mut Writer<'_>, node: NodeRef, saved: SavedNode) -> Option<Self> {
        let is_root_that_says_its_document = node.parent().is_none()
            && match saved {
                SavedNode::Document | SavedNode::ShadowRoot => false,
                SavedNode::DocumentFragment => node.host().is_none(),
                _ => true,
            };
        let says_its_document = is_root_that_says_its_document && kind_of_document(writer, node.document()).is_some();
        let has_children = matches!(
            saved,
            SavedNode::Document | SavedNode::Element { .. } | SavedNode::DocumentFragment | SavedNode::ShadowRoot
        );
        let frame = match saved {
            SavedNode::Element { .. } => FrameHead::of(writer, node),
            _ => None,
        };
        Some(Self {
            document: says_its_document.then(|| node.document().into()),
            frame,
            node: NodeToMake::of(writer, node, saved)?,
            child_count: if has_children {
                node.children().count() as u64
            } else {
                0
            },
        })
    }
}

impl FrameHead {
    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let cx = on_main_thread(writer.vm());
        // FIXME: Each process has to write a file, and Hub has to put them together. Until then, the document loads again.
        if dom_snapshot::is_frame_of_another_process(cx, node.cell()) {
            let url = dom_snapshot::url_of_frame_of_another_process(node);
            let Some(url) = url.filter(|url| matches!(url.scheme(), "http" | "https")) else {
                writer.refuse("a frame of another process whose document cannot be loaded again by its URL");
                return None;
            };
            let navigable = dom_snapshot::content_navigable_id(node)?;
            let navigations = &page_writer(writer).navigations;
            // NB: A frame of a loaded page that is still on its way to the same document takes the same way again.
            if navigations.is_navigating(navigable) && dom_snapshot::url_of_frame_that_loads_again(node).is_none() {
                writer.refuse_for_now(navigations::IS_UNDER_WAY);
                return None;
            }
            if navigations.has_document_requested_by_post(navigable) {
                writer.refuse("a frame of another process with the answer to a form that was sent by POST");
                return None;
            }
            // NB: The page hears nothing of a frame that loads again, so it must have had the load event of this document.
            if dom_snapshot::is_load_event_of_frame_of_another_process_to_come(node) {
                writer.refuse_for_now("a frame of another process whose document is still arriving");
                return None;
            }
            if window::has_messages_for_frame_that_loads_again(node) {
                writer.refuse_for_now("a message to a frame of another process that is still to arrive: is under way");
                return None;
            }
            super::note_loss("the state of a frame of another process, which loads again");
            return Some(Self::Elsewhere { url: SavedUrl(url) });
        }
        let content = dom_snapshot::content_document_of_frame(cx, node.cell())?;
        let realm = writer.number_of_realm(realm_of_document(content))?;
        Some(Self::Realm { realm })
    }
}

impl NodeToMake {
    fn of(writer: &mut Writer<'_>, node: NodeRef, saved: SavedNode) -> Option<Self> {
        Some(match saved {
            SavedNode::Document => kind_of_document(writer, node).unwrap_or_else(|| Self::Document {
                mode: mode_of_document(writer, node),
            }),
            SavedNode::Element {
                namespace,
                prefix,
                local_name,
                is_value,
                attributes,
            } => Self::Element {
                namespace: namespace.map(SavedName),
                prefix: prefix.map(SavedName),
                local_name: SavedName(local_name),
                is_value: is_value.map(SavedName),
                attributes: attributes.into_iter().map(AttributeHead::from).collect(),
            },
            SavedNode::Text(data) => Self::Text { data },
            SavedNode::Comment(data) => Self::Comment { data },
            SavedNode::CDATASection(data) => Self::CDATASection { data },
            SavedNode::ProcessingInstruction { target, data } => Self::ProcessingInstruction {
                target: SavedName(target),
                data,
            },
            SavedNode::DocumentType {
                name,
                public_id,
                system_id,
            } => Self::DocumentType {
                name: SavedName(name),
                public_id,
                system_id,
            },
            SavedNode::DocumentFragment => match node.host() {
                Some(template) => Self::TemplateContents {
                    template: template.into(),
                },
                None => Self::DocumentFragment,
            },
            SavedNode::ShadowRoot => Self::ShadowRoot {
                host: node.host().expect("a shadow root has a host").into(),
                state: ShadowRootState::of(writer, node),
            },
            SavedNode::Attribute => {
                writer.refuse("Attr: a node of its own");
                return None;
            }
        })
    }
}

/// https://dom.spec.whatwg.org/#shadowroot
#[derive(Snapshot)]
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
    /// The elements that are the root of a tree, whose nodes are linked as they are made.
    elements_that_are_roots: Vec<NodeRef>,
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
    let wire = loader.head_wire();
    let head = NodeHead::read(loader, &wire)?;
    if let Some(document) = head.document {
        node_document = document.0;
    }
    let (frame, url_to_load_again) = match head.frame {
        None => (None, None),
        Some(FrameHead::Realm { realm }) => {
            let frame = frame_with_realm(loader, realm);
            let frame = frame.ok_or_else(|| Refusal::damaged("an iframe element has the window of another"))?;
            (Some(frame), None)
        }
        Some(FrameHead::Elsewhere { url }) => (None, Some(url.0)),
    };
    let has_children = !matches!(
        head.node,
        NodeToMake::Text { .. }
            | NodeToMake::Comment { .. }
            | NodeToMake::CDATASection { .. }
            | NodeToMake::ProcessingInstruction { .. }
            | NodeToMake::DocumentType { .. }
    );
    let child_count = head.child_count;
    let is_element = matches!(head.node, NodeToMake::Element { .. });
    if ((frame.is_some() || url_to_load_again.is_some()) && !is_element) || (child_count != 0 && !has_children) {
        return Err(Refusal::damaged("a node has what nodes of its type cannot have"));
    }
    // NB: The nodes of the tree are put into such a node once all of them have their state.
    let collects_children = !is_element && has_children;
    // NB: What is made next is parsed as the mode of its document says.
    let with_mode = |document: NodeRef, mode: &Utf16FlyString| {
        let mode = mode.to_utf8();
        dom_snapshot::set_mode_of_document(cx, document.cell(), &mode)
            .then_some(document)
            .ok_or_else(|| Refusal::unknown_choice("mode of a document", &mode))
    };
    let node = match head.node {
        NodeToMake::DocumentOfTemplateContents { mode } => {
            with_mode(dom_snapshot::document_of_template_contents(cx, document.cell()), &mode)?
        }
        NodeToMake::DocumentWithoutWindow {
            mode,
            is_html_document_object,
        } => {
            let other = if is_html_document_object {
                cell_of(new_html_document_without_window(cx, &document).cell())
            } else {
                let parsed = create_document_for_parse_html(cx, document.cell());
                dom_bindings::make_html_document(cx, parsed.cell());
                cell_of(parsed.cell())
            };
            with_mode(as_node(other).expect("a document is a node"), &mode)?
        }
        NodeToMake::Document { mode } => {
            with_mode(as_node(cell_of(document.cell())).expect("a document is a node"), &mode)?
        }
        NodeToMake::TemplateContents { template } => dom_snapshot::template_contents(cx, template.0.cell()),
        NodeToMake::ShadowRoot { host, state } => {
            dom_snapshot::make_shadow_root(cx, host.0.cell(), &state.into_saved())
                .ok_or_else(|| Refusal::new("this build cannot attach a shadow root to an element of the file"))?
        }
        NodeToMake::Element { attributes, .. } if url_to_load_again.is_some() => {
            let attributes = attributes.into_iter().map(SavedAttribute::from).collect();
            let kind_of_frame = FrameOfSavedPage::OfAnotherProcess;
            let (element, _) =
                dom_snapshot::make_frame(cx, node_document.cell(), attributes, kind_of_frame, None, |_| {});
            let url = url_to_load_again.expect("the guard looked for it");
            let load_again = move |vm: &Vm, _: &DeferGc<'_>| {
                dom_snapshot::load_frame_again(on_main_thread(vm), element.cell(), &url);
            };
            page_loader(loader).frames_that_load_again.push(Box::new(load_again));
            element
        }
        node => {
            let saved = match node {
                NodeToMake::Element {
                    namespace,
                    prefix,
                    local_name,
                    is_value,
                    attributes,
                } => SavedNode::Element {
                    namespace: namespace.map(|name| name.0),
                    prefix: prefix.map(|name| name.0),
                    local_name: local_name.0,
                    is_value: is_value.map(|name| name.0),
                    attributes: attributes.into_iter().map(SavedAttribute::from).collect(),
                },
                NodeToMake::Text { data } => SavedNode::Text(data),
                NodeToMake::Comment { data } => SavedNode::Comment(data),
                NodeToMake::CDATASection { data } => SavedNode::CDATASection(data),
                NodeToMake::ProcessingInstruction { target, data } => {
                    SavedNode::ProcessingInstruction { target: target.0, data }
                }
                NodeToMake::DocumentType {
                    name,
                    public_id,
                    system_id,
                } => SavedNode::DocumentType {
                    name: name.0,
                    public_id,
                    system_id,
                },
                _ => SavedNode::DocumentFragment,
            };
            dom_snapshot::make_node(cx, node_document.cell(), saved, frame)
                .ok_or_else(|| Refusal::new("this build cannot make a node of the file"))?
        }
    };

    let nodes = &mut page_loader(loader).nodes;
    if nodes.open.is_empty() {
        if collects_children {
            nodes.trees.push(Tree {
                root: node,
                children: Vec::new(),
            });
        } else if child_count != 0 {
            nodes.elements_that_are_roots.push(node);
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
    let elements_that_are_roots = core::mem::take(&mut nodes.elements_that_are_roots);
    let (documents, others): (Vec<_>, Vec<_>) = core::mem::take(&mut nodes.trees)
        .into_iter()
        .partition(|tree| tree.root.is_document());
    // NB: The document of the page comes last, so that the frames in it have what they show. A new document of a frame is
    //     not empty.
    let page = as_node(cell_of(page.cell())).expect("a document is a node");
    let (of_page, of_frames): (Vec<_>, Vec<_>) = documents.into_iter().partition(|tree| tree.root == page);
    let documents_of_frames = page_loader(loader).windows[1..]
        .iter()
        .filter(|window| !window.is_of_other_world)
        .filter_map(|window| window.document.as_ref());
    for document in documents_of_frames {
        dom_snapshot::remove_all_children(cx, document.cell());
    }
    for root in elements_that_are_roots {
        dom_snapshot::run_insertion_steps_of_descendants(cx, root.cell());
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
    // NB: A document that document.open() emptied counts as loaded, though its parser waits for more.
    let is_parsed = dom_bindings::document_ready_state(cx, document.cell()) == DocumentReadyState::Complete;
    if !is_parsed || !dom_bindings::document_is_completely_loaded(cx, document.cell()) {
        writer.refuse_for_now("DocumentLoads");
    }
    // NB: A frame that was made after the load event shows an empty document until the one that it asked for is there.
    if document.navigable().is_some_and(|navigable| {
        navigable.has_ongoing_navigation() || page_writer(writer).navigations.is_navigating(navigable.id())
    }) {
        writer.refuse_for_now(navigations::IS_UNDER_WAY);
    }
    if let Some(reason) = dom_snapshot::what_keeps_document_from_a_snapshot(cx, document.cell()) {
        writer.refuse(reason);
    }
    if animation_snapshot::has_animation_events_to_dispatch(cx, document.cell()) {
        writer.refuse_for_now("events of animations that are still to be delivered");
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
