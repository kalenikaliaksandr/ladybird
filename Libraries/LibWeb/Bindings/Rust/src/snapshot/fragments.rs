/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The fragments that belong to an element: its shadow root, or the contents of a template element. Their heads refer
//! to the element, so they come after those of the other nodes.

use libjs_rust::api::snapshot::{KindWithHead, next_cell};
use libsnapshot_rust::{AnyCell, Kind, Loader, Refusal, Snapshot, Writer};
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::reference_to_node::{KIND_OF_FRAGMENTS_OF_ELEMENTS, ReferenceToNode};
use libweb_rust::dom::page_snapshot::saved_fragment::{FragmentToMake, ShadowRootToMake, host_of_fragment};

use super::nodes::{self, SavedNode};
use super::{PageLoader, PageWriter, SavedCell, kind_of};
use crate::bindings::world::on_main_thread;

pub(super) static FRAGMENT: Kind = kind_of::<SavedFragment>();

mod type_of_fragment {
    pub(super) const CONTENTS_OF_TEMPLATE: u8 = 0;
    pub(super) const SHADOW_ROOT: u8 = 1;
}

pub(super) const FRAGMENT_WITH_HEAD: KindWithHead = KindWithHead {
    kind: &FRAGMENT,
    write_head: |cell, writer, output| {
        let page = PageWriter::of_realm_writer(writer);
        page.nodes.add(cell);
        let fragment = nodes::as_node(cell).expect("it is a node");
        let host = host_of_fragment(fragment).expect("rule_of() gives this kind to fragments with a host");
        page.nodes.write(nodes::cell_of(host.cell()), output);
        match FragmentToMake::of(fragment) {
            FragmentToMake::ContentsOfTemplate {
                belong_to_document_of_templates,
            } => {
                output.byte(type_of_fragment::CONTENTS_OF_TEMPLATE);
                output.boolean(belong_to_document_of_templates);
            }
            FragmentToMake::ShadowRoot(root) => {
                output.byte(type_of_fragment::SHADOW_ROOT);
                output.boolean(root.delegates_focus);
                output.boolean(root.has_manual_slot_assignment);
                output.boolean(root.is_available_to_element_internals);
                output.boolean(root.is_clonable);
                output.boolean(root.is_closed);
                output.boolean(root.is_declarative);
                output.boolean(root.is_serializable);
            }
        }
    },
    make: |loader, input| {
        let page = PageLoader::of_realm_loader(loader);
        let host = nodes::as_node(page.nodes.read(input)?).expect("it is a node");
        let fragment = match input.byte()? {
            type_of_fragment::CONTENTS_OF_TEMPLATE => FragmentToMake::ContentsOfTemplate {
                belong_to_document_of_templates: input.boolean()?,
            },
            type_of_fragment::SHADOW_ROOT => FragmentToMake::ShadowRoot(ShadowRootToMake {
                delegates_focus: input.boolean()?,
                has_manual_slot_assignment: input.boolean()?,
                is_available_to_element_internals: input.boolean()?,
                is_clonable: input.boolean()?,
                is_closed: input.boolean()?,
                is_declarative: input.boolean()?,
                is_serializable: input.boolean()?,
            }),
            _ => return Err(Refusal::unknown_choice()),
        };
        let fragment = fragment
            .make(on_main_thread(page.vm), host.cell(), page.document.cell())
            .ok_or_else(|| {
                Refusal::damaged("an element can't have the shadow root or the contents that the file gives it")
            })?;
        let cell = nodes::cell_of(fragment.cell());
        page.nodes.add(cell);
        Ok(cell)
    },
};

#[derive(Snapshot)]
struct SavedFragment {
    /// The head needs the host, so the record has to lead the writer to it.
    #[snapshot("host")]
    host: ReferenceToNode,
    #[snapshot("node")]
    node: SavedNode,
}

impl SavedCell for SavedFragment {
    const NAME: &'static str = KIND_OF_FRAGMENTS_OF_ELEMENTS;
    type Cell = NodeRef;

    fn cell_from(cell: AnyCell) -> NodeRef {
        SavedNode::cell_from(cell)
    }

    fn refuse_what_files_lack(fragment: NodeRef, page: &PageWriter<'_>, writer: &mut Writer<'_>) {
        SavedNode::refuse_what_files_lack(fragment, page, writer);
    }

    fn of(fragment: NodeRef, page: &PageWriter<'_>) -> Self {
        Self {
            host: ReferenceToNode(host_of_fragment(fragment).expect("the fragment has a host")),
            node: SavedNode::of(fragment, page),
        }
    }

    fn make(loader: &mut Loader<'_>) -> Result<AnyCell, Refusal> {
        next_cell(loader, &FRAGMENT)
    }

    fn restore(self, fragment: NodeRef, page: &PageLoader<'_>) -> Result<(), Refusal> {
        if host_of_fragment(fragment) != Some(self.host.0) {
            return Err(Refusal::damaged("a fragment has another host than its record says"));
        }
        self.node.restore(fragment, page)
    }
}
