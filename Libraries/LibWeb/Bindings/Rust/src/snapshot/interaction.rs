/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the user and the page are in the middle of: where in the document the user is, how text is edited there,
//! dialogs that are open, and what closes them.

use libjs_rust::api::{DeferGc, Trace};
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{
    self as dom_snapshot, SavedCloseWatchers, SavedCommandOverrides, SavedDialog, SavedPlaceInDocument,
};
use libweb_rust::dom::visual_viewport::{DocumentVisualViewport, SavedVisualViewport};

use super::groups::{Group, NOTHING};
use super::parts::{NodePart, is_document_of_window, part};
use super::prelude::*;
use super::window::{WindowPart, window_of};
use crate::bindings::interface::Ref;
use crate::bindings::world::on_main_thread;
use crate::dom::abstract_range::cell_of_range;
use crate::dom::range::Range;
use crate::html::window::SavedUserActivation;
use crate::selection::selection::object_of_range;

pub(super) const GROUP: Group = Group {
    node_parts: &[
        part::<DialogState>(),
        part::<EditingState>(),
        part::<OpenDialogs>(),
        part::<PlaceInDocument>(),
        part::<VisualViewport>(),
    ],
    window_parts: &[
        WindowPart {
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
        },
        WindowPart {
            name: "user activation",
            wire: SavedUserActivation::wire,
            write: |writer, _| {
                window_of(writer.realm()).state().saved_user_activation().write(writer);
            },
            read: |loader, wire| {
                let saved = SavedUserActivation::read(loader, wire)?;
                window_of(loader.realm()).state().restore_user_activation(&saved);
                Ok(())
            },
        },
    ],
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

#[derive(Snapshot, Trace)]
struct PlaceInDocument {
    /// https://html.spec.whatwg.org/multipage/interaction.html#visibility-state
    #[snapshot("is visible")]
    is_visible: bool,
    /// https://html.spec.whatwg.org/multipage/browsing-the-web.html#target-element
    #[snapshot("target element")]
    target_element: Option<SavedNodeRef>,
    /// https://html.spec.whatwg.org/multipage/interaction.html#sequential-focus-navigation-starting-point
    #[snapshot("sequential focus navigation starting point")]
    sequential_focus_navigation_starting_point: Option<SavedNodeRef>,
    /// https://wicg.github.io/scroll-to-text-fragment/#indicating-the-text-match
    #[snapshot("text that the fragment of the URL names")]
    text_fragment_ranges: Vec<Ref<Range>>,
}

impl NodePart for PlaceInDocument {
    const NAME: &'static str = "place in the document";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !node.is_document() || !is_document_of_window(writer, node) {
            return None;
        }
        if dom_snapshot::searches_for_text_of_fragment(node) {
            writer.refuse("a search for the text that the fragment of a URL names");
        }
        let saved = dom_snapshot::saved_place_in_document(node);
        Some(Self {
            is_visible: saved.is_visible,
            target_element: saved.target_element.map(SavedNodeRef),
            sequential_focus_navigation_starting_point: saved
                .sequential_focus_navigation_starting_point
                .map(SavedNodeRef),
            text_fragment_ranges: dom_snapshot::text_fragment_ranges(node)
                .into_iter()
                // SAFETY: The document keeps the ranges, which are Range objects, alive.
                .map(|range| object_of_range(unsafe { range.as_ref() }))
                .collect(),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let starting_point = self.sequential_focus_navigation_starting_point;
        let saved = SavedPlaceInDocument {
            is_visible: self.is_visible,
            target_element: self.target_element.map(|element| element.0),
            sequential_focus_navigation_starting_point: starting_point.map(|node| node.0),
        };
        // NB: Moving the focus forgets the starting point, so this is after the stage of the focus.
        after_insertion(loader, Stage::Listeners, move |loader| {
            let cx = on_main_thread(loader.vm());
            dom_snapshot::restore_place_in_document(cx, node.cell(), &saved);
            let ranges: Vec<_> = self.text_fragment_ranges.iter().map(cell_of_range).collect();
            dom_snapshot::restore_text_fragment_ranges(cx, node.cell(), &ranges);
            Ok(())
        });
        Ok(())
    }
}

#[derive(Snapshot)]
struct EditingState {
    /// https://html.spec.whatwg.org/multipage/interaction.html#design-mode-enabled
    #[snapshot("design mode enabled")]
    is_in_design_mode: bool,
    /// By the names of commands. https://w3c.github.io/editing/docs/execCommand/#state-override
    #[snapshot("state overrides")]
    state_overrides: Vec<(ak::Utf16String, bool)>,
    /// By the names of commands. https://w3c.github.io/editing/docs/execCommand/#value-override
    #[snapshot("value overrides")]
    value_overrides: Vec<(ak::Utf16String, ak::Utf16String)>,
}

impl NodePart for EditingState {
    const NAME: &'static str = "editing";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !node.is_document() {
            return None;
        }
        if dom_snapshot::has_undo_history(node) {
            note_loss("what the user could undo and redo in the text of a document");
        }
        let overrides = dom_snapshot::saved_command_overrides(node);
        let this = Self {
            is_in_design_mode: dom_snapshot::is_in_design_mode(on_main_thread(writer.vm()), node.cell()),
            state_overrides: overrides.states,
            value_overrides: overrides.values,
        };
        (this.is_in_design_mode || !this.state_overrides.is_empty() || !this.value_overrides.is_empty()).then_some(this)
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if self.is_in_design_mode {
            after_insertion(loader, Stage::Elements, move |loader| {
                dom_snapshot::restore_design_mode(on_main_thread(loader.vm()), node.cell());
                Ok(())
            });
        }
        let overrides = SavedCommandOverrides {
            states: self.state_overrides,
            values: self.value_overrides,
        };
        // NB: The selection is there by then. A change of it unsets the overrides.
        after_insertion(loader, Stage::Observers, move |_| {
            dom_snapshot::restore_command_overrides(node, &overrides)
                .map_err(|name| Refusal::unknown_choice("editing command", &to_utf8(&name)))
        });
        Ok(())
    }
}

