/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Paint timing, https://w3c.github.io/paint-timing/

use core::cell::{Cell, RefCell};
use std::collections::HashMap;

use ak::Utf16String;
use libcompositing_rust::css_pixels::CssPixelRect;
use libjs_rust::api::{DeferGc, EmbedderCell, EmbedderClass, EmbedderValue, Gc, GcRefCell, MarkedVec, Trace, Vm};
use libsnapshot_rust::SnapshotInParts;
use libweb_rust::dom::node::NodeCell;
use libweb_rust::html::decoded_image::DecodedImageDataRef;
use libweb_rust::paint_timing::{
    PaintedContent, append_to_set_of_elements_with_rendered_text, elements_with_available_images,
    elements_with_rendered_text, is_reportable_in_snapshot, paint_timing_frame, root_is,
    stop_noting_text_for_first_paint, text_may_await_first_paint, url_of_available_image,
};

use crate::bindings::cpp_cell::{CppCell, LentCppCell, WeakCppCell, cpp_class};
use crate::bindings::global_object::{CppWindow, window_from_global_object};
use crate::bindings::realm_data::realm_data;
use crate::bindings::world::on_main_thread;
use crate::css::image_resources::background_images_told_to_paint_timing;
use crate::dom::document::{CppDocument, WeakCppDocument, document_of};
use crate::dom::element::CppElement;
use crate::largest_contentful_paint::largest_contentful_paint::{
    LargestContentfulPaintCandidate, SavedLargestContentfulPaintCandidate, report_largest_contentful_paint,
};
use crate::paint_timing::paint_timing_mixin::PaintTimingInfo;
use crate::paint_timing::performance_paint_timing::PerformancePaintTiming;
use crate::performance_timeline::performance_entry::AnyPerformanceEntry;
use crate::performance_timeline::performance_timeline::PerformanceTimeline;
use crate::resize_observer::resize_observation::element_node_cell;
use crate::snapshot::prelude::*;

/// https://html.spec.whatwg.org/multipage/images.html#image-request
/// NB: What paint timing needs to know about an image request.
#[derive(Clone, Default, Trace)]
pub(crate) struct ImageRequestInfo {
    pub(crate) url: Utf16String,
    /// https://html.spec.whatwg.org/multipage/images.html#img-req-data
    /// NB: The natural dimensions of the image data, which an image request has once it is available.
    pub(crate) natural_size: Option<(f64, f64)>,
}

/// https://w3c.github.io/paint-timing/#pending-image-record
#[derive(Clone, Trace)]
pub(crate) struct PendingImageRecord {
    /// element, an Element
    pub(crate) element: CppCell,
    /// request, an image request
    pub(crate) request: ImageRequestInfo,
    /// loadTime, a DOMHighResTimeStamp
    pub(crate) load_time: f64,
}

/// An element whose first owned text nodes were painted, and the union of the client rects of those.
#[derive(Clone, Trace)]
pub(crate) struct PaintedTextNode {
    pub(crate) element: CppCell,
    #[gc(untraced = "holds no cells")]
    pub(crate) rect: CssPixelRect,
}

