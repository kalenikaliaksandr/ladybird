/*
 * Copyright (c) 2021, Tim Flynn <trflynn89@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! IntersectionObserver, https://w3c.github.io/IntersectionObserver/#intersection-observer-interface

use core::cell::RefCell;
use core::ffi::c_void;
use core::ptr::NonNull;
use libweb_rust::dom::bindings::OnMainThread;

use ak::Utf16String;
use libjs_rust::api::{GcRefCell, MarkedVec, Trace, Vm};
use libweb_rust::dom::bindings as dom_bindings;
use libweb_rust::dom::intersection_observation::{self, ObserverView};
use libweb_rust::dom::node::NodeCell;
use libweb_rust::dom::node_class::NodeClassId;

use super::document_intersection_observers::register_intersection_observer;
use super::element_registrations;
use super::intersection_observer_entry::IntersectionObserverEntry;
use crate::bindings::callback::CallbackFunction;
use crate::bindings::conversions::{CppInterface, FrozenArray, WorldArrays};
use crate::bindings::cpp_cell::{CppCell, WeakCppCell};
use crate::bindings::dom_node::{DomNode, wrap_wrappable};
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::BrandedCallContext;
use crate::bindings::world::on_main_thread;
use crate::bindings::{Exception, WebIdlResult};
use crate::dom::document::{CppDocument, WeakCppDocument};
use crate::resize_observer::resize_observation::element_node_cell;
use crate::snapshot::prelude::*;
use libweb_rust::{
    IntersectionObserverMargin, parse_an_intersection_observer_margin, serialize_intersection_observer_margins,
};

unsafe extern "C" {
    /// What observing a target makes the document, which may be null, and the target's own document do.
    fn web_intersection_observer_did_observe(document: *mut c_void, target: *mut c_void);
    fn web_intersection_observer_first_rendering_update(document: *mut c_void) -> u64;
    /// Has the rendering update in flight of the document, which may be null, observe intersections in its layout.
    fn web_intersection_observer_observe_layout_in_flight(document: *mut c_void);
}

/// The active document of the local root of the navigable of `document`, or `document` where it has no navigable.
pub(crate) fn implicit_root_document(cx: impl OnMainThread, document: &CppDocument) -> CppDocument {
    let root = intersection_observation::implicit_root_document(cx, element_node_cell(document.as_cell()));
    // SAFETY: The root is a live Document.
    unsafe { CppDocument::from_raw(root.as_ptr().cast()) }
}

/// A target in [[ObservationTargets]], with the properties of its IntersectionObserverRegistration.
// NB: This implementation deviates from the spec's storage model. target's [[RegisteredIntersectionObservers]] only
//     keeps a strong reference to the observer for lifetime management, while the mutable registration fields live
//     in the observer-side observation target below.
pub(crate) struct ObservationTarget {
    pub(crate) target: WeakCppCell,
    pub(crate) previous_threshold_index: Option<usize>,
    pub(crate) previous_is_intersecting: bool,
    /// The serial number of the first rendering update that observes the target: script that runs beside a rendering
    /// update in flight comes after the whole of it, so what it observes is the next update's.
    pub(crate) first_rendering_update: u64,
}

impl ObservationTarget {
    pub(crate) fn is_target(&self, target: *mut c_void) -> bool {
        self.target.get().is_some_and(|cell| cell.as_ptr() == target)
    }
}

/// The union (double or sequence<double>) of IntersectionObserver.idl.
pub(crate) enum DoubleOrDoubleSequence {
    Double(f64),
    Sequence(Vec<f64>),
}

// https://w3c.github.io/IntersectionObserver/#intersection-observer-init
pub(crate) struct IntersectionObserverInit {
    pub(crate) root: Option<CppInterface>,
    pub(crate) root_margin: Utf16String,
    pub(crate) scroll_margin: Utf16String,
    pub(crate) threshold: DoubleOrDoubleSequence,
    pub(crate) delay: i32,
    pub(crate) track_visibility: bool,
}

// https://w3c.github.io/IntersectionObserver/#intersection-observer-interface
#[derive(Trace)]
pub(crate) struct IntersectionObserver {
    // https://www.w3.org/TR/intersection-observer/#dom-intersectionobserver-callback-slot
    callback: CallbackFunction,

    // https://www.w3.org/TR/intersection-observer/#dom-intersectionobserver-root
    root: Option<CppCell>,

    // https://www.w3.org/TR/intersection-observer/#dom-intersectionobserver-rootmargin
    #[gc(untraced)]
    root_margin: [IntersectionObserverMargin; 4],

    // https://www.w3.org/TR/intersection-observer/#dom-intersectionobserver-scrollmargin
    #[gc(untraced)]
    scroll_margin: [IntersectionObserverMargin; 4],

    // https://www.w3.org/TR/intersection-observer/#dom-intersectionobserver-thresholds
    #[gc(untraced)]
    thresholds: Vec<f64>,
    thresholds_arrays: WorldArrays,

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-delay
    #[gc(untraced)]
    delay: i32,

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-trackvisibility
    #[gc(untraced)]
    track_visibility: bool,

    // https://www.w3.org/TR/intersection-observer/#dom-intersectionobserver-queuedentries-slot
    queued_entries: GcRefCell<Vec<Ref<IntersectionObserverEntry>>>,

    // https://www.w3.org/TR/intersection-observer/#dom-intersectionobserver-observationtargets-slot
    #[gc(untraced = "the targets are referenced weakly")]
    observation_targets: RefCell<Vec<ObservationTarget>>,

    // AD-HOC: This is the document where we've registered the IntersectionObserver.
    #[gc(untraced = "a weak reference holds no cell")]
    document: WeakCppDocument,
}

impl Wrappable for IntersectionObserver {}

pub(crate) fn element_of(target: CppInterface) -> CppCell {
    let element = DomNode::of_wrapper(&target.wrapper(), NodeClassId::Element)
        .expect("the bindings converted the value to an Element");
    // SAFETY: The wrapper keeps the element alive.
    unsafe { CppCell::from_raw(core::ptr::from_ref(element.cell()).cast_mut().cast()) }
}

fn node_of(node: CppInterface) -> CppCell {
    let node =
        DomNode::of_wrapper(&node.wrapper(), NodeClassId::Node).expect("the bindings converted the value to a Node");
    // SAFETY: The wrapper keeps the node alive.
    unsafe { CppCell::from_raw(core::ptr::from_ref(node.cell()).cast_mut().cast()) }
}

impl IntersectionObserver {
    // https://w3c.github.io/IntersectionObserver/#initialize-a-new-intersectionobserver
    fn create_with_implicit_root_document(
        vm: &Vm,
        callback: CallbackFunction,
        options: IntersectionObserverInit,
        implicit_root_document: CppDocument,
    ) -> WebIdlResult<Ref<Self>> {
        // 1. Let this be a new IntersectionObserver object
        // 2. Set this’s internal [[callback]] slot to callback.
        // NOTE: Steps 1 and 2 are handled by creating the IntersectionObserver at the very end of this function.

        // 3. Attempt to parse a margin from options.rootMargin. If a list is returned, set this’s internal [[rootMargin]] slot to that. Otherwise, throw a SyntaxError exception.
        let Some(root_margin) = parse_an_intersection_observer_margin(&options.root_margin) else {
            return Err(Exception::dom(
                "SyntaxError",
                "IntersectionObserver: Cannot parse root margin as a margin.",
            ));
        };

        // 4. Attempt to parse a margin from options.scrollMargin. If a list is returned, set this’s internal [[scrollMargin]] slot to that. Otherwise, throw a SyntaxError exception.
        let Some(scroll_margin) = parse_an_intersection_observer_margin(&options.scroll_margin) else {
            return Err(Exception::dom(
                "SyntaxError",
                "IntersectionObserver: Cannot parse scroll margin as a margin.",
            ));
        };

        // 5. Let thresholds be a list equal to options.threshold.
        let mut thresholds = match options.threshold {
            DoubleOrDoubleSequence::Double(threshold) => vec![threshold],
            DoubleOrDoubleSequence::Sequence(thresholds) => thresholds,
        };

        // 6. If any value in thresholds is less than 0.0 or greater than 1.0, throw a RangeError exception.
        if thresholds.iter().any(|value| *value < 0.0 || *value > 1.0) {
            return Err(Exception::range_error(
                "Threshold values must be between 0.0 and 1.0 inclusive",
            ));
        }

        // 7. Sort thresholds in ascending order.
        thresholds.sort_by(|left, right| left.partial_cmp(right).unwrap_or(core::cmp::Ordering::Equal));

        // 8. If thresholds is empty, append 0 to thresholds.
        if thresholds.is_empty() {
            thresholds.push(0.0);
        }

        // 9. The thresholds attribute getter will return this sorted thresholds list.
        // NOTE: Handled implicitly by passing it into the constructor at the end of this function

        // 10. Let delay be the value of options.delay.
        let mut delay = options.delay;

        // 11. If options.trackVisibility is true and delay is less than 100, set delay to 100.
        if options.track_visibility && delay < 100 {
            delay = 100;
        }

        // 12. Set this’s internal [[delay]] slot to options.delay to delay.
        // 13. Set this’s internal [[trackVisibility]] slot to options.trackVisibility.
        // 14. Return this.
        let root = options.root.map(node_of);
        let document = match &root {
            // SAFETY: The root is a live node, whose node document is live.
            Some(root) => unsafe { CppDocument::from_raw(node_document(root, on_main_thread(vm))) },
            None => implicit_root_document,
        };
        if let Some(root) = &root {
            dom_bindings::note_intersection_observer_root(on_main_thread(vm), element_node_cell(root));
        }
        let observer = allocate(vm, |_| Self {
            callback,
            root,
            root_margin,
            scroll_margin,
            thresholds,
            thresholds_arrays: WorldArrays::default(),
            delay,
            track_visibility: options.track_visibility,
            queued_entries: GcRefCell::default(),
            observation_targets: RefCell::default(),
            document: document.downgrade(vm),
        });
        register_intersection_observer(vm, &document, observer);
        Ok(observer)
    }

    pub(crate) fn construct(
        cx: &BrandedCallContext<'_>,
        callback: CallbackFunction,
        options: IntersectionObserverInit,
    ) -> WebIdlResult<Ref<Self>> {
        let window =
            window_from_global_object(cx.realm().global_object()).expect("IntersectionObserver is exposed to Window");
        // The implicit root is the top-level browsing context's document.
        // FIXME: Where another process hosts that document, the document rooting this process's part of the tree stands
        //        in, so intersections are not clipped by the viewports of the ancestors hosted there.
        // A window whose browsing context is gone (a removed iframe's) has no top-level browsing context either, so its own
        // document stands in. Nothing updates its observations.
        let implicit_root_document = implicit_root_document(cx, &window.associated_document());
        Self::create_with_implicit_root_document(cx.vm(), callback, options, implicit_root_document)
    }

    /// An observer of the document with an implicit root, which the document creates for itself.
    pub(crate) fn create_internal(
        vm: &Vm,
        document: CppDocument,
        callback: CallbackFunction,
        root_margin: Utf16String,
        scroll_margin: Utf16String,
    ) -> Ref<Self> {
        let options = IntersectionObserverInit {
            root: None,
            root_margin,
            scroll_margin,
            threshold: DoubleOrDoubleSequence::Double(0.0),
            delay: 0,
            track_visibility: false,
        };
        let Ok(observer) = Self::create_with_implicit_root_document(vm, callback, options, document) else {
            unreachable!("the margins of an internal observer parse");
        };
        observer
    }

    pub(crate) fn document(&self) -> Option<CppDocument> {
        self.document.get()
    }

    pub(crate) fn observation_targets(&self) -> &RefCell<Vec<ObservationTarget>> {
        &self.observation_targets
    }

    pub(crate) fn thresholds_list(&self) -> &[f64] {
        &self.thresholds
    }

    /// Calls `steps` with what the geometry of the observer's root and targets is computed from.
    pub(crate) fn with_view<R>(&self, steps: impl FnOnce(&ObserverView<'_>) -> R) -> R {
        let document = self.document();
        // SAFETY: The root and the document are live nodes, which the observer and the local keep alive for the call.
        let node = |pointer: *mut c_void| unsafe { &*pointer.cast_const().cast::<NodeCell>() };
        steps(&ObserverView {
            root: self.root.as_ref().map(|root| node(root.as_ptr())),
            document: document.as_ref().map(|document| node(document.as_ptr())),
            root_margin: self.root_margin,
            scroll_margin: self.scroll_margin,
            track_visibility: self.track_visibility,
        })
    }

    /// Whether `matches` answers yes for a target of the observer.
    pub(crate) fn any_target(&self, matches: impl Fn(*mut c_void) -> bool) -> bool {
        self.observation_targets
            .borrow()
            .iter()
            .filter_map(|observed_target| observed_target.target.get())
            .any(|target| matches(target.as_ptr()))
    }

    /// Whether the observer has a target, and `matches` answers yes for its root.
    pub(crate) fn root_of_targets_matches(&self, matches: impl Fn(*mut c_void) -> bool) -> bool {
        !self.observation_targets.borrow().is_empty() && self.root.as_ref().is_some_and(|root| matches(root.as_ptr()))
    }

    pub(crate) fn remove_dead_observation_targets(&self) {
        self.observation_targets
            .borrow_mut()
            .retain(|observed_target| observed_target.target.get().is_some());
    }

    /// Whether the last update of intersection observations found the target intersecting, or nothing if no update has
    /// observed it yet.
    pub(crate) fn target_is_intersecting(&self, target: *mut c_void) -> Option<bool> {
        self.observation_targets
            .borrow()
            .iter()
            .find(|observed_target| observed_target.is_target(target))
            .filter(|observed_target| observed_target.previous_threshold_index.is_some())
            .map(|observed_target| observed_target.previous_is_intersecting)
    }

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-observe
    pub(crate) fn observe(this: &Ref<Self>, cx: &BrandedCallContext<'_>, target: CppInterface) -> WebIdlResult<()> {
        Self::observe_element(this, cx.vm(), &element_of(target));
        Ok(())
    }

    pub(crate) fn observe_element(this: &Ref<Self>, vm: &Vm, target: &CppCell) {
        // Run the observe a target Element algorithm, providing this and target.
        // https://www.w3.org/TR/intersection-observer/#observe-a-target-element
        // 1. If target is in observer’s internal [[ObservationTargets]] slot, return.
        if this
            .observation_targets
            .borrow()
            .iter()
            .any(|observed_target| observed_target.is_target(target.as_ptr()))
        {
            return;
        }

        // 2. Let intersectionObserverRegistration be an IntersectionObserverRegistration record with an observer
        //    property set to observer, a previousThresholdIndex property set to -1, and a previousIsIntersecting
        //    property set to false.
        // NB: This implementation deviates from the spec's storage model. target's
        //     [[RegisteredIntersectionObservers]] only keeps a strong reference to the observer for lifetime
        //     management, while the mutable registration fields live in the observer-side observation target below.
        element_registrations::register_intersection_observer(vm, target, *this);
        let document = this
            .document()
            .map_or(core::ptr::null_mut(), |document| document.as_ptr());

        // 3. Append intersectionObserverRegistration to target’s internal [[RegisteredIntersectionObservers]] slot.
        // NB: Keeping previousThresholdIndex and previousIsIntersecting on the observer-side observation target lets
        //     the update loop read and write them without a second lookup through target’s registered observers.
        //
        // 4. Add target to observer’s internal [[ObservationTargets]] slot.
        this.observation_targets.borrow_mut().push(ObservationTarget {
            target: WeakCppCell::new(vm, target),
            previous_threshold_index: None,
            previous_is_intersecting: false,
            // SAFETY: The document is null or live.
            first_rendering_update: unsafe { web_intersection_observer_first_rendering_update(document) },
        });

        // AD-HOC: Registering an observation changes whether transforms can remain compositor driven. Bring any pending
        //         throttled animation state to a point where compositor eligibility can be updated by the requested frame.
        // SAFETY: The document is null or live, and the cell is a live Element.
        unsafe { web_intersection_observer_did_observe(document, target.as_ptr()) };
    }

    /// Queues the entries of the rendering update whose layout is in flight, which comes before the running script.
    fn observe_layout_in_flight(&self) {
        if self.observation_targets.borrow().is_empty() {
            return;
        }
        let document = self
            .document()
            .map_or(core::ptr::null_mut(), |document| document.as_ptr());
        // SAFETY: The document is null or live, and no slot of the observer is borrowed.
        unsafe { web_intersection_observer_observe_layout_in_flight(document) };
    }

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-unobserve
    pub(crate) fn unobserve(this: &Ref<Self>, cx: &BrandedCallContext<'_>, target: CppInterface) -> WebIdlResult<()> {
        this.observe_layout_in_flight();
        Self::unobserve_element(this, cx.vm(), &element_of(target));
        Ok(())
    }

    pub(crate) fn unobserve_element(this: &Ref<Self>, vm: &Vm, target: &CppCell) {
        // Run the unobserve a target Element algorithm, providing this and target.
        // https://www.w3.org/TR/intersection-observer/#unobserve-a-target-element
        // 1. Remove the IntersectionObserverRegistration record whose observer property is equal to this from target’s internal [[RegisteredIntersectionObservers]] slot, if present.
        element_registrations::unregister_intersection_observer(vm, target, *this);

        // 2. Remove target from this’s internal [[ObservationTargets]] slot, if present
        let mut observation_targets = this.observation_targets.borrow_mut();
        if let Some(index) = observation_targets
            .iter()
            .position(|observed_target| observed_target.is_target(target.as_ptr()))
        {
            observation_targets.remove(index);
        }
    }

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-disconnect
    pub(crate) fn disconnect(this: &Ref<Self>, cx: &BrandedCallContext<'_>) -> WebIdlResult<()> {
        this.observe_layout_in_flight();

        // For each target in this’s internal [[ObservationTargets]] slot:
        // 1. Remove the IntersectionObserverRegistration record whose observer property is equal to this from target’s internal
        //    [[RegisteredIntersectionObservers]] slot.
        // 2. Remove target from this’s internal [[ObservationTargets]] slot.
        let observation_targets = core::mem::take(&mut *this.observation_targets.borrow_mut());
        for observed_target in &observation_targets {
            if let Some(target) = observed_target.target.get() {
                element_registrations::unregister_intersection_observer(cx.vm(), &target, *this);
            }
        }
        Ok(())
    }

    // https://www.w3.org/TR/intersection-observer/#dom-intersectionobserver-takerecords
    pub(crate) fn take_records<'vm>(
        &self,
        cx: &BrandedCallContext<'vm>,
    ) -> WebIdlResult<MarkedVec<'vm, Ref<IntersectionObserverEntry>>> {
        self.observe_layout_in_flight();
        Ok(self.take_queued_entries(cx.vm()))
    }

    pub(crate) fn take_queued_entries<'vm>(&self, vm: &'vm Vm) -> MarkedVec<'vm, Ref<IntersectionObserverEntry>> {
        // 1. Let queue be a copy of this’s internal [[QueuedEntries]] slot.
        let queue = MarkedVec::new(vm);
        let mut queued_entries = self.queued_entries.borrow_mut(vm);
        for entry in queued_entries.iter() {
            queue.push(*entry);
        }

        // 2. Clear this’s internal [[QueuedEntries]] slot.
        queued_entries.clear();

        // 3. Return queue.
        queue
    }

    pub(crate) fn queue_entry(&self, vm: &Vm, entry: Ref<IntersectionObserverEntry>) {
        self.queued_entries.borrow_mut(vm).push(entry);
    }

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-root
    pub(crate) fn root(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<Option<CppInterface>> {
        Ok(self.root.as_ref().map(|root| {
            let root = NonNull::new(root.as_ptr()).expect("a root is a node");
            // SAFETY: The observer keeps its root alive, an Element or a Document, which is a
            //         Bindings::GCAllocatedWrappable.
            unsafe { CppInterface::from_wrapper(wrap_wrappable(cx, root)) }
        }))
    }

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-rootmargin
    pub(crate) fn root_margin(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        // On getting, return the result of serializing the elements of [[rootMargin]] space-separated, where pixel
        // lengths serialize as the numeric value followed by "px", and percentages serialize as the numeric value
        // followed by "%". Note that this is not guaranteed to be identical to the options.rootMargin passed to the
        // IntersectionObserver constructor. If no rootMargin was passed to the IntersectionObserver
        // constructor, the value of this attribute is "0px 0px 0px 0px".
        Ok(serialize_intersection_observer_margins(&self.root_margin))
    }

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-scrollmargin
    pub(crate) fn scroll_margin(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        // On getting, return the result of serializing the elements of [[scrollMargin]] space-separated, where pixel
        // lengths serialize as the numeric value followed by "px", and percentages serialize as the numeric value
        // followed by "%". Note that this is not guaranteed to be identical to the options.scrollMargin passed to the
        // IntersectionObserver constructor. If no scrollMargin was passed to the IntersectionObserver
        // constructor, the value of this attribute is "0px 0px 0px 0px".
        Ok(serialize_intersection_observer_margins(&self.scroll_margin))
    }

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-thresholds
    pub(crate) fn thresholds(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<FrozenArray> {
        self.thresholds_arrays
            .get_or_create(cx, || FrozenArray::from_values(cx, self.thresholds.clone()))
    }

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-delay
    pub(crate) fn delay(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<i32> {
        Ok(self.delay)
    }

    // https://w3c.github.io/IntersectionObserver/#dom-intersectionobserver-trackvisibility
    pub(crate) fn track_visibility(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<bool> {
        Ok(self.track_visibility)
    }

    /// Invokes [[callback]] with the queue as the first argument, the observer as the second argument, and the
    /// observer as the callback this value, reporting the exception that it throws.
    pub(crate) fn invoke_callback(this: Ref<Self>, vm: &Vm, queue: &MarkedVec<'_, Ref<IntersectionObserverEntry>>) {
        // NOTE: This does not follow the spec as written precisely, but this is the
        // same thing we do elsewhere and there is a WPT test that relies on this.
        this.callback.invoke_and_report(vm, this, (queue, this));
    }
}

fn node_document(node: &CppCell, cx: impl OnMainThread) -> *mut c_void {
    let cell = element_node_cell(node);
    let document = dom_bindings::owner_document(cx, cell);
    core::ptr::from_ref(document.as_ref().map_or(cell, |document| document.cell()))
        .cast_mut()
        .cast()
}

/// https://www.w3.org/TR/intersection-observer/#intersectionobserverregistration
#[derive(Snapshot, Trace)]
struct SavedObservationTarget {
    #[snapshot("target")]
    target: SavedElementRef,
    #[snapshot("previousThresholdIndex")]
    previous_threshold_index: Option<usize>,
    #[snapshot("previousIsIntersecting")]
    previous_is_intersecting: bool,
}

/// https://www.w3.org/TR/intersection-observer/#intersection-observer-interface
#[derive(Snapshot, Trace)]
pub(crate) struct SavedIntersectionObserver {
    #[snapshot("[[callback]]")]
    callback: CallbackFunction,
    #[snapshot("root")]
    root: Option<SavedNodeRef>,
    #[snapshot("[[rootMargin]]")]
    root_margin: Vec<(bool, f64)>,
    #[snapshot("[[scrollMargin]]")]
    scroll_margin: Vec<(bool, f64)>,
    #[snapshot("thresholds")]
    thresholds: Vec<f64>,
    #[snapshot("[[delay]]")]
    delay: i32,
    #[snapshot("[[trackVisibility]]")]
    track_visibility: bool,
    #[snapshot("[[ObservationTargets]]")]
    targets: Vec<SavedObservationTarget>,
}

fn margins_of_snapshot(margins: Vec<(bool, f64)>) -> Result<[IntersectionObserverMargin; 4], Refusal> {
    let margins: Vec<_> = margins
        .into_iter()
        .map(|(is_percentage, value)| IntersectionObserverMargin::of_snapshot(is_percentage, value))
        .collect();
    <[_; 4]>::try_from(margins).map_err(|_| Refusal::damaged("an IntersectionObserver has not four margins"))
}

impl SavedInterface for IntersectionObserver {
    type Saved = SavedIntersectionObserver;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        let Self {
            callback,
            root,
            root_margin,
            scroll_margin,
            thresholds,
            thresholds_arrays: lost!("that observer.thresholds is still the same array"),
            delay,
            track_visibility,
            queued_entries,
            observation_targets,
            document: made_again!("that of the page"),
        } = self;
        if !queued_entries.borrow().is_empty() {
            writer.refuse_for_now("entries of an IntersectionObserver that are still to be delivered");
        }
        SavedIntersectionObserver {
            callback: callback.clone(),
            // SAFETY: The root is a node.
            root: root.as_ref().map(|root| unsafe { SavedNodeRef::of_cell(root) }),
            root_margin: root_margin
                .iter()
                .map(IntersectionObserverMargin::to_snapshot)
                .collect(),
            scroll_margin: scroll_margin
                .iter()
                .map(IntersectionObserverMargin::to_snapshot)
                .collect(),
            thresholds: thresholds.clone(),
            delay: *delay,
            track_visibility: *track_visibility,
            targets: observation_targets
                .borrow()
                .iter()
                .filter_map(|target| {
                    Some(SavedObservationTarget {
                        // SAFETY: Targets are elements.
                        target: unsafe { SavedNodeRef::of_cell(&target.target.get()?) }.into(),
                        previous_threshold_index: target.previous_threshold_index,
                        previous_is_intersecting: target.previous_is_intersecting,
                    })
                })
                .collect(),
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        let vm = loader.vm();
        let document = document_of_page(loader);
        Ok(Self {
            callback: saved.callback,
            root: saved.root.map(SavedNodeRef::to_cell),
            root_margin: margins_of_snapshot(saved.root_margin)?,
            scroll_margin: margins_of_snapshot(saved.scroll_margin)?,
            thresholds: saved.thresholds,
            thresholds_arrays: WorldArrays::default(),
            delay: saved.delay,
            track_visibility: saved.track_visibility,
            queued_entries: GcRefCell::default(),
            observation_targets: RefCell::new(
                saved
                    .targets
                    .into_iter()
                    .map(|target| ObservationTarget {
                        target: WeakCppCell::new(vm, &target.target.to_cell()),
                        previous_threshold_index: target.previous_threshold_index,
                        previous_is_intersecting: target.previous_is_intersecting,
                        first_rendering_update: 0,
                    })
                    .collect(),
            ),
            document: document.downgrade(vm),
        })
    }

    fn after_load(this: Ref<Self>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Observers, move |loader| {
            let vm = loader.vm();
            let document = document_of_page(loader);
            if let Some(root) = &this.root {
                dom_bindings::note_intersection_observer_root(on_main_thread(vm), element_node_cell(root));
            }
            register_intersection_observer(vm, &document, this);
            // SAFETY: The document is live.
            let first_rendering_update = unsafe { web_intersection_observer_first_rendering_update(document.as_ptr()) };
            let mut targets = Vec::new();
            for target in this.observation_targets.borrow_mut().iter_mut() {
                target.first_rendering_update = first_rendering_update;
                targets.extend(target.target.get());
            }
            for target in targets {
                element_registrations::register_intersection_observer(vm, &target, this);
                // SAFETY: The document and the target are live.
                unsafe { web_intersection_observer_did_observe(document.as_ptr(), target.as_ptr()) };
            }
            Ok(())
        });
        Ok(())
    }
}

impl IntersectionObserver {
    /// Whether script made the observer, rather than the document for itself.
    pub(crate) fn is_of_script(&self) -> bool {
        libjs_rust::api::snapshot::class_of(self.callback.callback_object()).id
            != libjs_rust::api::snapshot::ClassId::CapturingNativeFunction
    }
}

impl IntersectionObserver {
    pub(crate) fn realm_for_snapshot(&self) -> Option<libjs_rust::api::Gc<libjs_rust::api::Realm>> {
        Some(self.document.get()?.relevant_settings_object().realm())
    }
}
