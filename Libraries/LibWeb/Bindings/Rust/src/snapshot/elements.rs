/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The DOM: custom elements, internals, ranges, the selection, listeners and what only shows something of nodes.

use libjs_rust::api::EmbedderCell;
use libjs_rust::api::snapshot::GcCell;

use super::groups::{Group, NOTHING};
use super::groups::{RealmOfObjects, object};
use super::interfaces::{interface, interface_by_hand, internal};
use super::parts;
use crate::bindings::interface::Wrapped;
use crate::html::custom_element_registry::CustomElementRegistry;
use crate::selection::selection::Selection;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface_by_hand::<CustomElementRegistry, crate::html::custom_element_registry::RegistryKind>(),
        interface::<crate::html::element_internals::ElementInternals>("ElementInternals"),
        interface::<crate::dom::range::Range>("Range"),
        interface_by_hand::<Selection, crate::selection::selection::SelectionKind>(),
        interface::<crate::dom::tree_walker::TreeWalker>("TreeWalker"),
        internal::<crate::html::custom_element_registry::CustomElementDefinition>("custom element definition"),
        internal::<crate::dom::dom_event_listener::DomEventListener>("event listener"),
    ],
    node_parts: parts::PARTS,
    realms: &[RealmOfObjects {
        class: || <EmbedderCell<Wrapped<Selection>> as GcCell>::CLASS,
        realm_of: |cell| Some(object::<Selection>(cell).realm_for_snapshot()),
    }],
    made_again: &[
        "Attr",
        "BarProp",
        "CachedAttrAssociatedElementsObjects",
        "CallbackType",
        "CustomElementRegistry",
        "CustomStateSet",
        "DOMEventListener",
        "DOMImplementation",
        "DOMStringMap",
        "DOMTokenList",
        "DocumentObserver",
        "GlobalScopeObjects",
        "HTMLAllCollection",
        "HTMLCollection",
        "HTMLFormControlsCollection",
        // Of a script element whose import map is registered, which happens as it is executed.
        "HTMLImportMapParseResult",
        "HTMLOptionsCollection",
        // Of an img element in a document that is not fully active, such as the contents of a template: setting its
        // attributes has it wait again.
        "ImageContinuation",
        "NamedNodeMap",
        "NodeList",
        // Where the caret was painted last.
        "Position",
        "RustEventTarget",
        "SVGAnimatedLength",
        "SVGAnimatedString",
        // A file that elements such as `use` refer to, which they load again.
        "SVGResourceDocument",
        "Selection",
        "ValidityState",
    ],
    what_would_be_lost: &[
        ("CustomElementRegistry", |cell| {
            let has_definitions = object::<CustomElementRegistry>(cell).has_definitions();
            has_definitions.then(|| "definitions of a custom element registry that nothing refers to".to_string())
        }),
        ("Selection", |cell| {
            object::<Selection>(cell)
                .has_range()
                .then(|| "the selection of another document".to_string())
        }),
    ],
    ..NOTHING
};
