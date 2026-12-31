/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The DOM as page snapshots have it (crate::snapshot of the bindings): what a node is without its state, and making it
//! again.
//!
//! The algorithms of the DOM standard fetch, prepare scripts, upgrade custom elements and queue events, which has all
//! happened to a saved page already. So the loader inserts its nodes as InsertionKind::LoadedPage, for which each class
//! of elements says in element_steps.rs what it does in place of its insertion steps, and which attributes it gets without
//! their steps. The few algorithms that still have to know that a page is being loaded ask a function here that says why.

use core::cell::Cell;
use core::ptr::NonNull;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use ak::{Utf16FlyString, Utf16String, Utf16StringUnits};

use super::attributes::{
    ParserAttribute, append_initial_attributes_and_run_steps_of, release_qualified_name, shared_element_data,
    synchronize_attribute,
};
use super::bindings::OnMainThreadByContract;
use super::bindings::{OnMainThread, event_target, main_thread, main_thread_and_node, node};
use super::cssom_view;
use super::element::{
    CustomElementState, as_element, custom_element_state, inline_style_declarations, set_custom_element_state,
    set_style_attribute_awaits_policy_check,
};
use super::element_core::{ElementCore, FormFlags, OPTION_DIRTINESS, OPTION_SELECTEDNESS, OptionFlags};
use super::element_factory::{ElementRegistry, create_an_uncustomized_element, with_qualified_name};
use super::element_interface::{html_element_interface, mathml_element_interface, svg_element_interface};
use super::element_steps::{element_steps, run_insertion_steps};
use super::event_handlers::{
    SavedEventHandler, names_event_handler_content_attribute, restore_event_handlers, saved_event_handlers,
};
use super::event_listeners::{EventListenerRef, append_event_listener, forget_event_listeners, saved_event_listeners};
use super::event_target::{EVENT_TARGET_IS_RUST_EVENT_TARGET, EventTargetCell, EventTargetRef, RustEventTargetCore};
use super::find_in_page::FoundRange;
use super::insert::{InsertionKind, insert_children_of_loaded_page};
use super::links::{append_loaded_child, finish_element_for_parser};
use super::mutation_observers;
use super::node::NodeCell;
use super::node_class::NodeClassId;
use super::node_core::{DocumentCore, NodeCore, NodeType};
use super::node_objects;
use super::node_ref::NodeRef;
use super::prefix::{CharacterDataPrefix, prefix_of};
use super::qualified_name::{self, QualifiedNameImpl};
use super::range::{RangeCell, RangeCore, are_in_order, is_in_its_node, start_container};
use super::rare_extras::RareExtras;
use super::saved_scroll_offsets::keep_in_range_while_loading;
use super::shadow_root::{AttachShadowRootOptions, attach_a_shadow_root, core_of};
use super::slots::{
    SHADOW_ROOT_AVAILABLE_TO_ELEMENT_INTERNALS, SHADOW_ROOT_CLONABLE, SHADOW_ROOT_DECLARATIVE,
    SHADOW_ROOT_DELEGATES_FOCUS, SHADOW_ROOT_KEEP_CUSTOM_ELEMENT_REGISTRY_NULL, SHADOW_ROOT_SERIALIZABLE,
    SLOT_ASSIGNMENT_MANUAL, SLOT_ASSIGNMENT_NAMED, ShadowRootFlags,
};
use super::strings::StringField;
use crate::animations::animation::AnimationRecord;
use crate::css::css_pixels::{CssPixelPoint, CssPixels};
use crate::css::declaration_block::DeclarationRef;
use crate::css::media_list::MediaList;
use crate::css::property_metadata::{expanded_longhands_for_shorthand, property_name};
use crate::css::scroll_state;
use crate::css::serialize::{
    SerializationMode, TextSink, serialize_style_value, while_serializing_without_loss, written_shorthand_of,
};
use crate::css::style::scope_sheets::ScopeSheet;
use crate::css::style::sheet_input;
use crate::css::style::sheet_parsing::parse_the_rules_of_a_style_sheet;
use crate::css::style::tree::StyleNodeID;
use crate::css::style_sheet::{NativeStyleSheet, NativeStyleSheetFlag, StyleSheetSource};
use crate::css::style_value::{StyleValueData, optional_style_values_equal};
use crate::css::typed_om::{parse_declaration_value, property_from_name};
use crate::html::custom_element_registry::{
    CustomElementDefinition, CustomElementRegistry, custom_element_definition, is_value,
    look_up_a_custom_element_registry, restore_custom_element_definition,
};
use crate::html::focus;
pub use crate::html::iframe::LazyLoadResumptionSteps;
use crate::html::image::REFERRER_POLICIES;
use crate::html::image_provider::{ElementImage, SharedResourceRequestRef, shown_image_data};
use crate::html::label::LabelFlags;
use crate::html::link::LinkFlags;
pub use crate::html::navigable_container::FrameOfSavedPage;
use crate::html::parser::set_document_mode;
use crate::html::presentational_hints::attribute_in_no_namespace;
use crate::html::select_rendering::clone_selected_option_into_select_button;
use crate::html::style_element::is_style_element_class;
use crate::html::text_control::{InputFlags, TextAreaFlags, is_text_control, text_control_core, text_node};
use crate::html::{html_text_area_element, image_button, input_shadow_tree, link, option, script, style_element};
use crate::layout::layout_changes;
use crate::namespace;
use crate::selection::core::{SelectionCore, SelectionDirection, selection_object_of};
use crate::stage::MainThread;
use crate::svg::{svg_fe_image_element, svg_image_element, use_element};
use crate::{CssomDeclarationContext, NativeDeclarationBlock, SharedDeclarationBlock};
use libsnapshot_rust::bits::FlagsOf;
use libsnapshot_rust::field::Answers;
use libsnapshot_rust::{Obstacle, SnapshotInParts};
use liburl_rust::Url;
use liburl_rust::origin::Origin;
use libweb_html_tokenizer::parser::QuirksMode;
use libwebcommon_rust::html::cross_process_id::CrossProcessId;
use libwebcommon_rust::referrer_policy::ReferrerPolicy;

pub use crate::editing::history::SavedCommandOverrides;
pub use crate::html::close_watcher::SavedCloseWatchers;
pub use crate::html::dialog::SavedDialog;
pub use crate::html::image::{SavedImageElement, SavedImageRequest};
pub use crate::html::media_snapshot::{SavedMedia, SavedSourceSelection, media_state_of_name};

/// What the thread does with a saved page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Loading {
    Nothing,
    /// The page gets back what it had. Nothing may happen to it: all of that happened before it was saved.
    PutsBackWhatWasThere,
    /// The page has its state. It gets its images, its first style and its first layout, which start things of their own.
    LaysOut,
}

thread_local! {
    static LOADING: Cell<Loading> = const { Cell::new(Loading::Nothing) };
}

/// Whether a saved page is being loaded. Those who do something else then say why by a function of their own here.
#[inline]
fn is_loading_a_page() -> bool {
    LOADING.get() != Loading::Nothing
}

/// Says that the page that is being loaded has its state, so that things may happen to it from now on.
pub fn page_has_its_state() {
    LOADING.set(Loading::LaysOut);
}

/// Whether a style that is not like the one before starts transitions. The elements of a saved page had their styles, and
/// the file has the transitions that these started.
pub(crate) fn new_styles_start_transitions() -> bool {
    !is_loading_a_page()
}

/// Whether what happens to a custom element is a reaction of it. That of a saved page has had its reactions.
pub(crate) fn custom_elements_get_reactions() -> bool {
    !is_loading_a_page()
}

/// Whether an image button, or an SVG image or feImage element, gets its image from the loader, and not as its attributes
/// say. These may have named another one when they were set, as the page had another base URL.
pub(crate) fn loader_brings_the_image() -> bool {
    LOADING.get() == Loading::PutsBackWhatWasThere
}

/// Whether the page hears of the image that an img element loads because it got another source. An element of a saved page
/// gets the source that it had.
pub(crate) fn pages_hear_of_images_with_new_sources() -> bool {
    !is_loading_a_page()
}

/// Whether a select element shows a copy of an option in its selectedcontent element once it is selected. The file has the
/// children of that element, and the options of a saved page are selected one after the other.
pub(crate) fn selects_copy_the_options_that_get_selected() -> bool {
    !is_loading_a_page()
}

/// Whether the tasks that the nodes would queue have run already.
pub(crate) fn what_nodes_would_queue_has_happened() -> bool {
    LOADING.get() == Loading::PutsBackWhatWasThere
}

/// Whether an object is made, and gets its wrapper, before it has its state. All those of a file are, as they refer to
/// each other.
pub fn objects_are_made_before_they_have_their_state() -> bool {
    is_loading_a_page()
}

/// Whether the copy of an element whose style attribute a policy blocked has none of its declarations either, without
/// another question to the policies. They answered for the copies of a saved page as well, and reported what they blocked.
pub(super) fn copies_take_over_what_policies_blocked() -> bool {
    is_loading_a_page()
}

/// Runs `steps` as part of loading a saved page.
pub fn while_loading_a_page<R>(steps: impl FnOnce() -> R) -> R {
    if is_loading_a_page() {
        return steps();
    }
    LOADING.set(Loading::PutsBackWhatWasThere);
    let result = steps();
    LOADING.set(Loading::Nothing);
    result
}

/// Runs `steps` in the middle of loading a page as usual, for a document that is parsed for it.
pub fn outside_of_the_page_being_loaded<R>(steps: impl FnOnce() -> R) -> R {
    let before = LOADING.replace(Loading::Nothing);
    let result = steps();
    LOADING.set(before);
    result
}

/// Has the frame of an iframe element of a loaded page load the document that it showed again.
pub fn load_frame_again(cx: impl OnMainThread, element: &NodeCell, url: &Url) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    crate::html::iframe::load_again_in_silence(&mut main_thread, element, url);
}

/// The URL of the document that another process had for the frame of an iframe element of a loaded page, while it is still
/// to arrive.
pub fn url_of_frame_that_loads_again(element: NodeRef) -> Option<Url> {
    (element.class_id() == NodeClassId::HTMLIFrameElement)
        .then(|| crate::html::iframe::url_that_loads_again_in_silence(element))
        .flatten()
}

/// Whether what the page sends to the frame of the element has to wait until the document of the frame is there again.
pub fn messages_for_frame_have_to_wait(element: NodeRef) -> bool {
    element.class_id() == NodeClassId::HTMLIFrameElement
        && crate::html::iframe::messages_for_frame_have_to_wait(element)
}

/// Returns whether messages for the frame of the element waited for this.
pub fn document_of_frame_talks(element: NodeRef) -> bool {
    element.class_id() == NodeClassId::HTMLIFrameElement && crate::html::iframe::document_of_frame_talks(element)
}

/// Whether the page is still to have the load event of the document that another process has for the frame of an iframe
/// element.
pub fn is_load_event_of_frame_of_another_process_to_come(element: NodeRef) -> bool {
    crate::html::navigable_container::content_navigable(element)
        .is_some_and(|navigable| navigable.waits_for_document_of_another_process_to_load())
        && !crate::html::iframe::loads_again_in_silence(element)
}

/// The URL of the document that another process has for the frame of an iframe element.
pub fn url_of_frame_of_another_process(element: NodeRef) -> Option<Url> {
    url_of_frame_that_loads_again(element)
        .or_else(|| crate::html::navigable_container::content_navigable(element)?.active_document_url())
}

pub fn content_navigable_id(element: NodeRef) -> Option<CrossProcessId> {
    crate::html::navigable_container::content_navigable(element).map(|navigable| navigable.id())
}

/// Whether another process has the document of an iframe element, or had it and it is still to arrive.
pub fn is_frame_of_another_process(cx: impl OnMainThread, element: &NodeCell) -> bool {
    let element = node(cx, element);
    element.class_id() == NodeClassId::HTMLIFrameElement
        && crate::html::navigable_container::content_navigable(element)
            .is_some_and(|navigable| navigable.as_local().is_none() || url_of_frame_that_loads_again(element).is_some())
}

/// What an iframe element does once it is seen, as it loads lazily. None for other elements.
pub fn lazy_load_resumption_steps(cx: impl OnMainThread, element: &NodeCell) -> Option<LazyLoadResumptionSteps> {
    let element = node(cx, element);
    (element.class_id() == NodeClassId::HTMLIFrameElement)
        .then(|| crate::html::iframe::lazy_load_resumption_steps(element))
        .flatten()
}