/// The paint timing state of a document.
#[derive(SnapshotInParts, Trace)]
pub(crate) struct DocumentPaintTimingState {
    /// NB: The state lives with the realm of the document's Window, which a new document can take over.
    #[snapshot(made_again = "with the realm")]
    document: WeakCppDocument,
    /// https://w3c.github.io/paint-timing/#set-of-previously-reported-paints
    /// Each Document has a set of previously reported paints, which is an ordered set of strings, initially empty.
    /// NB: Only "first-paint" and "first-contentful-paint" are ever appended to it.
    #[snapshot(in_part = "SavedPaintTiming: first-paint is reported")]
    reported_first_paint: Cell<bool>,
    #[snapshot(in_part = "SavedPaintTiming: first-contentful-paint is reported")]
    reported_first_contentful_paint: Cell<bool>,
    /// https://w3c.github.io/paint-timing/#images-pending-rendering
    /// Each Document has an images pending rendering, which is a list of pending image records, initially empty.
    #[snapshot(in_part = "SavedPaintTiming: images that finished loading")]
    images_pending_rendering: GcRefCell<Vec<PendingImageRecord>>,
    /// https://w3c.github.io/largest-contentful-paint/#current-largest-contentful-paint-candidate
    /// A current largest contentful paint candidate, a largest contentful paint candidate or null, initially null.
    #[gc(untraced = "the reference to the element is weak")]
    #[snapshot(in_part = "SavedPaintTiming: current largest contentful paint candidate")]
    pub(crate) current_largest_contentful_paint_candidate: RefCell<Option<LargestContentfulPaintCandidate>>,
    /// The images that had finished loading when the page was saved.
    #[gc(untraced = "the references to the elements are weak")]
    #[snapshot(in_part = "SavedPaintTiming: images that finished loading")]
    images_of_saved_page: RefCell<Vec<ImageOfSavedPage>>,
}

struct ImageOfSavedPage {
    element: WeakCppCell,
    url: Utf16String,
    /// The request and loadTime of the record that the image has among the images pending rendering, if it has one.
    pending: Option<(ImageRequestInfo, f64)>,
    /// Whether the image is still to finish loading once more, as it was not in the page's file.
    finishes_again: bool,
}

static DOCUMENT_PAINT_TIMING_STATE_CLASS: EmbedderClass<DocumentPaintTimingState> =
    EmbedderClass::new("DocumentPaintTimingState");

impl EmbedderValue for DocumentPaintTimingState {
    const CLASS: &'static EmbedderClass<Self> = &DOCUMENT_PAINT_TIMING_STATE_CLASS;
}

pub(crate) type DocumentPaintTimingStateRef = Gc<EmbedderCell<DocumentPaintTimingState>>;

/// The paint timing state of `document`, whose Window is `window`.
fn paint_timing_state(vm: &Vm, window: &CppWindow, document: &CppDocument) -> DocumentPaintTimingStateRef {
    let data = realm_data(vm, window.realm());
    if let Some(state) = data.paint_timing_state.get()
        && state
            .document
            .get()
            .is_some_and(|state_document| state_document.as_ptr() == document.as_ptr())
    {
        return state;
    }
    let state = DOCUMENT_PAINT_TIMING_STATE_CLASS.allocate(vm, |_| DocumentPaintTimingState {
        document: document.downgrade(vm),
        reported_first_paint: Cell::new(false),
        reported_first_contentful_paint: Cell::new(false),
        images_pending_rendering: GcRefCell::default(),
        current_largest_contentful_paint_candidate: RefCell::default(),
        images_of_saved_page: RefCell::default(),
    });
    data.paint_timing_state.set(Some(state));
    state
}

impl DocumentPaintTimingState {
    fn add_pending_image_record(&self, vm: &Vm, element: CppCell, request: ImageRequestInfo, load_time: f64) {
        self.images_pending_rendering.borrow_mut(vm).push(PendingImageRecord {
            element,
            request,
            load_time,
        });
    }
}

impl ImageOfSavedPage {
    fn is(&self, element: &CppCell, url: &Utf16String) -> bool {
        self.url == *url
            && self
                .element
                .get()
                .is_some_and(|other| other.as_ptr() == element.as_ptr())
    }
}

// NB: A Window can outlive a document it served, such as the initial about:blank one, whose window() still returns it.
//     Only the document the Window serves now keeps the state of the Window's realm, so another one records nothing.
fn window_serves(window: &CppWindow, document: &CppDocument) -> bool {
    window.associated_document().as_ptr() == document.as_ptr()
}

/// Whether the Window has dispatched a scroll event or an input event, after which largest contentful paint reports
/// nothing.
pub(crate) fn has_dispatched_scroll_or_input_event(vm: &Vm, window: &CppWindow) -> bool {
    window.state().has_dispatched_scroll_event() || window.event_timing_state(vm).has_dispatched_input_event()
}

