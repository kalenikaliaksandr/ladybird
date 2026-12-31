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
use std::collections::HashMap;

use ak::Utf16String;
use libfetch_rust::infrastructure::http::request::Mode;
use libjs_rust::api::{EmbedderCell, Realm, Trace};
use liburl_rust::url::ExcludeFragment;
use liburl_rust::{RustUrl, Url};
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedImageElement, SavedImageRequest};
use libweb_rust::html::decoded_image::DecodedImageDataRef;
use libweb_rust::html::image_provider::SharedResourceRequestRef;

use super::groups::{Group, NOTHING};
use super::parts::{NodePart, part};
use super::prelude::*;
use super::{as_document, once_loaded, realm_of_document};
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::world::on_main_thread;
use crate::dom::document::CppDocument;
use crate::fetch::request::{ReferrerPolicy, RequestCredentials};
use crate::html::decoded_image_data::{
    SavedImage, natural_size_in_pixels, placeholder_image, raster_image_from_snapshot, saved_image, size_of_raster_file,
};
use crate::html::shared_resource_request::{
    Key, RequestRef, SharedResourceRequest, SvgFile, create_with_saved_image, for_each_shared_resource_request_of,
    is_request_of_document, request_from_ref,
};
use crate::performance_timeline::performance_timeline::PerformanceTimeline;

pub(super) const GROUP: Group = Group {
    node_parts: &[
        part::<ImageOfElement>(),
        part::<ImageOfUrl>(),
        part::<ShownImages>(),
        part::<SourceInPicture>(),
        part::<StateOfImageElement>(),
    ],
    ..NOTHING
};

/// The most that one image, and all images of a page, may add to the file.
const LARGEST_IMAGE: usize = 16 * 1024 * 1024;
const LARGEST_IMAGES_OF_PAGE: usize = 128 * 1024 * 1024;

unsafe extern "C" {
    /// The SVG image whose file, which came from `url`, has the bytes, before what its document loads itself is there.
    /// None if the file is none.
    fn web_page_snapshot_make_svg_image(
        document: *mut c_void,
        url: &RustUrl,
        bytes: ak::Span<'_, u8>,
    ) -> Option<DecodedImageDataRef>;
}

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
    let size_of_svg_file = request.svg_file().as_ref().map_or(0, |file| file.data.len());
    let size = request.image_data().map_or(0, size_of_raster_file) + size_of_svg_file;
    let is_in_file = !request.response_forbids_storing()
        && size != 0
        && size <= LARGEST_IMAGE
        && images.size + size <= LARGEST_IMAGES_OF_PAGE;
    images.is_in_file.insert(key, is_in_file);
    if is_in_file {
        images.size += size;
    } else if size != 0 && dom_snapshot::is_revoked_blob_url(&serialized(request.url())) {
        writer.refuse("an image that is not in the file, of a blob URL that was revoked");
    } else {
        note_loss("an image that is not in the file and loads again");
    }
    is_in_file
}

fn serialized(url: &Url) -> Utf16String {
    Utf16String::from_utf8(url.serialize(ExcludeFragment::No))
}

#[derive(Clone, Copy)]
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
    referrer_policy: ReferrerPolicy,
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

fn realm_of_request(request: RequestRef) -> Gc<Realm> {
    request.document().relevant_settings_object().realm()
}

/// Not the document of the request if that was the first one of a frame, whose window has another document since.
fn document_of_window_of(request: RequestRef) -> Option<CppDocument> {
    let window = window_from_global_object(realm_of_request(request).global_object())?;
    Some(window.associated_document())
}

