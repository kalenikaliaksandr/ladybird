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

mod animations;
mod browser;
pub(crate) mod canvas;
mod cells;
mod channels;
pub(crate) mod databases;
mod elements;
mod events;
pub(crate) mod fetch;
pub(crate) mod fields;
mod groups;
mod images;
pub(crate) mod interfaces;
mod leftovers;
mod media;
pub(crate) mod messages;
pub(crate) mod nodes;
mod observers;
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
    self, Context, Embedder, EmbedderDecision, HiddenObject, Kept,
    empty_registers_that_a_paused_function_never_reads_again, kind_by_hand,
};
pub(crate) use libjs_rust::api::snapshot::{
    Field, JsLoader, JsWriter, Kind, KindByHand, Loader, Refusal, Snapshot, SnapshotField, StandsFor,
    WeakToWhatOthersReferTo, Wire, Writer,
};
use libjs_rust::api::{CellHeader, DeferGc, Deferred, Gc, Object, Realm, Vm, wrappable_of};
use libsnapshot_rust::container;
use libweb_rust::dom::bindings::{self as dom_bindings, EventTargetCell};
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, FrameOfSavedPage};

use crate::bindings::cpp_cell::{LentCppCell, cpp_class};
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::interface::with_temporary_execution_context;
use crate::bindings::world::on_main_thread;
use crate::bindings::world_realms::{forget_realm_of_world, realm_of_world_for_window};
use crate::bindings::wrapper_world::{extension_world, forget_extension_world};
use crate::dom::document::CppDocument;
use libweb_rust::animation_snapshot::{SavedCssAnimations, finish_restoring_css_animations, restore_css_animations};
use libweb_rust::dom::node::NodeCell;
use libweb_rust::dom::node_ref::NodeRef;

use cells::KnownCells;

/// What a file that defines a kind needs: `use crate::snapshot::prelude::*;`.
#[allow(unused_imports, reason = "each kind needs some of it")]
pub(crate) mod prelude {
    pub(crate) use libjs_rust::api::{CellHeader, Gc};

    pub(crate) use super::fields::{
        CopyOfField, ObjectOfWindow, SavedBytes, SavedEventTargetRef, SavedNodeRef, SavedUrl, name_in, named_values,
        object_of_one_of, refused_field, value_in,
    };
    pub(crate) use super::interfaces::{
        SavedInterface, for_each_embedder_cell, for_each_object, refer_to_wrapper, saved_by_its_fields,
    };
    pub(crate) use super::{
        Field, JsLoader, JsWriter, KindByHand, Loader, Refusal, Snapshot, SnapshotField, Stage, StandsFor,
        WeakToWhatOthersReferTo, Wire, Writer, after_insertion, document_of_page, note_loss, once_loaded, page_loader,
        page_writer, to_utf8,
    };
}

/// A window of the page: its own, or that of a frame.
struct PageWindow {
    realm: Gc<Realm>,
    /// The realm that the window's realm is compared with: the one of the same window in a world of its own.
    new_realm: Gc<Realm>,
    /// None for the realm of a worker, which is a file of its own.
    document: Option<CppDocument>,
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
    remembered_sizes: HashMap<*const NodeCell, dom_snapshot::RememberedSizes>,
    web_assembly: web_assembly::WriterState<'a>,
}

