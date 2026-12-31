/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Writes a page to a file, object by object, and loads it in another process.
//!
//! libjs_rust::api::snapshot walks the realm and has the format. This module tells it about the cells of LibWeb:
//!
//! - `nodes` has the DOM: a node is met with its whole tree, and all nodes are made before any of them has its state.
//! - `parts` has the state of nodes that is not in their attributes and children.
//! - `wrappers` has the objects that script holds, and the ones that are only a way to something else, like
//!   `navigator` or `element.classList`, which are found again by that way.
//! - `groups` lists what there is, by groups with a file each: kinds of cells, parts of nodes and of the window, and
//!   what is made again. `interfaces` has what such kinds share.
//! - `window` has what a window keeps for its script, such as timers.
//! - `leftovers` looks at everything that is alive once the walk is done, and refuses what nobody decided about.
//! - `page_file` has the way of a page to its file and back.

mod animations;
mod browser;
pub(crate) mod canvas;
mod cells;
mod channels;
pub(crate) mod databases;
mod elements;
mod events;
mod extensions;
pub(crate) mod fetch;
pub(crate) mod fields;
mod forms;
mod groups;
mod images;
mod interaction;
pub(crate) mod interfaces;
mod leftovers;
mod locks;
mod media;
pub(crate) mod messages;
mod navigations;
pub(crate) mod nodes;
mod observers;
mod page_file;
pub(crate) mod parts;
mod performance;
mod restrictions;
pub(crate) mod service_workers;
mod small_objects;
mod styles;
mod views;
pub(crate) mod web_assembly;
mod web_fonts;
mod window;
pub(crate) mod workers;
mod wrappers;

use core::cell::{OnceCell, RefCell};
use core::ffi::c_void;
use core::ptr::NonNull;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use libjs_rust::api::snapshot::{
    self, Context, Embedder, EmbedderDecision, GcCell, HiddenObject, Kept, KindsInHostDefined,
    empty_registers_that_a_paused_function_never_reads_again, kind_by_hand,
};
pub(crate) use libjs_rust::api::snapshot::{
    Field, JsLoader, JsWriter, Kind, KindByHand, Loader, Obstacle, Refusal, Snapshot, SnapshotField, StandsFor,
    WeakToWhatOthersReferTo, Wire, Writer,
};
use libjs_rust::api::{CellHeader, DeferGc, Deferred, Gc, GcWeak, Object, Realm, Vm, wrappable_of};
use libsnapshot_rust::container;
use liburl_rust::url::ExcludeFragment;
use libweb_rust::dom::bindings::{self as dom_bindings, EventTargetCell};
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, FrameOfSavedPage, SavedHistoryEntry};
use libwebcommon_rust::html::cross_process_id::CrossProcessId;

use crate::bindings::cpp_cell::{LentCppCell, cpp_class};
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::interface::with_temporary_execution_context;
use crate::bindings::realm_data::wrapper_world_of;
use crate::bindings::world::on_main_thread;
use crate::bindings::world_realms::{forget_realm_of_world, realm_of_world_for_window, realms_in_worlds_of_type};
use crate::bindings::wrapper::preserve_wrapper_and_allow_cached_additions;
use crate::bindings::wrapper_world::{
    WrapperWorld, WrapperWorldType, forget_world_with_name, name_of_world, world_with_name,
};
use crate::dom::document::CppDocument;
use crate::html::environments::agent_data;
use crate::html::message_port::HandedOverPort;
use libweb_rust::animation_snapshot::{
    SavedCssAnimations, finish_restoring_css_animations, restore_css_animations, sample_scroll_driven_animations,
};
use libweb_rust::dom::node::NodeCell;
use libweb_rust::dom::node_ref::NodeRef;

use cells::KnownCells;
use navigations::Navigations;

/// What a file that defines a kind needs: `use crate::snapshot::prelude::*;`.
#[allow(unused_imports, reason = "each kind needs some of it")]
pub(crate) mod prelude {
    pub(crate) use libjs_rust::api::{CellHeader, Gc};
    pub(crate) use libsnapshot_rust::{SavedBytes, in_part, lost, made_again, refused};

    pub(crate) use super::fields::{
        CopyOfField, FiniteNumber, NumberButNan, NumberedRealm, ObjectOfWindow, SavedDialogRef, SavedDocumentRef,
        SavedElementRef, SavedEventTargetRef, SavedFormRef, SavedHTMLElementRef, SavedMediaElementRef, SavedNodeRef,
        SavedSourceElementRef, SavedTemplateRef, SavedTrackElementRef, SavedUrl, name_in, named_values,
        object_of_one_of, refused_field, value_in,
    };
    pub(crate) use super::interfaces::{
        SavedInterface, for_each_embedder_cell, for_each_object, is_same_object, refer_to_wrappers, saved_by_its_fields,
    };
    pub(crate) use super::{
        Field, JsLoader, JsWriter, KindByHand, Loader, Obstacle, Refusal, Snapshot, SnapshotField, Stage, StandsFor,
        WeakToWhatOthersReferTo, Wire, Writer, after_insertion, document_of_page, note_loss, once_loaded, page_loader,
        page_writer,
    };
}

/// A window of the page, its own or that of a frame, in one of the worlds that have a realm for it.
struct PageWindow {
    realm: Gc<Realm>,
    /// The realm that the window's realm is compared with: the one of the same window in a world of its own.
    new_realm: Gc<Realm>,
    /// The name of the world, unless it is the main one.
    other_world: Option<ak::Utf16String>,
    /// None for the realm of a worker, which is a file of its own.
    document: Option<CppDocument>,
    /// Whether loading asks the browser process what the frame was allowed to do.
    is_restricted_by_the_browser_process: bool,
}

/// What this module keeps while a page is written.
pub(crate) struct PageWriter<'a> {
    windows: Deferred<'a, Vec<PageWindow>>,
    /// Those of objects that a window has one of, which the record of the window has.
    event_targets_of_windows: HashSet<*const EventTargetCell>,
    /// The live cells that all windows of the page look for, once one of them did.
    known_cells: OnceCell<Rc<KnownCells<'a>>>,
    pub(crate) fetch: fetch::FetchWriter<'a>,
    images: images::ImageWriter,
    /// Those of each document, once an element of it was written.
    layout_memories: HashMap<*const NodeCell, dom_snapshot::LayoutMemory>,
    web_assembly: web_assembly::WriterState<'a>,
    navigations: Navigations,
    frames_of_other_processes: wrappers::FramesOfOtherProcesses<'a>,
}

impl<'a> PageWriter<'a> {
    fn new(defer_gc: &'a DeferGc<'a>, window: PageWindow, navigations: Navigations) -> Self {
        Self {
            windows: defer_gc.cover(vec![window]),
            event_targets_of_windows: HashSet::new(),
            known_cells: OnceCell::new(),
            fetch: fetch::FetchWriter::new(defer_gc),
            images: images::ImageWriter::default(),
            layout_memories: HashMap::new(),
            web_assembly: web_assembly::WriterState::new(defer_gc),
            navigations,
            frames_of_other_processes: wrappers::FramesOfOtherProcesses::new(defer_gc),
        }
    }