// NB: Largest contentful paint is the only user of the images pending rendering and of the text nodes that are
//     painted, and it reports nothing once the window has dispatched a scroll event or an input event. A document has a
//     Window only where it has a browsing context.
// FIXME: Keep tracking these for element timing, once it is implemented.
fn window_tracking_painted_images_and_text(vm: &Vm, document: &CppDocument) -> Option<CppWindow> {
    document
        .window()
        .filter(|window| !has_dispatched_scroll_or_input_event(vm, window))
}

/// https://w3c.github.io/paint-timing/#process-an-image-that-finished-loading
pub(crate) fn process_an_image_that_finished_loading(
    element: &NodeCell,
    url: Utf16String,
    image_data: Option<DecodedImageDataRef>,
) {
    let vm = Vm::of_this_thread();
    // 1. Let root be element's root.
    // 2. If root is not a Document, return.
    // NB: The only Document that can be the root of an element is its node document.
    let root = document_of(vm, element);
    if !root_is(on_main_thread(vm), element, element_node_cell(root.as_cell())) {
        return;
    }

    // OPTIMIZATION: An image that nothing would report once it is painted is not recorded.
    let Some(window) = window_tracking_painted_images_and_text(vm, &root).filter(|window| window_serves(window, &root))
    else {
        return;
    };

    let state = paint_timing_state(vm, &window, &root);
    let element = CppCell::of_node(element);
    let mut images_of_saved_page = state.images_of_saved_page.borrow_mut();
    if let Some(image) = images_of_saved_page
        .iter_mut()
        .find(|image| image.finishes_again && image.is(&element, &url))
    {
        image.finishes_again = false;
        if let Some((request, load_time)) = image.pending.take() {
            state.add_pending_image_record(vm, element, request, load_time);
        }
        return;
    }

    let natural_size = image_data.and_then(DecodedImageDataRef::natural_dimensions);
    // 3. Let now be the current high resolution time given element's relevant global object.
    let now = window.relevant_settings_object().current_high_resolution_time();

    // 4. Let record be a pending image record with element element, request imageRequest and loadTime now.
    // 5. Add record to root's images pending rendering.
    state.add_pending_image_record(vm, element, ImageRequestInfo { url, natural_size }, now);
}

