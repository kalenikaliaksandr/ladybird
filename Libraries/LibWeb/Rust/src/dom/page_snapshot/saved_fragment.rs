/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a file has of the fragments that belong to an element: its shadow root, or the contents of a template element.

use core::ptr::NonNull;

use libsnapshot_rust::{Refusal, SnapshotFlags, Writer};

use super::refuse_what_files_lack_of_node;
use crate::dom::adopt::adopt;
use crate::dom::bindings::{
    main_thread_and_node, may_run_script_and_node, node, wrappable_main_world_wrapper_is_preserved,
};
use crate::dom::event_target::EventTargetRef;
use crate::dom::mutation_observers::page_snapshot::registered_observers_of;
use crate::dom::node::NodeCell;
use crate::dom::node_class::NodeClassId;
use crate::dom::node_ref::NodeRef;
use crate::dom::shadow_root::{AttachShadowRootOptions, attach_a_shadow_root, core_of};
use crate::dom::slots::{self, *};
use crate::html::custom_element_registry::CustomElementRegistry;
use crate::html::select_rendering::has_list_box_of_current_children;
use crate::html::template::{appropriate_template_contents_owner_document, template_contents};
use crate::stage::OnMainThread;

/// What such a fragment is from the start, which its head in the file has.
pub enum FragmentToMake {
    /// The element has made them as it was created, in the document of templates. Script can have adopted them into the
    /// document of the page since.
    ContentsOfTemplate {
        belong_to_document_of_templates: bool,
    },
    ShadowRoot(ShadowRootToMake),
}

pub struct ShadowRootToMake {
    pub delegates_focus: bool,
    pub has_manual_slot_assignment: bool,
    pub is_available_to_element_internals: bool,
    pub is_clonable: bool,
    pub is_closed: bool,
    pub is_declarative: bool,
    pub is_serializable: bool,
}

pub fn fragment_of_element(element: NodeRef) -> Option<NodeRef> {
    if let Some(root) = element.shadow_root()
        && !root.is_user_agent_internal_shadow_root()
    {
        return Some(root);
    }
    (element.class_id() == NodeClassId::HTMLTemplateElement).then(|| template_contents(element))
}

pub fn host_of_fragment(node: NodeRef) -> Option<NodeRef> {
    node.host()
}

impl FragmentToMake {
    pub fn of(fragment: NodeRef) -> Self {
        if !fragment.is_shadow_root() {
            return Self::ContentsOfTemplate {
                belong_to_document_of_templates: fragment
                    .document()
                    .document_core()
                    .created_for_appropriate_template_contents(),
            };
        }
        let core = core_of(&fragment);
        let has = |flag| core.flags() & flag != 0;
        Self::ShadowRoot(ShadowRootToMake {
            delegates_focus: has(SHADOW_ROOT_DELEGATES_FOCUS),
            has_manual_slot_assignment: core.is_manual(),
            is_available_to_element_internals: has(SHADOW_ROOT_AVAILABLE_TO_ELEMENT_INTERNALS),
            is_clonable: has(SHADOW_ROOT_CLONABLE),
            is_closed: fragment.is_closed_shadow_root(),
            is_declarative: has(SHADOW_ROOT_DECLARATIVE),
            is_serializable: has(SHADOW_ROOT_SERIALIZABLE),
        })
    }

    pub fn make(&self, cx: impl OnMainThread, element: &NodeCell, document_of_page: &NodeCell) -> Option<NodeRef> {
        let (mut main_thread, element) = may_run_script_and_node(cx, element);
        let root = match self {
            Self::ContentsOfTemplate {
                belong_to_document_of_templates,
            } => {
                if element.class_id() != NodeClassId::HTMLTemplateElement {
                    return None;
                }
                let contents = template_contents(element);
                if !belong_to_document_of_templates {
                    adopt(&mut main_thread, contents, node(cx, document_of_page));
                }
                return Some(contents);
            }
            Self::ShadowRoot(root) => root,
        };
        if !element.is_element() || element.shadow_root().is_some() {
            return None;
        }
        let options = AttachShadowRootOptions {
            closed: root.is_closed,
            delegates_focus: root.delegates_focus,
            serializable: root.is_serializable,
            slot_assignment: if root.has_manual_slot_assignment {
                SLOT_ASSIGNMENT_MANUAL
            } else {
                SLOT_ASSIGNMENT_NAMED
            },
            clonable: root.is_clonable,
            registry: CustomElementRegistry::of_document(element.document()),
        };
        attach_a_shadow_root(&mut main_thread, element, &options).ok()?;
        let shadow_root = element.shadow_root()?;
        let core = core_of(&shadow_root);
        if root.is_declarative {
            core.add_flags(SHADOW_ROOT_DECLARATIVE);
        }
        if root.is_available_to_element_internals {
            core.add_flags(SHADOW_ROOT_AVAILABLE_TO_ELEMENT_INTERNALS);
        }
        Some(shadow_root)
    }
}

pub fn manually_assigned_nodes(element: NodeRef) -> Vec<NodeRef> {
    if !is_slot(element) {
        return Vec::new();
    }
    let nodes = slot_core(&element).manually_assigned_nodes();
    (0..nodes.len()).map(|index| nodes.get(index)).collect()
}