/// Has an iframe element of a loaded page load lazily. Returns whether the element and the steps are such that can be.
pub fn restore_lazy_load_resumption_steps(
    cx: impl OnMainThread,
    element: &NodeCell,
    steps: LazyLoadResumptionSteps,
) -> bool {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    let has_referrer_policy = match steps {
        LazyLoadResumptionSteps::NavigateToTheSrcdocResource => true,
        LazyLoadResumptionSteps::Navigate { referrer_policy, .. } => referrer_policy <= REFERRER_POLICIES.len(),
    };
    let can_navigate = has_referrer_policy
        && element.class_id() == NodeClassId::HTMLIFrameElement
        && crate::html::navigable_container::content_navigable(element).is_some();
    if can_navigate {
        crate::html::iframe::wait_again_for_lazy_loading(&mut main_thread, element, steps);
    }
    can_navigate
}

/// The URL of the file that a use element refers to, if it has asked for one. None for other elements.
pub fn url_of_file_of_use_element(element: NodeRef) -> Option<Url> {
    use_element::is_use_element(element)
        .then(|| use_element::url_of_requested_file(element))
        .flatten()
}

pub fn is_use_element(element: NodeRef) -> bool {
    use_element::is_use_element(element)
}

pub fn is_media_element(element: NodeRef) -> bool {
    element.class_id().is_a(NodeClassId::HTMLMediaElement)
}

/// Has a use element that is not in its document yet refer to a file. Returns whether the element is one.
pub fn restore_url_of_file_of_use_element(element: NodeRef, url: Url) -> bool {
    let is_use_element = use_element::is_use_element(element);
    if is_use_element {
        use_element::restore_url_of_requested_file(element, url);
    }
    is_use_element
}

/// Has a use element of a loaded page fetch the file that it refers to.
pub fn load_file_of_use_element_again(cx: impl OnMainThread, element: &NodeCell) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    use_element::request_file_again(&mut main_thread, element);
}

/// The state of a video or audio element, or what of it a file has no place for. None for other elements.
pub fn saved_media(cx: impl OnMainThread, element: &NodeCell) -> Option<Result<SavedMedia, Obstacle>> {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    is_media_element(element).then(|| crate::html::media_snapshot::saved_media(&mut main_thread, element))
}

/// Restores a video or audio element, whose media resource is still to load again, see load_media_again().
pub fn restore_media(cx: impl OnMainThread, element: &NodeCell, saved: &SavedMedia) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    crate::html::media_snapshot::restore_media(&mut main_thread, element, saved);
}

/// Has a video or audio element of a loaded page load its media resource again. `has_enabled_audio_track` says whether it
/// can be heard while it plays.
pub fn load_media_again(cx: impl OnMainThread, element: &NodeCell, has_enabled_audio_track: bool) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    let is_audible = has_enabled_audio_track && crate::html::media_snapshot::is_loud(element);
    crate::html::media_snapshot::load_media_again(&mut main_thread, element, is_audible);
}

/// The cells of the audioTracks, videoTracks and textTracks lists of a video or audio element.
pub fn media_track_lists(element: NodeRef) -> [Option<NonNull<core::ffi::c_void>>; 3] {
    crate::html::media_snapshot::track_lists(element)
}

/// Whether the audio and video tracks that a media element has are those of the resource that loads again.
pub fn media_has_tracks_of_saved_page(cx: impl OnMainThread, element: &NodeCell) -> bool {
    crate::html::media_snapshot::has_tracks_of_saved_page(&node(cx, element))
}

/// Whether a media element of a loaded page is about to fetch what it had completely when the page was saved.
pub fn media_fetches_again_what_it_had(cx: impl OnMainThread, element: &NodeCell) -> bool {
    crate::html::media_snapshot::fetches_again_what_it_had(&node(cx, element))
}

/// The TextTrack of a track element.
pub fn text_track_of(element: NodeRef) -> Option<NonNull<core::ffi::c_void>> {
    let is_track = element.class_id() == NodeClassId::HTMLTrackElement;
    is_track.then(|| crate::html::html_track_element::text_track(element).cell())
}

pub fn restore_text_track(element: NodeRef, text_track: super::trace::InterfaceObjectRef) {
    crate::html::html_track_element::restore_text_track(element, text_track);
}

pub fn is_canvas(node: NodeRef) -> bool {
    node.class_id() == NodeClassId::HTMLCanvasElement
}

/// Whether a stream may capture what is drawn on the canvas, if the node is one.
pub fn is_captured_canvas(node: NodeRef) -> bool {
    is_canvas(node) && crate::html::html_canvas_element::is_captured(node)
}

/// An attribute of an element.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SavedAttribute {
    pub namespace: Option<Utf16FlyString>,
    pub prefix: Option<Utf16FlyString>,
    pub local_name: Utf16FlyString,
    pub value: Utf16String,
}

/// What a node is, without its children and without state that is not in its attributes.
pub enum SavedNode {
    Document,
    DocumentFragment,
    ShadowRoot,
    Element {
        namespace: Option<Utf16FlyString>,
        prefix: Option<Utf16FlyString>,
        local_name: Utf16FlyString,
        is_value: Option<Utf16FlyString>,
        attributes: Vec<SavedAttribute>,
    },
    Text(Utf16String),
    CDATASection(Utf16String),
    Comment(Utf16String),
    ProcessingInstruction {
        target: Utf16FlyString,
        data: Utf16String,
    },
    DocumentType {
        name: Utf16FlyString,
        public_id: Utf16String,
        system_id: Utf16String,
    },
    Attribute,
}

fn data_of(node: NodeRef) -> Utf16String {
    // SAFETY: The caller has a node with character data, which starts with the prefix.
    unsafe { prefix_of::<CharacterDataPrefix, _>(node.cell()) }
        .core
        .data()
        .to_utf16_string()
}

fn attributes_of(core: &ElementCore) -> Vec<SavedAttribute> {
    let attributes = core.attributes().iter().map(|attribute| {
        let name = attribute.name().parts();
        SavedAttribute {
            namespace: name.namespace().map(|namespace| namespace.to_fly_string()),
            prefix: name.prefix().map(|prefix| prefix.to_fly_string()),
            local_name: name.local_name().to_fly_string(),
            value: attribute.value().to_utf16_string(),
        }
    });
    attributes.collect()
}

/// What `this` is.
///
/// NB: Reading the style attribute writes to it what script changed in the declarations, which script cannot tell.
pub fn describe_node(cx: impl OnMainThread, this: &NodeCell) -> SavedNode {
    let (mut main_thread, node) = main_thread_and_node(cx, this);
    match node.node_type() {
        NodeType::ELEMENT_NODE => {
            synchronize_attribute(&mut main_thread, node, || true);
            let core = node.element_core().expect("the node is an element");
            let name = core.qualified_name().parts();
            SavedNode::Element {
                namespace: name.namespace().map(|namespace| namespace.to_fly_string()),
                prefix: name.prefix().map(|prefix| prefix.to_fly_string()),
                local_name: name.local_name().to_fly_string(),
                is_value: is_value(node),
                attributes: attributes_of(core),
            }
        }
        NodeType::TEXT_NODE => SavedNode::Text(data_of(node)),
        NodeType::CDATA_SECTION_NODE => SavedNode::CDATASection(data_of(node)),
        NodeType::COMMENT_NODE => SavedNode::Comment(data_of(node)),
        NodeType::PROCESSING_INSTRUCTION_NODE => SavedNode::ProcessingInstruction {
            target: node
                .processing_instruction_core()
                .expect("the node is a processing instruction")
                .target()
                .to_fly_string(),
            data: data_of(node),
        },
        NodeType::DOCUMENT_TYPE_NODE => {
            let core = node.document_type_core().expect("the node is a doctype");
            SavedNode::DocumentType {
                name: core.name().to_fly_string(),
                public_id: core.public_id().to_utf16_string(),
                system_id: core.system_id().to_utf16_string(),
            }
        }
        NodeType::DOCUMENT_NODE => SavedNode::Document,
        NodeType::DOCUMENT_FRAGMENT_NODE if node.is_shadow_root() => SavedNode::ShadowRoot,
        NodeType::DOCUMENT_FRAGMENT_NODE => SavedNode::DocumentFragment,
        _ => SavedNode::Attribute,
    }
}

/// Makes a node of `document` that nothing refers to yet, as describe_node() described it. Runs no script.
/// `frame` is the element of the node, if it was made before with its window.
pub fn make_node(
    cx: impl OnMainThread,
    document: &NodeCell,
    saved: SavedNode,
    frame: Option<NodeRef>,
) -> Option<NodeRef> {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    let main_thread = &mut main_thread;
    Some(match saved {
        SavedNode::Element {
            namespace,
            prefix,
            local_name,
            is_value,
            attributes,
        } => {
            if let Some(frame) = frame {
                // NB: It got its attributes as it was made.
                if is_value.is_some() {
                    crate::html::custom_element_registry::set_is_value(main_thread, frame, is_value.as_ref());
                }
                return Some(frame);
            }
            let element = with_qualified_name(
                main_thread,
                &local_name,
                prefix.as_ref(),
                namespace.as_ref(),
                |main_thread, name| {
                    let is = |other: &Utf16FlyString| namespace.as_ref() == Some(other);
                    let interface = if is(&namespace::HTML) {
                        html_element_interface(name.local_name())
                    } else if is(&namespace::SVG) {
                        svg_element_interface(name.local_name())
                    } else if is(&namespace::MATHML) {
                        mathml_element_interface(name.local_name())
                    } else {
                        NodeClassId::Element
                    };
                    let registry = ElementRegistry::of_document(document);
                    create_an_uncustomized_element(main_thread, document, interface.into(), name, registry)
                },
            );
            if is_value.is_some() {
                crate::html::custom_element_registry::set_is_value(main_thread, element, is_value.as_ref());
            }
            set_attributes(main_thread, element, attributes);
            element
        }
        SavedNode::Text(data) => node_objects::create_text(main_thread, document, data),
        SavedNode::CDATASection(data) => node_objects::create_cdata_section(main_thread, document, data),
        SavedNode::Comment(data) => node_objects::create_comment(main_thread, document, data),
        SavedNode::ProcessingInstruction { target, data } => {
            node_objects::create_processing_instruction(main_thread, document, data, target)
        }
        SavedNode::DocumentType {
            name,
            public_id,
            system_id,
        } => node_objects::create_document_type(main_thread, document, name, public_id, system_id),
        SavedNode::DocumentFragment => node_objects::create_document_fragment(main_thread, document),
        SavedNode::Document | SavedNode::ShadowRoot | SavedNode::Attribute => return None,
    })
}

fn set_attributes(main_thread: &mut MainThread<'_>, element: NodeRef, attributes: Vec<SavedAttribute>) {
    let raw = |string: &Option<Utf16FlyString>| string.as_ref().map_or(0, Utf16FlyString::raw_identity);
    if attributes.is_empty() {
        return;
    }
    let attributes: Vec<ParserAttribute> = attributes
        .into_iter()
        .map(|attribute| ParserAttribute {
            // SAFETY: The strings are live for the call.
            name: unsafe {
                qualified_name::ensure(
                    main_thread,
                    attribute.local_name.raw_identity(),
                    raw(&attribute.prefix),
                    raw(&attribute.namespace),
                )
            },
            value: attribute.value,
        })
        .collect();
    let shared = shared_element_data(element.document());
    let only_start_something = element_steps(element.class_id()).attributes_that_only_start_something;
    let runs_steps = |name: &QualifiedNameImpl| {
        // NB: The file has the event handler maps, which the attributes do not tell: script may have changed them since,
        //     and a policy may have blocked an attribute.
        !names_event_handler_content_attribute(name.local_name().raw_identity())
            && !matches!(name.local_name().units(), Utf16StringUnits::Ascii(units) if only_start_something.contains(&units))
    };
    // SAFETY: The element is new and the names are held for the call. The document keeps the lists, which nothing else
    //         borrows.
    unsafe {
        append_initial_attributes_and_run_steps_of(main_thread, element, &attributes, &shared.lists, None, runs_steps);
    }
    // NB: The file says so of the elements whose attribute no policy has seen yet, and which ones a policy blocked. What
    //     the others have may be from CSSOM.
    set_style_attribute_awaits_policy_check(element, false);
    for attribute in &attributes {
        release_qualified_name(main_thread, attribute.name);
    }
}

/// Appends `child`, which has no parent, to the children of `parent`, a node that make_node() made and that is in no
/// document yet. Runs no steps.
pub fn append_child(cx: impl OnMainThread, parent: &NodeCell, child: &NodeCell) {
    let (main_thread, parent) = main_thread_and_node(cx, parent);
    append_loaded_child(parent, NodeRef::from_cell(child, &main_thread));
}

/// Finishes the elements of a tree, given in tree order, once each has its children.
pub fn finish_elements(nodes: &[NodeRef]) {
    for node in nodes.iter().rev() {
        if node.is_element() && node.parent().is_some_and(NodeRef::is_element) {
            finish_element_for_parser(*node);
        }
    }
}