// https://w3c.github.io/paint-timing/#mark-paint-timing
fn mark_paint_timing(vm: &Vm, document: &CppDocument) {
    let cx = on_main_thread(vm);
    // 1. If the document's browsing context is not paint-timing eligible, return.
    // NB: We configure every nested browsing context to report paint timing, so every browsing context is eligible.
    let Some(window) = document.window().filter(|window| window_serves(window, document)) else {
        return;
    };
    let document_cell = element_node_cell(document.as_cell());
    let state = paint_timing_state(vm, &window, document);

    // OPTIMIZATION: Nothing reports the images and text nodes that are painted from now on.
    let tracks_images_and_text = !has_dispatched_scroll_or_input_event(vm, &window);
    if !tracks_images_and_text {
        state.images_pending_rendering.borrow_mut(vm).clear();
        stop_noting_text_for_first_paint(cx, document_cell);
    }

    // OPTIMIZATION: The layout knows without being asked whether it noted any text row since the last frame, so a frame
    //               that made none and changed no text asks nothing about text.
    let (text_is_pending, may_have_noted_text) = text_may_await_first_paint(cx, document_cell);
    let may_have_noted_text = tracks_images_and_text && may_have_noted_text;

    // OPTIMIZATION: Nothing below reports anything once first paint and first contentful paint have been reported,
    //               unless an image or a text node may be painted for the first time.
    if state.reported_first_paint.get()
        && state.reported_first_contentful_paint.get()
        && state.images_pending_rendering.borrow().is_empty()
        && !text_is_pending
        && !may_have_noted_text
    {
        return;
    }

    // 2. Let paintTimingInfo be a new paint timing info, whose rendering update end time is the current high
    //    resolution time given document's relevant global object.
    let paint_timing_info = PaintTimingInfo {
        rendering_update_end_time: window.relevant_settings_object().current_high_resolution_time(),
        implementation_defined_presentation_time: None,
    };

    // 3. Let paintedImages be a new ordered set
    let painted_images = MarkedVec::new(vm);

    // 4. Let paintedTextNodes be a new ordered set
    // NB: The layout answers which text nodes are painted for the first time below.

    // AD-HOC: An image whose element left the document is never painted.
    // NB: An element is connected and in the document exactly where the document is its shadow-including ancestor.
    state.images_pending_rendering.borrow_mut(vm).retain(|record| {
        libweb_rust::dom::bindings::is_shadow_including_inclusive_ancestor_of(
            cx,
            document_cell,
            element_node_cell(&record.element),
        )
    });

    // NB: The render state answers at once whether the boxes of the images and the text nodes below are paintable, and
    //     what the document paints for first paint and first contentful paint, which it looks at once for both and not
    //     at all once both have been reported.
    let records = MarkedVec::new(vm);
    records.extend_from_slice(&state.images_pending_rendering.borrow());
    let records = records.values();
    let image_elements: Vec<&NodeCell> = records
        .iter()
        .map(|record| element_node_cell(&record.element))
        .collect();
    let frame = paint_timing_frame(
        cx,
        document_cell,
        &image_elements,
        may_have_noted_text,
        PaintedContent {
            has_non_default_content: state.reported_first_paint.get(),
            has_contentful_content: state.reported_first_contentful_paint.get(),
        },
    );

    // 5. For each record in doc's images pending rendering list:
    let mut record_index = 0;
    state.images_pending_rendering.borrow_mut(vm).retain(|record| {
        // 1. If record's request is available and ready to be painted, then run the following steps:
        let paintable = frame.paintable_images[record_index];
        record_index += 1;
        if !paintable {
            return true;
        }

        // 1. Append record to paintedImages.
        painted_images.push(record.clone());

        // 2. Remove record from doc's images pending rendering list.
        false
    });

    // NB: The layout appended the text nodes painted for the first time to the sets of owned text nodes of their
    //     elements, and steps 6.1 to 6.4.
    let painted_text_nodes = MarkedVec::new(vm);
    for &(element, rect) in &frame.painted_text_nodes {
        painted_text_nodes.push(PaintedTextNode {
            // SAFETY: The element is live, as nothing ran since the layout found it.
            element: unsafe { CppCell::from_raw(core::ptr::from_ref(element.cell()).cast_mut().cast()) },
            rect,
        });
    }

    // 7. Let reportedPaints be the document's set of previously reported paints.
    // FIXME: 8. Let frameTimingInfo be document's current frame timing info.
    // FIXME: 9. Set document's current frame timing info to null.

    // 10. Let flushPaintTimings be the following steps:
    let flush_paint_timings = || {
        // 1. If reportedPaints does not contain "first-paint", and the user agent is configured to mark first paint,
        //    then report paint timing given document, "first-paint", and paintTimingInfo.
        // NOTE: First paint excludes the default background paint, but includes non-default background paint.
        if !state.reported_first_paint.get() && frame.painted_content.has_non_default_content {
            report_paint_timing(vm, &window, &state, "first-paint", paint_timing_info);
        }

        // 2. If document should report first contentful paint, then:
        // https://w3c.github.io/paint-timing/#should-report-first-contentful-paint
        //   1. If document's set of previously reported paints contains "first-contentful-paint", then return false.
        //   2. If document contains at least one element that is both paintable and contentful, then return true.
        //   3. Otherwise, return false.
        if !state.reported_first_contentful_paint.get() && frame.painted_content.has_contentful_content {
            // 1. Report paint timing given document, "first-contentful-paint", and paintTimingInfo.
            report_paint_timing(vm, &window, &state, "first-contentful-paint", paint_timing_info);
        }

        // 3. Report largest contentful paint given document, paintTimingInfo, paintedImages and paintedTextNodes.
        if !painted_images.is_empty() || !painted_text_nodes.is_empty() {
            report_largest_contentful_paint(
                vm,
                document,
                &window,
                &state,
                paint_timing_info,
                &painted_images.values(),
                &painted_text_nodes.values(),
            );
        }

        // FIXME: 4. Report element timing given document, paintTimingInfo, paintedImages and paintedTextNodes.
        // FIXME: 5. If frameTimingInfo is not null, then queue a long animation frame entry given document,
        //           frameTimingInfo, and paintTimingInfo.
    };

    // 11. If the user-agent does not support implementation-defined presentation times, call flushPaintTimings and
    //     return.
    // NB: The frame is presented by another process, which does not report back when it was presented.
    flush_paint_timings();
}

