/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the IDL attributes that reflect elements keep of the arrays they returned.
//! https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#cached-attr-associated-elements-object

use core::cell::RefCell;

use libjs_rust::api::{DeferGc, EmbedderCell, EmbedderClass, EmbedderValue, Gc, Object, Trace, Vm};
use libweb_rust::dom::bindings::{self as dom_bindings, KeptObject, ReflectedElementsAttribute};

use crate::bindings::CallContext;
use crate::bindings::dom_node::DomNode;
use crate::bindings::setlike::WorldEntries;
use crate::bindings::world::on_main_thread;

/// What a page snapshot loses: the attributes return other arrays with the same elements once the page is loaded.
pub(crate) const ARRAYS_OF_ARIA_ATTRIBUTES: &str = "which array of elements an ARIA attribute returned last";

/// The cached attr-associated elements objects of a reflected target: the frozen array that each of its IDL attributes
/// of type FrozenArray<Element>? returned last in each wrapper world. The contents of an array are the cached
/// attr-associated elements.
/// https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#cached-attr-associated-elements-object
#[derive(Default, Trace)]
pub(crate) struct CachedAttrAssociatedElementsObjects {
    #[gc(untraced = "the references are weak")]
    objects: RefCell<Vec<(ReflectedElementsAttribute, WorldEntries<Object>)>>,
}

impl CachedAttrAssociatedElementsObjects {
    pub(super) fn get(&self, cx: &CallContext, attribute: ReflectedElementsAttribute) -> Option<Gc<Object>> {
        let objects = self.objects.borrow();
        let (_, entries) = objects.iter().find(|(name, _)| *name == attribute)?;
        cx.with_brand(|cx| entries.get(cx))
    }

    pub(super) fn set(&self, cx: &CallContext, attribute: ReflectedElementsAttribute, object: Option<Gc<Object>>) {
        let mut objects = self.objects.borrow_mut();
        let index = objects.iter().position(|(name, _)| *name == attribute);
        let index = index.unwrap_or_else(|| {
            objects.push((attribute, WorldEntries::default()));
            objects.len() - 1
        });
        cx.with_brand(|cx| objects[index].1.set(cx, object));
    }

    pub(crate) fn arrays_for_snapshot(&self, defer_gc: &DeferGc<'_>) -> Vec<Gc<Object>> {
        let objects = self.objects.borrow();
        let arrays = objects
            .iter()
            .map(|(_, entries)| entries.live_entries_for_snapshot(defer_gc));
        arrays.flatten().collect()
    }
}

static CACHED_ATTR_ASSOCIATED_ELEMENTS_OBJECTS_CLASS: EmbedderClass<CachedAttrAssociatedElementsObjects> =
    EmbedderClass::new("CachedAttrAssociatedElementsObjects");

impl EmbedderValue for CachedAttrAssociatedElementsObjects {
    const CLASS: &'static EmbedderClass<Self> = &CACHED_ATTR_ASSOCIATED_ELEMENTS_OBJECTS_CLASS;
}

/// The cached attr-associated elements objects of `element` itself, which it keeps from the first time it is asked for
/// them.
pub(crate) fn cached_attr_associated_elements_objects_of_element(
    vm: &Vm,
    element: DomNode,
) -> Gc<EmbedderCell<CachedAttrAssociatedElementsObjects>> {
    // SAFETY: The element keeps a live cell of the class as its cached attr-associated elements objects.
    unsafe {
        let objects = dom_bindings::kept_object(
            on_main_thread(vm),
            element.cell(),
            KeptObject::CachedAttrAssociatedElementsObjects,
            || {
                CACHED_ATTR_ASSOCIATED_ELEMENTS_OBJECTS_CLASS
                    .allocate(vm, |_| CachedAttrAssociatedElementsObjects::default())
                    .as_non_null()
                    .cast()
            },
        );
        Gc::from_non_null(objects.cast())
    }
}