    fn window_with_realm(&self, realm: Gc<Realm>) -> Option<&PageWindow> {
        self.windows.iter().find(|window| window.realm == realm)
    }
}

impl Context for PageWriter<'static> {
    type During<'a> = PageWriter<'a>;
}

thread_local! {
    /// What the page that was written last loses, which the user has to accept.
    static LOSSES: RefCell<std::collections::BTreeMap<&'static str, u32>> = RefCell::default();
}

/// Notes that the page comes back without something, instead of refusing it.
pub(crate) fn note_loss(what: &'static str) {
    LOSSES.with_borrow_mut(|losses| *losses.entry(what).or_default() += 1);
}

/// A window that a page is loaded into, in one of the worlds that have a realm for it.
struct LoadedWindow {
    realm: Gc<Realm>,
    is_of_other_world: bool,
    /// None for the realm of a worker.
    document: Option<CppDocument>,
    /// The iframe element that the window is in, for the window of a frame.
    frame: Option<NodeRef>,
}

/// What this module keeps while a page is loaded.
pub(crate) struct PageLoader<'a> {
    defer_gc: &'a DeferGc<'a>,
    windows: Vec<LoadedWindow>,
    nodes: nodes::NodeLoader,
    /// The event targets that objects own, by the objects.
    event_targets: HashMap<Gc<CellHeader>, CppEventTarget>,
    /// What can only be done once the nodes are in the document, by stage, in the order in which the records asked for it.
    steps_of_stages: [Vec<StepsOfStage>; Stage::COUNT],
    /// None before the first one.
    stage: Option<Stage>,
    /// The navigations of the frames whose documents another process had. The browser process has to know of them before
    /// it hears that the page is back, and before the entries that the other frames have in the session history.
    frames_that_load_again: Vec<StepsOnceLoaded>,
    /// What the browser process has to know of the page before it hears that the page is back.
    before_page_is_back: Vec<StepsOnceLoaded>,
    /// What starts something, which nothing does while a page is loaded.
    once_loaded: Vec<StepsOnceLoaded>,
    pub(crate) fetch: fetch::FetchLoader<'a>,
    web_assembly: web_assembly::LoaderState,
}

impl PageLoader<'_> {
    fn window_with_realm(&self, realm: Gc<Realm>) -> Option<&LoadedWindow> {
        self.windows.iter().find(|window| window.realm == realm)
    }
}

impl Context for PageLoader<'static> {
    type During<'a> = PageLoader<'a>;
}

