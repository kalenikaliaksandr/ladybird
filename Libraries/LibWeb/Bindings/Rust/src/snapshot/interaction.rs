/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the user and the page are in the middle of: dialogs that are open, and what closes them.

use libjs_rust::api::{DeferGc, Trace};
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedCloseWatchers, SavedDialog};

use super::groups::{Group, NOTHING};
use super::parts::{NodePart, part};
use super::prelude::*;
use super::window::{WindowPart, window_of};
use crate::bindings::world::on_main_thread;

pub(super) const GROUP: Group = Group {
    node_parts: &[part::<DialogState>(), part::<OpenDialogs>()],
    window_parts: &[WindowPart {
        name: "close watcher manager",
        wire: CloseWatchers::wire,
        write: |writer, _| {
            let saved = window_of(writer.realm()).state().close_watcher_manager().saved();
            match saved {
                Ok(saved) => CloseWatchers::of(saved, writer.defer_gc()).write(writer),
                Err(what) => writer.refuse(what),
            }
        },
        read: |loader, wire| {
            let saved = CloseWatchers::read(loader, wire)?;
            expect_dialogs(saved.groups.iter().flatten())?;
            after_insertion(loader, Stage::Interaction, move |loader| {
                let window = window_of(loader.realm());
                let saved = saved.into_saved(loader.defer_gc());
                window.state().close_watcher_manager().restore(saved);
                Ok(())
            });
            Ok(())
        },
    }],
    ..NOTHING
};

/// https://html.spec.whatwg.org/multipage/interaction.html#close-watcher-manager
#[derive(Snapshot, Trace)]
struct CloseWatchers {
    /// The dialogs that the close watchers are of.
    #[snapshot("groups")]
    groups: Vec<Vec<SavedNodeRef>>,
    #[snapshot("allowed number of groups")]
    allowed_number_of_groups: u32,
    #[snapshot("next user interaction allows a new group")]
    next_user_interaction_allows_a_new_group: bool,
}

impl CloseWatchers {
    fn of(saved: SavedCloseWatchers, _: &DeferGc<'_>) -> Self {
        let groups = saved.groups.into_iter();
        Self {
            groups: groups
                .map(|group| group.into_iter().map(SavedNodeRef).collect())
                .collect(),
            allowed_number_of_groups: saved.allowed_number_of_groups,
            next_user_interaction_allows_a_new_group: saved.next_user_interaction_allows_a_new_group,
        }
    }

    fn into_saved(self, _: &DeferGc<'_>) -> SavedCloseWatchers {
        let groups = self.groups.into_iter();
        SavedCloseWatchers {
            groups: groups
                .map(|group| group.into_iter().map(|dialog| dialog.0).collect())
                .collect(),
            allowed_number_of_groups: self.allowed_number_of_groups,
            next_user_interaction_allows_a_new_group: self.next_user_interaction_allows_a_new_group,
        }
    }
}

fn expect_dialogs<'a>(nodes: impl IntoIterator<Item = &'a SavedNodeRef>) -> Result<(), Refusal> {
    match nodes.into_iter().all(|node| dom_snapshot::is_dialog(node.0)) {
        true => Ok(()),
        false => Err(Refusal::damaged("another element is a dialog")),
    }
}

/// https://html.spec.whatwg.org/multipage/interactive-elements.html#the-dialog-element
#[derive(Snapshot)]
struct DialogState {
    #[snapshot("return value")]
    return_value: ak::Utf16String,
    #[snapshot("request close return value")]
    request_close_return_value: Option<ak::Utf16String>,
    #[snapshot("request close source element")]
    request_close_source_element: Option<SavedNodeRef>,
    #[snapshot("previously focused element")]
    previously_focused_element: Option<SavedNodeRef>,
    #[snapshot("has a close watcher")]
    has_close_watcher: bool,
}

impl NodePart for DialogState {
    const NAME: &'static str = "dialog";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let saved = dom_snapshot::saved_dialog(node)?;
        let previously_focused_element = saved.previously_focused_element;
        if previously_focused_element.is_some_and(|element| dom_snapshot::is_user_agent_shadow_root(element.root())) {
            writer.refuse("a dialog that was opened with the focus inside a shadow tree of the user agent");
        }
        Some(Self {
            return_value: saved.return_value,
            request_close_return_value: saved.request_close_return_value,
            request_close_source_element: saved.request_close_source_element.map(SavedNodeRef),
            previously_focused_element: previously_focused_element.map(SavedNodeRef),
            has_close_watcher: saved.has_close_watcher,
        })
    }

    fn restore(self, _: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        expect_dialogs([&SavedNodeRef(node)])?;
        let saved = SavedDialog {
            return_value: self.return_value,
            request_close_return_value: self.request_close_return_value,
            request_close_source_element: self.request_close_source_element.map(|element| element.0),
            previously_focused_element: self.previously_focused_element.map(|element| element.0),
            has_close_watcher: self.has_close_watcher,
        };
        dom_snapshot::restore_dialog(node, saved);
        Ok(())
    }
}

#[derive(Snapshot, Trace)]
struct OpenDialogs {
    /// https://html.spec.whatwg.org/multipage/interactive-elements.html#open-dialogs-list
    #[snapshot("open dialogs list")]
    open_dialogs: Vec<SavedNodeRef>,
    /// https://html.spec.whatwg.org/multipage/interactive-elements.html#dialog-pointerdown-target
    #[snapshot("dialog pointerdown target")]
    pointerdown_target: Option<SavedNodeRef>,
}

impl NodePart for OpenDialogs {
    const NAME: &'static str = "open dialogs of a document";

    fn of(_: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let (open_dialogs, pointerdown_target) = node.is_document().then(|| dom_snapshot::saved_open_dialogs(node))?;
        (!open_dialogs.is_empty()).then(|| Self {
            open_dialogs: open_dialogs.into_iter().map(SavedNodeRef).collect(),
            pointerdown_target: pointerdown_target.map(SavedNodeRef),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        expect_dialogs(self.open_dialogs.iter().chain(&self.pointerdown_target))?;
        let open_dialogs: Vec<_> = self.open_dialogs.iter().map(|dialog| dialog.0).collect();
        let pointerdown_target = self.pointerdown_target.map(|dialog| dialog.0);
        dom_snapshot::restore_open_dialogs(
            on_main_thread(loader.vm()),
            node.cell(),
            &open_dialogs,
            pointerdown_target,
        );
        Ok(())
    }
}