/// Inserts the children of a loaded tree's root into the document, or a shadow root, that the root stands for.
pub fn insert_children(cx: impl OnMainThread, parent: &NodeCell, children: &[NodeRef]) {
    let (mut main_thread, parent) = main_thread_and_node(cx, parent);
    while_loading_a_page(|| insert_children_of_loaded_page(&mut main_thread, children, parent));
}

/// Runs the insertion steps of the nodes below `root`, an element without a parent, which append_child() left out.
pub fn run_insertion_steps_of_descendants(cx: impl OnMainThread, root: &NodeCell) {
    let (mut main_thread, root) = main_thread_and_node(cx, root);
    while_loading_a_page(|| {
        for node in root.inclusive_descendants().skip(1) {
            run_insertion_steps(&mut main_thread, node, None, InsertionKind::LoadedPage);
        }
    });
}

/// The custom element state, and whether the element's registry is the global one of its document.
pub fn custom_element_state_of(cx: impl OnMainThread, element: &NodeCell) -> (CustomElementState, bool) {
    let element = node(cx, element);
    // NB: The contents of templates have none, like their document.
    let uses_registry_of_document = crate::html::custom_element_registry::custom_element_registry(element)
        == CustomElementRegistry::of_document(element.document());
    (custom_element_state(element), uses_registry_of_document)
}

/// All nodes of the tree that `root` is the root of, in tree order.
pub fn nodes_of_tree(cx: impl OnMainThread, root: &NodeCell) -> Vec<NodeRef> {
    node(cx, root).inclusive_descendants().collect()
}

/// The event listener list and the event handlers of an event target.
pub struct SavedEventTarget {
    pub listeners: Vec<EventListenerRef>,
    pub handlers: Vec<SavedEventHandler>,
}

/// What script added to an event target.
pub fn saved_event_target(cx: impl OnMainThread, target: &EventTargetCell) -> SavedEventTarget {
    let target = event_target(cx, target);
    SavedEventTarget {
        listeners: saved_event_listeners(&target),
        handlers: saved_event_handlers(&target),
    }
}

/// Gives an event target the listeners and handlers of a saved one, in place of those that making it gave it.
pub fn restore_event_target(cx: impl OnMainThread, target: &EventTargetCell, saved: SavedEventTarget) {
    let mut main_thread = main_thread(cx);
    let target = EventTargetRef::from_cell(target, &main_thread);
    forget_event_listeners(&target);
    restore_event_handlers(&target, saved.handlers);
    for listener in saved.listeners {
        append_event_listener(&mut main_thread, target, listener);
    }
}

/// The types that LibGC tells the cells of nodes made in Rust from others by, see gc_allocator_create().
static TYPES_OF_NODES_SO_FAR: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// All of them in order, which whoever has a cell reads without a lock: they are registered before any node exists.
static TYPES_OF_NODES: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();

pub(super) fn remember_type_of_nodes(foreign_type: *const core::ffi::c_void) {
    assert!(
        TYPES_OF_NODES.get().is_none(),
        "the types of nodes are registered before any node exists"
    );
    let mut types = TYPES_OF_NODES_SO_FAR.lock().expect("nothing panics with the lock");
    types.push(foreign_type.addr());
}

fn types_of_nodes() -> &'static [usize] {
    TYPES_OF_NODES.get_or_init(|| {
        let mut types = TYPES_OF_NODES_SO_FAR.lock().expect("nothing panics with the lock");
        types.sort_unstable();
        core::mem::take(&mut *types)
    })
}

/// The node whose cell starts at `cell`, if it is one. `foreign_type` is the one LibGC has for the block of the cell, or
/// null for a cell of a C++ class.
///
/// # Safety
///
/// The cell must be live.
pub unsafe fn node_of_cell(
    cell: NonNull<core::ffi::c_void>,
    foreign_type: *const core::ffi::c_void,
) -> Option<NodeRef> {
    let is_made_in_rust = types_of_nodes().binary_search(&foreign_type.addr()).is_ok();
    // SAFETY: The caller has a live cell, and the header of every cell of a C++ class has the class of a node or NotANode.
    unsafe {
        if !is_made_in_rust && !(foreign_type.is_null() && NodeClassId::of_cell(cell.as_ptr()).is_a(NodeClassId::Node))
        {
            return None;
        }
        Some(NodeRef::from_cell_unchecked(cell.cast()))
    }
}

/// What the root of a tree is, without its attributes if it is an element.
pub fn describe_root(cx: impl OnMainThread, root: &NodeCell) -> SavedNode {
    if describes_an_element(root) {
        return SavedNode::Text(Utf16String::default());
    }
    describe_node(cx, root)
}

pub fn is_user_agent_shadow_root(root: NodeRef) -> bool {
    root.is_user_agent_internal_shadow_root()
}

/// https://dom.spec.whatwg.org/#shadowroot
pub struct SavedShadowRoot {
    pub closed: bool,
    pub slot_assignment_is_manual: bool,
    pub flags: ShadowRootFlags,
    pub has_registry_of_its_own: bool,
}

pub fn saved_shadow_root(root: NodeRef) -> SavedShadowRoot {
    let core = core_of(&root);
    let has = |flag| core.flags() & flag != 0;
    SavedShadowRoot {
        closed: root.is_closed_shadow_root(),
        slot_assignment_is_manual: core.slot_assignment() == SLOT_ASSIGNMENT_MANUAL,
        flags: ShadowRootFlags(core.flags()),
        has_registry_of_its_own: has(SHADOW_ROOT_KEEP_CUSTOM_ELEMENT_REGISTRY_NULL)
            || look_up_a_custom_element_registry(root) != CustomElementRegistry::of_document(root.document()),
    }
}

/// Attaches a shadow root without children to a new element.
pub fn make_shadow_root(cx: impl OnMainThread, host: &NodeCell, saved: &SavedShadowRoot) -> Option<NodeRef> {
    let (mut main_thread, host) = main_thread_and_node(cx, host);
    let options = AttachShadowRootOptions {
        closed: saved.closed,
        delegates_focus: saved.flags.0 & SHADOW_ROOT_DELEGATES_FOCUS != 0,
        serializable: saved.flags.0 & SHADOW_ROOT_SERIALIZABLE != 0,
        slot_assignment: if saved.slot_assignment_is_manual {
            SLOT_ASSIGNMENT_MANUAL
        } else {
            SLOT_ASSIGNMENT_NAMED
        },
        clonable: saved.flags.0 & SHADOW_ROOT_CLONABLE != 0,
        registry: CustomElementRegistry::of_document(host.document()),
    };
    attach_a_shadow_root(&mut main_thread, host, &options).ok()?;
    let root = host.shadow_root()?;
    // NB: The options have the others.
    let set_later = SHADOW_ROOT_DECLARATIVE | SHADOW_ROOT_AVAILABLE_TO_ELEMENT_INTERNALS;
    core_of(&root).add_flags(saved.flags.0 & set_later);
    Some(root)
}

/// What the document is in the middle of, by name, that a file has no room for.
pub fn what_keeps_document_from_a_snapshot(cx: impl OnMainThread, document: &NodeCell) -> Option<&'static str> {
    let (main_thread, document) = main_thread_and_node(cx, document);
    let core = document.document_core();
    if !core.custom_element_registry_is_global() {
        return Some("a document with a scoped custom element registry");
    }
    if core.has_lifecycle_flag(super::node_core::DocumentLifecycleFlag::WillDeclarativelyRefresh) {
        return Some("a refresh of the page that is planned");
    }
    if core.flags() & super::node_core::DOCUMENT_IS_HTML_DOCUMENT == 0 {
        return Some("a document of XML");
    }
    if core
        .editing()
        .get()
        .is_some_and(|editing| editing.composition.is_in_progress())
    {
        return Some("text that an input method is composing");
    }
    if super::document_highlights::has_highlight_registry(document) {
        return Some("the custom highlights of CSS.highlights");
    }
    let has_box_at_fallback_position_option =
        cssom_view::document_and_host(&main_thread, document).is_some_and(|host| {
            host.ask(cssom_view::forced_read(), |state| {
                state.arena_mut().has_box_at_fallback_position_option()
            })
        });
    if has_box_at_fallback_position_option {
        return Some("a box at a fallback position of position-try-fallbacks");
    }
    None
}

fn describes_an_element(cell: &NodeCell) -> bool {
    // SAFETY: The reference is to a live node.
    unsafe { NodeRef::from_cell_unchecked(NonNull::from(cell)) }.is_element()
}

/// The flags of a text control, whose word input and textarea elements use differently.
#[derive(Clone, Copy, libsnapshot_rust::Snapshot)]
pub enum TextControlFlagsOf {
    #[snapshot("input")]
    Input(#[snapshot("flags")] InputFlags),
    #[snapshot("textarea")]
    TextArea(#[snapshot("flags")] TextAreaFlags),
}

/// The value and the flags of an input or textarea element.
/// https://html.spec.whatwg.org/multipage/form-control-infrastructure.html
pub struct SavedTextControl {
    pub value: Utf16String,
    /// What an input shows where that is not its value.
    pub text_beside_value: Option<Utf16String>,
    pub flags: TextControlFlagsOf,
    /// Of a textarea element with an edit that no change event has committed yet.
    pub value_before_first_user_edit: Option<Utf16String>,
    pub selection_direction: u8,
    pub selection_anchor: u32,
    pub selection_focus: u32,
}

pub fn saved_text_control(cx: impl OnMainThread, element: &NodeCell) -> Option<SavedTextControl> {
    let (main_thread, element) = main_thread_and_node(cx, element);
    if !is_text_control(&element) {
        return None;
    }
    let core = text_control_core(&element);
    let is_text_area = element.class_id().is_a(NodeClassId::HTMLTextAreaElement);
    Some(SavedTextControl {
        value: core.value.to_utf16_string(),
        text_beside_value: (!is_text_area)
            .then(|| crate::html::input_shadow_tree::text_beside_value(&main_thread, element))
            .flatten(),
        flags: if is_text_area {
            TextControlFlagsOf::TextArea(TextAreaFlags(core.flags.get()))
        } else {
            TextControlFlagsOf::Input(InputFlags(core.flags.get()))
        },
        value_before_first_user_edit: is_text_area
            .then(|| html_text_area_element::value_before_first_user_edit(element))
            .flatten(),
        selection_direction: core.selection_direction.get(),
        selection_anchor: core.selection_start.get(),
        selection_focus: core.selection_end.get(),
    })
}

/// Gives the control of a loaded page its value and flags as they were, without sanitizing the value or telling anybody
/// but what shows it. Returns false if the file has the state of another control.
pub fn restore_text_control(cx: impl OnMainThread, element: &NodeCell, saved: SavedTextControl) -> bool {
    let element = node(cx, element);
    let core = text_control_core(&element);
    let is_text_area = element.class_id().is_a(NodeClassId::HTMLTextAreaElement);
    if let Some(value) = saved.value_before_first_user_edit {
        if !is_text_area {
            return false;
        }
        html_text_area_element::record_user_edit(element, &value);
    }
    match saved.flags {
        TextControlFlagsOf::Input(flags) if !is_text_area => flags.put_into(&core.flags),
        TextControlFlagsOf::TextArea(flags) if is_text_area => flags.put_into(&core.flags),
        _ => return false,
    }
    // SAFETY: Nothing borrows the value of the control.
    drop(unsafe { core.value.replace(saved.value) });
    if is_text_area {
        html_text_area_element::restore_api_value(element);
    }
    core.selection_direction.set(saved.selection_direction);
    core.selection_start.set(saved.selection_anchor);
    core.selection_end.set(saved.selection_focus);
    true
}

/// Has an input that is in its document show what it showed, if that is not its value.
pub fn restore_text_beside_value(cx: impl OnMainThread, input: &NodeCell, text: &Utf16String) {
    let (mut main_thread, input) = main_thread_and_node(cx, input);
    if input.class_id() == NodeClassId::HTMLInputElement {
        crate::html::input_shadow_tree::restore_text_beside_value(&mut main_thread, input, text);
    }
}

/// The flags of an option, and a number that orders options by when they were last selected.
pub fn saved_option(option: NodeRef) -> (OptionFlags, u64) {
    let selectedness = if option::selectedness(option) {
        OPTION_SELECTEDNESS
    } else {
        0
    };
    let dirtiness = if option::dirtiness(option) { OPTION_DIRTINESS } else { 0 };
    (
        OptionFlags(selectedness | dirtiness),
        option::selectedness_update_index(option),
    )
}

pub fn restore_option(
    cx: impl OnMainThread,
    option: &NodeCell,
    OptionFlags(flags): OptionFlags,
    selectedness_update_index: u64,
) {
    let (mut main_thread, option) = main_thread_and_node(cx, option);
    let was_selected = option::selectedness(option);
    let is_selected = flags & OPTION_SELECTEDNESS != 0;
    option::set_selectedness(&mut main_thread, option, is_selected);
    option::restore_selectedness_update_index(option, selectedness_update_index);
    option::set_dirtiness(option, flags & OPTION_DIRTINESS != 0);
    option::update_selection_label_in_select_elements(&mut main_thread, option);
    if was_selected
        && !is_selected
        && let Some(select) = option::first_ancestor_of_class(option, NodeClassId::HTMLSelectElement)
    {
        clone_selected_option_into_select_button(&mut main_thread, select);
    }
}

pub use crate::svg::animation::{
    SavedSvgAnimation, SavedSvgTimeline, restore_svg_animation, restore_svg_timeline, saved_svg_animation,
    saved_svg_timeline,
};

pub use crate::html::script::{SavedScript, ScriptFlags};

/// The state of a script element, or what it is in the middle of. None for other elements.
pub fn saved_script(cx: impl OnMainThread, element: &NodeCell) -> Option<Result<SavedScript, &'static str>> {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    if !is_script(element) {
        return None;
    }
    Some(script::saved_script(&mut main_thread, element))
}