/// https://w3c.github.io/paint-timing/#mark-paint-timing
#[unsafe(no_mangle)]
pub extern "C" fn web_rust_paint_timing_mark_paint_timing(document: &LentCppCell<cpp_class::Document>) {
    mark_paint_timing(document.vm(), &CppDocument::from_lent(document));
}

/// Whether the document has reported its first contentful paint, or else its first paint.
#[unsafe(no_mangle)]
pub extern "C" fn web_rust_paint_timing_has_reported_paint(
    document: &LentCppCell<cpp_class::Document>,
    contentful: bool,
) -> bool {
    let vm = document.vm();
    let document = CppDocument::from_lent(document);
    document
        .window()
        .filter(|window| window_serves(window, &document))
        .is_some_and(|window| {
            let state = paint_timing_state(vm, &window, &document);
            if contentful {
                state.reported_first_contentful_paint.get()
            } else {
                state.reported_first_paint.get()
            }
        })
}

// https://w3c.github.io/paint-timing/#report-paint-timing
fn report_paint_timing(
    vm: &Vm,
    window: &CppWindow,
    state: &DocumentPaintTimingState,
    paint_type: &str,
    paint_timing_info: PaintTimingInfo,
) {
    // 1. Create a new PerformancePaintTiming object newEntry with document's relevant realm and set its attributes as
    //    follows:
    //    1. Set newEntry's name attribute to paintType.
    //    2. Set newEntry's entryType attribute to "paint".
    //    3. Set newEntry's startTime attribute to the default paint timestamp given paintTimingInfo.
    //    4. Set newEntry's duration attribute to 0.
    // 2. Set newEntry's paint timing info to paintTimingInfo.
    let new_entry = AnyPerformanceEntry::PerformancePaintTiming(PerformancePaintTiming::create(
        vm,
        Utf16String::from_utf8(paint_type),
        paint_timing_info,
    ));

    // 3. Queue newEntry in document's relevant realm.
    let timeline = PerformanceTimeline::of(vm, window.realm());
    timeline.queue_performance_entry(vm, &new_entry);
    timeline.add_performance_entry(vm, &new_entry, false);

    // 4. Append paintType to document's set of previously reported paints.
    if paint_type == "first-paint" {
        state.reported_first_paint.set(true);
    } else {
        state.reported_first_contentful_paint.set(true);
    }
}