type StepsOnceLoaded = Box<dyn FnOnce(&Vm, &DeferGc<'_>)>;
type StepsWithLoader = Box<dyn FnOnce(&mut Loader<'_>) -> Result<(), Refusal>>;

struct StepsOfStage {
    realm: Gc<Realm>,
    /// The element that the steps are for, if the stage goes through one document after the other.
    element: Option<NodeRef>,
    steps: StepsWithLoader,
}

thread_local! {
    static DOCUMENT_TO_LOAD_INTO: RefCell<Option<CppDocument>> = const { RefCell::new(None) };
}

thread_local! {
    static IS_MAKING_REALM_TO_COMPARE_WITH: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Whether the realm that is being made has to have all that the realm of a page has, although it is of another world.
pub(crate) fn is_making_realm_to_compare_with() -> bool {
    IS_MAKING_REALM_TO_COMPARE_WITH.get()
}

fn while_making_realm_to_compare_with<R>(make: impl FnOnce() -> R) -> R {
    IS_MAKING_REALM_TO_COMPARE_WITH.set(true);
    let realm = make();
    IS_MAKING_REALM_TO_COMPARE_WITH.set(false);
    realm
}

pub(crate) fn page_writer<'a, 'during>(writer: &'a mut Writer<'during>) -> &'a mut PageWriter<'during> {
    writer
        .js_mut()
        .embedder_state
        .get_mut::<PageWriter<'static>>()
        .expect("a page is being written")
}

pub(crate) fn page_loader<'a, 'during>(loader: &'a mut Loader<'during>) -> &'a mut PageLoader<'during> {
    loader
        .js_mut()
        .embedder_state
        .get_mut::<PageLoader<'static>>()
        .expect("a page is being loaded")
}

/// When something of a page is put back once its nodes are in the document. Each stage may rely on the ones before it, and
/// its steps may ask for more steps of the same stage or a later one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
    /// The state of elements, and ranges, which insertions no longer move.
    Elements,
    StyleSheets,
    /// Focus, selection and scroll positions.
    Interaction,
    /// Listeners and handlers, so that nothing before this is heard.
    Listeners,
    /// Observers and what the event loop comes back to by itself.
    Observers,
    /// The images that elements ask for by a URL. One that is in the file is there for the first layout, and one that is
    /// not begins to load again.
    Images,
    /// The sizes that the first layout takes from elements whose contents it leaves out. Layout knows an element by what it
    /// gets with its first style, which is there by then. See before_first_layout_of_document_with().
    RememberedSizes,
    /// Which elements have contents that the first layout does not leave out, though nothing shows them. As above.
    RelevanceToTheUser,
    /// The style of the elements made the animations by now, and the first layout their boxes.
    CssAnimations,
}

impl Stage {
    const COUNT: usize = Self::CssAnimations as usize + 1;
}

/// Runs `steps` in the stage, once the nodes of the page are in its document.
pub(crate) fn after_insertion(
    loader: &mut Loader<'_>,
    stage: Stage,
    steps: impl FnOnce(&mut Loader<'_>) -> Result<(), Refusal> + 'static,
) {
    assert!(!matches!(stage, Stage::RememberedSizes | Stage::RelevanceToTheUser));
    add_steps_of_stage(loader, stage, None, Box::new(steps));
}

/// Runs `steps`, which are for `element`, in the stage before the document of the element is laid out for the first time.
/// All documents around it have a layout by then, from which it has its size.
fn before_first_layout_of_document_with(
    loader: &mut Loader<'_>,
    element: NodeRef,
    stage: Stage,
    steps: impl FnOnce(&mut Loader<'_>) -> Result<(), Refusal> + 'static,
) {
    assert!(matches!(stage, Stage::RememberedSizes | Stage::RelevanceToTheUser));
    add_steps_of_stage(loader, stage, Some(element), Box::new(steps));
}

fn add_steps_of_stage(loader: &mut Loader<'_>, stage: Stage, element: Option<NodeRef>, steps: StepsWithLoader) {
    let realm = loader.realm();
    let loader = page_loader(loader);
    assert!(loader.stage.is_none_or(|current| stage >= current), "the stage is over");
    loader.steps_of_stages[stage as usize].push(StepsOfStage { realm, element, steps });
}

fn run_stage(loader: &mut Loader<'_>, stage: Stage) -> Result<(), Refusal> {
    page_loader(loader).stage = Some(stage);
    loop {
        let steps = core::mem::take(&mut page_loader(loader).steps_of_stages[stage as usize]);
        if steps.is_empty() {
            return Ok(());
        }
        run_steps_of_stage(loader, steps)?;
    }
}

fn run_steps_of_stage(loader: &mut Loader<'_>, steps: Vec<StepsOfStage>) -> Result<(), Refusal> {
    for StepsOfStage { realm, steps, .. } in steps {
        loader.set_realm(realm);
        steps(loader)?;
    }
    Ok(())
}

/// Runs `steps` once the page is loaded, but before the browser process hears of it, which only believes some things of a
/// page that it waits for. The page may still be refused afterwards.
pub(crate) fn before_page_is_back(loader: &mut Loader<'_>, steps: impl FnOnce(&Vm, &DeferGc<'_>) + 'static) {
    page_loader(loader).before_page_is_back.push(Box::new(steps));
}

/// Runs `steps` once the page is loaded, when tasks can be queued and things fetched again. They must not run script.
pub(crate) fn once_loaded(loader: &mut Loader<'_>, steps: impl FnOnce(&Vm, &DeferGc<'_>) + 'static) {
    page_loader(loader).once_loaded.push(Box::new(steps));
}

/// Sorts what a loaded page has registered as it was registered in the saved one. What was not is last.
pub(crate) fn sort_as<T: GcCell>(registered: &mut [GcWeak<T>], as_saved: &[GcWeak<T>]) {
    let address_of = |cell: &GcWeak<T>| cell.get().map(|cell| cell.as_non_null());
    let places: HashMap<_, _> = as_saved.iter().map(address_of).zip(0..).collect();
    registered.sort_by_key(|cell| places.get(&address_of(cell)).copied().unwrap_or(usize::MAX));
}

/// The document of the window that the record which is being read is of.
pub(crate) fn document_of_page(loader: &mut Loader<'_>) -> CppDocument {
    let realm = loader.realm();
    let window = page_loader(loader).window_with_realm(realm);
    let window = window.expect("every realm of a page has a window");
    window
        .document
        .clone()
        .expect("only a window has what asks for its document")
}

/// The iframe element that has the window with the number of a realm.
fn frame_with_realm(loader: &mut Loader<'_>, realm: u32) -> Option<NodeRef> {
    page_loader(loader).windows.get(realm as usize)?.frame
}

/// The realm that `realm` is compared with.
fn new_realm_for(writer: &mut Writer<'_>, realm: Gc<Realm>) -> Gc<Realm> {
    let window = page_writer(writer).window_with_realm(realm);
    window.expect("the realm was added to the file").new_realm
}

/// The document of the window with the realm.
fn document_for(writer: &mut Writer<'_>, realm: Gc<Realm>) -> Option<CppDocument> {
    let window = page_writer(writer).window_with_realm(realm);
    window?.document.clone()
}

/// The document that a node is.
fn as_document(node: NodeRef) -> CppDocument {
    assert!(node.is_document());
    // SAFETY: The node is a live document.
    unsafe { CppDocument::from_raw(cell_of(node.cell()).as_ptr().cast()) }
}

/// Whether the realm is one that a window has in a world other than the main one.
pub(crate) fn is_of_other_world(realm: Gc<Realm>) -> bool {
    !wrapper_world_of(Vm::of_this_thread(), realm).is_main_world()
}

fn realm_of_document(document: NodeRef) -> Gc<Realm> {
    as_document(document).relevant_settings_object().realm()
}

fn realm_of_cell(cell: Gc<CellHeader>) -> Option<Gc<Realm>> {
    if let Some(node) = nodes::as_node(cell) {
        return Some(realm_of_document(if node.is_document() {
            node
        } else {
            node.document()
        }));
    }
    if is_cpp_cell(cell) {
        return matches!(name_of_cell(cell), "ClassicScript" | "ModuleScript")
            .then(|| crate::html::scripts::realm_of_script(cell.as_non_null().cast()));
    }
    if let Some(object) = cell.downcast::<Object>() {
        return wrappers::realm_of_window_proxy(object)
            .or_else(|| wrappers::realm_around_frame_that_loads_again(object));
    }
    images::realm_of(cell).or_else(|| interfaces::realm_of(cell))
}

/// Finds out about another window that the walk got to.
fn add_realm(writer: &mut Writer<'_>, realm: Gc<Realm>) -> Option<Gc<Realm>> {
    let Some(window) = window_from_global_object(realm.global_object()) else {
        writer.refuse("a realm without a window");
        return None;
    };
    let document = window.associated_document();
    if is_of_other_world(realm) {
        return add_realm_of_other_world(writer, realm, window.realm(), document);
    }
    let mut is_restricted_by_the_browser_process = false;
    if let Some(frame) = dom_snapshot::container_of_document(on_main_thread(writer.vm()), document.cell()) {
        // NB: The window that a frame is in is made before that of the frame.
        writer.number_of_realm(realm_of_document(frame.document()))?;
        if let Some(window) = page_writer(writer).window_with_realm(realm) {
            return Some(window.new_realm);
        }
        match has_to_be_restricted_by_the_browser_process(writer, &document, frame) {
            Ok(has_to_be) => is_restricted_by_the_browser_process = has_to_be,
            Err(why) => {
                writer.refuse(why);
                return None;
            }
        }
    } else if document.browsing_context().is_some() {
        writer.refuse("a window that no frame of the page has, and that is not closed");
        return None;
    } else if let Some(document_of_page) = page_writer(writer).windows[0].document.clone() {
        if !document.origin().is_same_origin(&document_of_page.origin()) {
            writer.refuse("a window of another origin whose frame is gone");
            return None;
        }
        if let Some(name) = what_a_new_frame_has_otherwise(writer, &document, None, &document_of_page) {
            // NB: The browser process has nothing of a frame that is gone.
            writer.refuse(would_not_be_given_back(&name));
            return None;
        }
    }
    let new_realm = make_realm_to_compare_with(writer.vm(), realm, None);
    page_writer(writer).windows.push(PageWindow {
        realm,
        new_realm,
        other_world: None,
        document: Some(document),
        is_restricted_by_the_browser_process,
    });
    Some(new_realm)
}

/// As above, for the realm that a window has in a world other than the main one.
fn add_realm_of_other_world(
    writer: &mut Writer<'_>,
    realm: Gc<Realm>,
    principal_realm: Gc<Realm>,
    document: CppDocument,
) -> Option<Gc<Realm>> {
    let vm = writer.vm();
    let world = wrapper_world_of(vm, realm);
    let name = name_of_world(vm, world).filter(|_| world.r#type() == WrapperWorldType::Test);
    let Some(name) = name else {
        writer.refuse(window::SCRIPT_OF_AN_EXTENSION);
        return None;
    };
    // NB: The realm of the window in the main world is made before those in others.
    writer.number_of_realm(principal_realm)?;
    if let Some(window) = page_writer(writer).window_with_realm(realm) {
        return Some(window.new_realm);
    }
    // NB: The realm of a window whose frame is gone has another global this value if it is made after that.
    if document.browsing_context().is_none() {
        writer.refuse("a world other than the main one in a window whose frame is gone");
        return None;
    }
    let new_realm = make_realm_to_compare_with(vm, realm, Some(&name));
    page_writer(writer).windows.push(PageWindow {
        realm,
        new_realm,
        other_world: Some(name),
        document: Some(document),
        is_restricted_by_the_browser_process: false,
    });
    Some(new_realm)
}

/// Whether loading has to ask the browser process what the frame is allowed to do, as its attributes do not say all of it.
/// An error is why not even that gives the frame back as it was.
fn has_to_be_restricted_by_the_browser_process(
    writer: &mut Writer<'_>,
    document: &CppDocument,
    frame: NodeRef,
) -> Result<bool, String> {
    let document_around_it = as_document(frame.document());
    let has_another_origin = !document.origin().is_same_origin(&document_around_it.origin())
        && !is_first_document_of_sandboxed_frame(writer.vm(), document);
    if has_another_origin && !share_the_agent_of_their_site(document, &document_around_it) {
        return Err("a frame of another origin that does not share the agent of its site".to_string());
    }
    let difference = what_a_new_frame_has_otherwise(writer, document, Some(frame), &document_around_it);
    let page = page_writer(writer);
    let frame_takes_after_one_that_is_restricted = page.windows.iter().any(|window| {
        window.is_restricted_by_the_browser_process
            && window
                .document
                .as_ref()
                .is_some_and(|document| core::ptr::eq(document.cell(), document_around_it.cell()))
    });
    if difference.is_none() && !frame_takes_after_one_that_is_restricted && !has_another_origin {
        return Ok(false);
    }
    // NB: Only the sandbox gives a document an opaque origin.
    if document.origin().is_opaque()
        && let Some(name) = difference.filter(|name| name == restrictions::SANDBOXING_FLAGS)
    {
        return Err(would_not_be_given_back(&name));
    }
    let navigable = document.navigable().map(|navigable| navigable.id());
    let Some(in_the_browser_process) = navigable.and_then(|id| page.navigations.restrictions_of(id)) else {
        return Err("a frame of which the browser process has another document".to_string());
    };
    restrictions::what_is_not_as_created(document, in_the_browser_process)
        .map_or(Ok(true), |name| Err(would_not_be_given_back(&name)))
}

/// Whether the origins of both documents are of one site, and both are in the agent that was chosen by it.
fn share_the_agent_of_their_site(document: &CppDocument, other_document: &CppDocument) -> bool {
    let (settings, other_settings) = (
        document.relevant_settings_object(),
        other_document.relevant_settings_object(),
    );
    document.origin().is_same_site(&other_document.origin())
        && !document.origin().is_opaque()
        && settings.agent_cluster().is_some()
        && settings.agent_cluster() == other_settings.agent_cluster()
        && !settings.agent_cluster_is_origin_keyed()
        && !other_settings.agent_cluster_is_origin_keyed()
}

/// Whether the document is that of the page itself, and not one of a frame.
fn is_page(writer: &mut Writer<'_>, document: &CppDocument) -> bool {
    let page = page_writer(writer).windows[0].document.as_ref();
    page.is_some_and(|page| core::ptr::eq(page.cell(), document.cell()))
}

fn would_not_be_given_back(name: &str) -> String {
    format!("a frame whose {name} loading would not give back")
}

/// Nothing can have changed this document: it runs no script of its own, and no other document reaches into it.
fn is_first_document_of_sandboxed_frame(vm: &Vm, document: &CppDocument) -> bool {
    let cx = on_main_thread(vm);
    document.origin().is_opaque()
        && dom_bindings::document_is_initial_about_blank(cx, document.cell())
        && dom_bindings::document_url(cx, document.cell()).serialize(ExcludeFragment::No) == "about:blank"
}

fn what_a_new_frame_has_otherwise(
    writer: &mut Writer<'_>,
    document: &CppDocument,
    frame: Option<NodeRef>,
    document_around_it: &CppDocument,
) -> Option<String> {
    let document_of_page = page_writer(writer).windows[0].document.as_ref()?;
    restrictions::what_a_new_frame_has_otherwise(document, frame, document_around_it, document_of_page)
}

/// Refers to what is alive in a window although no script leads to it.
fn add_roots_of_realm(writer: &mut Writer<'_>, realm: Gc<Realm>) {
    if !is_of_other_world(realm) {
        return add_roots_of_window(writer, realm);
    }
    writer.enter_field("changed by script");
    for object in wrappers::changed_views(writer) {
        writer.reference(object.upcast());
    }
    writer.enter_field("the window in another world");
    if let Some(cell) = window::cell_of(realm) {
        writer.reference(cell);
    }
}

fn add_roots_of_window(writer: &mut Writer<'_>, realm: Gc<Realm>) {
    let document = document_for(writer, realm).expect("the realm was added");
    nodes::check_document(writer, &document);
    writer.enter_field("the document");
    nodes::meet(writer, document.cell());
    let cx = on_main_thread(writer.vm());
    for cell in [
        dom_snapshot::custom_element_registry_of(cx, document.cell()),
        dom_snapshot::selection_of(cx, document.cell()),
    ]
    .into_iter()
    .flatten()
    {
        // SAFETY: The document keeps both alive.
        writer.reference(unsafe { Gc::from_non_null(cell.cast()) });
    }
    writer.enter_field("changed by script");
    for object in wrappers::changed_views(writer) {
        writer.reference(object.upcast());
    }
    writer.enter_field("the window");
    if let Some(cell) = window::cell_of(realm) {
        writer.reference(cell);
    }
    for realm in realms_in_worlds_of_type(writer.vm(), writer.defer_gc(), realm, WrapperWorldType::Test) {
        writer.number_of_realm(realm);
    }
}

/// How a realm other than that of the page comes to be.
#[derive(Snapshot)]
enum RealmHead {
    #[snapshot("window of a frame")]
    Frame { window: WindowOfFrame },
    #[snapshot("window in another world")]
    OtherWorld {
        /// The number of its realm in the main world.
        window: u32,
        world: OtherWorld,
    },
}

/// A world other than the main one.
#[derive(Snapshot)]
enum OtherWorld {
    #[snapshot("of a test")]
    Test { name: ak::Utf16String },
}

/// How the window of a frame comes to be.
#[derive(Snapshot)]
struct WindowOfFrame {
    /// The number of the realm of the document that the frame is in.
    #[snapshot("realm around it")]
    parent: u32,
    #[snapshot("the frame is gone")]
    is_gone: bool,
    /// The browser process has the rest under the number of the realm, and nothing here says what it is.
    #[snapshot("restricted by the browser process")]
    is_restricted_by_the_browser_process: bool,
    /// Of the element that shows it: they restrict the document from the start.
    #[snapshot("attributes")]
    attributes: Vec<nodes::AttributeHead>,
    /// In units of 1/64 CSS pixel.
    #[snapshot("size of the viewport")]
    viewport_size: (i32, i32),
    #[snapshot("session history entry")]
    history_entry: Option<HistoryEntryOfFrame>,
}

#[derive(Snapshot)]
struct HistoryEntryOfFrame {
    #[snapshot("navigation API key")]
    navigation_api_key: ak::Utf16String,
    #[snapshot("navigation API ID")]
    navigation_api_id: ak::Utf16String,
    #[snapshot("restores the scroll position")]
    restores_scroll_position: bool,
}

fn history_entry_of_frame(writer: &mut Writer<'_>, frame: NodeRef) -> Option<HistoryEntryOfFrame> {
    let saved = dom_snapshot::history_entry_of_frame(on_main_thread(writer.vm()), frame.cell())?
        .inspect_err(|what| writer.refuse(*what))
        .ok()?;
    let navigable = dom_snapshot::content_navigable_id(frame)?;
    if !page_writer(writer)
        .navigations
        .has_active_entry(navigable, &saved.navigation_api_id)
    {
        writer.refuse("a frame whose session history entry is another one in the browser process");
        return None;
    }
    Some(HistoryEntryOfFrame {
        navigation_api_key: saved.navigation_api_key,
        navigation_api_id: saved.navigation_api_id,
        restores_scroll_position: saved.restores_scroll_position,
    })
}

fn describe_realm(writer: &mut Writer<'_>, realm: Gc<Realm>) {
    let window = page_writer(writer).window_with_realm(realm);
    if let Some(name) = window.and_then(|window| window.other_world.clone()) {
        let principal_realm = window::window_of(realm).realm();
        let head = RealmHead::OtherWorld {
            window: writer.number_of_realm(principal_realm).expect("the realm was added"),
            world: OtherWorld::Test { name },
        };
        return head.write(writer);
    }
    let document = document_for(writer, realm).expect("the realm was added");
    let frame = dom_snapshot::container_of_document(on_main_thread(writer.vm()), document.cell());
    let parent = frame.and_then(|frame| writer.number_of_realm(realm_of_document(frame.document())));
    let attributes = frame.map(|frame| dom_snapshot::attributes_of_frame(on_main_thread(writer.vm()), frame.cell()));
    let is_restricted_by_the_browser_process = page_writer(writer)
        .window_with_realm(realm)
        .is_some_and(|window| window.is_restricted_by_the_browser_process);
    let window = WindowOfFrame {
        parent: parent.unwrap_or(0),
        is_gone: frame.is_none(),
        is_restricted_by_the_browser_process,
        attributes: attributes
            .into_iter()
            .flatten()
            .map(nodes::AttributeHead::from)
            .collect(),
        viewport_size: dom_snapshot::viewport_size(on_main_thread(writer.vm()), document.cell()),
        history_entry: frame.and_then(|frame| history_entry_of_frame(writer, frame)),
    };
    RealmHead::Frame { window }.write(writer);
}

fn make_realm(loader: &mut Loader<'_>, wire: &Wire) -> Result<Gc<Realm>, Refusal> {
    match RealmHead::read(loader, wire)? {
        RealmHead::Frame { window } => make_realm_of_frame(loader, window),
        RealmHead::OtherWorld { window, world } => make_realm_of_other_world(loader, window, world),
    }
}

fn make_realm_of_other_world(
    loader: &mut Loader<'_>,
    window: u32,
    OtherWorld::Test { name }: OtherWorld,
) -> Result<Gc<Realm>, Refusal> {
    let window = page_loader(loader).windows.get(window as usize);
    let window = window.filter(|window| !window.is_of_other_world);
    let window = window.ok_or_else(|| Refusal::damaged("a window has a realm in a world before it has one"))?;
    let (principal_realm, document) = (window.realm, window.document.clone());
    let world = world_with_name(loader.vm(), &name, WrapperWorldType::Test);
    let realm = realm_in_world(loader.vm(), world, principal_realm);
    page_loader(loader).windows.push(LoadedWindow {
        realm,
        is_of_other_world: true,
        document,
        frame: None,
    });
    Ok(realm)
}

/// The realm that the window with the realm has in the world, which this makes if there is none.
fn realm_in_world(vm: &Vm, world: WrapperWorld, realm: Gc<Realm>) -> Gc<Realm> {
    let window_cell = wrappable_of(&realm.global_object()).expect("the global object of a window wraps it");
    // SAFETY: The window is live.
    unsafe { realm_of_world_for_window(vm, world, window_cell) }
}

fn make_realm_of_frame(
    loader: &mut Loader<'_>,
    WindowOfFrame {
        parent,
        is_gone,
        is_restricted_by_the_browser_process,
        attributes,
        viewport_size,
        history_entry,
    }: WindowOfFrame,
) -> Result<Gc<Realm>, Refusal> {
    let history_entry = history_entry.map(|entry| SavedHistoryEntry {
        navigation_api_key: entry.navigation_api_key,
        navigation_api_id: entry.navigation_api_id,
        restores_scroll_position: entry.restores_scroll_position,
    });
    let parent = page_loader(loader)
        .windows
        .get(parent as usize)
        .and_then(|window| window.document.clone());
    let parent = parent.ok_or_else(|| Refusal::damaged("a frame comes before the document that it is in"))?;
    let kind_of_frame = match is_gone {
        true => FrameOfSavedPage::Removed,
        false => FrameOfSavedPage::OfThisProcess(history_entry),
    };
    let attributes = attributes.into_iter().map(dom_snapshot::SavedAttribute::from).collect();
    let window_number = page_loader(loader).windows.len() as u32;
    let determined_origin = is_restricted_by_the_browser_process
        .then(|| restrictions::origin_of_restricted_frame(window_number))
        .flatten();
    let mut has_its_restrictions = !is_restricted_by_the_browser_process;
    let restrict = |document| {
        if is_restricted_by_the_browser_process {
            has_its_restrictions =
                restrictions::restrict_document_of_frame(loader.vm(), &as_document(document), window_number);
        }
    };
    let (frame, document) = dom_snapshot::make_frame(
        on_main_thread(loader.vm()),
        parent.cell(),
        attributes,
        kind_of_frame,
        determined_origin.as_ref(),
        restrict,
    );
    if !has_its_restrictions {
        return Err(Refusal::damaged(
            "the browser process does not know what a frame was allowed to do",
        ));
    }
    dom_snapshot::restore_viewport_size(on_main_thread(loader.vm()), document.cell(), viewport_size);
    let realm = realm_of_document(document);
    page_loader(loader).windows.push(LoadedWindow {
        realm,
        is_of_other_world: false,
        document: Some(as_document(document)),
        frame: (!is_gone).then_some(frame),
    });
    Ok(realm)
}

/// The world whose realms are compared with those of the main world, or of the world with the name.
fn world_to_compare_with(vm: &Vm, other_world: Option<&ak::Utf16String>) -> WrapperWorld {
    world_with_name(
        vm,
        &name_of_world_to_compare_with(other_world),
        WrapperWorldType::PageSnapshot,
    )
}

fn name_of_world_to_compare_with(other_world: Option<&ak::Utf16String>) -> ak::Utf16String {
    let of = other_world.map_or_else(String::new, |name| format!(" of {}", name.to_utf8()));
    ak::Utf16String::from_utf8(&format!("page snapshots{of}"))
}

fn make_realm_to_compare_with(vm: &Vm, realm: Gc<Realm>, other_world: Option<&ak::Utf16String>) -> Gc<Realm> {
    let world = world_to_compare_with(vm, other_world);
    match other_world {
        Some(_) => realm_in_world(vm, world, realm),
        None => while_making_realm_to_compare_with(|| realm_in_world(vm, world, realm)),
    }
}

/// The objects with built-in functions that no property of the global object leads to, or not under a name of theirs.
fn hidden_objects() -> Vec<HiddenObject> {
    let mut objects = canvas::hidden_prototypes();
    objects.extend(fetch::hidden_prototypes());
    // NB: Each Location has the functions of its interface as its own properties, which pages copy to other objects. Script
    //     can put another object in the place of the one of a worker.
    objects.push(HiddenObject {
        name: "location".to_string(),
        find: Box::new(|vm, realm, _| {
            window_from_global_object(realm.global_object())?;
            wrappers::follow(vm, realm.global_object(), &["location"])
        }),
    });
    objects
}

static EMBEDDER: Embedder = Embedder {
    kinds: all_kinds,
    kinds_in_host_defined: KindsInHostDefined {
        script: crate::html::scripts::ClassicScriptKind::NAME,
        module: crate::html::scripts::ModuleScriptKind::NAME,
        job_callback: crate::html::microtask_queue::JOB_CALLBACK_HOST_DEFINED.kind.name,
    },
    loads_module_again: crate::html::module_map::module_map_has_loaded_module,
    hidden_objects,
    has_no_class: |cell| nodes::as_node(cell).is_some() || is_cpp_cell(cell),
    decide,
    is_led_to: wrappers::is_led_to,
    realm_of: realm_of_cell,
    add_realm,
    add_roots_of_realm,
    storage_owned_by: web_assembly::storage_owned_by,
    describe_realm,
    wire_of_realm: RealmHead::wire,
    make_realm,
    keep_changed_builtin: preserve_wrapper_and_allow_cached_additions,
    start_loading: |loader| {
        if window::is_worker(loader.realm()) {
            workers::check_kinds(loader)?;
        }
        let defer_gc = loader.defer_gc();
        let state = PageLoader {
            defer_gc,
            windows: vec![LoadedWindow {
                realm: loader.realm(),
                is_of_other_world: false,
                document: DOCUMENT_TO_LOAD_INTO.take(),
                frame: None,
            }],
            nodes: nodes::NodeLoader::default(),
            event_targets: HashMap::new(),
            steps_of_stages: [const { Vec::new() }; Stage::COUNT],
            stage: None,
            frames_that_load_again: Vec::new(),
            before_page_is_back: Vec::new(),
            once_loaded: Vec::new(),
            fetch: fetch::FetchLoader::new(defer_gc),
            web_assembly: web_assembly::LoaderState::default(),
        };
        loader.js_mut().embedder_state = Kept::new::<PageLoader<'static>>(defer_gc, state);
        Ok(())
    },
    finish_loading,
};

/// Puts the nodes into the documents, and then everything back that needs them there.
fn finish_loading(loader: &mut Loader<'_>) -> Result<(), Refusal> {
    if page_loader(loader)
        .event_targets
        .values()
        .any(|target| !target.has_owner())
    {
        return Err(Refusal::damaged("an event target belongs to an object that has none"));
    }
    nodes::insert_all(loader)?;
    for stage in [
        Stage::Elements,
        Stage::StyleSheets,
        Stage::Interaction,
        Stage::Listeners,
    ] {
        run_stage(loader, stage)?;
    }
    dom_snapshot::page_has_its_state();
    run_stage(loader, Stage::Observers)?;
    run_stage(loader, Stage::Images)?;
    let documents: Vec<_> = page_loader(loader)
        .windows
        .iter()
        .filter(|window| !window.is_of_other_world)
        .filter_map(|window| window.document.clone())
        .collect();
    lay_out_for_the_first_time(loader, &documents)?;
    let has_css_animations = !page_loader(loader).steps_of_stages[Stage::CssAnimations as usize].is_empty();
    run_stage(loader, Stage::CssAnimations)?;
    if has_css_animations {
        for document in &documents {
            finish_restoring_css_animations(on_main_thread(loader.vm()), document.cell());
        }
    }
    Ok(())
}

/// Computes the style of the elements, which makes their CSS animations, and lays the documents out. It is done here, so
/// that no element enters the page a second time. A frame has its size from the document around it.
fn lay_out_for_the_first_time(loader: &mut Loader<'_>, documents: &[CppDocument]) -> Result<(), Refusal> {
    // NB: The steps are for one document after the other, so none of them may ask for more of these.
    page_loader(loader).stage = Some(Stage::CssAnimations);
    let mut take_steps = |stage: Stage| core::mem::take(&mut page_loader(loader).steps_of_stages[stage as usize]);
    let mut steps: Vec<_> = [Stage::RememberedSizes, Stage::RelevanceToTheUser]
        .into_iter()
        .flat_map(&mut take_steps)
        .collect();
    for document in documents {
        let of_document;
        (of_document, steps) = steps.into_iter().partition(|steps| {
            let element = steps.element.expect("the steps are for an element");
            core::ptr::eq(element.document().cell(), document.cell())
        });
        if !of_document.is_empty() {
            // SAFETY: The document is live.
            unsafe { web_page_snapshot_update_style(document.as_ptr()) };
        }
        run_steps_of_stage(loader, of_document)?;
        // SAFETY: The document is live.
        unsafe { web_page_snapshot_update_layout(document.as_ptr()) };
    }
    for document in documents {
        sample_scroll_driven_animations(on_main_thread(loader.vm()), document.cell());
    }
    Ok(())
}

static IMAGE: Kind = kind_by_hand::<images::RequestKind>();
static NODE: Kind = Kind {
    meaning: 3,
    ..kind_by_hand::<nodes::NodeKind>()
};
static WINDOW: Kind = kind_by_hand::<window::WindowKind>();
static WINDOW_IN_OTHER_WORLD: Kind = kind_by_hand::<window::WindowInOtherWorldKind>();
static CLASSIC_SCRIPT: Kind = kind_by_hand::<crate::html::scripts::ClassicScriptKind>();
static MODULE_SCRIPT: Kind = kind_by_hand::<crate::html::scripts::ModuleScriptKind>();
static WINDOW_PROXY: Kind = kind_by_hand::<wrappers::WindowProxyKind>();
static WRAPPER: Kind = kind_by_hand::<wrappers::WrapperKind>();
static WORKER_GLOBAL_SCOPE: Kind = kind_by_hand::<workers::WorkerGlobalScopeKind>();

pub(crate) use nodes::{as_node, cell_of};

/// The kinds of cells of LibWeb, in the order in which they are made: what a wrapper wraps comes before the wrapper, and an
/// image before the nodes that ask for one.
fn all_kinds() -> Vec<&'static Kind> {
    let mut kinds = vec![
        &IMAGE,
        &NODE,
        &WINDOW,
        &WINDOW_IN_OTHER_WORLD,
        &CLASSIC_SCRIPT,
        &MODULE_SCRIPT,
    ];
    kinds.extend(web_assembly::KINDS);
    kinds.extend(interfaces::interfaces().map(|interface| &interface.kind));
    kinds.extend(crate::bindings::waiting_steps::KINDS_OF_STEPS.iter().flatten());
    kinds.extend(crate::bindings::promise::KINDS_OF_WAITING_CELLS);
    kinds.extend([&WINDOW_PROXY, &WRAPPER, &WORKER_GLOBAL_SCOPE]);
    kinds
}

/// What a cell that the language does not know is.
fn decide(writer: &mut Writer<'_>, cell: Gc<CellHeader>) -> EmbedderDecision {
    if let Some(node) = nodes::as_node(cell) {
        return nodes::meet_tree_of(writer, node);
    }
    if is_cpp_cell(cell) {
        return match name_of_cell(cell) {
            "ClassicScript" => EmbedderDecision::Kind(&CLASSIC_SCRIPT),
            "ModuleScript" => EmbedderDecision::Kind(&MODULE_SCRIPT),
            name => match web_assembly::kind_of_cell(cell, name)
                .or_else(|| interfaces::interface_of(cell).map(|interface| &interface.kind))
            {
                Some(kind) => EmbedderDecision::Kind(kind),
                None => EmbedderDecision::Refused(format!("{name}: a cell of C++ that is not in snapshots yet").into()),
            },
        };
    }
    if let Some(object) = cell.downcast::<Object>() {
        return wrappers::decide(writer, object);
    }
    if Some(cell) == window::cell_of(writer.realm()) {
        return EmbedderDecision::Kind(if window::is_worker(writer.realm()) {
            &WORKER_GLOBAL_SCOPE
        } else if is_of_other_world(writer.realm()) {
            &WINDOW_IN_OTHER_WORLD
        } else {
            &WINDOW
        });
    }
    if let Some(steps) = crate::bindings::promise::kind_of_waiting_cell(cell) {
        return match steps {
            Ok(kind) => EmbedderDecision::Kind(kind),
            Err(what) => EmbedderDecision::Refused(what),
        };
    }
    if images::is_request(cell) {
        return EmbedderDecision::Kind(&IMAGE);
    }
    match interfaces::interface_of(cell) {
        Some(interface) => EmbedderDecision::Kind(&interface.kind),
        None => EmbedderDecision::Refused(
            format!("{}: this kind of cell is not in snapshots yet", name_of_cell(cell)).into(),
        ),
    }
}

/// Whether the cell is one of LibGC's C++ classes, which have no class in Rust.
fn is_cpp_cell(cell: Gc<CellHeader>) -> bool {
    // SAFETY: The cell is live.
    unsafe { snapshot::block_class_pointer_at(cell.as_ptr().cast()) }.is_null()
}

unsafe extern "C" {
    /// The name of the class of a cell, which may be of C++ or Rust. The callee writes the length.
    fn web_page_snapshot_class_name(cell: NonNull<c_void>, length: &mut usize) -> *const u8;
}

/// The name of the class of a cell in this build, for messages only.
fn name_of_cell(cell: Gc<CellHeader>) -> &'static str {
    let mut length = 0;
    // SAFETY: The cell is live, and the name lives forever.
    let name: &'static [u8] = unsafe {
        let name = web_page_snapshot_class_name(cell.as_non_null().cast(), &mut length);
        ak::slice_from_raw_parts(name, length)
    };
    str::from_utf8(name).expect("the name of a class is text")
}