pub fn restore_script(cx: impl OnMainThread, element: &NodeCell, saved: SavedScript) -> bool {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    script::restore_script(&mut main_thread, element, saved)
}

fn is_script(element: NodeRef) -> bool {
    element.class_id().is_a(NodeClassId::HTMLScriptElement) || element.class_id().is_a(NodeClassId::SVGScriptElement)
}

/// A style sheet, without its rules.
pub struct SavedSheet {
    pub location: Option<Utf16String>,
    pub base_url: Option<Utf16String>,
    /// Of the response that the sheet was fetched from.
    pub fetched_referrer_policy: Option<ReferrerPolicy>,
    pub media_text: Utf16String,
    pub flags: FlagsOf<NativeStyleSheetFlag>,
}

/// What a link or style element knows of its style sheet.
pub struct SavedSheetOwner {
    /// Of a link element.
    pub link_flags: Option<LinkFlags>,
    pub has_sheet: bool,
}

fn is_link_or_style(element: NodeRef) -> bool {
    element.class_id().is_a(NodeClassId::HTMLLinkElement) || is_style_element_class(element.class_id())
}

/// The sheet of a link or style element, or None for other elements. An error says what keeps it from being saved.
pub fn saved_sheet_owner(cx: impl OnMainThread, element: &NodeCell) -> Option<Result<SavedSheetOwner, &'static str>> {
    let element = node(cx, element);
    if !is_link_or_style(element) {
        return None;
    }
    let (sheet, link_flags) = if element.class_id().is_a(NodeClassId::HTMLLinkElement) {
        let saved = link::saved_link(element);
        if let Some(busy) = saved.busy {
            return Some(Err(busy));
        }
        (saved.sheet, Some(saved.flags))
    } else {
        (style_element::associated_sheet(element), None)
    };
    Some(Ok(SavedSheetOwner {
        link_flags,
        has_sheet: sheet.is_some(),
    }))
}

/// How many style sheets browser extensions and `internals` put into a document, and whether one of them has an import
/// rule.
pub fn count_of_injected_sheets(cx: impl OnMainThread, document: &NodeCell) -> (usize, bool) {
    crate::css::style::scope_sheets::count_of_injected_sheets(node(cx, document))
}

/// A sheet without its rules, or what of it a file has no place for.
pub fn saved_sheet(sheet: &NativeStyleSheet) -> Result<SavedSheet, &'static str> {
    if sheet.has_imports() {
        return Err("a style sheet with @import");
    }
    let source = sheet.source();
    Ok(SavedSheet {
        location: source.href(),
        base_url: source
            .base_url
            .as_ref()
            .map(|url| Utf16String::from_ascii(url.as_str().as_bytes())),
        fetched_referrer_policy: source.fetched_referrer_policy,
        media_text: while_serializing_without_loss(|| sheet.media().media_text()),
        flags: FlagsOf::new(sheet.flags()),
    })
}

/// The text that a style element's sheet is made from, if the sheet is that of its children.
pub fn child_text(cx: impl OnMainThread, element: &NodeCell) -> Utf16String {
    let (main_thread, element) = main_thread_and_node(cx, element);
    crate::dom::queries::child_text_content(&main_thread, element)
}

fn parse_url_of_sheet(url: &Utf16String) -> Option<Url> {
    liburl_rust::basic_parse(
        &String::from_utf16_lossy(&url.to_utf16()),
        liburl_rust::BasicParseOptions::new(),
    )
}

impl SavedSheet {
    /// Where the sheet came from, or None if a URL is none.
    fn source(&self) -> Option<StyleSheetSource> {
        let parse = |url: &Option<Utf16String>| match url {
            None => Some(None),
            Some(url) => parse_url_of_sheet(url).map(Some),
        };
        Some(StyleSheetSource {
            location: parse(&self.location)?,
            base_url: parse(&self.base_url)?,
            requested_url: None,
            fetched_referrer_policy: self.fetched_referrer_policy,
        })
    }
}

/// Makes a sheet without rules as script constructed it. None if a URL is none.
pub fn make_constructed_sheet(cx: impl OnMainThread, document: &NodeCell, saved: &SavedSheet) -> Option<ScopeSheet> {
    let media = MediaList::from_text(saved.media_text.as_units());
    let sheet = ScopeSheet::create_constructed(cx, document, media, saved.source()?);
    sheet.set_flag(NativeStyleSheetFlag::Constructed, true);
    let is_disabled = saved.flags.word & NativeStyleSheetFlag::Disabled as u8 != 0;
    sheet.set_flag(NativeStyleSheetFlag::Disabled, is_disabled);
    Some(sheet)
}

/// Parses the sheet of a link or style element, which attach_sheet() gives to the element. None if a URL is none.
pub fn make_sheet(
    cx: impl OnMainThread,
    element: &NodeCell,
    saved: &SavedSheet,
    text: &Utf16String,
) -> Option<ScopeSheet> {
    let document = node(cx, element).document();
    let source = saved.source()?;
    let rules = parse_the_rules_of_a_style_sheet(Some(document), text.as_units().into(), false);
    let media = MediaList::from_text(saved.media_text.as_units());
    let sheet = ScopeSheet::create(Some(document), rules, media, source);
    for flag in [
        NativeStyleSheetFlag::Alternate,
        NativeStyleSheetFlag::Disabled,
        NativeStyleSheetFlag::OriginClean,
    ] {
        sheet.set_flag(flag, saved.flags.word & flag as u8 != 0);
    }
    Some(sheet)
}

pub fn can_own_a_sheet(node: NodeRef) -> bool {
    let class = node.class_id();
    class.is_a(NodeClassId::HTMLLinkElement) || style_element::is_style_element_class(class)
}

/// Gives a link or style element what it knows of its sheet, and the sheet, once it is in its document. Fetches nothing.
pub fn restore_sheet_owner(
    cx: impl OnMainThread,
    element: &NodeCell,
    saved: &SavedSheetOwner,
    sheet: Option<&NativeStyleSheet>,
) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    let is_link = element.class_id().is_a(NodeClassId::HTMLLinkElement);
    if let Some(flags) = saved.link_flags.filter(|_| is_link) {
        link::restore_link(element, flags);
    }
    let Some(sheet) = sheet else {
        return;
    };
    let has = |flag| sheet.flag(flag);
    let (media_text, disabled) = (sheet.media().media_text(), has(NativeStyleSheetFlag::Disabled));
    let (alternate, origin_clean) = (
        has(NativeStyleSheetFlag::Alternate),
        has(NativeStyleSheetFlag::OriginClean),
    );
    if is_link {
        link::restore_sheet(element, ScopeSheet::new(sheet), origin_clean);
    } else {
        style_element::restore_sheet(&mut main_thread, element, ScopeSheet::new(sheet));
    }
    // NB: The element gives its sheet its own media and flags, which script may have changed since.
    // SAFETY: The steps run on the main thread.
    let cx = unsafe { OnMainThreadByContract::new() };
    if sheet.media().media_text() != media_text {
        sheet.media().set_media_text(media_text.as_units());
        sheet_input::media_changed(cx, sheet, false);
    }
    sheet.set_flag(NativeStyleSheetFlag::Alternate, alternate);
    if has(NativeStyleSheetFlag::Disabled) != disabled {
        sheet_input::set_disabled(cx, sheet, disabled);
    }
}

/// The object of an interface implemented in Rust that owns the event target, if one does.
pub fn owner_of_event_target(cx: impl OnMainThread, target: &EventTargetCell) -> Option<NonNull<core::ffi::c_void>> {
    let target = event_target(cx, target);
    if target.core().flags() & EVENT_TARGET_IS_RUST_EVENT_TARGET == 0 {
        return None;
    }
    // SAFETY: The flag says that the event target is one that an object of Rust owns.
    unsafe { RustEventTargetCore::of(NonNull::from(target.cell()).cast()) }.owner_if_any()
}

/// The start and the end of a range.
pub fn saved_range(cx: impl OnMainThread, range: &RangeCore) -> ((NodeRef, u32), (NodeRef, u32)) {
    let _ = cx;
    // SAFETY: A range keeps its nodes alive.
    unsafe {
        (
            (NodeRef::from_pointer(range.start_container()), range.start_offset()),
            (NodeRef::from_pointer(range.end_container()), range.end_offset()),
        )
    }
}

const SELECTION_DIRECTIONS: [(SelectionDirection, &str); 3] = [
    (SelectionDirection::Forwards, "forwards"),
    (SelectionDirection::Backwards, "backwards"),
    (SelectionDirection::Directionless, "directionless"),
];

/// The range of a selection as script sees it, whether the selection spans trees, and its direction.
pub fn saved_selection(selection: &SelectionCore) -> (Option<NonNull<RangeCell>>, bool, &'static str) {
    let direction = selection.direction();
    let name = SELECTION_DIRECTIONS.iter().find(|(value, _)| *value == direction);
    (
        selection.range_for_script(),
        selection.has_composed_range(),
        name.expect("every direction has a name").1,
    )
}

/// A boundary point inside the shadow tree that the user agent makes for a text control.
pub struct PlaceInControl {
    pub part: PartOfControl,
    pub offset: u32,
}

pub enum PartOfControl {
    /// The text node with what the user edits.
    Text,
    /// The element that holds only the text node.
    ParentOfText,
    /// A part of a control without such a text, as a slider or the fields of a date are: the index of each node on the way
    /// to it from the root of the tree, which is made as a whole.
    Other(Vec<u32>),
}

/// The element that holds the text node of the control, whose shadow tree is there.
fn parent_of_text(control: NodeRef) -> Option<NodeRef> {
    // NB: An input without a value has no text node before it is focused.
    if control.class_id() == NodeClassId::HTMLInputElement {
        return input_shadow_tree::inner_text_element(control);
    }
    text_node(&control)?.parent()
}

fn way_from_root(node: NodeRef) -> Vec<u32> {
    let mut way: Vec<_> = core::iter::successors(Some(node), |node| node.parent())
        .take_while(|node| node.parent().is_some())
        .map(|node| core::iter::successors(node.previous_sibling(), |node| node.previous_sibling()).count() as u32)
        .collect();
    way.reverse();
    way
}

/// Whether the selection is in a shadow tree of the user agent, as it is once the user pressed in a text control.
pub fn selection_is_in_user_agent_shadow_tree(selection: &SelectionCore) -> bool {
    selection.range() != selection.range_for_script()
}

/// The text control that the selection is in, and where it starts and ends.
pub fn saved_selection_in_control(
    cx: impl OnMainThread,
    selection: &SelectionCore,
) -> Option<(NodeRef, PlaceInControl, PlaceInControl)> {
    let (start, end) = selection.points(&main_thread(cx))?;
    let root = start.0.root();
    if !root.is_user_agent_internal_shadow_root() || end.0.root() != root {
        return None;
    }
    let control = root.host().filter(is_text_control)?;
    let place_of = |(node, offset): (NodeRef, u32)| {
        let part = match (text_node(&control), parent_of_text(control)) {
            (Some(text), _) if node == text => PartOfControl::Text,
            (_, Some(parent)) if node == parent => PartOfControl::ParentOfText,
            (None, None) => PartOfControl::Other(way_from_root(node)),
            _ => return None,
        };
        Some(PlaceInControl { part, offset })
    };
    Some((control, place_of(start)?, place_of(end)?))
}

/// Whether the range is one that restore_selection_in_control() makes again.
pub fn is_range_of_selection_in_control(cx: impl OnMainThread, range: &RangeCell) -> bool {
    let document = node(cx, start_container(cx, range)).document();
    selection_object_of(document).is_some_and(|selection| {
        selection.range() == Some(NonNull::from(range)) && saved_selection_in_control(cx, selection).is_some()
    })
}