/// https://w3c.github.io/paint-timing/#exposed-for-paint-timing
/// NB: Given a null document, unless one is given.
pub(crate) fn is_exposed_for_paint_timing(node: &CppCell, document: Option<&CppDocument>) -> bool {
    let cx = on_main_thread(Vm::of_this_thread());
    let element = element_node_cell(node);
    // NB: Only elements can be exposed for paint timing.
    if libweb_rust::dom::bindings::node_type(cx, element) != 1 {
        return false;
    }

    // 1. If element is not connected, return false.
    if !libweb_rust::dom::bindings::is_connected(cx, element) {
        return false;
    }

    // 2. If document is null, let document be element's relevant settings object's relevant global object's associated
    //    document.
    let document = match document {
        Some(document) => document.clone(),
        None => {
            // SAFETY: The node is a live Element.
            let element = unsafe { CppElement::from_raw(node.as_ptr()) };
            let global_object = element.relevant_settings_object().global_object();
            let Some(window) = window_from_global_object(global_object) else {
                return false;
            };
            window.associated_document()
        }
    };

    // 3. If document is not fully active, return false.
    if !document.is_fully_active() {
        return false;
    }

    // 4. If element's root is not equal to document, return false.
    if !root_is(cx, element, element_node_cell(document.as_cell())) {
        return false;
    }

    // 5. Return true.
    true
}

/// What the document of a window keeps so that it reports each paint once.
#[derive(Snapshot, Trace)]
pub(crate) struct SavedPaintTiming {
    /// https://w3c.github.io/largest-contentful-paint/#has-dispatched-scroll-event
    #[snapshot("has dispatched scroll event")]
    has_dispatched_scroll_event: bool,
    /// https://w3c.github.io/paint-timing/#set-of-previously-reported-paints
    #[snapshot("first-paint is reported")]
    reported_first_paint: bool,
    #[snapshot("first-contentful-paint is reported")]
    reported_first_contentful_paint: bool,
    #[snapshot("current largest contentful paint candidate")]
    current_largest_contentful_paint_candidate: Option<SavedLargestContentfulPaintCandidate>,
    // NB: The rest is empty once largest contentful paint reports nothing more.
    #[snapshot("images that finished loading")]
    images: Vec<SavedFinishedImage>,
    /// https://w3c.github.io/paint-timing/#set-of-elements-with-rendered-text
    #[snapshot("set of elements with rendered text")]
    elements_with_rendered_text: Vec<SavedElementRef>,
}

#[derive(Snapshot, Trace)]
struct SavedFinishedImage {
    #[snapshot("element")]
    element: SavedElementRef,
    #[snapshot("URL")]
    url: Utf16String,
    /// https://w3c.github.io/paint-timing/#pending-image-record
    #[snapshot("pending image record")]
    pending: Option<SavedPendingImageRecord>,
}

#[derive(Snapshot, Trace)]
struct SavedPendingImageRecord {
    #[snapshot("natural size")]
    natural_size: Option<(f64, f64)>,
    #[snapshot("loadTime")]
    load_time: f64,
}

impl SavedPaintTiming {
    pub(crate) fn of(writer: &mut Writer<'_>, window: &CppWindow) -> Self {
        let vm = writer.vm();
        let document = window.associated_document();
        let state = paint_timing_state(vm, window, &document);
        let may_report_images_and_text = !has_dispatched_scroll_or_input_event(vm, window);
        Self {
            has_dispatched_scroll_event: window.state().has_dispatched_scroll_event(),
            reported_first_paint: state.reported_first_paint.get(),
            reported_first_contentful_paint: state.reported_first_contentful_paint.get(),
            current_largest_contentful_paint_candidate: state
                .current_largest_contentful_paint_candidate
                .borrow()
                .as_ref()
                .map(LargestContentfulPaintCandidate::saved),
            images: if may_report_images_and_text {
                saved_images(writer, &document, &state)
            } else {
                Vec::new()
            },
            elements_with_rendered_text: if may_report_images_and_text {
                elements_with_rendered_text(on_main_thread(vm), element_node_cell(document.as_cell()))
                    .into_iter()
                    .map(Into::into)
                    .collect()
            } else {
                Vec::new()
            },
        }
    }

