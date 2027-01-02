/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! LinkStyle, https://drafts.csswg.org/cssom/#the-linkstyle-interface, and the disabled attribute of the style
//! elements.

use libweb_rust::NativeStyleSheet;
use libweb_rust::dom::bindings as dom_bindings;
use libweb_rust::dom::node::NodeCell;
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::html::link;
use libweb_rust::html::style_element;

use crate::bindings::WebIdlResult;
use crate::bindings::dom_node::DomNode;
use crate::bindings::interface::Ref;
use crate::bindings::world::BrandedCallContext;
use crate::css::css_style_sheet::CSSStyleSheet;

/// https://drafts.csswg.org/cssom/#dom-linkstyle-sheet
pub(crate) fn sheet(this: &DomNode, cx: &BrandedCallContext<'_>) -> WebIdlResult<Option<Ref<CSSStyleSheet>>> {
    // The sheet attribute must return the associated CSS style sheet for the node or null if there is no associated
    // CSS style sheet.
    Ok(associated_style_sheet(cx, this.cell()))
}

/// The object of the style sheet of the node, which is an element that can have one.
pub(crate) fn associated_style_sheet(cx: &BrandedCallContext<'_>, node: &NodeCell) -> Option<Ref<CSSStyleSheet>> {
    let object_of = |sheet: &NativeStyleSheet| CSSStyleSheet::of_native(cx.vm(), sheet);
    if dom_bindings::node_is_a(cx, node, NodeClassId::HTMLLinkElement) {
        link::with_associated_css_style_sheet(cx, node, object_of)
    } else {
        style_element::with_associated_css_style_sheet(cx, node, object_of)
    }
}

/// https://html.spec.whatwg.org/multipage/semantics.html#dom-style-disabled
pub(crate) fn disabled(this: &DomNode, cx: &BrandedCallContext<'_>) -> WebIdlResult<bool> {
    Ok(style_element::disabled(cx, this.cell()))
}

/// https://html.spec.whatwg.org/multipage/semantics.html#dom-style-disabled
pub(crate) fn set_disabled(this: &DomNode, cx: &BrandedCallContext<'_>, value: bool) -> WebIdlResult<()> {
    style_element::set_disabled(cx, this.cell(), value);
    Ok(())
}
