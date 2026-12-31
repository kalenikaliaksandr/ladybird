/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The images that a page shows, https://html.spec.whatwg.org/multipage/images.html
//!
//! An image that is in the file is there at the first layout, as the page knows it, and nothing fetches it. One that is
//! too large for the file only has its size there, and loads again.

use core::ffi::c_void;
use core::ptr::{NonNull, null_mut};
use std::collections::HashMap;

use ak::Utf16String;
use libjs_rust::api::snapshot::{GcCell, class_of};
use libjs_rust::api::{EmbedderCell, Realm, Trace};
use liburl_rust::url::ExcludeFragment;
use liburl_rust::{BasicParseOptions, RustUrl, basic_parse};
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedImageElement, SavedImageRequest};
use libweb_rust::html::decoded_image::DecodedImageDataRef;
use libweb_rust::html::image_provider::SharedResourceRequestRef;

use super::groups::{Group, NOTHING};
use super::parts::{NodePart, is_document_of_window, part};
use super::prelude::*;
use super::{as_document, once_loaded, realm_of_document};
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::world::on_main_thread;
use crate::dom::document::CppDocument;
use crate::fetch::request::RequestCredentials;
use crate::html::decoded_image_data::{
    SavedImage, natural_size_in_pixels, placeholder_image, raster_image_from_snapshot, saved_image, size_of_raster_file,
};
use crate::html::shared_resource_request::{
    RequestRef, SharedResourceRequest, finish_with_saved_image, request_from_cell, request_from_ref,
};
use crate::performance_timeline::performance_timeline::PerformanceTimeline;

pub(super) const GROUP: Group = Group {
    node_parts: &[
        part::<ImageOfElement>(),
        part::<ImageThatFailed>(),
        part::<ShownImages>(),
        part::<SourceInPicture>(),
        part::<StateOfImageElement>(),
    ],
    ..NOTHING
};

/// The most that one image, and all images of a page, may add to the file.
const LARGEST_IMAGE: usize = 16 * 1024 * 1024;
const LARGEST_IMAGES_OF_PAGE: usize = 128 * 1024 * 1024;

/// Which images are in the file of the page, by their requests.
#[derive(Default)]
pub(crate) struct ImageWriter {
    is_in_file: HashMap<*const c_void, bool>,
    size: usize,
}

fn is_in_file(writer: &mut Writer<'_>, request: RequestRef) -> bool {
    let images = &mut page_writer(writer).images;
    let key = request.as_ptr().cast_const().cast();
    if let Some(is_in_file) = images.is_in_file.get(&key) {
        return *is_in_file;
    }
    let lent = LentRequest::of(request);
    let size = request.image_data().map_or(0, size_of_raster_file) + lent.svg_file.len();
    let is_in_file = !lent.response_forbids_storing
        && size != 0
        && size <= LARGEST_IMAGE
        && images.size + size <= LARGEST_IMAGES_OF_PAGE;
    images.is_in_file.insert(key, is_in_file);
    if is_in_file {
        images.size += size;
    } else if size != 0 && dom_snapshot::is_revoked_blob_url(&lent.url) {
        writer.refuse("an image that is not in the file, of a blob URL that was revoked");
    } else {
        note_loss("an image that is not in the file and loads again");
    }
    is_in_file
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum RequestMode {
    SameOrigin,
    Cors,
    NoCors,
}

named_values!(RequestMode {
    RequestMode::SameOrigin => "same-origin",
    RequestMode::Cors => "cors",
    RequestMode::NoCors => "no-cors",
});

/// What the images of a document that are the same have in common.
#[derive(Snapshot)]
struct SavedRequest {
    #[snapshot("URL")]
    url: SavedUrl,
    #[snapshot("mode")]
    mode: RequestMode,
    #[snapshot("credentials mode")]
    credentials_mode: RequestCredentials,
    #[snapshot("integrity metadata")]
    integrity_metadata: Utf16String,
    #[snapshot("referrer policy")]
    referrer_policy: Utf16String,
    #[snapshot("MIME type")]
    mime_type: Option<Utf16String>,
    #[snapshot("CORS-cross-origin")]
    is_cors_cross_origin: bool,
    /// Whether another image of the document with this URL shows this one, instead of fetching it.
    #[snapshot("shared")]
    is_in_document: bool,
    #[snapshot("image data")]
    image: SavedImage,
    /// The file of a vector image, and where it came from.
    #[snapshot("vector image file")]
    svg_file: Option<(SavedUrl, SavedBytes)>,
}

#[repr(C)]
struct FfiRequest<'a> {
    url: usize,
    integrity_metadata: usize,
    referrer_policy: usize,
    mime_type: usize,
    svg_url: usize,
    svg_file: ak::Span<'a, u8>,
    mode: u8,
    credentials_mode: u8,
    is_in_document: bool,
    response_forbids_storing: bool,
}