    /// Makes the state again before the first rendering update of the page.
    pub(crate) fn restore(self, vm: &Vm, _: &DeferGc<'_>, window: &CppWindow) {
        let cx = on_main_thread(vm);
        let state = paint_timing_state(vm, window, &window.associated_document());
        if self.has_dispatched_scroll_event {
            window.state().set_has_dispatched_scroll_event();
        }
        state.reported_first_paint.set(self.reported_first_paint);
        state
            .reported_first_contentful_paint
            .set(self.reported_first_contentful_paint);
        *state.current_largest_contentful_paint_candidate.borrow_mut() = self
            .current_largest_contentful_paint_candidate
            .map(|candidate| LargestContentfulPaintCandidate::of_saved(vm, candidate));
        for element in self.elements_with_rendered_text {
            append_to_set_of_elements_with_rendered_text(cx, element.0.cell());
        }
        for SavedFinishedImage { element, url, pending } in self.images {
            let mut pending = pending.map(
                |SavedPendingImageRecord {
                     natural_size,
                     load_time,
                 }| {
                    let request = ImageRequestInfo {
                        url: url.clone(),
                        natural_size,
                    };
                    (request, load_time)
                },
            );
            let is_available = url_of_available_image(cx, element.0.cell()).as_ref() == Some(&url);
            if is_available && let Some((request, load_time)) = pending.take() {
                state.add_pending_image_record(vm, element.to_cell(), request, load_time);
            }
            state.images_of_saved_page.borrow_mut().push(ImageOfSavedPage {
                element: WeakCppCell::new(vm, &element.to_cell()),
                url,
                pending,
                finishes_again: !is_available,
            });
        }
    }
}

fn saved_images(
    writer: &mut Writer<'_>,
    document: &CppDocument,
    state: &DocumentPaintTimingState,
) -> Vec<SavedFinishedImage> {
    let cx = on_main_thread(writer.vm());
    let document_cell = element_node_cell(document.as_cell());
    let pending_record = |request: &ImageRequestInfo, load_time| SavedPendingImageRecord {
        natural_size: request.natural_size,
        load_time,
    };
    // NB: The images of a loaded page finish loading in another order, so the order of its file counts.
    let of_saved_page = state.images_of_saved_page.borrow();
    let of_saved_page = of_saved_page.iter().filter_map(|image| {
        let pending = image.pending.as_ref();
        let pending = pending.map(|(request, load_time)| pending_record(request, *load_time));
        Some((image.element.get()?, image.url.clone(), pending))
    });
    let pending_rendering = state.images_pending_rendering.borrow();
    let pending_rendering = pending_rendering.iter().map(|record| {
        let pending = pending_record(&record.request, record.load_time);
        (record.element.clone(), record.request.url.clone(), Some(pending))
    });
    let of_elements = elements_with_available_images(cx, document_cell)
        .into_iter()
        .map(|(element, url)| (CppCell::of_node(element.cell()), url, None));
    let of_backgrounds = background_images_told_to_paint_timing(writer, document)
        .into_iter()
        .map(|(element, url)| (element, url, None));

    let mut images: Vec<(CppCell, Utf16String, Option<SavedPendingImageRecord>)> = Vec::new();
    let mut known = HashMap::new();
    for (element, url, pending) in of_saved_page
        .chain(pending_rendering)
        .chain(of_elements)
        .chain(of_backgrounds)
    {
        if !is_reportable_in_snapshot(cx, document_cell, element_node_cell(&element)) {
            continue;
        }
        let index = *known.entry((element.as_ptr(), url.clone())).or_insert(images.len());
        if index == images.len() {
            images.push((element, url, pending));
        } else if pending.is_some() {
            images[index].2 = pending;
        }
    }
    images.sort_by(|(.., one), (.., other)| {
        let load_time = |pending: &Option<SavedPendingImageRecord>| {
            pending.as_ref().map_or(f64::INFINITY, |pending| pending.load_time)
        };
        load_time(one).total_cmp(&load_time(other))
    });
    images
        .into_iter()
        .map(|(element, url, pending)| SavedFinishedImage {
            // SAFETY: The cell is an element.
            element: unsafe { SavedNodeRef::of_cell(&element) }.into(),
            url,
            pending,
        })
        .collect()
}