/// Returns whether the control has such places.
pub fn restore_selection_in_control(
    cx: impl OnMainThread,
    selection: &SelectionCore,
    control: &NodeCell,
    start: &PlaceInControl,
    end: &PlaceInControl,
) -> bool {
    let (mut main_thread, control) = main_thread_and_node(cx, control);
    if !is_text_control(&control) {
        return false;
    }
    // NB: The style of an input has it make its shadow tree, and the loaded page has none yet. A textarea makes its own once
    //     it is inserted, which one that was removed since is not.
    if control.class_id() == NodeClassId::HTMLInputElement {
        input_shadow_tree::create_shadow_tree_if_needed(&mut main_thread, control);
        let _ = input_shadow_tree::ensure_text_node(&mut main_thread, control);
    } else {
        html_text_area_element::create_shadow_tree_if_needed(&mut main_thread, control);
    }
    let node_at = |place: &PlaceInControl| {
        let node = match &place.part {
            PartOfControl::Text => text_node(&control),
            PartOfControl::ParentOfText => parent_of_text(control),
            PartOfControl::Other(way) => way.iter().try_fold(control.shadow_root()?, |parent, &index| {
                parent.children().nth(index as usize)
            }),
        }?;
        is_in_its_node(cx, (node.cell(), place.offset)).then_some((node, place.offset))
    };
    let (Some(start), Some(end)) = (node_at(start), node_at(end)) else {
        return false;
    };
    if !are_in_order(cx, (start.0.cell(), start.1), (end.0.cell(), end.1)) {
        return false;
    }
    selection.restore_range_in_user_agent_shadow_tree(&mut main_thread, (start, end));
    true
}

pub fn restore_selection_range(cx: impl OnMainThread, selection: &SelectionCore, range: Option<NonNull<RangeCell>>) {
    selection.restore_range(&mut main_thread(cx), range);
}

pub fn restore_selection_direction(selection: &SelectionCore, direction: &str) -> bool {
    let Some((direction, _)) = SELECTION_DIRECTIONS.iter().find(|(_, name)| *name == direction) else {
        return false;
    };
    selection.restore_direction(*direction);
    true
}

/// The cell of the document's Selection object.
pub fn selection_of(cx: impl OnMainThread, document: &NodeCell) -> Option<NonNull<core::ffi::c_void>> {
    let selection = node(cx, document).document_core().selection.get()?;
    Some(selection.cell())
}

/// The cell of the document's CustomElementRegistry object.
pub fn custom_element_registry_of(cx: impl OnMainThread, document: &NodeCell) -> Option<NonNull<core::ffi::c_void>> {
    CustomElementRegistry::of_document(node(cx, document)).map(CustomElementRegistry::cell)
}

pub use super::mutation_observers::SavedRegisteredObserver;

/// The registered observer list of a node, or what of it a file cannot have.
pub fn saved_registered_observers(
    cx: impl OnMainThread,
    this: &NodeCell,
) -> Result<Vec<SavedRegisteredObserver>, &'static str> {
    mutation_observers::saved_registered_observers(node(cx, this))
}

pub fn restore_registered_observer(cx: impl OnMainThread, this: &NodeCell, saved: SavedRegisteredObserver) {
    let (mut main_thread, node) = main_thread_and_node(cx, this);
    mutation_observers::restore_registered_observer(&mut main_thread, node, saved);
}

/// Whether an element has custom element reactions that are still to be invoked.
pub fn has_reactions(cx: impl OnMainThread, element: &NodeCell) -> bool {
    crate::html::custom_element_reactions::has_reactions(node(cx, element))
}

/// The cell of the custom element definition of an element.
pub fn custom_element_definition_of(cx: impl OnMainThread, element: &NodeCell) -> Option<NonNull<core::ffi::c_void>> {
    custom_element_definition(node(cx, element)).map(CustomElementDefinition::cell)
}

pub fn restore_custom_element(
    cx: impl OnMainThread,
    element: &NodeCell,
    state: CustomElementState,
    definition: Option<NonNull<core::ffi::c_void>>,
    is_form_associated: bool,
) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    if let Some(definition) = definition {
        // SAFETY: The caller passes a live definition.
        let definition = unsafe { CustomElementDefinition::from_cell(definition) };
        restore_custom_element_definition(&mut main_thread, element, definition, is_form_associated);
    }
    set_custom_element_state(&mut main_thread, element, state);
}

/// Whether the element is a form-associated custom element.
pub fn is_form_associated_custom_element(element: NodeRef) -> bool {
    crate::html::form_owner::is_form_associated_custom_element(element)
}

/// The disabled state that a form-associated custom element was told last.
pub fn last_reported_disabled_state(element: NodeRef) -> bool {
    crate::html::form_owner::face_disabled_state(element)
}

pub fn restore_last_reported_disabled_state(cx: impl OnMainThread, element: &NodeCell, is_disabled: bool) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    crate::html::form_owner::set_face_disabled_state(&mut main_thread, element, is_disabled);
}

pub use crate::html::date_time_fields::SavedDateTimeFields;

pub fn saved_date_time_fields(node: NodeRef) -> Option<SavedDateTimeFields> {
    crate::html::date_time_fields::saved_fields(node)
}

/// Answers whether the input has the fields for it.
pub fn restore_date_time_fields(cx: impl OnMainThread, input: &NodeCell, saved: &SavedDateTimeFields) -> bool {
    let (mut main_thread, input) = main_thread_and_node(cx, input);
    // NB: The fields are in the shadow tree, which an input that was not rendered yet has not made.
    crate::html::input_shadow_tree::create_shadow_tree_if_needed(&mut main_thread, input);
    crate::html::date_time_fields::restore_fields(&mut main_thread, input, saved)
}

pub use super::element_visibility::ContentVisibilityAutoFlags;

/// What a contentvisibilityautostatechange event told the page of the element last, if one did.
pub fn saved_content_visibility_auto_state(element: NodeRef) -> Option<ContentVisibilityAutoFlags> {
    let flags = super::element_visibility::saved_content_visibility_auto_state(element);
    (flags.0 != 0).then_some(flags)
}

pub fn restore_content_visibility_auto_state(
    cx: impl OnMainThread,
    element: &NodeCell,
    flags: ContentVisibilityAutoFlags,
) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    super::element_visibility::restore_content_visibility_auto_state(&mut main_thread, element, flags);
}

fn is_select(node: NodeRef) -> bool {
    node.class_id() == NodeClassId::HTMLSelectElement
}

pub use crate::html::select::SelectFlags;

/// The flags of a select element that are not as in a new one and not made again. None for other elements.
pub fn saved_select_flags(node: NodeRef) -> Option<SelectFlags> {
    if !is_select(node) {
        return None;
    }
    let flags = crate::html::select::flags_to_save(node);
    (flags.0 != 0).then_some(flags)
}

/// Gives a select element the user validity of a saved one. Answers whether the node is a select element.
pub fn restore_select_flags(cx: impl OnMainThread, node: &NodeCell, SelectFlags(flags): SelectFlags) -> bool {
    let (mut main_thread, node) = main_thread_and_node(cx, node);
    let is_select = is_select(node);
    if is_select {
        let user_validity = flags & crate::html::select::SELECT_USER_VALIDITY != 0;
        crate::html::select::set_user_validity(&mut main_thread, node, user_validity);
    }
    is_select
}

/// The entries of the past names map of a form element, oldest first.
/// https://html.spec.whatwg.org/multipage/forms.html#past-names-map
pub fn saved_past_names(node: NodeRef) -> Vec<(Utf16FlyString, NodeRef)> {
    if node.class_id() != NodeClassId::HTMLFormElement {
        return Vec::new();
    }
    crate::html::form::saved_past_names(node)
}

/// Fills the past names map of a form element. Answers whether it could.
pub fn restore_past_names(node: NodeRef, entries: &[(Utf16FlyString, NodeRef)]) -> bool {
    node.class_id() == NodeClassId::HTMLFormElement && crate::html::form::restore_past_names(node, entries)
}

/// https://html.spec.whatwg.org/multipage/form-elements.html#selectedcontent-disabled
pub fn is_disabled_selectedcontent(node: NodeRef) -> bool {
    node.class_id() == NodeClassId::HTMLSelectedContentElement && crate::html::selected_content::is_disabled(node)
}

/// Disables a selectedcontent element. Answers whether the node is one.
pub fn disable_selectedcontent(node: NodeRef) -> bool {
    let is_selectedcontent = node.class_id() == NodeClassId::HTMLSelectedContentElement;
    if is_selectedcontent {
        crate::html::selected_content::set_disabled(node, true);
    }
    is_selectedcontent
}

unsafe extern "C" {
    fn web_page_snapshot_viewport_scroll_offset(
        document: super::node_ref::RawNodeRef,
        scroll_x: &mut i32,
        scroll_y: &mut i32,
    );
    fn web_page_snapshot_is_in_frame_with_keyboard(document: super::node_ref::RawNodeRef) -> bool;
    fn web_page_snapshot_give_keyboard_to_frame_of(document: super::node_ref::RawNodeRef);
    fn web_page_snapshot_restore_viewport_scroll_offset(
        document: super::node_ref::RawNodeRef,
        scroll_x: i32,
        scroll_y: i32,
    );
    fn web_page_snapshot_viewport_size(document: super::node_ref::RawNodeRef, width: &mut i32, height: &mut i32);
    fn web_page_snapshot_restore_viewport_size(document: super::node_ref::RawNodeRef, width: i32, height: i32);
}

/// The state of a document that is not in its nodes.
/// https://dom.spec.whatwg.org/#document
pub struct SavedDocument {
    pub encoding: Utf16String,
    pub referrer: Utf16String,
    /// The raw value of the scroll position of the viewport.
    pub viewport_scroll_offset: (i32, i32),
    pub focus: SavedFocus,
    pub is_in_frame_with_keyboard: bool,
    pub flags: SavedDocumentFlags,
}

const DOCUMENT_MODES: [(QuirksMode, &str); 3] = [
    (QuirksMode::No, "no-quirks"),
    (QuirksMode::Limited, "limited-quirks"),
    (QuirksMode::Yes, "quirks"),
];

/// "no-quirks", "limited-quirks" or "quirks".
pub fn mode_of_document(cx: impl OnMainThread, document: &NodeCell) -> &'static str {
    let mode = node(cx, document).document_core().mode();
    let name = DOCUMENT_MODES.iter().find(|(value, _)| *value == mode);
    name.expect("every mode has a name").1
}

/// Gives the document of a loaded page its mode, which the nodes and style sheets that are made next depend on. Answers
/// whether there is such a mode.
pub fn set_mode_of_document(cx: impl OnMainThread, document: &NodeCell, mode: &str) -> bool {
    let Some((mode, _)) = DOCUMENT_MODES.iter().find(|(_, name)| *name == mode) else {
        return false;
    };
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    set_document_mode(&mut main_thread, document, *mode);
    true
}

pub fn saved_document(cx: impl OnMainThread, document: &NodeCell) -> SavedDocument {
    let document = node(cx, document);
    let (mut scroll_x, mut scroll_y) = (0, 0);
    // SAFETY: The document is live.
    unsafe { web_page_snapshot_viewport_scroll_offset(document, &mut scroll_x, &mut scroll_y) };
    let core = document.document_core();
    SavedDocument {
        encoding: Utf16String::from_utf8(document.document_object().encoding_or_default()),
        referrer: core.referrer().to_utf16_string(),
        viewport_scroll_offset: (scroll_x, scroll_y),
        focus: focus::saved_focus(document),
        // SAFETY: The document is live.
        is_in_frame_with_keyboard: unsafe { web_page_snapshot_is_in_frame_with_keyboard(document) },
        flags: core.saved_flags(),
    }
}

/// What the response, the creator and the meta and base elements of a document said of it, which they may not say again.
pub struct SavedDocumentMetadata {
    pub http_status: u16,
    pub content_type: Utf16FlyString,
    /// In milliseconds since the Unix epoch.
    pub last_modified: Option<i64>,
    pub http_content_language: Option<Utf16String>,
    pub about_base_url: Option<Url>,
    pub pragma_set_default_language: Option<Utf16String>,
    pub frozen_base_url: Option<Url>,
}

pub fn saved_document_metadata(document: NodeRef) -> SavedDocumentMetadata {
    let core = document.document_core();
    SavedDocumentMetadata {
        http_status: core.http_status.get(),
        content_type: core.content_type().to_fly_string(),
        last_modified: core.last_modified(),
        http_content_language: core.http_content_language().map(|language| language.to_utf16_string()),
        about_base_url: core.about_base_url.get().map(|url| (*url).clone()),
        pragma_set_default_language: core
            .pragma_set_default_language()
            .map(|language| language.to_utf16_string()),
        frozen_base_url: core.frozen_base_url.get().map(|url| (*url).clone()),
    }
}

