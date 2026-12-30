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
use crate::bindings::interface::{Ref, Wrapped};
use crate::css::css_rule::{AnyCSSRule, CSSRule};
use crate::css::css_rule_list::CSSRuleList;
use crate::css::css_style_declaration::CSSStyleDeclaration;
use crate::css::css_style_properties::CSSStyleProperties;
use crate::css::css_style_sheet::CSSStyleSheet;
use crate::css::media_list::MediaList;
use crate::css::style_sheet_list::StyleSheetList;
use crate::dom::dom_implementation::DOMImplementation;
use crate::dom::dom_token_list::DOMTokenList;
use crate::dom::html_collection::HTMLCollection;
use crate::dom::named_node_map::NamedNodeMap;
use crate::dom::node_list::NodeList;
use crate::html::dom_string_map::DOMStringMap;
use crate::html::html_all_collection::HTMLAllCollection;

/// The objects that a window has one of, by the interface and the attributes that lead to it.
pub(super) const WAYS_FROM_WINDOW: &[(&str, &[&str])] = &[
    ("Navigator", &["navigator"]),
    ("Screen", &["screen"]),
    ("ScreenOrientation", &["screen", "orientation"]),
    ("Location", &["location"]),
    ("DOMStringList", &["location", "ancestorOrigins"]),
    ("Storage", &["localStorage"]),
    ("Storage", &["sessionStorage"]),
    ("Performance", &["performance"]),
    ("PerformanceTiming", &["performance", "timing"]),
    ("PerformanceNavigation", &["performance", "navigation"]),
    ("Crypto", &["crypto"]),
    ("SubtleCrypto", &["crypto", "subtle"]),
    ("VisualViewport", &["visualViewport"]),
    ("DOMImplementation", &["document", "implementation"]),
    ("FragmentDirective", &["document", "fragmentDirective"]),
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
    ("MimeType", &["navigator", "mimeTypes", "0"]),
    ("MimeType", &["navigator", "mimeTypes", "1"]),
    ("Plugin", &["navigator", "plugins", "0"]),
    ("Plugin", &["navigator", "plugins", "1"]),
    ("Plugin", &["navigator", "plugins", "2"]),
    ("Plugin", &["navigator", "plugins", "3"]),
    ("Plugin", &["navigator", "plugins", "4"]),
    ("MediaCapabilities", &["navigator", "mediaCapabilities"]),
    ("Permissions", &["navigator", "permissions"]),
    ("Clipboard", &["navigator", "clipboard"]),
    ("CredentialsContainer", &["navigator", "credentials"]),
    ("DocumentTimeline", &["document", "timeline"]),
    ("Geolocation", &["navigator", "geolocation"]),
    ("MediaSession", &["navigator", "mediaSession"]),
    ("SpeechSynthesis", &["speechSynthesis"]),
];

/// The attributes of nodes that lead to an object which only shows something of the node, by the interface of the object.
const ATTRIBUTES_OF_NODES: &[(&str, &[&str])] = &[
    (
        "DOMTokenList",
        &[
            "classList",
            "relList",
            "sandbox",
            "sizes",
            "htmlFor",
            "part",
            "blocking",
        ],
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
            "applets",
            "plugins",
            "options",
            "elements",
        ],
    ),
    ("HTMLAllCollection", &["all"]),
    ("HTMLOptionsCollection", &["options"]),
    ("HTMLFormControlsCollection", &["elements"]),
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

/// The steps from a style sheet to an object of the CSSOM: attributes, and indices in lists of rules.
pub(super) struct WayFromSheet {
    pub(super) sheet: Ref<CSSStyleSheet>,
    pub(super) steps: Vec<String>,
}

impl WayFromSheet {
    fn new(sheet: Ref<CSSStyleSheet>) -> Self {
        Self {
            sheet,
            steps: Vec::new(),
        }
    }

    fn then(mut self, step: impl Into<String>) -> Self {
        self.steps.push(step.into());
        self
    }

    /// None if the rule, or one that it is in, was removed from its sheet.
    fn to_rule(vm: &Vm, rule: &CSSRule) -> Option<Self> {
        let (way, rules) = match rule.parent_rule_object() {
            Some(parent) => (Self::to_rule(vm, &parent)?, parent.child_rules(vm)?),
            None => {
                let sheet = rule.parent_sheet()?;
                (Self::new(sheet), sheet.rule_list(vm))
            }
        };
        let identity = rule.native_rule().cssom_identity();
        let native_rules = rules.native_rules();
        let index = (0..rules.native_length()).find(|index| native_rules.cssom_identity_at(*index) == identity)?;
        Some(way.then("cssRules").then(index.to_string()))
    }
}

pub(super) fn is_css_rule(name: &str) -> bool {
    name.starts_with("CSS") && name.ends_with("Rule")
        || ["CSSFunctionDeclarations", "CSSNestedDeclarations"].contains(&name)
}

/// The way to an object of the CSSOM from the style sheet that it belongs to, if it is one that belongs to a sheet.
pub(super) fn way_from_sheet(vm: &Vm, cell: Gc<CellHeader>, name: &str) -> Option<WayFromSheet> {
    let to_part_of = |rule: Option<AnyCSSRule>, attribute: &str| {
        let rule = rule?;
        Some(WayFromSheet::to_rule(vm, &rule)?.then(attribute))
    };
    // SAFETY: The name is that of the class of the cell, and all rules start with what CSSRule has.
    unsafe {
        match name {
            "CSSRuleList" => match cell.cast_unchecked::<Cell<CSSRuleList>>().owner_of_snapshot() {
                (None, sheet) => Some(WayFromSheet::new(sheet?).then("cssRules")),
                (rule, _) => to_part_of(rule, "cssRules"),
            },
            // NB: All interfaces that inherit from CSSStyleDeclaration start with what it has.
            _ if name == "CSSStyleProperties" || name.starts_with("CSS") && name.ends_with("Descriptors") => {
                to_part_of(
                    cell.cast_unchecked::<Cell<CSSStyleDeclaration>>().parent_rule_object(),
                    "style",
                )
            }
            "MediaList" => {
                let list = cell.cast_unchecked::<Cell<MediaList>>();
                match list.sheet_of_snapshot() {
                    Some(sheet) => Some(WayFromSheet::new(CSSStyleSheet::of_native(vm, sheet)).then("media")),
                    None => to_part_of(list.rule_of_snapshot(), "media"),
                }
            }
            _ if is_css_rule(name) => WayFromSheet::to_rule(vm, &cell.cast_unchecked::<Cell<CSSRule>>()),
            _ => None,
        }
    }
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
            "HTMLCollection" | "HTMLFormControlsCollection" | "HTMLOptionsCollection" => {
                cell.cast_unchecked::<Cell<HTMLCollection>>().node_of_snapshot(vm)
            }
            "HTMLAllCollection" => cell.cast_unchecked::<Cell<HTMLAllCollection>>().node_of_snapshot(vm),
            "StyleSheetList" => Some(cell.cast_unchecked::<Cell<StyleSheetList>>().node_of_snapshot()),
            _ => None,
        }
    }
}

type Cell<T> = EmbedderCell<Wrapped<T>>;
