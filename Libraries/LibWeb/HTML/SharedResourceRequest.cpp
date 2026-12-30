/*
 * Copyright (c) 2023, Andreas Kling <andreas@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibFetch/Fetch/Infrastructure/HTTP/Requests.h>
#include <LibFetch/HTML/PotentialCORSRequest.h>
#include <LibGC/Heap.h>
#include <LibGC/Weak.h>
#include <LibHTTP/Cache/Utilities.h>
#include <LibHTTP/HeaderList.h>
#include <LibWeb/CSS/StyleEngineInput.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/Fetch/Fetching/Fetching.h>
#include <LibWeb/Fetch/Infrastructure/FetchAlgorithms.h>
#include <LibWeb/Fetch/Infrastructure/FetchController.h>
#include <LibWeb/Fetch/Infrastructure/HTTP/Bodies.h>
#include <LibWeb/Fetch/Infrastructure/HTTP/ResponseView.h>
#include <LibWeb/HTML/DecodedImageData.h>
#include <LibWeb/HTML/LocalNavigable.h>
#include <LibWeb/HTML/Scripting/Environments.h>
#include <LibWeb/HTML/SharedResourceRequest.h>
#include <LibWeb/Loader/ResourceLoader.h>
#include <LibWeb/Page/Page.h>
#include <LibWeb/Page/RenderingStats.h>
#include <LibWeb/Painting/BoxViews.h>
#include <LibWeb/Painting/PaintFacts.h>
#include <LibWeb/SVG/SVGDecodedImageData.h>
#include <LibWebCommon/Fetch/Infrastructure/HTTP/MIME.h>
#include <LibWebCommon/MimeSniff/Resource.h>

namespace Web::HTML {

extern "C" {
void* web_rust_shared_resource_request_create(DOM::Document&, SharedResourceRequest::Resource*, bool can_be_shared);
void web_rust_shared_resource_request_touch(SharedResourceRequest const*);
void web_rust_shared_resource_request_add_callbacks(SharedResourceRequest*, GC::Function<void()>* on_finish, GC::Function<void()>* on_fail, GC::Function<void()>* on_stop, bool reads_pixels, bool delays_load_event);
void web_rust_shared_resource_request_wait_without_callbacks(SharedResourceRequest*);
void web_rust_shared_resource_request_will_fetch(SharedResourceRequest*);
void web_rust_shared_resource_request_set_fetch_controller(SharedResourceRequest*, Fetch::Infrastructure::FetchController*);
void web_rust_shared_resource_request_decode_image(SharedResourceRequest*, ReadonlyBytes, bool is_cors_cross_origin);
void web_rust_shared_resource_request_did_load(SharedResourceRequest*, DecodedImageData*, bool is_cors_cross_origin);
void web_rust_shared_resource_request_did_fail(SharedResourceRequest*);
void web_rust_shared_resource_request_did_stop(SharedResourceRequest*);

void web_html_shared_resource_request_destroy_resource(SharedResourceRequest::Resource*);
void web_html_shared_resource_request_end_rendering_pending_operation(GC::Cell const*);
void web_html_shared_resource_request_remove_from_document(DOM::Document&, SharedResourceRequest const*);
bool web_html_shared_resource_request_viewport_size(DOM::Document const&, Gfx::IntSize*);
void web_html_shared_resource_request_prune_image_resource_caches(DOM::Document&);
}

static GC::Cell const* rendering_pending_operation_token(SharedResourceRequest const& request)
{
    // NB: The token only tells the operations apart.
    return reinterpret_cast<GC::Cell const*>(&request);
}

static GC::Ref<SharedResourceRequest> create(DOM::Document& document, SharedResourceRequest::Key key, bool can_be_shared)
{
    auto* resource = new SharedResourceRequest::Resource { move(key), {}, {}, {} };
    return *static_cast<SharedResourceRequest*>(web_rust_shared_resource_request_create(document, resource, can_be_shared));
}

GC::Ref<SharedResourceRequest> SharedResourceRequest::get_or_create(DOM::Document& document, URL::URL const& url, CORSSettingAttribute cors_setting)
{
    using Request = Fetch::Infrastructure::Request;
    auto mode = cors_setting == CORSSettingAttribute::NoCORS ? Request::Mode::NoCORS : Request::Mode::CORS;
    auto credentials_mode = cors_setting == CORSSettingAttribute::Anonymous ? Request::CredentialsMode::SameOrigin : Request::CredentialsMode::Include;
    return get_or_create(document, { url, mode, credentials_mode, {}, ReferrerPolicy::ReferrerPolicy::EmptyString });
}

GC::Ref<SharedResourceRequest> SharedResourceRequest::get_or_create(DOM::Document& document, Key key)
{
    auto& shared_resource_requests = document.shared_resource_requests();
    if (auto it = shared_resource_requests.find(key); it != shared_resource_requests.end()) {
        it->value->touch_memory_cache_entry();
        return *it->value;
    }
    auto request = create(document, key, true);
    shared_resource_requests.set(move(key), request);
    return request;
}

GC::Ref<SharedResourceRequest> SharedResourceRequest::get_or_create(DOM::Document& document, Fetch::Infrastructure::Request const& request)
{
    return get_or_create(document, { request.url(), request.mode(), request.credentials_mode(), request.integrity_metadata(), request.referrer_policy() });
}

GC::Ref<SharedResourceRequest> SharedResourceRequest::create_from_image_response_body(DOM::Document& document, URL::URL const& url, Fetch::Infrastructure::Body const& body, bool is_cors_cross_origin, GC::Ptr<GC::Function<void()>> on_body_read)
{
    using Request = Fetch::Infrastructure::Request;
    // NB: The element that presents the image may start to wait for it only after the body has been read, so the
    //     request delays the load event from the start.
    auto request = create(document, Key { url, Request::Mode::NoCORS, Request::CredentialsMode::Include, {}, ReferrerPolicy::ReferrerPolicy::EmptyString }, false);

    GC::Weak weak_request { *request };
    auto process_body = GC::create_function(GC::Heap::the(), GC::captures(weak_request, on_body_read, is_cors_cross_origin), [](auto& weak_request, auto& on_body_read, auto is_cors_cross_origin, ByteBuffer data) {
        // NB: A document for an SVG image is an XML document, so this is never an SVG image.
        if (auto request = weak_request.ptr())
            request->handle_successful_fetch(request->url(), IsSVGImage::No, move(data), is_cors_cross_origin);
        if (on_body_read)
            on_body_read->function()();
    });
    auto process_body_error = GC::create_function(GC::Heap::the(), GC::captures(weak_request, on_body_read), [](auto& weak_request, auto& on_body_read, Streams::StreamError) {
        if (auto request = weak_request.ptr())
            request->handle_failed_fetch();
        if (on_body_read)
            on_body_read->function()();
    });

    auto& settings_object = HTML::relevant_settings_object(document);
    body.fully_read(settings_object, process_body, process_body_error, GC::Ref { settings_object });
    return request;
}

bool SharedResourceRequest::can_be_pruned_from_memory_cache() const
{
    // NB: Pruning an image that still has clients (e.g. a live element displaying it) frees no memory, since the
    //     clients keep the decoded data alive, but it forces a refetch if script recreates an element with the
    //     same URL, e.g. when a framework re-renders the page.
    auto image_data = this->image_data();
    return image_data && !image_data->has_clients();
}

void SharedResourceRequest::touch_memory_cache_entry()
{
    web_rust_shared_resource_request_touch(this);
}

void SharedResourceRequest::fetch_resource(NonnullRefPtr<Fetch::Infrastructure::Request> request)
{
    auto& settings_object = HTML::relevant_settings_object(document());
    VERIFY(needs_fetching());

    if (!ResourceLoader::is_initialized()) {
        handle_failed_fetch();
        return;
    }

    GC::Weak weak_this { *this };
    Fetch::Infrastructure::FetchAlgorithms::Input fetch_algorithms_input { Fetch::Engine::BodyIntent::DeliverStreamToConsumerAgent };
    fetch_algorithms_input.process_response = GC::create_function<void(GC::Ref<Fetch::Infrastructure::ResponseView>)>(GC::Heap::the(), GC::captures(weak_this, settings_object, request), [](auto& weak_this, auto& settings_object, auto& request, GC::Ref<Fetch::Infrastructure::ResponseView> response) {
        auto self = weak_this.ptr();
        if (!self)
            return;

        auto image_data_is_cors_cross_origin = response->is_cors_cross_origin();

        // FIXME: If the response is CORS cross-origin, we must use its internal response to query any of its data. See:
        //        https://github.com/whatwg/html/issues/9355
        response = response->unsafe_response();
        auto cache_control = response->header_list()->get("Cache-Control"sv);
        self->facts().resource->response_forbids_storing = cache_control.has_value() && HTTP::contains_cache_control_directive(*cache_control, "no-store"sv);

        auto process_body = GC::create_function(GC::Heap::the(), GC::captures(weak_this, request, response, image_data_is_cors_cross_origin), [](auto& weak_this, auto& request, auto& response, auto& image_data_is_cors_cross_origin, ByteBuffer data) {
            auto self = weak_this.ptr();
            if (!self)
                return;

            auto extracted_mime_type = Fetch::Infrastructure::extract_mime_type(response->header_list());
            auto const is_svg_image = extracted_mime_type.has_value()
                ? extracted_mime_type.value().essence() == "image/svg+xml"sv
                : request->url().basename().ends_with(".svg"sv);
            if (extracted_mime_type.has_value())
                self->facts().resource->image_mime_type = extracted_mime_type->essence();
            self->handle_successful_fetch(response->url().value_or(request->url()), is_svg_image ? IsSVGImage::Yes : IsSVGImage::No, move(data), image_data_is_cors_cross_origin);
        });
        auto process_body_error = GC::create_function(GC::Heap::the(), GC::captures(weak_this), [](auto& weak_this, Streams::StreamError) {
            auto self = weak_this.ptr();
            if (!self)
                return;

            self->handle_failed_fetch();
        });

        if (!response->body()) {
            self->handle_failed_fetch();
            return;
        }

        response->body()->fully_read(settings_object, process_body, process_body_error, GC::Ref { settings_object });
    });

    web_rust_shared_resource_request_will_fetch(this);

    auto fetch_controller = Fetch::Fetching::fetch(
        settings_object,
        request,
        Fetch::Infrastructure::FetchAlgorithms::create(move(fetch_algorithms_input)));

    fetch_controller->set_stop_steps(GC::create_function(GC::Heap::the(), GC::captures(weak_this), [](auto& weak_this) {
        if (auto self = weak_this.ptr())
            self->handle_stopped_fetch();
    }));
    web_rust_shared_resource_request_set_fetch_controller(this, fetch_controller.ptr());
}

void SharedResourceRequest::wait_without_callbacks()
{
    web_rust_shared_resource_request_wait_without_callbacks(this);
}

void SharedResourceRequest::add_callbacks(GC::Ptr<GC::Function<void()>> on_finish, GC::Ptr<GC::Function<void()>> on_fail, GC::Ptr<GC::Function<void()>> on_stop, ReadsPixels reads_pixels, DelaysLoadEvent delays_load_event)
{
    web_rust_shared_resource_request_add_callbacks(this, on_finish.ptr(), on_fail.ptr(), on_stop.ptr(), reads_pixels == ReadsPixels::Yes, delays_load_event == DelaysLoadEvent::Yes);
}

void SharedResourceRequest::handle_successful_fetch(URL::URL const& url_string, IsSVGImage is_svg_image, ByteBuffer data, bool image_data_is_cors_cross_origin)
{
    begin_rendering_pending_operation(rendering_pending_operation_token(*this), document(), RenderingPendingReason::ImageDecodes);
    // AD-HOC: At this point, things gets very ad-hoc.
    // FIXME: Bring this closer to spec.

    if (is_svg_image == IsSVGImage::Yes) {
        facts().resource->image_mime_type = "image/svg+xml"_string;
        facts().resource->svg_file = Resource::SVGFile { url_string, data };

        // NB: The decode waits for the image's document to load completely, which it may never do, and its promise keeps
        //     both handlers. So they hold this request weakly: its document keeps it alive for as long as it is needed.
        SVG::decode_svg_image(document().page(), url_string, data)
            ->when_resolved([weak_this = GC::Weak { *this }, image_data_is_cors_cross_origin](auto& image_data) {
                auto self = weak_this.ptr();
                if (!self)
                    return;
                web_rust_shared_resource_request_did_load(self.ptr(), image_data.ptr(), image_data_is_cors_cross_origin);
            })
            .when_rejected([weak_this = GC::Weak { *this }](Error&) {
                if (auto self = weak_this.ptr())
                    self->handle_failed_fetch();
            });
        return;
    }

    // NB: The image's own bytes are a better source than the server's claim, which is often missing or wrong. Formats
    //     that sniffing does not know keep the claimed type.
    if (auto sniffed_type = MimeSniff::Resource::sniff(data, { .sniffing_context = MimeSniff::SniffingContext::Image }); sniffed_type.is_image())
        facts().resource->image_mime_type = sniffed_type.essence();

    web_rust_shared_resource_request_decode_image(this, data.bytes(), image_data_is_cors_cross_origin);
}

void SharedResourceRequest::handle_failed_fetch()
{
    web_rust_shared_resource_request_did_fail(this);
}

void SharedResourceRequest::response_body_fetch_was_stopped()
{
    handle_stopped_fetch();
}

void SharedResourceRequest::handle_stopped_fetch()
{
    web_rust_shared_resource_request_did_stop(this);
}

void web_html_shared_resource_request_destroy_resource(SharedResourceRequest::Resource* resource)
{
    delete resource;
}

void web_html_shared_resource_request_end_rendering_pending_operation(GC::Cell const* token)
{
    end_rendering_pending_operation(token);
}

void web_html_shared_resource_request_remove_from_document(DOM::Document& document, SharedResourceRequest const* request)
{
    auto& shared_resource_requests = document.shared_resource_requests();
    if (auto it = shared_resource_requests.find(request->key()); it != shared_resource_requests.end() && it->value.ptr() == request)
        shared_resource_requests.remove(it);
}

bool web_html_shared_resource_request_viewport_size(DOM::Document const& document, Gfx::IntSize* size)
{
    auto navigable = document.navigable();
    auto const* local_navigable = navigable ? as_if<LocalNavigable>(*navigable) : nullptr;
    if (!local_navigable)
        return false;
    *size = local_navigable->viewport_size_in_device_pixels();
    return !size->is_empty();
}

void web_html_shared_resource_request_prune_image_resource_caches(DOM::Document& document)
{
    document.prune_image_resource_caches();
}

struct PageSnapshotImages {
    static SharedResourceRequest::Resource& resource(SharedResourceRequest& request) { return *request.facts().resource; }
    static SharedResourceRequest::Resource const& resource(SharedResourceRequest const& request) { return *request.facts().resource; }
    static DOM::Document& document(SharedResourceRequest const& request) { return request.document(); }
};

// What a page snapshot has of a request. The strings are raw UTF-16 strings, or 0 for none.
struct PageSnapshotImageRequest {
    FlatPtr url;
    FlatPtr integrity_metadata;
    FlatPtr referrer_policy;
    FlatPtr mime_type;
    FlatPtr svg_url;
    u8 const* svg_file;
    size_t svg_file_size;
    u8 mode;
    u8 credentials_mode;
    // Whether the document finds the request by its key.
    bool is_in_document;
    bool response_forbids_storing;
};

extern "C" {
DOM::Document* web_page_snapshot_document_of_image_request(SharedResourceRequest const&);
void web_page_snapshot_describe_image_request(SharedResourceRequest const&, PageSnapshotImageRequest&);
void web_page_snapshot_shown_image_requests(DOM::Document&, void* requests, void (*append)(void*, SharedResourceRequest*));
SharedResourceRequest* web_page_snapshot_make_image_request(DOM::Document&, URL::FFI::RustUrl const& url, URL::FFI::RustUrl const* svg_url, PageSnapshotImageRequest const&, DecodedImageData*& svg_image_data);
}

DOM::Document* web_page_snapshot_document_of_image_request(SharedResourceRequest const& request)
{
    return &PageSnapshotImages::document(request);
}

// Gives up the strings, and lends the file until the request dies.
void web_page_snapshot_describe_image_request(SharedResourceRequest const& request, PageSnapshotImageRequest& saved)
{
    auto const& [key, image_mime_type, svg_file, response_forbids_storing] = PageSnapshotImages::resource(request);
    auto const& requests = PageSnapshotImages::document(request).shared_resource_requests();
    auto in_document = requests.get(key);
    saved = {
        .url = Utf16String::from_utf8(key.url.serialize()).into_raw(),
        .integrity_metadata = Utf16String { key.integrity_metadata }.into_raw(),
        .referrer_policy = Utf16String::from_utf8(ReferrerPolicy::to_string(key.referrer_policy)).into_raw(),
        .mime_type = image_mime_type.has_value() ? Utf16String::from_utf8(*image_mime_type).into_raw() : 0,
        .svg_url = svg_file.has_value() ? Utf16String::from_utf8(svg_file->url.serialize()).into_raw() : 0,
        .svg_file = svg_file.has_value() ? svg_file->data.data() : nullptr,
        .svg_file_size = svg_file.has_value() ? svg_file->data.size() : 0,
        .mode = static_cast<u8>(key.mode),
        .credentials_mode = static_cast<u8>(key.credentials_mode),
        .is_in_document = in_document.has_value() && in_document->ptr() == &request,
        .response_forbids_storing = response_forbids_storing,
    };
}

// The new request of the document that the file describes, and the image data if it is an SVG image. None if the document has
// another request with the key already, or if the file of the SVG image is none.
SharedResourceRequest* web_page_snapshot_make_image_request(DOM::Document& document, URL::FFI::RustUrl const& url, URL::FFI::RustUrl const* svg_url, PageSnapshotImageRequest const& saved, DecodedImageData*& svg_image_data)
{
    using Request = Fetch::Infrastructure::Request;
    auto referrer_policy = ReferrerPolicy::from_string(Utf16String::from_raw(saved.referrer_policy));
    if (!referrer_policy.has_value() || saved.mode > to_underlying(Request::Mode::WebSocket) || saved.credentials_mode > to_underlying(Request::CredentialsMode::Include))
        return nullptr;
    SharedResourceRequest::Key key { {}, static_cast<Request::Mode>(saved.mode), static_cast<Request::CredentialsMode>(saved.credentials_mode), Utf16String::from_raw(saved.integrity_metadata), *referrer_policy };
    key.url.set_from_rust(url);
    if (saved.is_in_document && document.shared_resource_requests().contains(key))
        return nullptr;

    if (svg_url) {
        URL::URL url_of_svg_file;
        url_of_svg_file.set_from_rust(*svg_url);
        auto image_data = SVG::make_svg_image_before_it_loads(document.page(), url_of_svg_file, { saved.svg_file, saved.svg_file_size });
        if (image_data.is_error())
            return nullptr;
        svg_image_data = image_data.value().ptr();
    }

    auto request = create(document, key, saved.is_in_document);
    auto& resource = PageSnapshotImages::resource(request);
    if (saved.mime_type)
        resource.image_mime_type = Utf16String::from_raw(saved.mime_type).to_utf8();
    if (svg_url) {
        auto data = ByteBuffer::copy(saved.svg_file, saved.svg_file_size);
        if (data.is_error())
            return nullptr;
        resource.svg_file = SharedResourceRequest::Resource::SVGFile { svg_image_data->svg_document().url(), data.release_value() };
    }
    if (saved.is_in_document)
        document.shared_resource_requests().set(move(key), request);
    return request.ptr();
}

void web_page_snapshot_shown_image_requests(DOM::Document& document, void* requests, void (*append)(void*, SharedResourceRequest*))
{
    for (auto const& it : document.shared_resource_requests()) {
        if (auto image_data = it.value->image_data(); image_data && image_data->has_clients())
            append(requests, it.value.ptr());
    }
}

}

namespace Web::DOM::RustFFI {

// NB: The elements in Rust/src that show an image fetch it with these.
void* web_html_shared_resource_request_for_url(Node* document, void const* raw_url, u8 cors_setting)
{
    URL::URL url;
    url.set_from_rust(*static_cast<URL::FFI::RustUrl const*>(raw_url));
    return HTML::SharedResourceRequest::get_or_create(as<Document>(*document), url, static_cast<HTML::CORSSettingAttribute>(cors_setting)).ptr();
}

static void fetch_image_if_needed(HTML::SharedResourceRequest& resource_request, Document& document)
{
    if (!resource_request.needs_fetching())
        return;
    auto request = HTML::create_potential_CORS_request(resource_request.url(), Fetch::Infrastructure::Request::Destination::Image, HTML::CORSSettingAttribute::NoCORS);
    request->set_client(document.relevant_settings_object().address());
    resource_request.fetch_resource(request);
}

void web_svg_fe_image_element_fetch(Node* fe_image, void* raw_resource_request)
{
    auto& resource_request = *static_cast<HTML::SharedResourceRequest*>(raw_resource_request);
    resource_request.add_callbacks(
        GC::create_function(GC::Heap::the(), GC::captures(*fe_image), [](Node& fe_image) {
            auto& document = fe_image.document();
            document.note_svg_paint_resources_changed();
            document.schedule_full_accumulated_visual_context_rebuild(Layout::RustFFI::VisualContextUpdateScope::EveryBox);
            Painting::request_document_repaint(document, InvalidateDisplayList::PaintCommands);
        }),
        nullptr, nullptr, HTML::SharedResourceRequest::ReadsPixels::Yes);
    fetch_image_if_needed(resource_request, fe_image->document());
}

void web_svg_image_element_fetch(Node* image, void* raw_resource_request, u64 fetch_id)
{
    CSS::record_element_replaced_content_input(as<Element>(*image));

    auto& resource_request = *static_cast<HTML::SharedResourceRequest*>(raw_resource_request);
    auto steps_for = [&](ImageElementFetchEnd fetch_end) {
        return GC::create_function<void()>(GC::Heap::the(), GC::captures(*image, fetch_id, fetch_end), [](Node& image, auto& fetch_id, auto& fetch_end) {
            rust_svg_image_element_fetch_ended(&image, fetch_id, fetch_end);
        });
    };
    resource_request.add_callbacks(steps_for(ImageElementFetchEnd::Loaded), steps_for(ImageElementFetchEnd::Failed), steps_for(ImageElementFetchEnd::Stopped));
    fetch_image_if_needed(resource_request, image->document());
}

void web_svg_image_element_queue_event_task(Node* node, u64 task_id)
{
    auto& image = as<Element>(*node);
    image.queue_an_element_task(HTML::Task::Source::DOMManipulation, GC::create_function<void()>(GC::Heap::the(), GC::captures(image, task_id), [](Element& image, auto& task_id) {
        rust_svg_image_element_event_task(&image, task_id);
    }));
}

void web_svg_image_element_image_changed(Node* image)
{
    CSS::record_element_replaced_content_input(as<Element>(*image));
    web_svg_image_element_push_paint_facts(image);
    image->set_needs_layout_update(RustFFI::LayoutUpdateReason::SVGImageElementFetchTheDocument);
}

void web_svg_image_element_push_paint_facts(Node* image)
{
    Painting::push_replaced_image_paint_facts(as<Element>(*image));
}

}