/// Restores what a document has before its nodes.
pub fn restore_document_metadata(document: NodeRef, saved: &SavedDocumentMetadata) {
    let core = document.document_core();
    core.http_status.set(saved.http_status);
    core.set_content_type(saved.content_type.clone());
    if let Some(last_modified) = saved.last_modified {
        core.set_last_modified(last_modified);
    }
    if let Some(language) = &saved.http_content_language {
        core.set_http_content_language(language.clone());
    }
    core.about_base_url.set(saved.about_base_url.clone().map(Rc::new));
}

/// Restores what the meta and base elements said when they were inserted, once they are inserted again.
pub fn restore_what_elements_said_of_document(
    cx: impl OnMainThread,
    document: &NodeCell,
    saved: SavedDocumentMetadata,
) {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    document
        .document_core()
        .set_pragma_set_default_language(saved.pragma_set_default_language);
    crate::html::base::restore_frozen_base_url(&mut main_thread, document, saved.frozen_base_url);
}

/// Whether what a pseudo-element of the element generates is scrolled.
pub fn has_scrolled_pseudo_element(element: NodeRef) -> bool {
    super::pseudo_element::has_scrolled_pseudo_element(element)
}

/// Whether the text that the fragment of the document's URL names is still searched for.
pub fn searches_for_text_of_fragment(document: NodeRef) -> bool {
    crate::html::fragment_scrolling::has_pending_text_directives(document)
}

pub fn has_text_directive_user_activation(document: NodeRef) -> bool {
    crate::html::fragment_scrolling::has_text_directive_user_activation(document)
}

/// The text that is highlighted because the fragment of the document's URL named it.
pub fn text_fragment_ranges(document: NodeRef) -> Vec<NonNull<RangeCell>> {
    let mut ranges = Vec::new();
    crate::html::fragment_scrolling::for_each_text_fragment_range(document, |range| ranges.push(NonNull::from(range)));
    ranges
}

pub fn restore_text_fragment_ranges(cx: impl OnMainThread, document: &NodeCell, ranges: &[&RangeCell]) {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    let ranges: Vec<_> = ranges
        .iter()
        .map(|range| FoundRange::new(NonNull::from(*range)))
        .collect();
    crate::html::fragment_scrolling::restore_text_fragment_ranges(&mut main_thread, document, &ranges);
}

/// Whether design mode is enabled in the document.
pub fn is_in_design_mode(cx: impl OnMainThread, document: &NodeCell) -> bool {
    super::bindings::document_design_mode_enabled(cx, document)
}

pub fn restore_design_mode(cx: impl OnMainThread, document: &NodeCell) {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    super::editability::set_design_mode_enabled(&mut main_thread, document, true);
}

pub fn saved_command_overrides(document: NodeRef) -> SavedCommandOverrides {
    crate::editing::history::saved_command_overrides(document)
}

/// Restores the overrides, or answers the name of a command that this build does not have.
pub fn restore_command_overrides(document: NodeRef, saved: &SavedCommandOverrides) -> Result<(), Utf16String> {
    crate::editing::history::restore_command_overrides(document, saved)
}

/// Whether the user could undo or redo something in the document.
pub fn has_undo_history(document: NodeRef) -> bool {
    crate::editing::history::has_steps(document)
}

/// Where the user is in a document of a window.
pub struct SavedPlaceInDocument {
    pub is_visible: bool,
    pub target_element: Option<NodeRef>,
    /// For a node in a shadow tree of the user agent, the element that has the tree.
    pub sequential_focus_navigation_starting_point: Option<NodeRef>,
}

pub fn saved_place_in_document(document: NodeRef) -> SavedPlaceInDocument {
    let core = document.document_core();
    let mut starting_point = core.sequential_focus_navigation_starting_point();
    while let Some(root) = starting_point
        .map(NodeRef::root)
        .filter(|root| is_user_agent_shadow_root(*root))
    {
        starting_point = root.host();
    }
    SavedPlaceInDocument {
        is_visible: !core.is_hidden(),
        target_element: core.target_element(),
        sequential_focus_navigation_starting_point: starting_point,
    }
}

/// Restores the place without events. A document whose visibility state is another one now gets it with an event once the
/// page resumes, see Page::let_documents_go_on().
pub fn restore_place_in_document(cx: impl OnMainThread, document: &NodeCell, saved: &SavedPlaceInDocument) {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    crate::html::document_lifecycle::restore_visibility(&mut main_thread, document, saved.is_visible);
    crate::html::fragment_scrolling::set_target_element(&mut main_thread, document, saved.target_element);
    document
        .document_core()
        .set_sequential_focus_navigation_starting_point(saved.sequential_focus_navigation_starting_point);
}

pub use super::node_core::SavedDocumentFlags;

pub use crate::html::focus::SavedFocus;

pub fn restore_document_flags(cx: impl OnMainThread, document: &NodeCell, flags: SavedDocumentFlags) {
    node(cx, document).document_core().restore_flags(flags);
}

pub fn last_video_frame_request_callback_identifier(cx: impl OnMainThread, document: &NodeCell) -> u32 {
    node(cx, document)
        .document_core()
        .last_video_frame_request_callback_identifier()
}

pub fn restore_last_video_frame_request_callback_identifier(
    cx: impl OnMainThread,
    document: &NodeCell,
    identifier: u32,
) {
    node(cx, document)
        .document_core()
        .restore_last_video_frame_request_callback_identifier(identifier);
}

pub fn restore_viewport_scroll_offset(cx: impl OnMainThread, document: &NodeCell, offset: (i32, i32)) {
    let document = node(cx, document);
    // SAFETY: The document is live.
    unsafe { web_page_snapshot_restore_viewport_scroll_offset(document, offset.0, offset.1) };
    keep_in_range_while_loading(document, document, css_pixel_point_of_raw_values(offset));
}

/// Has the keyboard input of the tab go to the frame of a loaded document, without events.
pub fn give_keyboard_to_frame_of(cx: impl OnMainThread, document: &NodeCell) {
    // SAFETY: The document is live.
    unsafe { web_page_snapshot_give_keyboard_to_frame_of(node(cx, document)) };
}

/// The raw values of the width and the height of the viewport.
pub fn viewport_size(cx: impl OnMainThread, document: &NodeCell) -> (i32, i32) {
    let (mut width, mut height) = (0, 0);
    // SAFETY: The document is live.
    unsafe { web_page_snapshot_viewport_size(node(cx, document), &mut width, &mut height) };
    (width, height)
}

/// Gives the viewport of a loaded frame its size. Layout does so only for a frame that has a box, and only after the
/// fonts and the style of the frame have asked for it.
pub fn restore_viewport_size(cx: impl OnMainThread, document: &NodeCell, (width, height): (i32, i32)) {
    // SAFETY: The document is live.
    unsafe { web_page_snapshot_restore_viewport_size(node(cx, document), width, height) };
}

/// Focuses the area that had the focus, without events. Returns false if what moved the focus is unknown.
pub fn restore_focus(cx: impl OnMainThread, document: &NodeCell, saved: SavedFocus) -> bool {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    focus::restore_focus(&mut main_thread, document, saved)
}

fn css_pixel_point_of_raw_values((x, y): (i32, i32)) -> CssPixelPoint {
    CssPixelPoint {
        x: CssPixels::from_raw(x),
        y: CssPixels::from_raw(y),
    }
}

/// The element whose box scrolls for `element`. The file has no node for the box that the text of an input scrolls in.
fn element_for_scrolling(element: NodeRef) -> NodeRef {
    let is_input = element.class_id() == NodeClassId::HTMLInputElement;
    let inner_text = is_input.then(|| crate::html::input_shadow_tree::inner_text_element(element));
    inner_text.flatten().unwrap_or(element)
}

/// The elements of the tree that the user agent made for `host`, which no file has, in tree order. The one that scrolls
/// for the host is not among them.
pub fn elements_of_user_agent(host: NodeRef) -> Vec<NodeRef> {
    let mut elements = Vec::new();
    if let Some(root) = host.shadow_root().filter(|root| is_user_agent_shadow_root(*root)) {
        let scrolls_for_host = element_for_scrolling(host);
        super::tree::for_each_shadow_including_descendant(root, &mut |node| {
            if node.is_element() && node != scrolls_for_host {
                elements.push(node);
            }
        });
    }
    elements
}

/// The name of the pseudo-element of its shadow host that an element of the user agent stands for.
pub fn name_of_associated_shadow_host_pseudo_element(element: NodeRef) -> Option<&'static str> {
    super::pseudo_element::name_of_associated_shadow_host_pseudo_element(element)
}

/// The element that the user agent made for `host` and that stands for the pseudo-element of the name.
pub fn element_of_pseudo_element(cx: impl OnMainThread, host: &NodeCell, name: &str) -> Option<NodeRef> {
    super::bindings::ensure_input_shadow_tree(cx, host);
    super::pseudo_element::referenced_element_by_name(node(cx, host), name)
}

/// The raw value of what an element has scrolled to.
pub fn element_scroll_offset(cx: impl OnMainThread, element: &NodeCell) -> (i32, i32) {
    let offset = cssom_view::element_scroll_offset(element_for_scrolling(node(cx, element)));
    (offset.x.raw_value(), offset.y.raw_value())
}

pub use crate::css::scroll_state::{LastScrollDirection, SavedSnappedAreas};

/// Which way an element scrolled last, or the viewport of a document.
pub fn last_scroll_direction(cx: impl OnMainThread, scroller: &NodeCell) -> LastScrollDirection {
    let node = node(cx, scroller);
    let element = node.is_element().then_some(node);
    LastScrollDirection(scroll_state::last_scroll_direction_of(node.document(), element))
}

pub fn restore_last_scroll_direction(cx: impl OnMainThread, scroller: &NodeCell, direction: LastScrollDirection) {
    let (mut main_thread, node) = main_thread_and_node(cx, scroller);
    let element = node.is_element().then_some(node);
    scroll_state::set_last_scroll_direction_of(&mut main_thread, node.document(), element, direction.0);
}

pub fn saved_snapped_areas(cx: impl OnMainThread, document: &NodeCell) -> Result<Vec<SavedSnappedAreas>, &'static str> {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    scroll_state::saved_snapped_areas(&mut main_thread, document)
}

pub fn restore_snapped_areas(cx: impl OnMainThread, document: &NodeCell, areas: SavedSnappedAreas) {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    scroll_state::restore_snapped_areas(&mut main_thread, document, areas);
}

pub fn restore_element_scroll_offset(cx: impl OnMainThread, element: &NodeCell, offset: (i32, i32)) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    let offset = css_pixel_point_of_raw_values(offset);
    if element.class_id() == NodeClassId::HTMLInputElement {
        crate::html::input_shadow_tree::create_shadow_tree_if_needed(&mut main_thread, element);
    }
    let element = element_for_scrolling(element);
    cssom_view::restore_element_scroll_offset(&mut main_thread, element, offset);
    keep_in_range_while_loading(element.document(), element, offset);
}

/// https://drafts.csswg.org/css-sizing-4/#last-remembered
/// The raw values of the last remembered inline and block size of an element.
pub type SavedRememberedSize = (Option<i32>, Option<i32>);

/// What the layout of a document keeps of its elements from one time to the next.
#[derive(Default)]
pub struct LayoutMemory {
    remembered_sizes: HashMap<StyleNodeID, SavedRememberedSize>,
    elements_relevant_to_the_user: HashSet<StyleNodeID>,
}

impl LayoutMemory {
    pub fn of_document(cx: impl OnMainThread, document: &NodeCell) -> Self {
        let (main_thread, document) = main_thread_and_node(cx, document);
        let Some(host) = cssom_view::host_of(&main_thread, document) else {
            return Self::default();
        };
        let raw = |size: Option<CssPixels>| size.map(|size| size.raw_value());
        host.ask(cssom_view::forced_read(), |state| {
            let arena = state.arena_mut();
            Self {
                remembered_sizes: arena
                    .last_remembered_sizes()
                    .map(|(element, size)| (element, (raw(size.inline_size), raw(size.block_size))))
                    .collect(),
                elements_relevant_to_the_user: arena.elements_relevant_to_the_user().collect(),
            }
        })
    }

    pub fn remembered_size(&self, element: NodeRef) -> Option<SavedRememberedSize> {
        self.remembered_sizes.get(&element.style_node_id()?).copied()
    }

    pub fn is_relevant_to_the_user(&self, element: NodeRef) -> bool {
        let style_node = element.style_node_id();
        style_node.is_some_and(|style_node| self.elements_relevant_to_the_user.contains(&style_node))
    }
}

/// Has an element that has a style show its contents where it has content-visibility: auto, before the first layout.
pub fn restore_relevance_to_the_user(cx: impl OnMainThread, element: &NodeCell) {
    let (main_thread, element) = main_thread_and_node(cx, element);
    if let (Some(host), Some(style_node)) = (cssom_view::host_of(&main_thread, element), element.style_node_id()) {
        layout_changes::set_elements_relevant_to_the_user(host, vec![(style_node, true)]);
    }
}