/// https://drafts.csswg.org/cssom-view/#visualviewport
#[derive(Snapshot)]
struct VisualViewport {
    /// In units of 1/64 CSS pixel, in the layout viewport.
    #[snapshot("offset")]
    offset: (i32, i32),
    #[snapshot("scale")]
    scale: f64,
    #[snapshot("sizes that the page was told of")]
    last_sizes: Option<LastSizes>,
}

#[derive(Snapshot)]
struct LastSizes {
    #[snapshot("layout viewport")]
    viewport: (i32, i32),
    #[snapshot("scale")]
    scale: f64,
    #[snapshot("width")]
    width: f64,
    #[snapshot("height")]
    height: f64,
}

impl NodePart for VisualViewport {
    const NAME: &'static str = "visual viewport";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !node.is_document() || !is_document_of_window(writer, node) {
            return None;
        }
        let saved = DocumentVisualViewport::of(on_main_thread(writer.vm()), node.cell()).saved();
        Some(Self {
            offset: saved.offset,
            scale: saved.scale,
            last_sizes: saved.last_sizes.map(|(viewport, (scale, width, height))| LastSizes {
                viewport,
                scale,
                width,
                height,
            }),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if !(self.scale.is_finite() && self.scale > 0.0) {
            return Err(Refusal::damaged("the scale of a visual viewport"));
        }
        let sizes = self.last_sizes;
        let saved = SavedVisualViewport {
            offset: self.offset,
            scale: self.scale,
            last_sizes: sizes.map(|sizes| (sizes.viewport, (sizes.scale, sizes.width, sizes.height))),
        };
        after_insertion(loader, Stage::Interaction, move |loader| {
            DocumentVisualViewport::of(on_main_thread(loader.vm()), node.cell()).restore(&saved);
            Ok(())
        });
        Ok(())
    }
}
