/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The custom elements of a page: what it has defined, and what each element has of that. They are made without their
//! constructors, and none of their callbacks is called, as the page has seen that before it was saved.

use ak::Utf16FlyString;
use libjs_rust::api::snapshot::{RealmLoader, header};
use libjs_rust::api::{CellHeader, EmbedderCell, Gc, Vm};
use libsnapshot_rust::{AnyCell, Kind, Loader, Refusal, Snapshot, SnapshotInParts, Writer};
use libweb_rust::dom::bindings::look_up_a_custom_element_registry;
use libweb_rust::dom::element::CustomElementState;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::saved_custom_element::{CustomElement, restore_custom_element};

use super::{PageLoader, PageWriter, SavedCell, Stage, kind_of};
use crate::bindings::callback::CallbackFunction;
use crate::bindings::interface::Ref;
use crate::bindings::world::on_main_thread;
use crate::dom::document::CppDocument;
use crate::html::custom_element_registry::{
    CustomElementDefinition, CustomElementRegistry, DefinitionRef, WhenDefinedPromise, definition_of,
    handle_of_definition, registry_of,
};

pub(super) static CUSTOM_ELEMENT_DEFINITION: Kind = kind_of::<SavedDefinition>();

pub(super) fn is_definition(cell: Gc<CellHeader>) -> bool {
    cell.downcast::<EmbedderCell<CustomElementDefinition>>().is_some()
}

/// https://html.spec.whatwg.org/multipage/custom-elements.html#custom-element-definition
#[derive(Snapshot)]
pub(crate) struct SavedDefinition {
    #[snapshot("name")]
    pub(crate) name: Utf16FlyString,
    #[snapshot("local name")]
    pub(crate) local_name: Utf16FlyString,
    #[snapshot("constructor")]
    pub(crate) constructor: CallbackFunction,
    #[snapshot("observed attributes")]
    pub(crate) observed_attributes: Vec<Utf16FlyString>,
    /// By their names.
    #[snapshot("lifecycle callbacks")]
    pub(crate) lifecycle_callbacks: Vec<(Utf16FlyString, CallbackFunction)>,
    #[snapshot("form-associated")]
    pub(crate) is_form_associated: bool,
    #[snapshot("disable internals")]
    pub(crate) disables_internals: bool,
    #[snapshot("disable shadow")]
    pub(crate) disables_shadow: bool,
}

impl SavedCell for SavedDefinition {
    const NAME: &'static str = "CustomElementDefinition";
    type Cell = DefinitionRef;

    fn cell_from(cell: AnyCell) -> DefinitionRef {
        header(cell)
            .downcast()
            .expect("rule_of() gives this kind to definitions")
    }

    fn refuse_what_files_lack(definition: DefinitionRef, _: &PageWriter<'_>, writer: &mut Writer<'_>) {
        definition.refuse_what_files_lack(writer);
    }

    fn of(definition: DefinitionRef, _: &PageWriter<'_>) -> Self {
        definition.saved()
    }

    fn make(loader: &mut Loader<'_>) -> Result<AnyCell, Refusal> {
        let definition = RealmLoader::of(loader).allocate_embedder_cell::<CustomElementDefinition>();
        Ok(definition.as_non_null().cast())
    }

    fn restore(self, definition: DefinitionRef, _: &PageLoader<'_>) -> Result<(), Refusal> {
        let value = CustomElementDefinition::from_saved(self)?;
        // SAFETY: make() allocated the cell without a value, and the loader reads its record once.
        unsafe { EmbedderCell::fill(definition, value) };
        Ok(())
    }
}

pub(super) fn registry_of_document(vm: &Vm, document: &CppDocument) -> Option<Ref<CustomElementRegistry>> {
    look_up_a_custom_element_registry(on_main_thread(vm), document.cell()).map(registry_of)
}

#[derive(Snapshot)]
pub(crate) struct SavedCustomElementRegistry {
    #[snapshot("custom element definition set")]
    pub(crate) definitions: Vec<DefinitionRef>,
    #[snapshot("when-defined promise map")]
    pub(crate) promises: Vec<WhenDefinedPromise>,
}

/// What is different about an element that is a custom element, can become one, or could not.
#[derive(Snapshot)]
pub(super) struct SavedCustomElement {
    #[snapshot("custom element state")]
    state: CustomElementState,
    #[snapshot("is value")]
    is_value: Option<Utf16FlyString>,
    #[snapshot("custom element definition")]
    definition: Option<DefinitionRef>,
}

impl SavedCustomElement {
    pub(super) fn of(page: &PageWriter<'_>, node: NodeRef) -> Option<Self> {
        let element = CustomElement::of(on_main_thread(page.vm), node.cell())?;
        Some(Self {
            state: element.state,
            is_value: element.is_value,
            definition: element.definition.map(definition_of),
        })
    }

    pub(super) fn restore(self, page: &PageLoader<'_>, node: NodeRef) {
        // Appending attributes to an element that is already custom would enqueue reactions.
        page.in_stage(Stage::Attributes, move |page| {
            restore_custom_element(
                on_main_thread(page.vm),
                node.cell(),
                self.state,
                self.is_value,
                self.definition.map(handle_of_definition),
            )
        });
    }
}