unsafe extern "C" {
    fn web_page_snapshot_document_of_image_request(request: *const c_void) -> *mut c_void;
    /// Gives up the strings, and lends the file until the request dies.
    fn web_page_snapshot_describe_image_request(request: *const c_void, saved: *mut c_void);
    fn web_page_snapshot_shown_image_requests(
        document: *mut c_void,
        requests: *mut c_void,
        append: unsafe extern "C" fn(*mut c_void, NonNull<c_void>),
    );
    /// A new request, and the image data if it is an SVG image. Null if the document has one with the key already, or if
    /// the file of the SVG image is none.
    fn web_page_snapshot_make_image_request(
        document: *mut c_void,
        url: &RustUrl,
        svg_url: Option<&RustUrl>,
        saved: *const c_void,
        svg_image_data: &mut *mut c_void,
    ) -> *mut c_void;
}

struct LentRequest<'a> {
    url: Utf16String,
    integrity_metadata: Utf16String,
    referrer_policy: Utf16String,
    mime_type: Option<Utf16String>,
    svg_url: Option<Utf16String>,
    svg_file: &'a [u8],
    mode: u8,
    credentials_mode: u8,
    is_in_document: bool,
    response_forbids_storing: bool,
}

impl LentRequest<'_> {
    fn of(request: RequestRef) -> Self {
        let mut saved = FfiRequest {
            url: 0,
            integrity_metadata: 0,
            referrer_policy: 0,
            mime_type: 0,
            svg_url: 0,
            svg_file: ak::Span::new(&[]),
            mode: 0,
            credentials_mode: 0,
            is_in_document: false,
            response_forbids_storing: false,
        };
        let optional = |raw: usize| (raw != 0).then(|| unsafe { Utf16String::from_raw_owned(raw) });
        // SAFETY: The request is live, C++ gives up every string once, and the file lives as long as the request.
        unsafe {
            web_page_snapshot_describe_image_request(request.as_ptr().cast(), (&raw mut saved).cast());
            Self {
                url: Utf16String::from_raw_owned(saved.url),
                integrity_metadata: Utf16String::from_raw_owned(saved.integrity_metadata),
                referrer_policy: Utf16String::from_raw_owned(saved.referrer_policy),
                mime_type: optional(saved.mime_type),
                svg_url: optional(saved.svg_url),
                svg_file: saved.svg_file.as_slice(),
                mode: saved.mode,
                credentials_mode: saved.credentials_mode,
                is_in_document: saved.is_in_document,
                response_forbids_storing: saved.response_forbids_storing,
            }
        }
    }
}

fn realm_of_request(request: RequestRef) -> Gc<Realm> {
    // SAFETY: The request keeps its document alive.
    let document =
        unsafe { CppDocument::from_raw(web_page_snapshot_document_of_image_request(request.as_ptr().cast())) };
    document.relevant_settings_object().realm()
}

/// The request of an image that the cell is, if it is one.
fn as_request(cell: Gc<CellHeader>) -> Option<RequestRef> {
    core::ptr::eq(class_of(cell), <EmbedderCell<SharedResourceRequest> as GcCell>::CLASS)
        // SAFETY: The cell is one of the class.
        .then(|| unsafe { request_from_cell(cell.as_non_null().cast()) })
}

pub(super) fn is_request(cell: Gc<CellHeader>) -> bool {
    as_request(cell).is_some()
}

