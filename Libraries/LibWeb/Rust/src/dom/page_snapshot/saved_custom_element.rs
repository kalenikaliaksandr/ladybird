/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The custom element state of an element, whose definition the bindings save.

use ak::Utf16FlyString;
use libsnapshot_rust::Refusal;

use crate::dom::bindings::{main_thread_and_node, node};
use crate::dom::element::{CustomElementState, custom_element_state, set_custom_element_state};
use crate::dom::node::NodeCell;
use crate::dom::node_ref::NodeRef;
use crate::html::custom_element_registry::{
    CustomElementDefinition, custom_element_definition, is_value, set_custom_element_definition, set_is_value,
};
use crate::stage::OnMainThread;

pub struct CustomElement {
    pub state: CustomElementState,
    pub is_value: Option<Utf16FlyString>,
    pub definition: Option<CustomElementDefinition>,
}

impl CustomElement {
    pub fn of(cx: impl OnMainThread, cell: &NodeCell) -> Option<Self> {
        let element = node(cx, cell);
        if !element.is_element() {
            return None;
        }
        let state = custom_element_state(element);
        let is_value = is_value(element);
        let definition = custom_element_definition(element);
        if state == CustomElementState::Uncustomized && is_value.is_none() && definition.is_none() {
            return None;
        }
        Some(Self {
            state,
            is_value,
            definition,
        })
    }
}

/// NB: An element whose constructor threw as it was upgraded stays "failed" or "precustomized", but has no definition.
pub(super) fn is_being_upgraded(element: NodeRef) -> bool {
    custom_element_definition(element).is_some() && custom_element_state(element) != CustomElementState::Custom
}

pub fn restore_custom_element(
    cx: impl OnMainThread,
    element: &NodeCell,
    state: CustomElementState,
    is_value: Option<Utf16FlyString>,
    definition: Option<CustomElementDefinition>,
) -> Result<(), Refusal> {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    if !element.is_element() {
        return Err(Refusal::damaged("a node that is no element has custom element state"));
    }
    if (state == CustomElementState::Custom) != definition.is_some() {
        return Err(Refusal::damaged("the custom element state and definition disagree"));
    }
    if definition.is_some_and(CustomElementDefinition::is_form_associated) {
        return Err(Refusal::damaged("a form-associated custom element"));
    }
    set_is_value(&mut main_thread, element, is_value.as_ref());
    set_custom_element_definition(&mut main_thread, element, definition);
    set_custom_element_state(&mut main_thread, element, state);
    Ok(())
}