/// Writes the page of a window's document. No script may be running.
pub(crate) fn write_page(vm: &Vm, document: &CppDocument, stays_frozen: bool) -> Result<WrittenPage, Vec<Refusal>> {
    snapshot::set_embedder(&EMBEDDER);
    let settings_object = document.relevant_settings_object();
    let realm = settings_object.realm();
    if window_from_global_object(realm.global_object()).is_none() {
        return Err(vec![Refusal::new("a document without a window of its own")]);
    }
    if !document.is_fully_active() {
        return Err(vec![Refusal::new(
            "a page that went to another document before it was saved",
        )]);
    }
    if let Some(what) = snapshot::what_keeps_agent_from_a_snapshot(vm) {
        return Err(vec![what]);
    }
    let frames = RefCell::new(Vec::new());
    let write = |new_realm: Gc<Realm>, navigations: Navigations| {
        snapshot::write_realm_with(
            vm,
            realm,
            &|_| new_realm,
            |writer| {
                let defer_gc = writer.defer_gc();
                let window = PageWindow {
                    realm,
                    new_realm,
                    other_world: None,
                    document: Some(document.clone()),
                    is_restricted_by_the_browser_process: false,
                };
                let state = PageWriter::new(defer_gc, window, navigations);
                writer.js_mut().embedder_state = Kept::new::<PageWriter<'static>>(defer_gc, state);
                add_roots_of_window(writer, realm);
                writer.enter_field("kept alive by a standard");
                for cell in leftovers::objects_kept_by_standards(writer) {
                    writer.reference(cell);
                }
            },
            |writer| {
                workers::check_page(writer);
                leftovers::refuse_what_nobody_decided_about(writer);
                frames.replace(restricted_frames(writer));
                forget_realms_to_compare_with(writer);
            },
        )
    };
    let ask_browser_process = || Navigations::of_page(document).map_err(|reason| vec![Refusal::new(reason)]);
    let bytes = workers::while_workers_rest(vm, realm, stays_frozen, ask_browser_process, |navigations| {
        let new_realm = make_realm_to_compare_with(vm, realm, None);
        // NB: Getters of the new realm say what is found by which way.
        with_temporary_execution_context(new_realm, || write(new_realm, navigations))
    })?;
    Ok(WrittenPage {
        bytes,
        restricted_frames: frames.take(),
    })
}