pub use super::element_visibility::{is_close_to_the_viewport, restore_proximity_to_the_viewport};

/// Gives an element that has a style the size back, before the first layout.
pub fn restore_remembered_size(cx: impl OnMainThread, element: &NodeCell, size: SavedRememberedSize) {
    let (main_thread, element) = main_thread_and_node(cx, element);
    if let (Some(host), Some(style_node)) = (cssom_view::host_of(&main_thread, element), element.style_node_id()) {
        let (inline_size, block_size) = (size.0.map(CssPixels::from_raw), size.1.map(CssPixels::from_raw));
        layout_changes::restore_last_remembered_size(host, style_node, inline_size, block_size);
    }
}

pub fn restore_document_encoding(cx: impl OnMainThread, document: &NodeCell, encoding: &Utf16String) {
    node(cx, document).document_core().set_encoding(encoding.clone());
}

/// The class state of an element of the class, which is a word of flags of its own for each class.
fn class_state_of(node: NodeRef, class: NodeClassId) -> Option<u8> {
    let core = node.element_core().filter(|_| node.class_id() == class)?;
    Some(core.class_state())
}

libsnapshot_rust::flags_at_rest! {
    fn what_is_under_way_by_class_state(node: NodeRef) {
        FormFlags: class_state_of(node, NodeClassId::HTMLFormElement),
        LabelFlags: class_state_of(node, NodeClassId::HTMLLabelElement),
    }
}

/// Names what is under way in a node, as the answers of its fields say.
fn what_is_under_way(node: NodeRef) -> Vec<&'static str> {
    let mut names = what_is_under_way_by_class_state(node);
    node.core().name_what_is_not_at_rest(&mut names);
    if let Some(core) = node.element_core() {
        core.name_what_is_not_at_rest(&mut names);
    }
    if node.is_document() {
        node.document_core().name_what_is_not_at_rest(&mut names);
    }
    if let Some(extras) = super::rare_extras::rare_extras(node) {
        extras.name_what_is_not_at_rest(&mut names);
    }
    if let Some(payload) = super::element_steps::payload_class(node.class_id()) {
        // SAFETY: The class is that of the element.
        unsafe { (payload.name_what_is_not_at_rest)(node, &mut names) };
    }
    names
}

/// The types whose state no record has as a whole, and what each of their fields says about it. Types that they have as
/// parts are not listed, as the answers lead to them.
pub fn types_in_parts() -> Vec<(&'static str, Answers)> {
    let mut types = vec![
        ("NodeCore", NodeCore::ANSWERS),
        ("ElementCore", ElementCore::ANSWERS),
        ("DocumentCore", DocumentCore::ANSWERS),
        ("RareExtras", RareExtras::ANSWERS),
        ("AnimationRecord", AnimationRecord::ANSWERS),
        ("NativeStyleSheet", NativeStyleSheet::ANSWERS),
    ];
    types.extend(super::element_steps::payload_classes().map(|payload| (payload.name, payload.answers)));
    types
}

/// Names the state of a node that a page snapshot has no place for.
pub fn what_a_snapshot_lacks(cx: impl OnMainThread, this: &NodeCell) -> Vec<Obstacle> {
    use NodeClassId as Class;
    let node = node(cx, this);
    let mut lacks: Vec<_> = what_is_under_way(node).into_iter().map(Obstacle::that_passes).collect();
    super::rare_extras::what_a_snapshot_lacks_of_extras(node, &mut lacks);
    let has_random_values = node.is_document()
        && node
            .document_core()
            .style_engine_host()
            .is_some_and(|host| host.random_base_values_may_exist());
    if has_random_values {
        lacks.push("a style with random() in it, which would get other values".into());
    }
    match node.class_id() {
        Class::HTMLDialogElement if crate::html::dialog::is_modal(node) => lacks.push("a dialog that is modal".into()),
        Class::HTMLOutputElement if crate::html::output::has_default_value_override(node) => {
            lacks.push("an output element whose value script set".into());
        }
        // NB: The loader runs no post-connection steps, which have an embed element show its resource, and no insertion
        //     steps of a marquee element. Once a file has such elements, it has to start again what they do.
        Class::HTMLObjectElement | Class::HTMLEmbedElement | Class::HTMLMarqueeElement => {
            lacks.push("an object, embed, frame or marquee element".into());
        }
        Class::SVGSVGElement if crate::svg::svg_svg_element::has_current_scale_or_translate(node) => {
            lacks.push("the current scale or translate of an svg element".into());
        }
        _ => {}
    }
    lacks
}

fn is_dialog(node: NodeRef) -> bool {
    node.class_id() == NodeClassId::HTMLDialogElement
}

/// The state of a dialog element, unless it is that of a new one.
pub fn saved_dialog(element: NodeRef) -> Option<SavedDialog> {
    let saved = is_dialog(element).then(|| crate::html::dialog::saved_dialog(element));
    saved.filter(|saved| *saved != SavedDialog::default())
}

/// The element has to be a dialog element.
pub fn restore_dialog(element: NodeRef, saved: SavedDialog) {
    crate::html::dialog::restore_dialog(element, saved);
}

/// The open dialogs list and the dialog pointerdown target of a document.
pub fn saved_open_dialogs(document: NodeRef) -> (Vec<NodeRef>, Option<NodeRef>) {
    crate::html::dialog::saved_open_dialogs(document)
}

pub fn restore_open_dialogs(
    cx: impl OnMainThread,
    document: &NodeCell,
    open_dialogs: &[NodeRef],
    pointerdown_target: Option<NodeRef>,
) {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    crate::html::dialog::restore_open_dialogs(&mut main_thread, document, open_dialogs, pointerdown_target);
}

pub fn is_template(node: NodeRef) -> bool {
    node.class_id() == NodeClassId::HTMLTemplateElement
}

/// The contents of a template element, and the document that owns them.
pub fn template_contents(cx: impl OnMainThread, template: &NodeCell) -> NodeRef {
    crate::html::template::template_contents(node(cx, template))
}

/// The state of the image of an img element: whether the page has had its load or error event. None for other elements.
pub fn saved_image(cx: impl OnMainThread, element: &NodeCell) -> Option<Result<bool, Obstacle>> {
    let element = node(cx, element);
    match element.class_id() {
        NodeClassId::HTMLImageElement => {
            let (is_done, busy) = crate::html::image::saved_image(element);
            Some(busy.map_or(Ok(is_done), Err))
        }
        _ => element_image_has_had_its_event(element).map(Ok),
    }
}

/// None for an element that is no image button or SVG image element, and for one without an image.
fn element_image_has_had_its_event(element: NodeRef) -> Option<bool> {
    match element.class_id() {
        NodeClassId::HTMLInputElement => image_button::has_had_its_event(element),
        NodeClassId::SVGImageElement => svg_image_element::has_had_its_event(element),
        _ => None,
    }
}

/// None for an element that is no image button or SVG image element.
fn ensure_element_image<'a>(main_thread: &mut MainThread<'_>, element: NodeRef) -> Option<&'a ElementImage> {
    match element.class_id() {
        NodeClassId::HTMLInputElement => Some(image_button::ensure_image(main_thread, element)),
        NodeClassId::SVGImageElement => Some(svg_image_element::ensure_image(main_thread, element)),
        _ => None,
    }
}

/// The image that an img element shows.
pub fn saved_image_request(cx: impl OnMainThread, element: &NodeCell) -> Option<SavedImageRequest> {
    let element = node(cx, element);
    (element.class_id() == NodeClassId::HTMLImageElement)
        .then(|| crate::html::image::saved_image_request(element))
        .flatten()
}

/// Whether an img element could load its image again, which it does not in a document that is not shown.
pub fn image_can_load_again(cx: impl OnMainThread, img: &NodeCell) -> bool {
    crate::html::image::can_load_again(node(cx, img))
}

/// False for an element that is no img element.
pub fn restore_image_request(cx: impl OnMainThread, element: &NodeCell, saved: SavedImageRequest) -> bool {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    let is_image = element.class_id() == NodeClassId::HTMLImageElement;
    if is_image {
        crate::html::image::restore_image_request(&mut main_thread, element, saved);
    }
    is_image
}

pub fn saved_image_element(cx: impl OnMainThread, element: &NodeCell) -> Option<SavedImageElement> {
    let element = node(cx, element);
    (element.class_id() == NodeClassId::HTMLImageElement)
        .then(|| crate::html::image::saved_image_element(element))
        .flatten()
}

/// False for an element that cannot have the state.
pub fn restore_image_element(cx: impl OnMainThread, element: &NodeCell, saved: SavedImageElement) -> bool {
    let element = node(cx, element);
    element.class_id() == NodeClassId::HTMLImageElement && crate::html::image::restore_image_element(element, saved)
}

/// Has an img element of a loaded page follow the source elements of its picture element, as its insertion steps would.
pub fn update_dimension_attribute_source(cx: impl OnMainThread, img: &NodeCell) {
    let (mut main_thread, img) = main_thread_and_node(cx, img);
    crate::html::html_image_element::update_dimension_attribute_source(&mut main_thread, img);
}

/// Whether the insertion of a source element into its picture element was a change for the images of that.
pub fn is_source_in_picture(cx: impl OnMainThread, element: &NodeCell) -> bool {
    let element = node(cx, element);
    element.class_id() == NodeClassId::HTMLSourceElement && element.core().is_source_in_picture()
}

/// False for an element that is no source element.
pub fn restore_source_in_picture(cx: impl OnMainThread, element: &NodeCell) -> bool {
    let element = node(cx, element);
    let is_source = element.class_id() == NodeClassId::HTMLSourceElement;
    if is_source {
        element.replace_is_source_in_picture(true);
    }
    is_source
}

/// The request for the image of an image button, or of an SVG image or feImage element.
pub fn image_request(cx: impl OnMainThread, element: &NodeCell) -> Option<SharedResourceRequestRef> {
    let element = node(cx, element);
    match element.class_id() {
        NodeClassId::HTMLInputElement => image_button::resource_request_of_image_button(element),
        NodeClassId::SVGImageElement => svg_image_element::resource_request(element),
        NodeClassId::SVGFEImageElement => svg_fe_image_element::resource_request(element),
        _ => None,
    }
}

/// Has an image button, or an SVG image or feImage element with its instances in use elements, show the image of `url`
/// again. False for others.
pub fn restore_image_of_url(cx: impl OnMainThread, element: &NodeCell, url: &Url) -> bool {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    let show_image = match element.class_id() {
        NodeClassId::HTMLInputElement => image_button::restore_image,
        NodeClassId::SVGImageElement => svg_image_element::show_image,
        NodeClassId::SVGFEImageElement => svg_fe_image_element::show_image,
        _ => return false,
    };
    show_image(&mut main_thread, element, url);
    for instance in use_element::instances(element) {
        show_image(&mut main_thread, instance, url);
    }
    true
}

/// Whether the image of an image button or an SVG image element failed to load.
pub fn image_failed(cx: impl OnMainThread, element: &NodeCell) -> bool {
    let element = node(cx, element);
    element_image_has_had_its_event(element) == Some(true)
        && shown_image_data(element).is_some_and(|(image_data, _)| image_data.is_none())
}

/// Has an image button or an SVG image element say that its image loaded, and not that it failed again. False for others.
pub fn expect_image_to_fail(cx: impl OnMainThread, element: &NodeCell) -> bool {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    let image = ensure_element_image(&mut main_thread, element);
    if let Some(image) = image {
        image.expect_to_fail();
        if element.class_id() == NodeClassId::HTMLInputElement {
            input_shadow_tree::update_image_button_alt_text_shadow_tree(&mut main_thread, element);
        }
    }
    image.is_some()
}

/// Whether `url` is a blob URL that is no longer in the blob URL store, so that nothing can load what it was of again.
pub fn is_revoked_blob_url(url: &Utf16String) -> bool {
    unsafe extern "C" {
        /// `url` is the raw word of a string, which is borrowed for the call.
        fn web_page_snapshot_is_revoked_blob_url(url: usize) -> bool;
    }
    // SAFETY: The string outlives the call.
    unsafe { web_page_snapshot_is_revoked_blob_url(url.raw_identity()) }
}

pub fn restore_image(cx: impl OnMainThread, element: &NodeCell, has_had_its_event: bool) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    if element.class_id() == NodeClassId::HTMLImageElement {
        crate::html::image::restore_image(element, has_had_its_event);
    } else if has_had_its_event && let Some(image) = ensure_element_image(&mut main_thread, element) {
        image.load_again_in_silence();
    }
}