/// The realm of the document of an image, if the cell is the request of one.
pub(super) fn realm_of(cell: Gc<CellHeader>) -> Option<Gc<Realm>> {
    as_request(cell).map(realm_of_request)
}

/// The request of an image, with the image.
pub(super) struct RequestKind;

impl KindByHand for RequestKind {
    const NAME: &'static str = "image";
    const FIELD_COUNT: usize = 0;

    fn head() -> Wire {
        SavedRequest::wire()
    }

    fn fields(_: &mut Vec<Field>) {}

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        if writer.is_searching() {
            return;
        }
        // SAFETY: The kind has cells of the class only.
        let request = unsafe { request_from_cell(cell.as_non_null().cast()) };
        let lent = LentRequest::of(request);
        let image_data = request.image_data();
        let saved = image_data.and_then(|image_data| {
            let parse = |url: &Utf16String| basic_parse(&to_utf8(url), BasicParseOptions::new()).map(SavedUrl);
            Some(SavedRequest {
                url: parse(&lent.url)?,
                mode: match lent.mode {
                    0 => RequestMode::SameOrigin,
                    1 => RequestMode::Cors,
                    2 => RequestMode::NoCors,
                    _ => return None,
                },
                credentials_mode: match lent.credentials_mode {
                    0 => RequestCredentials::Omit,
                    1 => RequestCredentials::SameOrigin,
                    2 => RequestCredentials::Include,
                    _ => return None,
                },
                integrity_metadata: lent.integrity_metadata,
                referrer_policy: lent.referrer_policy,
                mime_type: lent.mime_type,
                is_cors_cross_origin: image_data.facts().is_cors_cross_origin.get(),
                is_in_document: lent.is_in_document,
                image: saved_image(image_data)?,
                svg_file: match &lent.svg_url {
                    Some(url) => Some((parse(url)?, SavedBytes(lent.svg_file.to_vec()))),
                    None => None,
                },
            })
        });
        match saved {
            Some(saved) => writer.write_head(|writer| saved.write(writer)),
            None => writer.refuse("an image whose request or file nothing tells"),
        }
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let wire = loader.head_wire();
        let saved = SavedRequest::read(loader, &wire)?;
        let window = window_from_global_object(loader.realm().global_object());
        let document = window
            .ok_or_else(|| Refusal::damaged("an image is not of a window"))?
            .associated_document();
        let (svg_url, svg_file) = match (&saved.image, saved.svg_file) {
            (SavedImage::Vector {}, Some((url, file))) => (Some(url), file.0),
            (SavedImage::Vector {}, None) | (_, Some(_)) => {
                return Err(Refusal::damaged("an image is of two kinds, or has no file"));
            }
            (_, None) => (None, Vec::new()),
        };
        let described = FfiRequest {
            url: 0,
            integrity_metadata: saved.integrity_metadata.raw_identity(),
            referrer_policy: saved.referrer_policy.raw_identity(),
            mime_type: saved.mime_type.as_ref().map_or(0, Utf16String::raw_identity),
            svg_url: 0,
            svg_file: ak::Span::new(&svg_file),
            mode: saved.mode as u8,
            credentials_mode: match saved.credentials_mode {
                RequestCredentials::Omit => 0,
                RequestCredentials::SameOrigin => 1,
                RequestCredentials::Include => 2,
            },
            is_in_document: saved.is_in_document,
            response_forbids_storing: false,
        };
        let url = Utf16String::from_utf8(saved.url.0.serialize(ExcludeFragment::No));
        let mut svg_image_data = null_mut();
        let request = dom_snapshot::outside_of_the_page_being_loaded(|| {
            // SAFETY: The document is live, and everything is lent for the call.
            NonNull::new(unsafe {
                web_page_snapshot_make_image_request(
                    document.as_ptr(),
                    &RustUrl::from_url(&saved.url.0),
                    svg_url.map(|url| RustUrl::from_url(&url.0)).as_ref(),
                    (&raw const described).cast(),
                    &mut svg_image_data,
                )
            })
        });
        let request = request.ok_or_else(|| Refusal::damaged("an image is there twice, or is none"))?;
        let image_data = match NonNull::new(svg_image_data) {
            // SAFETY: C++ answers live image data.
            Some(image_data) => Some(unsafe { DecodedImageDataRef::from_cell(image_data) }),
            None => raster_image_from_snapshot(loader.vm(), &document, saved.image),
        };
        let image_data = image_data.ok_or_else(|| Refusal::damaged("an image has no size or no pixels"))?;
        // SAFETY: C++ answers a live request.
        let request = unsafe { request_from_cell(request) };
        finish_with_saved_image(request, image_data, saved.is_cors_cross_origin);
        if saved.is_in_document {
            let realm = loader.realm();
            once_loaded(loader, move |vm, _| {
                let timeline = PerformanceTimeline::of(vm, realm);
                timeline.forget_resource_that_loads_again_unnoticed(&url);
            });
        }
        Ok(request.upcast())
    }

    fn read_field(_: Gc<CellHeader>, _: usize, _: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        Err(Refusal::damaged("an image has a field"))
    }
}