/// A page that was written, and what the browser process has to keep with it.
pub(crate) struct WrittenPage {
    pub(crate) bytes: Vec<u8>,
    pub(crate) restricted_frames: Vec<RestrictedFrame>,
}

/// A frame that is restricted by the browser process, as that knows it.
pub(crate) struct RestrictedFrame {
    pub(crate) window_number: u32,
    pub(crate) navigable: CrossProcessId,
    pub(crate) document: CrossProcessId,
}

fn restricted_frames(writer: &mut Writer<'_>) -> Vec<RestrictedFrame> {
    let cx = on_main_thread(writer.vm());
    let windows = page_writer(writer).windows.iter().zip(0..);
    windows
        .filter(|(window, _)| window.is_restricted_by_the_browser_process)
        .filter_map(|(window, window_number)| {
            let document = window.document.as_ref()?;
            Some(RestrictedFrame {
                window_number,
                navigable: document.navigable()?.id(),
                document: dom_bindings::document_cross_process_id(cx, document.cell()),
            })
        })
        .collect()
}

/// Another save must not compare the page with realms that this one had a look at.
fn forget_realms_to_compare_with(writer: &mut Writer<'_>) {
    let vm = writer.vm();
    let windows = &page_writer(writer).windows;
    for window in windows.iter() {
        let principal_realm = window_from_global_object(window.realm.global_object()).map(|window| window.realm());
        let world = world_to_compare_with(vm, window.other_world.as_ref());
        forget_realm_of_world(vm, principal_realm.unwrap_or(window.realm), world);
    }
    for window in windows.iter() {
        forget_world_with_name(vm, &name_of_world_to_compare_with(window.other_world.as_ref()));
    }
}

