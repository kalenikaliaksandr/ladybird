/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a file has of how a document is edited. It does not have what the user could undo.

use std::collections::HashSet;

use libsnapshot_rust::Snapshot;
use libsnapshot_rust::flags::SavedFlags;

use crate::dom::bindings::{main_thread_and_node, node};
use crate::dom::editability::is_in_editable_subtree;
use crate::dom::hooks;
use crate::dom::node::NodeCell;
use crate::dom::node_ref::NodeRef;
use crate::dom::page_snapshot::saved_document::DocumentEditingFlags;
use crate::dom::page_snapshot::saved_fragment::{fragment_of_element, host_of_fragment};
use crate::editing::history::{self, CommandOverrides, command_overrides, restore_command_overrides};
use crate::stage::{MainThread, OnMainThread};

#[derive(Snapshot)]
pub struct SavedEditing {
    #[snapshot("flags")]
    pub(crate) flags: SavedFlags<DocumentEditingFlags>,
    /// https://html.spec.whatwg.org/multipage/interaction.html#design-mode-enabled
    #[snapshot("design mode enabled")]
    pub(crate) is_in_design_mode: bool,
    #[snapshot("had user edits")]
    pub(crate) had_user_edits: bool,
    /// https://w3c.github.io/editing/docs/execCommand/#state-override
    /// https://w3c.github.io/editing/docs/execCommand/#value-override
    #[snapshot("command overrides")]
    pub(crate) command_overrides: CommandOverrides,
}

/// The nodes that the document keeps, or may keep, only for the user to undo or redo an edit, each with all of its tree,
/// with the trees around that one, and with the shadow trees and the contents of templates in them.
pub fn nodes_to_undo_edits_with(cx: impl OnMainThread, document: &NodeCell) -> Vec<NodeRef> {
    let root_around = |node: NodeRef| {
        let hosts = core::iter::successors(Some(node), |node| host_of_fragment(node.root()));
        hosts.last().unwrap_or(node).root()
    };
    let nodes_of_steps = history::nodes_of_steps(node(cx, document)).into_iter();
    let roots: HashSet<_> = nodes_of_steps.map(root_around).collect();
    let mut roots: Vec<_> = roots.into_iter().collect();
    let mut nodes = Vec::new();
    while let Some(root) = roots.pop() {
        for node in root.inclusive_descendants() {
            nodes.push(node);
            roots.extend(fragment_of_element(node));
        }
    }
    nodes
}

impl SavedEditing {
    pub fn of(cx: impl OnMainThread, document: NodeRef) -> Self {
        let core = document.document_core();
        Self {
            flags: SavedFlags::new(core.editing_flags.get()),
            is_in_design_mode: is_in_editable_subtree(&MainThread::of(cx), document),
            had_user_edits: core.had_user_edits(),
            command_overrides: command_overrides(document),
        }
    }

    /// For a document without nodes, which are editable or not as they are inserted.
    pub fn restore_before_insertion(&self, cx: impl OnMainThread, document: &NodeCell) {
        let (main_thread, document) = main_thread_and_node(cx, document);
        self.flags.put_into(&document.document_core().editing_flags);
        document
            .read(&main_thread)
            .core()
            .set_in_editable_subtree(self.is_in_design_mode);
        if self.had_user_edits {
            document.document_core().set_had_user_edits();
        }
    }

    /// For once the selection is there, as a change of it ends the overrides.
    pub fn restore_command_overrides(self, cx: impl OnMainThread, document: &NodeCell) {
        restore_command_overrides(node(cx, document), self.command_overrides);
    }

    /// Has the browser hear that the user edited the document, which it asks about before the document is left.
    pub fn tell_browser_of_user_edits(cx: impl OnMainThread, document: &NodeCell) {
        let (mut main_thread, document) = main_thread_and_node(cx, document);
        if document.document_core().had_user_edits() {
            hooks::had_user_edits_changed(&mut main_thread, document);
        }
    }
}