impl<'a> PageWriter<'a> {
    fn new(defer_gc: &'a DeferGc<'a>, window: PageWindow) -> Self {
        Self {
            windows: defer_gc.cover(vec![window]),
            event_targets_of_windows: HashSet::new(),
            known_cells: OnceCell::new(),
            fetch: fetch::FetchWriter::new(defer_gc),
            images: images::ImageWriter::default(),
            remembered_sizes: HashMap::new(),
            web_assembly: web_assembly::WriterState::new(defer_gc),
        }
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

/// A window that a page is loaded into.
struct LoadedWindow {
    realm: Gc<Realm>,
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
    /// What can only be done once the nodes are in the document, in the order in which the records asked for it.
    after_insertion: Vec<AfterInsertion>,
    /// What starts something, which nothing does while a page is loaded.
    once_loaded: Vec<StepsOnceLoaded>,
    /// Layout knows an element by what it gets with its first style, and needs its size for the first layout.
    remembered_sizes: Vec<(NodeRef, dom_snapshot::SavedRememberedSize)>,
    /// The style of the elements makes the animations, so they come last.
    css_animations: Vec<(NodeRef, SavedCssAnimations)>,
    pub(crate) fetch: fetch::FetchLoader<'a>,
    web_assembly: web_assembly::LoaderState,
}

impl Context for PageLoader<'static> {
    type During<'a> = PageLoader<'a>;
}

type StepsOnceLoaded = Box<dyn FnOnce(&Vm, &DeferGc<'_>)>;

type AfterInsertion = (
    Stage,
    Gc<Realm>,
    Box<dyn FnOnce(&mut Loader<'_>) -> Result<(), Refusal>>,
);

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

/// When something of a page is put back once its nodes are in the document. Each stage may rely on the ones before it.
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
}

/// Runs `steps` in the stage, once the nodes of the page are in its document.
pub(crate) fn after_insertion(
    loader: &mut Loader<'_>,
    stage: Stage,
    steps: impl FnOnce(&mut Loader<'_>) -> Result<(), Refusal> + 'static,
) {
    let realm = loader.realm();
    page_loader(loader)
        .after_insertion
        .push((stage, realm, Box::new(steps)));
}

/// Runs `steps` once the page is loaded, when tasks can be queued and things fetched again. They must not run script.
pub(crate) fn once_loaded(loader: &mut Loader<'_>, steps: impl FnOnce(&Vm, &DeferGc<'_>) + 'static) {
    page_loader(loader).once_loaded.push(Box::new(steps));
}

/// The document of the window that the record which is being read is of.
pub(crate) fn document_of_page(loader: &mut Loader<'_>) -> CppDocument {
    let realm = loader.realm();
    let window = page_loader(loader).windows.iter().find(|window| window.realm == realm);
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
    let window = page_writer(writer).windows.iter().find(|window| window.realm == realm);
    window.expect("the realm was added to the file").new_realm
}

/// The document of the window with the realm.
fn document_for(writer: &mut Writer<'_>, realm: Gc<Realm>) -> Option<CppDocument> {
    let window = page_writer(writer).windows.iter().find(|window| window.realm == realm);
    window?.document.clone()
}

/// The document that a node is.
fn as_document(node: NodeRef) -> CppDocument {
    assert!(node.is_document());
    // SAFETY: The node is a live document.
    unsafe { CppDocument::from_raw(cell_of(node.cell()).as_ptr().cast()) }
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
        return matches!(name_of_cell(cell).as_str(), "ClassicScript" | "ModuleScript")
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
    if let Some(frame) = dom_snapshot::container_of_document(on_main_thread(writer.vm()), document.cell()) {
        // NB: The window that a frame is in is made before that of the frame.
        writer.number_of_realm(realm_of_document(frame.document()))?;
        if let Some(why) = what_keeps_frame_from_a_snapshot(writer, &document, frame) {
            writer.refuse(why);
            return None;
        }
    } else if document.browsing_context().is_some() {
        writer.refuse("a window that no frame of the page has, and that is not closed");
        return None;
    } else if let Some(document_of_page) = page_writer(writer).windows[0].document.clone()
        && let Some(why) = what_a_new_frame_has_otherwise(writer, &document, &document_of_page)
    {
        writer.refuse(why);
        return None;
    }
    let new_realm = make_realm_to_compare_with(writer.vm(), realm);
    page_writer(writer).windows.push(PageWindow {
        realm,
        new_realm,
        document: Some(document),
    });
    Some(new_realm)
}

fn what_keeps_frame_from_a_snapshot(writer: &mut Writer<'_>, document: &CppDocument, frame: NodeRef) -> Option<String> {
    let document_around_it = as_document(frame.document());
    if !document.origin().is_same_origin(&document_around_it.origin()) {
        return Some("a frame of another origin".to_string());
    }
    what_a_new_frame_has_otherwise(writer, document, &document_around_it)
}

fn what_a_new_frame_has_otherwise(
    writer: &mut Writer<'_>,
    document: &CppDocument,
    document_around_it: &CppDocument,
) -> Option<String> {
    let document_of_page = page_writer(writer).windows[0].document.as_ref()?;
    let name = restrictions::what_a_new_frame_has_otherwise(document, document_around_it, document_of_page)?;
    Some(format!("a frame whose {name} loading would not give back"))
}

/// Refers to what is alive in a window although no script leads to it.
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
}

/// How the window of a frame comes to be.
#[derive(Snapshot)]
struct WindowOfFrame {
    /// The number of the realm of the document that the frame is in.
    #[snapshot("realm around it")]
    parent: u32,
    #[snapshot("the frame is gone")]
    is_gone: bool,
    #[snapshot("name")]
    name: Option<ak::Utf16String>,
}

fn describe_realm(writer: &mut Writer<'_>, realm: Gc<Realm>) {
    let document = document_for(writer, realm).expect("the realm was added");
    let frame = dom_snapshot::container_of_document(on_main_thread(writer.vm()), document.cell());
    let parent = frame.and_then(|frame| writer.number_of_realm(realm_of_document(frame.document())));
    let window = WindowOfFrame {
        parent: parent.unwrap_or(0),
        is_gone: frame.is_none(),
        name: frame.and_then(dom_snapshot::name_of_frame),
    };
    window.write(writer);
}

fn make_realm(loader: &mut Loader<'_>, wire: &Wire) -> Result<Gc<Realm>, Refusal> {
    let WindowOfFrame { parent, is_gone, name } = WindowOfFrame::read(loader, wire)?;
    let parent = page_loader(loader)
        .windows
        .get(parent as usize)
        .and_then(|window| window.document.clone());
    let parent = parent.ok_or_else(|| Refusal::damaged("a frame comes before the document that it is in"))?;
    let kind_of_frame = match is_gone {
        true => FrameOfSavedPage::Removed,
        false => FrameOfSavedPage::OfThisProcess,
    };
    let (frame, document) =
        dom_snapshot::make_frame(on_main_thread(loader.vm()), parent.cell(), name.as_ref(), kind_of_frame);
    let realm = realm_of_document(document);
    page_loader(loader).windows.push(LoadedWindow {
        realm,
        document: Some(as_document(document)),
        frame: (!is_gone).then_some(frame),
    });
    Ok(realm)
}

fn world_to_compare_with() -> ak::Utf16String {
    ak::Utf16String::from_utf8("page snapshots")
}

fn make_realm_to_compare_with(vm: &Vm, realm: Gc<Realm>) -> Gc<Realm> {
    let world = extension_world(vm, &world_to_compare_with());
    let window_cell = wrappable_of(&realm.global_object()).expect("the global object of a window wraps it");
    // SAFETY: The window is live.
    while_making_realm_to_compare_with(|| unsafe { realm_of_world_for_window(vm, world, window_cell) })
}

/// The objects with built-in functions that no property of the global object leads to, or not under a name of theirs.
fn hidden_objects() -> Vec<HiddenObject> {
    let mut objects = canvas::hidden_prototypes();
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
    hidden_objects,
    has_no_class: |cell| nodes::as_node(cell).is_some() || is_cpp_cell(cell),
    decide,
    is_led_to: wrappers::is_led_to,
    realm_of: realm_of_cell,
    add_realm,
    add_roots_of_realm: add_roots_of_window,
    storage_owned_by: web_assembly::storage_owned_by,
    describe_realm,
    wire_of_realm: WindowOfFrame::wire,
    make_realm,
    start_loading: |loader| {
        if window::is_worker(loader.realm()) {
            workers::check_kinds(loader)?;
        }
        let defer_gc = loader.defer_gc();
        let state = PageLoader {
            defer_gc,
            windows: vec![LoadedWindow {
                realm: loader.realm(),
                document: DOCUMENT_TO_LOAD_INTO.take(),
                frame: None,
            }],
            nodes: nodes::NodeLoader::default(),
            event_targets: HashMap::new(),
            after_insertion: Vec::new(),
            once_loaded: Vec::new(),
            remembered_sizes: Vec::new(),
            css_animations: Vec::new(),
            fetch: fetch::FetchLoader::new(defer_gc),
            web_assembly: web_assembly::LoaderState::default(),
        };
        loader.js_mut().embedder_state = Kept::new::<PageLoader<'static>>(defer_gc, state);
        Ok(())
    },
    finish_loading: |loader| {
        if page_loader(loader)
            .event_targets
            .values()
            .any(|target| !target.has_owner())
        {
            return Err(Refusal::damaged("an event target belongs to an object that has none"));
        }
        nodes::insert_all(loader)?;
        // NB: Such steps may ask for more steps.
        loop {
            let mut steps = core::mem::take(&mut page_loader(loader).after_insertion);
            if steps.is_empty() {
                break;
            }
            steps.sort_by_key(|(stage, _, _)| *stage);
            for (_, realm, step) in steps {
                loader.set_realm(realm);
                step(loader)?;
            }
        }
        // NB: The style of the elements makes their CSS animations. It is computed here, so that no element enters the page
        //     a second time. A frame has its size from the document around it.
        let documents: Vec<_> = page_loader(loader)
            .windows
            .iter()
            .filter_map(|window| window.document.clone())
            .collect();
        let remembered_sizes = core::mem::take(&mut page_loader(loader).remembered_sizes);
        let cx = on_main_thread(loader.vm());
        for document in &documents {
            let mut sizes = remembered_sizes
                .iter()
                .filter(|(element, _)| core::ptr::eq(element.document().cell(), document.cell()))
                .peekable();
            if sizes.peek().is_some() {
                // SAFETY: The document is live.
                unsafe { web_page_snapshot_update_style(document.as_ptr()) };
            }
            for (element, size) in sizes {
                dom_snapshot::restore_remembered_size(cx, element.cell(), *size);
            }
            // SAFETY: The document is live.
            unsafe { web_page_snapshot_update_layout(document.as_ptr()) };
        }
        let css_animations = core::mem::take(&mut page_loader(loader).css_animations);
        if !css_animations.is_empty() {
            for (element, saved) in css_animations {
                restore_css_animations(cx, element.cell(), saved);
            }
            for document in &documents {
                finish_restoring_css_animations(cx, document.cell());
            }
        }
        Ok(())
    },
};

static IMAGE: Kind = kind_by_hand::<images::RequestKind>();
static NODE: Kind = kind_by_hand::<nodes::NodeKind>();
static WINDOW: Kind = kind_by_hand::<window::WindowKind>();
static CLASSIC_SCRIPT: Kind = kind_by_hand::<crate::html::scripts::ClassicScriptKind>();
static MODULE_SCRIPT: Kind = kind_by_hand::<crate::html::scripts::ModuleScriptKind>();
static WINDOW_PROXY: Kind = kind_by_hand::<wrappers::WindowProxyKind>();
static WRAPPER: Kind = kind_by_hand::<wrappers::WrapperKind>();
static WORKER_GLOBAL_SCOPE: Kind = kind_by_hand::<workers::WorkerGlobalScopeKind>();

pub(crate) use nodes::{as_node, cell_of};

/// The kinds of cells of LibWeb, in the order in which they are made: what a wrapper wraps comes before the wrapper, and an
/// image before the nodes that ask for one.
fn all_kinds() -> Vec<&'static Kind> {
    let mut kinds = vec![&IMAGE, &NODE, &WINDOW, &CLASSIC_SCRIPT, &MODULE_SCRIPT];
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
        return match name_of_cell(cell).as_str() {
            "ClassicScript" => EmbedderDecision::Kind(&CLASSIC_SCRIPT),
            "ModuleScript" => EmbedderDecision::Kind(&MODULE_SCRIPT),
            name => match web_assembly::kind_of_cell(cell, name)
                .or_else(|| interfaces::interface_of(cell).map(|interface| &interface.kind))
            {
                Some(kind) => EmbedderDecision::Kind(kind),
                None => EmbedderDecision::Refused(format!("{name}: a cell of C++ that is not in snapshots yet")),
            },
        };
    }
    if let Some(object) = cell.downcast::<Object>() {
        return wrappers::decide(writer, object);
    }
    if Some(cell) == window::cell_of(writer.realm()) {
        return EmbedderDecision::Kind(match window::is_worker(writer.realm()) {
            true => &WORKER_GLOBAL_SCOPE,
            false => &WINDOW,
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
        None => EmbedderDecision::Refused(format!(
            "{}: this kind of cell is not in snapshots yet",
            name_of_cell(cell)
        )),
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
fn name_of_cell(cell: Gc<CellHeader>) -> String {
    let mut length = 0;
    // SAFETY: The cell is live, and the name lives forever.
    let name = unsafe {
        let name = web_page_snapshot_class_name(cell.as_non_null().cast(), &mut length);
        ak::slice_from_raw_parts(name, length)
    };
    String::from_utf8_lossy(name).into_owned()
}

/// Writes the page of a window's document. No script may be running.
pub(crate) fn write_page(vm: &Vm, document: &CppDocument) -> Result<Vec<u8>, Vec<Refusal>> {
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
    let new_realm = make_realm_to_compare_with(vm, realm);
    // NB: Getters of the new realm say what is found by which way.
    let write = || {
        snapshot::write_realm_with(
            vm,
            realm,
            &|_| new_realm,
            |writer| {
                let defer_gc = writer.defer_gc();
                let window = PageWindow {
                    realm,
                    new_realm,
                    document: Some(document.clone()),
                };
                let state = PageWriter::new(defer_gc, window);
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
                forget_realms_to_compare_with(writer);
            },
        )
    };
    workers::while_workers_rest(vm, realm, || with_temporary_execution_context(new_realm, write))
}

/// Another save must not compare the page with realms that this one had a look at.
fn forget_realms_to_compare_with(writer: &mut Writer<'_>) {
    let vm = writer.vm();
    let world = extension_world(vm, &world_to_compare_with());
    for window in page_writer(writer).windows.iter() {
        forget_realm_of_world(vm, window.realm, world);
    }
    forget_extension_world(vm, &world_to_compare_with());
}

/// Loads a page into the document, which is empty and has a realm in which no script ran.
pub(crate) fn load_page(vm: &Vm, document: &CppDocument, file: &[u8]) -> Result<(), Vec<Refusal>> {
    snapshot::set_embedder(&EMBEDDER);
    let realm = document.relevant_settings_object().realm();
    DOCUMENT_TO_LOAD_INTO.set(Some(document.clone()));
    // NB: The steps can have cells that nothing else keeps alive, so the deferral lasts until they ran.
    DeferGc::scope_that_a_failure_never_ends(vm, |defer_gc| {
        let state = workers::load_page_with_workers(|| load_agent(vm, defer_gc, realm, file))?;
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
    with_temporary_execution_context(realm, || {
        dom_snapshot::while_loading_a_page(|| snapshot::load_realm_with(vm, defer_gc, realm, file))
    })
}

/// Runs what records of the agent asked once_loaded() for.
fn run_steps_once_loaded(vm: &Vm, realm: Gc<Realm>, mut state: Kept<'_>) {
    let state = state.get_mut::<PageLoader<'static>>().expect("an agent was loaded");
    with_temporary_execution_context(realm, || {
        for steps in core::mem::take(&mut state.once_loaded) {
            steps(vm, state.defer_gc);
        }
    });
}

pub(crate) fn to_utf8(string: &ak::Utf16String) -> String {
    libjs_rust::api::Utf16View::of_string(string).to_utf8()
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

/// Writes the page of the document to the file, and what became of it to another one beside it. Returns false if the page
/// should have another try, because it has something to do.
///
/// # Safety
///
/// `path` must be the raw word of a string that the caller lends.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_save(
    document: &LentCppCell<cpp_class::Document>,
    path: usize,
    is_last_try: bool,
) -> bool {
    let vm = document.vm();
    // SAFETY: Guaranteed by the caller.
    let path = to_utf8(&unsafe { ak::Utf16String::from_raw_borrowed(path) });
    let document = CppDocument::from_lent(document);
    let start = std::time::Instant::now();
    LOSSES.take();
    leftovers::forget_the_refused_cells();
    let result = write_page(vm, &document);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    let report = match &result {
        Err(refusals) if !is_last_try && refusals.iter().all(is_busy) => return false,
        Err(refusals) => format!(
            "refused in {elapsed:.1} ms\n{}{}",
            list_of(refusals),
            leftovers::describe_what_holds_the_refused_cells()
        ),
        Ok(_) if response_of(&document).is_none() => "refused\nthe response of the document is not known\n".to_string(),
        Ok(body) => match write_file(&path, body, &url_of(vm, &document), &response_to_load_with(&document)) {
            Ok(()) => {
                let losses = LOSSES
                    .take()
                    .into_iter()
                    .map(|(what, count)| format!("lost: {what} ×{count}\n"));
                format!(
                    "saved {} bytes in {elapsed:.1} ms\n{}",
                    body.len(),
                    losses.collect::<String>()
                )
            }
            Err(error) => format!("not written: {error}\n"),
        },
    };
    let list = leftovers::LIST.take();
    let held = (result.is_ok() && !list.is_empty()).then(leftovers::describe_what_holds_the_refused_cells);
    let report = report + &list + &held.unwrap_or_default();
    // For the set of stored pages, which has to have something of every kind.
    if let Ok(body) = &result
        && std::env::var_os("LADYBIRD_LIST_KINDS").is_some()
    {
        let _ = std::fs::write(format!("{path}.kinds"), snapshot::describe(body).unwrap_or_default());
    }
    // NB: The report is there at once, so that nobody reads half of it.
    let _ = std::fs::write(format!("{path}.partial"), report);
    let _ = std::fs::rename(format!("{path}.partial"), format!("{path}.result"));
    true
}

unsafe extern "C" {
    fn web_page_snapshot_update_layout(document: *mut c_void);
    fn web_page_snapshot_update_style(document: *mut c_void);
    /// Whether a task or a microtask waits to run.
    pub(crate) safe fn web_page_snapshot_has_tasks() -> bool;
}

thread_local! {
    /// The status and headers of the responses of documents, by the documents.
    static RESPONSES: RefCell<HashMap<usize, String>> = RefCell::default();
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

pub(crate) fn remember_response(document: &CppDocument, status: u16, headers: &[libhttp_rust::header::Header]) {
    let mut lines = format!("{status}\n");
    for header in headers {
        let name = String::from_utf8_lossy(&header.name);
        if !is_done_header(&header.name) {
            lines += &format!("{name}:{}\n", String::from_utf8_lossy(&header.value));
        }
    }
    RESPONSES.with_borrow_mut(|responses| responses.insert(document.as_ptr() as usize, lines));
}

fn url_of(vm: &Vm, document: &CppDocument) -> String {
    let url = dom_bindings::document_url(on_main_thread(vm), document.cell());
    url.serialize(liburl_rust::url::ExcludeFragment::No).to_string()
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

fn response_of(document: &CppDocument) -> Option<String> {
    RESPONSES.with_borrow(|responses| responses.get(&(document.as_ptr() as usize)).cloned())
}

/// What a refusal says that another try a little later may not. A page with any other refusal is refused at once.
const IS_BUSY: &[&str] = &[
    fetch::STEPS_ARE_WAITING,
    leftovers::ARE_ONLY_ALIVE,
    workers::BROADCAST_IS_ON_ITS_WAY,
    workers::EVENT_IS_WAITING,
    workers::WORKER_IS_BUSY,
    " under way",
    " on its way",
    " still to be delivered",
    " still to be entangled",
    " still to come",
    " still to run",
    " still arriving",
    " that nothing else refers to",
    " that the engine is reading",
    " that wait for the next frame",
    " whose task is queued",
    "DocumentLoads",
    "ElementResourceLoads",
    "EventIsQueued",
    "FetchController",
    "StepRuns",
    "a body that is read into a Blob or FormData",
    "a module script that did not run yet",
    "is about to load",
];

fn is_busy(refusal: &Refusal) -> bool {
    IS_BUSY.iter().any(|busy| refusal.what.contains(busy))
}

/// The refusals, one to a line.
fn list_of(refusals: &[Refusal]) -> String {
    refusals.iter().map(|refusal| format!("{refusal}\n")).collect()
}

/// Writes the body of a page to a file, compressed and sealed, with the key, the URL and the response of the document
/// beside it.
// FIXME: Hub makes the key of a page and keeps it with its record, and knows the build.
fn write_file(path: &str, body: &[u8], url: &str, response: &str) -> Result<(), String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let header = container::Header {
        release: "test".to_string(),
        commit: "test".to_string(),
        committed_at: 0,
        saved_at: now.map_or(0, |now| now.as_secs()),
        unpacked_size: body.len() as u64,
    };
    let failed = |error: container::Error| format!("{error:?}");
    let key = container::new_key().map_err(failed)?;
    let write = |name: &str, bytes: &[u8]| std::fs::write(name, bytes).map_err(|error| format!("{name}: {error}"));
    write(&format!("{path}.key"), &key)?;
    write(&format!("{path}.address"), url.as_bytes())?;
    write(&format!("{path}.response"), response.as_bytes())?;
    let mut file = std::fs::File::create(path).map_err(|error| error.to_string())?;
    container::write(&mut file, &key, &header, |output| output.push(body)).map_err(failed)
}

/// The body of a page that write_file() wrote.
fn read_file(path: &str) -> Result<Vec<u8>, String> {
    let key = std::fs::read(format!("{path}.key")).map_err(|error| error.to_string())?;
    let key = key.try_into().map_err(|_| "the key has another length".to_string())?;
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut body = Vec::new();
    let read = container::read(&mut file, &key, |chunk| {
        body.extend_from_slice(chunk);
        Ok(())
    });
    read.map(|_| body).map_err(|error| format!("{error:?}"))
}

/// The file of the page that this process was started to load, for a document of the top-level window.
pub(crate) fn file_to_load() -> Option<String> {
    std::env::var("LADYBIRD_LOAD_PAGE").ok().filter(|path| !path.is_empty())
}

/// Loads the page of the file into the document, whose own load is over, and says how it went on standard error.
pub(crate) fn load_page_from_file(vm: &Vm, document: &CppDocument, path: &str) {
    let start = std::time::Instant::now();
    let result = read_file(path)
        .map_err(|error| vec![Refusal::new(error)])
        .and_then(|body| load_page(vm, document, &body));
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    let start = std::time::Instant::now();
    if result.is_ok() && std::env::var_os("LADYBIRD_MEASURE_PAGE").is_some() {
        // SAFETY: The document is live.
        unsafe { web_page_snapshot_update_layout(document.as_ptr()) };
    }
    let first_layout = start.elapsed().as_secs_f64() * 1000.0;
    let report = match result {
        Ok(()) => format!("loaded in {elapsed:.1} ms, first style and layout {first_layout:.1} ms\n"),
        Err(refusals) => format!("not loaded: {}", list_of(&refusals)),
    };
    eprintln!("PAGE SNAPSHOT: {report}");
    let _ = std::fs::write(format!("{path}.load-result"), report);
}

/// Loads the page that this process was started to load into the document. Returns false if the document's own load is not
/// over yet.
#[unsafe(no_mangle)]
pub extern "C" fn web_page_snapshot_load(document: &LentCppCell<cpp_class::Document>) -> bool {
    let vm = document.vm();
    let document = CppDocument::from_lent(document);
    if !dom_bindings::document_is_completely_loaded(on_main_thread(vm), document.cell()) {
        return false;
    }
    if let Some(path) = file_to_load() {
        load_page_from_file(vm, &document, &path);
    }
    true
}

pub(crate) fn restore_css_animations_later(loader: &mut Loader<'_>, element: NodeRef, saved: SavedCssAnimations) {
    page_loader(loader).css_animations.push((element, saved));
}