/// The images that something in the document shows, such as its style. Those that it only keeps for later load again, if
/// they can.
#[derive(Snapshot, Trace)]
struct ShownImages {
    #[snapshot("images")]
    images: Vec<RequestRef>,
}

impl NodePart for ShownImages {
    const NAME: &'static str = "shown images";
    const CLASS: NodeClassId = NodeClassId::Document;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        unsafe extern "C" fn append(requests: *mut c_void, request: NonNull<c_void>) {
            // SAFETY: The context is the list below, and C++ passes a live request.
            unsafe { (*requests.cast::<Vec<RequestRef>>()).push(request_from_cell(request)) };
        }
        if !is_document_of_window(writer, node) {
            return None;
        }
        let mut images: Vec<RequestRef> = Vec::new();
        // SAFETY: The document is live, and the list is lent for the call.
        unsafe {
            web_page_snapshot_shown_image_requests(as_document(node).as_ptr(), (&raw mut images).cast(), append);
        }
        // NB: The document has them in a hash map, and the first ones get into the file if there are too many.
        images.sort_by_cached_key(|image| {
            let key = LentRequest::of(*image);
            (
                key.url,
                key.mode,
                key.credentials_mode,
                key.integrity_metadata,
                key.referrer_policy,
            )
        });
        images.retain(|image| is_in_file(writer, *image));
        (!images.is_empty()).then_some(Self { images })
    }

    fn restore(self, _: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let realm = realm_of_document(node);
        // NB: The document has them since they were made.
        match self.images.iter().all(|image| realm_of_request(*image) == realm) {
            true => Ok(()),
            false => Err(Refusal::damaged("a document shows an image of another one")),
        }
    }
}

/// https://html.spec.whatwg.org/multipage/images.html#current-request, if it is completely available or broken.
#[derive(Snapshot)]
struct ImageOfElement {
    #[snapshot("current URL")]
    current_url: Utf16String,
    #[snapshot("last selected source")]
    last_selected_source: Option<Utf16String>,
    #[snapshot("current pixel density")]
    current_pixel_density: f64,
    #[snapshot("image data")]
    image: ShownImage,
}

#[derive(Snapshot)]
enum ShownImage {
    #[snapshot("broken")]
    Broken {},
    #[snapshot("in the file")]
    InFile {
        #[snapshot("image")]
        image: RequestRef,
    },
    #[snapshot("loads again")]
    LoadsAgain {
        #[snapshot("natural size")]
        natural_size: (i32, i32),
    },
}

