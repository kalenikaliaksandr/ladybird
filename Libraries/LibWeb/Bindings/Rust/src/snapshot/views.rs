/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The objects that are only a way to look at something else, and the ways to them.

use libjs_rust::api::{CellHeader, EmbedderCell, Gc, Realm, Vm};
use libweb_rust::dom::node_ref::NodeRef;

use super::new_realm_for;
use super::prelude::*;
use super::wrappers::{cell_behind, follow};
use crate::bindings::dom_node::wrap_node_in_realm;
use crate::bindings::interface::Wrapped;
use crate::css::css_style_properties::CSSStyleProperties;
use crate::dom::dom_implementation::DOMImplementation;
use crate::dom::dom_token_list::DOMTokenList;
use crate::dom::html_collection::HTMLCollection;
use crate::dom::named_node_map::NamedNodeMap;
use crate::dom::node_list::NodeList;
use crate::html::dom_string_map::DOMStringMap;

/// The objects that a window has one of, by the interface and the attributes that lead to it.
pub(super) const WAYS_FROM_WINDOW: &[(&str, &[&str])] = &[
    ("Navigator", &["navigator"]),
    ("Screen", &["screen"]),
    ("ScreenOrientation", &["screen", "orientation"]),
    ("Location", &["location"]),
    ("Storage", &["localStorage"]),
    ("Storage", &["sessionStorage"]),
    ("Performance", &["performance"]),
    ("PerformanceTiming", &["performance", "timing"]),
    ("PerformanceNavigation", &["performance", "navigation"]),
    ("Crypto", &["crypto"]),
    ("SubtleCrypto", &["crypto", "subtle"]),
    ("VisualViewport", &["visualViewport"]),
    ("DOMImplementation", &["document", "implementation"]),
    ("FontFaceSet", &["document", "fonts"]),
    ("History", &["history"]),
    ("Navigation", &["navigation"]),
    ("CookieStore", &["cookieStore"]),
    ("TrustedTypePolicyFactory", &["trustedTypes"]),
    ("ServiceWorkerContainer", &["navigator", "serviceWorker"]),
    ("MediaDevices", &["navigator", "mediaDevices"]),
    ("LockManager", &["navigator", "locks"]),
    ("IDBFactory", &["indexedDB"]),
    ("CacheStorage", &["caches"]),
    ("BarProp", &["locationbar"]),
    ("BarProp", &["menubar"]),
    ("BarProp", &["personalbar"]),
    ("BarProp", &["scrollbars"]),
    ("BarProp", &["statusbar"]),
    ("BarProp", &["toolbar"]),
    ("External", &["external"]),
    ("WorkerLocation", &["location"]),
    ("WorkerNavigator", &["navigator"]),
    ("StorageManager", &["navigator", "storage"]),
    ("UserActivation", &["navigator", "userActivation"]),
    ("PluginArray", &["navigator", "plugins"]),
    ("MimeTypeArray", &["navigator", "mimeTypes"]),
    ("MediaCapabilities", &["navigator", "mediaCapabilities"]),
    ("Permissions", &["navigator", "permissions"]),
    ("Clipboard", &["navigator", "clipboard"]),
    ("CredentialsContainer", &["navigator", "credentials"]),
];

/// The attributes of nodes that lead to an object which only shows something of the node, by the interface of the object.
const ATTRIBUTES_OF_NODES: &[(&str, &[&str])] = &[
    (
        "DOMTokenList",
        &["classList", "relList", "sandbox", "sizes", "htmlFor", "part"],
    ),
    ("DOMStringMap", &["dataset"]),
    ("NamedNodeMap", &["attributes"]),
    ("CSSStyleProperties", &["style"]),
    ("NodeList", &["childNodes", "labels"]),
    (
        "HTMLCollection",
        &[
            "children",
            "rows",
            "cells",
            "tBodies",
            "selectedOptions",
            "forms",
            "images",
            "links",
            "scripts",
            "anchors",
            "embeds",
            "areas",
        ],
    ),
    ("HTMLOptionsCollection", &["options"]),
    ("HTMLFormControlsCollection", &["elements"]),
    ("ValidityState", &["validity"]),
    ("StyleSheetList", &["styleSheets"]),
    ("DOMImplementation", &["implementation"]),
];

/// The node that an object is a view of, and the attribute of the node that gives the object.
pub(super) fn way_from_node(
    writer: &mut Writer<'_>,
    realm: Gc<Realm>,
    cell: Gc<CellHeader>,
    name: &str,
) -> Option<(NodeRef, &'static str)> {
    let (_, attributes) = ATTRIBUTES_OF_NODES.iter().find(|(interface, _)| *interface == name)?;
    let node = node_shown_by(writer.vm(), cell, name)?;
    let object = wrap_node_in_realm(new_realm_for(writer, realm), node.cell());
    let attribute = attributes
        .iter()
        .find(|attribute| follow(writer.vm(), object, &[**attribute]).and_then(cell_behind) == Some(cell))?;
    Some((node, attribute))
}

/// The node that an object of one of the interfaces above is about.
fn node_shown_by(vm: &Vm, cell: Gc<CellHeader>, name: &str) -> Option<NodeRef> {
    // SAFETY: The name is that of the class of the cell.
    unsafe {
        match name {
            "DOMTokenList" => Some(cell.cast_unchecked::<Cell<DOMTokenList>>().node_of_snapshot()),
            "DOMStringMap" => Some(cell.cast_unchecked::<Cell<DOMStringMap>>().node_of_snapshot()),
            "NamedNodeMap" => cell.cast_unchecked::<Cell<NamedNodeMap>>().node_of_snapshot(vm),
            "CSSStyleProperties" => cell
                .cast_unchecked::<Cell<CSSStyleProperties>>()
                .declaration
                .node_of_snapshot(),
            "DOMImplementation" => cell.cast_unchecked::<Cell<DOMImplementation>>().node_of_snapshot(),
            "NodeList" => cell.cast_unchecked::<Cell<NodeList>>().node_of_snapshot(vm),
            "HTMLCollection" => cell.cast_unchecked::<Cell<HTMLCollection>>().node_of_snapshot(vm),
            _ => None,
        }
    }
}

type Cell<T> = EmbedderCell<Wrapped<T>>;