/// The request of an image that the cell is, if it is one.
fn as_request(cell: Gc<CellHeader>) -> Option<RequestRef> {
    cell.downcast::<EmbedderCell<SharedResourceRequest>>()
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
        let request = as_request(cell).expect("the kind has cells of the class only");
        let key = request.key();
        let saved = request.image_data().and_then(|image_data| {
            Some(SavedRequest {
                url: SavedUrl(key.url.clone()),
                mode: match key.mode {
                    Mode::SameOrigin => RequestMode::SameOrigin,
                    Mode::Cors => RequestMode::Cors,
                    Mode::NoCors => RequestMode::NoCors,
                    Mode::Navigate | Mode::WebSocket => return None,
                },
                credentials_mode: RequestCredentials::from_record(key.credentials_mode),
                integrity_metadata: key.integrity_metadata.clone(),
                referrer_policy: ReferrerPolicy::from_record(key.referrer_policy),
                mime_type: request.image_mime_type().as_deref().map(Utf16String::from_utf8),
                is_cors_cross_origin: image_data.facts().is_cors_cross_origin.get(),
                is_in_document: document_of_window_of(request)
                    .is_some_and(|document| is_request_of_document(&document, request)),
                image: saved_image(image_data)?,
                svg_file: request
                    .svg_file()
                    .as_ref()
                    .map(|file| (SavedUrl(file.url.clone()), SavedBytes(file.data.clone()))),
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
        let svg_file = saved.svg_file.map(|(url, file)| SvgFile {
            url: url.0,
            data: file.0,
        });
        let image_data = match (saved.image, &svg_file) {
            (SavedImage::Vector {}, Some(file)) => dom_snapshot::outside_of_the_page_being_loaded(|| {
                // SAFETY: The document is live, and the URL and the file are lent for the call.
                unsafe {
                    web_page_snapshot_make_svg_image(
                        document.as_ptr(),
                        &RustUrl::from_url(&file.url),
                        ak::Span::new(&file.data),
                    )
                }
            }),
            (SavedImage::Vector {}, None) | (_, Some(_)) => {
                return Err(Refusal::damaged("an image is of two kinds, or has no file"));
            }
            (image, None) => raster_image_from_snapshot(loader.vm(), &document, image),
        };
        let image_data = image_data.ok_or_else(|| Refusal::damaged("an image has no size or no pixels"))?;
        image_data.facts().is_cors_cross_origin.set(saved.is_cors_cross_origin);
        let url = serialized(&saved.url.0);
        let key = Key {
            url: saved.url.0,
            mode: match saved.mode {
                RequestMode::SameOrigin => Mode::SameOrigin,
                RequestMode::Cors => Mode::Cors,
                RequestMode::NoCors => Mode::NoCors,
            },
            credentials_mode: saved.credentials_mode.to_record(),
            integrity_metadata: saved.integrity_metadata,
            referrer_policy: saved.referrer_policy.to_record(),
        };
        let request = create_with_saved_image(
            loader.vm(),
            &document,
            key,
            saved.is_in_document,
            image_data,
            saved.mime_type.map(|mime_type| mime_type.to_utf8()),
            svg_file,
        );
        let request = request.ok_or_else(|| Refusal::damaged("an image is there twice"))?;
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
    const IS_OF_WINDOWS: bool = true;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let mut images: Vec<RequestRef> = Vec::new();
        for_each_shared_resource_request_of(&as_document(node), |request| {
            let is_shown = request.image_data().is_some_and(|image_data| {
                image_data.facts().has_clients.get() || dom_snapshot::is_revoked_blob_url(&serialized(request.url()))
            });
            if is_shown {
                images.push(request);
            }
        });
        // NB: The document has them in a hash map, and the first ones get into the file if there are too many.
        images.sort_by_cached_key(|image| {
            let key = image.key();
            (
                serialized(&key.url),
                key.mode as u8,
                key.credentials_mode as u8,
                key.integrity_metadata.clone(),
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
    #[snapshot("waits until its document is fully active")]
    has_waiting_update: bool,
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
            has_waiting_update: saved.has_waiting_update,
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
                has_waiting_update: self.has_waiting_update,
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
                    // NB: An SVG image can have a width or height of zero.
                    if natural_size.0 < 0 || natural_size.1 < 0 {
                        return Err(Refusal::damaged("an img element shows an image without a size"));
                    }
                    saved.image_data = Some(placeholder_image(loader.vm(), natural_size));
                    saved.loads_again = true;
                }
            }
            // NB: It is infinite with sizes="0", and 0 with a descriptor of 0x.
            let is_density = self.current_pixel_density >= 0.0;
            if !is_density || !dom_snapshot::restore_image_request(on_main_thread(loader.vm()), node.cell(), saved) {
                return Err(Refusal::damaged("an image for an element that shows none"));
            }
            Ok(())
        });
        Ok(())
    }
}

/// The image of an image button, https://html.spec.whatwg.org/multipage/input.html#attr-input-src, or of an SVG image or
/// feImage element.
#[derive(Snapshot)]
struct ImageOfUrl {
    /// What the attribute named when it was set. The document may have another base URL since.
    #[snapshot("URL")]
    url: SavedUrl,
    #[snapshot("failed to load")]
    has_failed: bool,
    /// The image, if it is in the file. The document has it by its URL since it was made.
    #[snapshot("image")]
    image: Option<RequestRef>,
}

impl NodePart for ImageOfUrl {
    const NAME: &'static str = "image of a URL";
    const CLASS: NodeClassId = NodeClassId::Element;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let cx = on_main_thread(writer.vm());
        let request = request_from_ref(dom_snapshot::image_request(cx, node.cell())?);
        // NB: An element that came from another document still has the request of that one.
        let document = as_document(node.document());
        let is_of_window = document.window().is_some() && is_request_of_document(&document, request);
        let can_be_in_file = is_of_window && request.image_data().is_some();
        Some(Self {
            url: SavedUrl(request.url().clone()),
            has_failed: dom_snapshot::image_failed(cx, node.cell()),
            image: (can_be_in_file && is_in_file(writer, request)).then_some(request),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let realm = realm_of_document(node.document());
        if self.image.is_some_and(|image| realm_of_request(image) != realm) {
            return Err(Refusal::damaged("an element shows an image of another document"));
        }
        if self.has_failed && !dom_snapshot::expect_image_to_fail(on_main_thread(loader.vm()), node.cell()) {
            return Err(Refusal::damaged(
                "an image that failed to load of an element that shows none",
            ));
        }
        after_insertion(
            loader,
            Stage::Images,
            move |loader| match dom_snapshot::restore_image_of_url(
                on_main_thread(loader.vm()),
                node.cell(),
                &self.url.0,
            ) {
                true => Ok(()),
                false => Err(Refusal::damaged("an image of a URL for an element that shows none")),
            },
        );
        Ok(())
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