/// The [[CryptographicNonce]] of an element if its attribute does not say it.
pub fn nonce_to_save(cx: impl OnMainThread, element: &NodeCell) -> Option<Utf16String> {
    let (_, element) = main_thread_and_node(cx, element);
    let nonce = crate::html::html_or_svg_element::nonce(element);
    let core = element.element_core()?;
    let is_in_attribute = core.attributes().iter().any(|attribute| {
        attribute.name().parts().local_name().raw_identity() == ak::fly_string_raw!("nonce")
            && attribute.value().to_utf16_string() == nonce
    });
    (!nonce.is_empty() && !is_in_attribute).then_some(nonce)
}

pub fn restore_nonce(cx: impl OnMainThread, element: &NodeCell, nonce: Utf16String) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    crate::html::html_or_svg_element::set_nonce(&mut main_thread, element, nonce);
}

pub fn custom_validity_message(cx: impl OnMainThread, element: &NodeCell) -> Option<Utf16String> {
    crate::html::constraint_validation::custom_validity_error_message(node(cx, element))
}

pub fn restore_custom_validity_message(cx: impl OnMainThread, element: &NodeCell, message: &Utf16String) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    crate::html::constraint_validation::set_custom_validity(&mut main_thread, element, &message.to_utf16());
}

/// The form owner of an element that the algorithm would not find again.
pub fn form_owner_to_save(cx: impl OnMainThread, element: &NodeCell) -> Option<Option<NodeRef>> {
    crate::html::form_owner::form_owner_to_save(node(cx, element))
}

pub fn restore_form_owner(cx: impl OnMainThread, element: &NodeCell, owner: Option<NodeRef>) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    crate::html::form_owner::restore_form_owner(&mut main_thread, element, owner);
}

/// The cell of the ElementInternals of an element.
pub fn attached_internals(cx: impl OnMainThread, element: &NodeCell) -> Option<NonNull<core::ffi::c_void>> {
    super::rare_extras::rare_extras(node(cx, element))?
        .rarer()?
        .attached_internals
        .get()
}

pub fn restore_attached_internals(cx: impl OnMainThread, element: &NodeCell, internals: NonNull<core::ffi::c_void>) {
    let (mut main_thread, element) = main_thread_and_node(cx, element);
    super::rare_extras::ensure_rare_extras(&mut main_thread, element)
        .ensure_rarer()
        .attached_internals
        .set(internals);
}

/// The document that has the contents of the templates of `document`.
pub fn document_of_template_contents(cx: impl OnMainThread, document: &NodeCell) -> NodeRef {
    let (mut main_thread, document) = main_thread_and_node(cx, document);
    super::hooks::appropriate_template_contents_owner_document(&mut main_thread, document)
}

/// Whether `document` is an HTML document that nothing shows, as DOMImplementation makes them.
pub fn is_html_document_without_window(cx: impl OnMainThread, document: &NodeCell) -> bool {
    let document = node(cx, document);
    let core = document.document_core();
    !core.has_browsing_context() && core.flags() & super::node_core::DOCUMENT_IS_HTML_DOCUMENT != 0
}

pub fn restore_document_url(cx: impl OnMainThread, document: &NodeCell, url: liburl_rust::Url) {
    node(cx, document).document_core().url.set(std::rc::Rc::new(url));
}

pub fn is_svg_animation_element(element: NodeRef) -> bool {
    element.class_id().is_a(NodeClassId::SVGAnimationElement)
}

/// The shadow root of an element, unless the user agent made it for itself.
pub fn shadow_root_of_page(node: NodeRef) -> Option<NodeRef> {
    node.shadow_root().filter(|root| !is_user_agent_shadow_root(*root))
}

pub fn has_style_attribute_without_effect(cx: impl OnMainThread, element: &NodeCell) -> bool {
    let (main_thread, node) = main_thread_and_node(cx, element);
    super::element::has_style_attribute_without_effect(&main_thread, node)
}

pub fn style_attribute_awaits_policy_check(cx: impl OnMainThread, element: &NodeCell) -> bool {
    super::element::style_attribute_awaits_policy_check(node(cx, element))
}

pub fn have_style_attribute_await_policy_check(cx: impl OnMainThread, element: &NodeCell) {
    set_style_attribute_awaits_policy_check(node(cx, element), true);
}

pub fn drop_declarations_of_style_attribute(cx: impl OnMainThread, element: &NodeCell) {
    let element = node(cx, element);
    super::element::drop_declarations_of_style_attribute(&mut super::bindings::main_thread(cx), element);
}

/// The document that an iframe element of this process shows.
pub fn content_document_of_frame(cx: impl OnMainThread, element: &NodeCell) -> Option<NodeRef> {
    let element = node(cx, element);
    if element.class_id() != NodeClassId::HTMLIFrameElement {
        return None;
    }
    crate::html::navigable_container::content_navigable(element)?
        .as_local()?
        .active_document()
}

/// The element whose frame shows the document.
pub fn container_of_document(cx: impl OnMainThread, document: &NodeCell) -> Option<NodeRef> {
    crate::html::navigable_container::container_of_node_navigable(node(cx, document))
}

pub fn attributes_of_frame(cx: impl OnMainThread, frame: &NodeCell) -> Vec<SavedAttribute> {
    let (mut main_thread, frame) = main_thread_and_node(cx, frame);
    synchronize_attribute(&mut main_thread, frame, || true);
    attributes_of(frame.element_core().expect("a frame is of an element"))
}

pub use crate::html::session_history_entry::SavedHistoryEntry;

/// The session history entry of a frame of this process, or what of it a file has no place for.
pub fn history_entry_of_frame(
    cx: impl OnMainThread,
    element: &NodeCell,
) -> Option<Result<SavedHistoryEntry, &'static str>> {
    let navigable = crate::html::navigable_container::content_navigable(node(cx, element))?;
    Some(navigable.as_local()?.active_session_history_entry()?.to_saved())
}

/// Makes an iframe element with a window, and returns both. A frame that is gone only has a document with a window. The
/// attributes restrict the document from the start, here and in the browser process. `change_first_document` can restrict
/// it otherwise before anybody hears of it.
pub fn make_frame(
    cx: impl OnMainThread,
    parent: &NodeCell,
    attributes: Vec<SavedAttribute>,
    frame: FrameOfSavedPage,
    determined_origin: Option<&Origin>,
    change_first_document: impl FnOnce(NodeRef),
) -> (NodeRef, NodeRef) {
    let (mut main_thread, parent) = main_thread_and_node(cx, parent);
    let main_thread = &mut main_thread;
    let local_name = Utf16FlyString::from_utf8("iframe");
    let element = with_qualified_name(
        main_thread,
        &local_name,
        None,
        Some(&namespace::HTML),
        |main_thread, name| {
            let registry = ElementRegistry::of_document(parent);
            create_an_uncustomized_element(
                main_thread,
                parent,
                NodeClassId::HTMLIFrameElement.into(),
                name,
                registry,
            )
        },
    );
    set_attributes(main_thread, element, attributes);
    let document = crate::html::navigable_container::make_window_of_loaded_frame(
        main_thread,
        element,
        frame,
        determined_origin,
        change_first_document,
    );
    (element, document)
}

pub fn remove_all_children(cx: impl OnMainThread, parent: &NodeCell) {
    let (mut main_thread, parent) = main_thread_and_node(cx, parent);
    while let Some(child) = parent.first_child() {
        super::remove::remove(&mut main_thread, child, true);
    }
}

/// A declaration that is set by itself, as script did in place of a longhand which a shorthand with variables had set
/// before.
pub struct SavedOverride {
    pub property: Utf16String,
    pub value: Utf16String,
    pub is_important: bool,
}

/// The declarations of an inline style: a text to parse, and those to set after it, one by one.
pub struct SavedInlineStyle {
    pub text: Utf16String,
    pub overrides: Vec<SavedOverride>,
}

impl SavedInlineStyle {
    /// The text makes longhands in the order that their shorthands have. Those that script set in another order come
    /// back in theirs only `one_by_one`.
    fn of(block: &NativeDeclarationBlock, one_by_one: bool) -> Self {
        let data = block.data();
        let declarations: Vec<_> = data.properties().iter().collect();
        let rest = NativeDeclarationBlock::new(block.data());
        let mut overrides = Vec::new();
        for (index, declaration) in declarations.iter().enumerate() {
            let is_overridden_part_of = |later: &DeclarationRef<'_>| {
                written_shorthand_of(later.value).is_some_and(|(shorthand, _)| {
                    expanded_longhands_for_shorthand(shorthand).contains(&declaration.property_id)
                })
            };
            if written_shorthand_of(declaration.value).is_some()
                || !one_by_one && !declarations[index..].iter().any(is_overridden_part_of)
            {
                continue;
            }
            let property = Utf16String::from_utf8(property_name(declaration.property_id));
            rest.cssom_remove(declaration.property_id, &property);
            let mut value = TextSink::new();
            while_serializing_without_loss(|| {
                serialize_style_value(&mut value, declaration.value, SerializationMode::Normal);
            });
            overrides.push(SavedOverride {
                property,
                value: value.into_utf16_string(),
                is_important: declaration.important,
            });
        }
        Self {
            text: while_serializing_without_loss(|| rest.cssom_serialized()),
            overrides,
        }
    }

    /// Gives a block the declarations. Returns false if this build does not know one of them.
    #[must_use]
    pub fn put_into(&self, block: &NativeDeclarationBlock, in_quirks_mode: bool) -> bool {
        block.cssom_set_text(&self.text, CssomDeclarationContext::Style, in_quirks_mode);
        self.overrides.iter().all(|declaration| {
            let property = property_from_name(&declaration.property);
            let value = property.and_then(|(name, id)| {
                let value = parse_declaration_value(id, &name, &declaration.value, in_quirks_mode)?;
                Some((name, id, value))
            });
            value.is_some_and(|(name, id, value)| block.cssom_set(id, &name, value, declaration.is_important))
        })
    }
}

pub fn is_in_quirks_mode(cx: impl OnMainThread, element: &NodeCell) -> bool {
    node(cx, element).document().document_core().in_quirks_mode()
}

/// Whether two blocks whose texts are the same have the same values too. The text of a relative color, for one, can leave
/// out what the hue of its origin color was.
fn declare_equal_values(first: &NativeDeclarationBlock, second: &NativeDeclarationBlock) -> bool {
    let (first, second) = (first.data(), second.data());
    let (first, second) = (first.properties(), second.properties());
    let is_told_by_its_text = |value: &StyleValueData| {
        matches!(
            value,
            StyleValueData::Unresolved(_) | StyleValueData::PendingSubstitution { .. }
        )
    };
    first.iter().count() == second.iter().count()
        && first.iter().zip(second.iter()).all(|(first, second)| {
            first.property_id == second.property_id
                && first.important == second.important
                && (is_told_by_its_text(first.value) && is_told_by_its_text(second.value)
                    || optional_style_values_equal(Some(first.value), Some(second.value)))
        })
}

/// The inline style of an element, if its style attribute does not say all of it: the attribute has what script set
/// with rounded numbers, and without what a shorthand with variables has left where script overrode a part of it. Fails
/// if what would be saved does not make the same block again.
pub fn inline_style_beyond_attribute(
    cx: impl OnMainThread,
    element: &NodeCell,
) -> Result<Option<SavedInlineStyle>, &'static str> {
    let (mut main_thread, node) = main_thread_and_node(cx, element);
    synchronize_attribute(&mut main_thread, node, || true);
    let Some(block) = inline_style_declarations(&main_thread, node) else {
        return Ok(None);
    };
    let in_quirks_mode = node.document().document_core().in_quirks_mode();
    let copy = NativeDeclarationBlock::new(SharedDeclarationBlock::default());
    let attribute = attribute_in_no_namespace(as_element(&main_thread, node), ak::fly_string_raw!("style"))
        .map(StringField::to_utf16_string)
        .unwrap_or_default();
    copy.cssom_set_text(&attribute, CssomDeclarationContext::Style, in_quirks_mode);
    if copy.data().declares_the_same_as(&block) {
        return Ok(None);
    }
    let block = NativeDeclarationBlock::new(block);
    let texts_of = |block: &NativeDeclarationBlock| {
        let text = block.cssom_serialized();
        (while_serializing_without_loss(|| block.cssom_serialized()), text)
    };
    let texts = texts_of(&block);
    if texts_of(&copy) == texts && declare_equal_values(&copy, &block) {
        return Ok(None);
    }
    let makes_the_same = |saved: &SavedInlineStyle| {
        saved.put_into(&copy, in_quirks_mode) && texts_of(&copy) == texts && declare_equal_values(&copy, &block)
    };
    [false, true]
        .into_iter()
        .map(|one_by_one| SavedInlineStyle::of(&block, one_by_one))
        .find(makes_the_same)
        .map(Some)
        .ok_or("an inline style that its text does not make again")
}