/// Loads a page into the document, which is empty and has a realm in which no script ran. Nothing of the page or its
/// workers runs until `on_loaded` returns.
fn load_page(
    vm: &Vm,
    document: &CppDocument,
    file: &[u8],
    outside: workers::OutsideOfPage,
    on_loaded: impl FnOnce(),
) -> Result<(), Vec<Refusal>> {
    snapshot::set_embedder(&EMBEDDER);
    let realm = document.relevant_settings_object().realm();
    DOCUMENT_TO_LOAD_INTO.set(Some(document.clone()));
    // NB: The steps can have cells that nothing else keeps alive, so the deferral lasts until they ran.
    DeferGc::scope_that_a_failure_never_ends(vm, |defer_gc| {
        let load = || {
            let mut state = load_agent(vm, defer_gc, realm, file)?;
            run_steps(vm, realm, &mut state, |loader| {
                let mut steps = core::mem::take(&mut loader.frames_that_load_again);
                steps.append(&mut loader.before_page_is_back);
                steps
            });
            Ok(state)
        };
        let state = workers::load_page_with_workers(outside, load, on_loaded)?;
        run_steps_once_loaded(vm, realm, state);
        Ok(())
    })
}

/// Loads the file of a page or a worker into its realm, and returns what run_steps_once_loaded() goes on with.
fn load_agent<'a>(
    vm: &'a Vm,
    defer_gc: &'a DeferGc<'a>,
    realm: Gc<Realm>,
    file: &'a [u8],
) -> Result<Kept<'a>, Vec<Refusal>> {
    let load = || snapshot::load_realm_with(vm, defer_gc, realm, file);
    let slots = &agent_data(vm).mutation_observers;
    with_temporary_execution_context(realm, || {
        dom_snapshot::while_loading_a_page(|| slots.while_slots_get_back_what_they_had(load))
    })
}