pub fn restore_manually_assigned_nodes(
    cx: impl OnMainThread,
    slot: &NodeCell,
    nodes: &[NodeRef],
) -> Result<(), Refusal> {
    let (mut main_thread, slot) = main_thread_and_node(cx, slot);
    if !is_slot(slot) || !nodes.iter().copied().all(is_slottable) {
        return Err(Refusal::damaged("no slot can have that assignment of nodes"));
    }
    slots::assign(&mut main_thread, slot, nodes);
    Ok(())
}

pub(super) fn refuse_slot_that_files_lack(slot: NodeRef, writer: &mut Writer<'_>) {
    // NB: Joining the host does not assign a manually assigned node. Calling assign() again would.
    for node in manually_assigned_nodes(slot) {
        if (find_a_slot(node, false) == Some(slot)) != (node.assigned_slot() == Some(slot)) {
            writer.refuse("a slot that is still to be given a node that script assigned to it");
            return;
        }
    }
}

pub(super) fn refuse_children_that_slot_of_browser_has_lost(parent: NodeRef, writer: &mut Writer<'_>) {
    let is_assigned_by_browser: fn(NodeRef) -> bool = match parent.class_id() {
        NodeClassId::HTMLDetailsElement if parent.shadow_root().is_some() => is_slottable,
        NodeClassId::HTMLSelectElement if has_list_box_of_current_children(parent) => {
            |child| child.is_element() && child.class_id() != NodeClassId::HTMLButtonElement
        }
        _ => return,
    };
    // NB: The browser assigns them again as they are inserted, or once the parent gets another child.
    if parent
        .children()
        .any(|child| is_assigned_by_browser(child) && child.assigned_slot().is_none())
    {
        writer.refuse("a child that script took from a slot of the browser");
    }
}

pub fn document_of_templates(document: NodeRef) -> Option<NodeRef> {
    // SAFETY: The document keeps its associated inert template document alive.
    unsafe { NodeRef::from_member(&document.document_core().associated_inert_template_document) }
}

pub fn make_document_of_templates(cx: impl OnMainThread, document: &NodeCell) -> NodeRef {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    appropriate_template_contents_owner_document(&mut main_thread, document)
}

pub fn refuse_what_files_lack_of_document_of_templates(
    cx: impl OnMainThread,
    document: &NodeCell,
    writer: &mut Writer<'_>,
) {
    let Some(document) = document_of_templates(node(cx, document)) else {
        return;
    };
    refuse_what_files_lack_of_node(document, writer);
    let is_observed = !registered_observers_of(cx, document.cell()).is_empty();
    let is_in_design_mode = document.core().is_in_editable_subtree();
    let has_editing_state = document.document_core().editing_flags.get() != 0;
    let target = EventTargetRef::from(document);
    let has_listeners_or_handlers = target.prefix().data.get().is_some_and(|data| {
        !data.listener_list.is_empty() || data.event_handlers.get().is_some_and(|handlers| !handlers.is_empty())
    });
    // SAFETY: The document is a live wrappable.
    let wrapper_is_preserved =
        unsafe { wrappable_main_world_wrapper_is_preserved(NonNull::from(document.cell()).cast()) };
    if document.first_child().is_some()
        || is_observed
        || is_in_design_mode
        || has_editing_state
        || has_listeners_or_handlers
        || wrapper_is_preserved
    {
        writer.refuse("the document of the contents of templates, which script has changed");
    }
    // NB: It outlives the meta element.
    if document.document_core().pragma_set_default_language.get().is_some() {
        writer.refuse("a language for the contents of templates");
    }
}

#[derive(SnapshotFlags)]
#[repr(u16)]
pub(in crate::dom) enum ShadowRootFlags {
    #[snapshot(made_again = "as the nodes are inserted")]
    HasSlotsNeedingAssignment = SHADOW_ROOT_HAS_SLOTS_NEEDING_ASSIGNMENT,
    #[snapshot(made_again = "with the shadow root, whose head has it")]
    DelegatesFocus = SHADOW_ROOT_DELEGATES_FOCUS,
    #[snapshot(made_again = "with the shadow root, whose head has it")]
    AvailableToElementInternals = SHADOW_ROOT_AVAILABLE_TO_ELEMENT_INTERNALS,
    #[snapshot(made_again = "with the shadow root, whose head has it")]
    Declarative = SHADOW_ROOT_DECLARATIVE,
    #[snapshot(made_again = "with the shadow root, whose head has it")]
    Clonable = SHADOW_ROOT_CLONABLE,
    #[snapshot(made_again = "with the shadow root, whose head has it")]
    Serializable = SHADOW_ROOT_SERIALIZABLE,
    #[snapshot(refused = "a scoped custom element registry")]
    KeepCustomElementRegistryNull = SHADOW_ROOT_KEEP_CUSTOM_ELEMENT_REGISTRY_NULL,
    #[snapshot(refused = "the shadow tree of an SVG element")]
    UsesDocumentStyleSheets = SHADOW_ROOT_USES_DOCUMENT_STYLE_SHEETS,
    #[snapshot(refused = "a shadow tree of the browser")]
    IsUserAgentInternal = SHADOW_ROOT_IS_USER_AGENT_INTERNAL,
}