impl NodePart for ImageOfElement {
    const NAME: &'static str = "img element";
    const CLASS: NodeClassId = NodeClassId::HTMLImageElement;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let cx = on_main_thread(writer.vm());
        let saved = dom_snapshot::saved_image_request(cx, node.cell())?;
        let request = saved.shared_resource_request.map(request_from_ref);
        let image = match (saved.image_data, request.filter(|request| is_in_file(writer, *request))) {
            (None, _) => ShownImage::Broken {},
            (Some(_), Some(image)) => ShownImage::InFile { image },
            (Some(image_data), None) => {
                if !dom_snapshot::image_can_load_again(cx, node.cell()) {
                    writer.refuse("an image that was loaded before its element came into a document that is not shown");
                }
                let Some(natural_size) = natural_size_in_pixels(image_data) else {
                    writer.refuse("an image that is too large for the file and has no size in whole pixels");
                    return None;
                };
                ShownImage::LoadsAgain { natural_size }
            }
        };
        Some(Self {
            current_url: saved.current_url,
            last_selected_source: saved.last_selected_source,
            current_pixel_density: saved.current_pixel_density,
            image,
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        // NB: By then the attributes asked for an image.
        after_insertion(loader, Stage::Elements, move |loader| {
            let mut saved = SavedImageRequest {
                current_url: self.current_url,
                last_selected_source: self.last_selected_source,
                current_pixel_density: self.current_pixel_density,
                image_data: None,
                shared_resource_request: None,
                loads_again: false,
            };
            match self.image {
                ShownImage::Broken {} => {}
                ShownImage::InFile { image } => {
                    // SAFETY: The request is a live HTML::SharedResourceRequest, on the main thread.
                    let request = unsafe { SharedResourceRequestRef::from_cell(image.as_non_null().cast()) };
                    saved.image_data = image.image_data();
                    saved.shared_resource_request = Some(request);
                }
                ShownImage::LoadsAgain { natural_size } => {
                    if natural_size.0 <= 0 || natural_size.1 <= 0 {
                        return Err(Refusal::damaged("an img element shows an image without a size"));
                    }
                    saved.image_data = Some(placeholder_image(loader.vm(), natural_size));
                    saved.loads_again = true;
                }
            }
            let is_density = self.current_pixel_density.is_finite() && self.current_pixel_density > 0.0;
            if !is_density || !dom_snapshot::restore_image_request(on_main_thread(loader.vm()), node.cell(), saved) {
                return Err(Refusal::damaged("an image for an element that shows none"));
            }
            Ok(())
        });
        Ok(())
    }
}

/// Of an image button or an SVG image element, whose images load again, https://html.spec.whatwg.org/multipage/input.html#attr-input-src
#[derive(Snapshot)]
struct ImageThatFailed {}

impl NodePart for ImageThatFailed {
    const NAME: &'static str = "image that failed to load";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        dom_snapshot::image_failed(on_main_thread(writer.vm()), node.cell()).then_some(Self {})
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        match dom_snapshot::expect_image_to_fail(on_main_thread(loader.vm()), node.cell()) {
            true => Ok(()),
            false => Err(Refusal::damaged(
                "an image that failed to load of an element that shows none",
            )),
        }
    }
}

/// What an img element knows apart from its images, such as its last auto-sizes width.
#[derive(Snapshot)]
struct StateOfImageElement {
    #[snapshot("state")]
    state: SavedImageElement,
}

impl NodePart for StateOfImageElement {
    const NAME: &'static str = "state of an img element";
    const CLASS: NodeClassId = NodeClassId::HTMLImageElement;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        dom_snapshot::saved_image_element(on_main_thread(writer.vm()), node.cell()).map(|state| Self { state })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if !dom_snapshot::restore_image_element(on_main_thread(loader.vm()), node.cell(), self.state) {
            return Err(Refusal::damaged("the state of an img element of another element"));
        }
        after_insertion(loader, Stage::Elements, move |loader| {
            dom_snapshot::update_dimension_attribute_source(on_main_thread(loader.vm()), node.cell());
            Ok(())
        });
        Ok(())
    }
}

/// Of a source element whose insertion into its picture was a relevant mutation for the images of that, so that another
/// insertion with the picture is none, https://html.spec.whatwg.org/multipage/images.html#relevant-mutations
#[derive(Snapshot)]
struct SourceInPicture {}

impl NodePart for SourceInPicture {
    const NAME: &'static str = "source in a picture";
    const CLASS: NodeClassId = NodeClassId::HTMLSourceElement;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        dom_snapshot::is_source_in_picture(on_main_thread(writer.vm()), node.cell()).then_some(Self {})
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        match dom_snapshot::restore_source_in_picture(on_main_thread(loader.vm()), node.cell()) {
            true => Ok(()),
            false => Err(Refusal::damaged("another element is a source in a picture")),
        }
    }
}