/// Runs what records of the agent asked once_loaded() for.
fn run_steps_once_loaded(vm: &Vm, realm: Gc<Realm>, mut state: Kept<'_>) {
    run_steps(vm, realm, &mut state, |loader| {
        assert!(loader.before_page_is_back.is_empty(), "only a page runs these, before");
        core::mem::take(&mut loader.once_loaded)
    });
}

fn run_steps(
    vm: &Vm,
    realm: Gc<Realm>,
    state: &mut Kept<'_>,
    take_steps: impl FnOnce(&mut PageLoader<'_>) -> Vec<StepsOnceLoaded>,
) {
    let state = state.get_mut::<PageLoader<'static>>().expect("an agent was loaded");
    with_temporary_execution_context(realm, || {
        for steps in take_steps(state) {
            steps(vm, state.defer_gc);
        }
    });
}

/// Frees what no script can reach before a page or a worker is written.
///
/// # Safety
///
/// Nothing further up the stack may hold a cell that is not rooted. A word there that only looks like one would keep
/// something alive.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_collect_garbage() {
    let vm = Vm::of_this_thread();
    // SAFETY: Guaranteed by the caller.
    unsafe { vm.collect_garbage_that_only_jit_code_holds() };
    let mut there_is_more_garbage = false;
    cells::for_each_cell_with_a_class_in_rust(&mut |cell| {
        there_is_more_garbage |= empty_registers_that_a_paused_function_never_reads_again(cell);
    });
    if there_is_more_garbage {
        // SAFETY: As above.
        unsafe { vm.collect_garbage_that_only_jit_code_holds() };
    }
}

unsafe extern "C" {
    fn web_page_snapshot_update_layout(document: *mut c_void);
    fn web_page_snapshot_update_style(document: *mut c_void);
    /// Whether a task or a microtask waits to run.
    pub(crate) safe fn web_page_snapshot_has_tasks() -> bool;
}

/// The headers that say something about how the response came, or that did their work when the page was loaded. A header
/// that is not here goes into the file, such as the policies.
const HEADERS_THAT_ARE_DONE: &[&str] = &[
    "clear-site-data",
    "connection",
    "content-disposition",
    "content-encoding",
    "content-length",
    "keep-alive",
    "link",
    "location",
    "refresh",
    "set-cookie",
    "strict-transport-security",
    "transfer-encoding",
    "www-authenticate",
];

/// The line that has the browser process give the loaded page a service worker that controls it. No header has no name.
const CONTROLLED_BY_SERVICE_WORKER: &str = ":controlled by a service worker\n";

pub(crate) fn is_done_header(name: &[u8]) -> bool {
    HEADERS_THAT_ARE_DONE.contains(&String::from_utf8_lossy(name).to_ascii_lowercase().as_str())
}

/// The response of a document as the browser process gives it to the page that is loaded.
fn response_to_load_with(document: &CppDocument) -> String {
    let controlled = if service_workers::has_controller(document) {
        CONTROLLED_BY_SERVICE_WORKER
    } else {
        ""
    };
    response_of(document).unwrap_or_default() + controlled
}

/// The status and the headers of the response that the document was loaded from, one to a line, if they are known.
fn response_of(document: &CppDocument) -> Option<String> {
    let response = dom_bindings::document_response(on_main_thread(Vm::of_this_thread()), document.cell())?;
    let mut lines = format!("{}\n", response.status);
    for header in response.header_list.borrow().headers() {
        let name = String::from_utf8_lossy(&header.name);
        if !is_done_header(&header.name) {
            lines += &format!("{name}:{}\n", String::from_utf8_lossy(&header.value));
        }
    }
    Some(lines)
}

/// The refusals, one to a line.
fn list_of(refusals: &[Refusal]) -> String {
    refusals.iter().map(|refusal| format!("{refusal}\n")).collect()
}

/// Restores the CSS animations of an element, or of one that the user agent makes for it, some only with the first layout.
fn restore_css_animations_later(
    loader: &mut Loader<'_>,
    element: NodeRef,
    place_in_tree_of_user_agent: Option<parts::PlaceInTreeOfUserAgent>,
    saved: SavedCssAnimations,
) {
    after_insertion(loader, Stage::CssAnimations, move |loader| {
        let element = match place_in_tree_of_user_agent {
            Some(place) => place.find(loader.vm(), element),
            None => Some(element),
        };
        if let Some(element) = element {
            restore_css_animations(on_main_thread(loader.vm()), element.cell(), saved);
        }
        Ok(())
    });
}
