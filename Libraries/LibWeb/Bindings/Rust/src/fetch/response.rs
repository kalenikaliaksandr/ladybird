/*
 * Copyright (c) 2022-2023, Linus Groh <linusg@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Response, https://fetch.spec.whatwg.org/#response-class

use core::ffi::c_void;
use std::rc::Rc;

use ak::Utf16String;
use libfetch_rust::Embedder;
use libfetch_rust::infrastructure::http::response::{
    CacheState, RedirectTaint, Response as RecordResponse, ResponseType as RecordResponseType,
};
use libhttp_rust::header::Header;
use libhttp_rust::header_list::HeaderListView;
use libjs_rust::api::{EmbedderCell, Gc, GcRefCell, RecordedCell, Trace, Visitor, Vm};
use liburl_rust::url::ExcludeFragment;

use crate::bindings::conversions::{ByteString, UsvString};
use crate::bindings::environment_settings_object::current_settings_object;
use crate::bindings::interface::{InterfaceCell, Ref, Wrappable, allocate, cell_into_abi};
use crate::bindings::world::{self, BrandedCallContext, StoredPromise};
use crate::bindings::{Exception, WebIdlResult};
use crate::fetch::body::{self, ConsumeBodyType};
use crate::fetch::body_init::{BodyInit, BodyWithType, extract_body};
use crate::fetch::fetch_method::{FetchedBodies, fetched_bodies_of_loaded_stream};
use crate::fetch::headers::{Guard, Headers, HeadersInit, SavedHeaderList, isomorphic_encode};
use crate::fetch::infrastructure::fetch_controller::CppFetchController;
use crate::fetch::infrastructure::http::bodies::{CppBody, SavedBody};
use crate::fetch::infrastructure::http::response_view::{CppResponseView, InfrastructureResponse, extract_json_body};
use crate::snapshot::prelude::*;
use crate::streams::readable_stream::ReadableStream;

// https://fetch.spec.whatwg.org/#responsetype
#[derive(Clone, Copy)]
pub(crate) enum ResponseType {
    Basic,
    Cors,
    Default,
    Error,
    Opaque,
    Opaqueredirect,
}

// https://fetch.spec.whatwg.org/#responseinit
pub(crate) struct ResponseInit {
    pub(crate) status: u16,
    pub(crate) status_text: ByteString,
    pub(crate) headers: Option<HeadersInit>,
}

// https://fetch.spec.whatwg.org/#null-body-status
fn is_null_body_status(status: u16) -> bool {
    // A null body status is a status that is 101, 103, 204, 205, or 304.
    matches!(status, 101 | 103 | 204 | 205 | 304)
}

// https://fetch.spec.whatwg.org/#ok-status
pub(crate) fn is_ok_status(status: u16) -> bool {
    // An ok status is a status in the range 200 to 299, inclusive.
    (200..=299).contains(&status)
}

// https://fetch.spec.whatwg.org/#redirect-status
fn is_redirect_status(status: u16) -> bool {
    // A redirect status is a status that is 301, 302, 303, 307, or 308.
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

// https://httpwg.org/specs/rfc9112.html#status.line
fn is_valid_status_text(status_text: &[u8]) -> bool {
    // A status text is valid if it is either the empty string or matches the reason-phrase token production.
    // reason-phrase  = 1*( HTAB / SP / VCHAR / obs-text )
    // VCHAR          = %x21-7E
    // obs-text       = %x80-FF
    status_text
        .iter()
        .all(|&byte| byte == b'\t' || byte == b' ' || (0x21..=0x7E).contains(&byte) || byte >= 0x80)
}

// https://fetch.spec.whatwg.org/#response-class
pub(crate) struct Response {
    // https://fetch.spec.whatwg.org/#concept-response-response
    // A Response object has an associated response (a response).
    // NB: The body of the response is the body of the object, with its stream.
    response: InfrastructureResponse,

    // https://fetch.spec.whatwg.org/#response-headers
    // A Response object also has an associated headers (null or a Headers object), initially null.
    headers: Ref<Headers>,

    /// What the abort steps of the fetch() call that made the object know, once the fetch has ended.
    fetched_bodies: RecordedCell<Option<Gc<EmbedderCell<FetchedBodies>>>>,
    /// The controller of that fetch() call, which its abort steps hold weakly.
    fetch_controller: GcRefCell<Option<CppFetchController>>,
}

// SAFETY: This visits every cell that the object refers to: the bodies of its response and of its response's unsafe
//         response, its headers, its fetched bodies and their controller.
unsafe impl Trace for Response {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        self.response.body.trace(visitor);
        self.response.unsafe_response().body.trace(visitor);
        self.headers.trace(visitor);
        self.fetched_bodies.trace(visitor);
        self.fetch_controller.trace(visitor);
    }
}

impl Wrappable for Response {}

impl ResponseType {
    fn from_record(r#type: RecordResponseType) -> Self {
        match r#type {
            RecordResponseType::Basic => Self::Basic,
            RecordResponseType::Cors => Self::Cors,
            RecordResponseType::Default => Self::Default,
            RecordResponseType::Error => Self::Error,
            RecordResponseType::Opaque => Self::Opaque,
            RecordResponseType::OpaqueRedirect => Self::Opaqueredirect,
        }
    }
}

impl Response {
    // https://fetch.spec.whatwg.org/#response-create
    // NB: This creates a Response object for a response that the fetch engine delivered, which the object reads once.
    pub(crate) fn create(vm: &Vm, response: CppResponseView, guard: Guard) -> Ref<Self> {
        Self::create_with_record(vm, response.describe(), guard)
    }

    // https://fetch.spec.whatwg.org/#response-create
    pub(crate) fn create_with_record(vm: &Vm, mut response: InfrastructureResponse, guard: Guard) -> Ref<Self> {
        // NB: Headers that script can change are the response's own.
        if guard != Guard::Immutable {
            response.unshare_header_list();
        }

        // 1. Let responseObject be a new Response object with realm.
        // 2. Set responseObject’s response to response.
        // 3. Set responseObject’s headers to a new Headers object with realm, whose headers list is response’s headers
        //    list and guard is guard.
        // 4. Return responseObject.
        let headers = Headers::create(vm, response.header_list.clone(), guard);
        allocate(vm, |_| Self {
            response,
            headers,
            fetched_bodies: RecordedCell::new(None),
            fetch_controller: GcRefCell::new(None),
        })
    }

    pub(crate) fn set_fetched_bodies(
        &self,
        vm: &Vm,
        fetched_bodies: Gc<EmbedderCell<FetchedBodies>>,
        fetch_controller: CppFetchController,
    ) {
        self.fetched_bodies.set(Some(fetched_bodies));
        *self.fetch_controller.borrow_mut(vm) = Some(fetch_controller);
    }

    // https://fetch.spec.whatwg.org/#initialize-a-response
    // NB: This initializes a new response before the Response object holding it is created, so the object's response
    //     is complete from the start. Nothing can observe the order.
    fn initialize(vm: &Vm, init: ResponseInit, body: Option<BodyWithType>) -> WebIdlResult<Self> {
        let mut response = InfrastructureResponse::new();
        let headers = Headers::create(vm, response.header_list.clone(), Guard::Response);

        // 1. If init["status"] is not in the range 200 to 599, inclusive, then throw a RangeError.
        if !(200..=599).contains(&init.status) {
            return Err(Exception::range_error("Status must be in range 200-599"));
        }

        // 2. If init["statusText"] is not the empty string and does not match the reason-phrase token production,
        //    then throw a TypeError.
        let status_text = init.status_text.as_bytes();
        if !is_valid_status_text(status_text) {
            return Err(Exception::type_error(
                "Invalid statusText: does not match the reason-phrase token production",
            ));
        }

        // 3. Set response’s response’s status to init["status"].
        response.status = init.status;

        // 4. Set response’s response’s status message to init["statusText"].
        // NB: The status message holds the UTF-8 encoding of the code points of the statusText, which the statusText
        //     getter decodes again.
        response.status_message = String::from_iter(status_text.iter().map(|&byte| char::from(byte))).into_bytes();

        // 5. If init["headers"] exists, then fill response’s headers with init["headers"].
        if let Some(init_headers) = init.headers {
            headers.fill(init_headers)?;
        }

        // 6. If body was given, then:
        if let Some(body) = body {
            // 1. If response’s status is a null body status, then throw a TypeError.
            if is_null_body_status(init.status) {
                return Err(Exception::type_error(
                    "Response with null body status cannot have a body",
                ));
            }

            // 2. Set response’s body to body’s body.
            response.body = Some(body.body);

            // 3. If body’s type is non-null and response’s header list does not contain `Content-Type`, then append
            //    (`Content-Type`, body’s type) to response’s header list.
            if let Some(r#type) = &body.r#type
                && !response.header_list.borrow().contains(b"Content-Type")
            {
                response
                    .header_list
                    .borrow_mut()
                    .append(Header::new(b"Content-Type".as_slice(), isomorphic_encode(r#type)));
            }
        }

        Ok(Self {
            response,
            headers,
            fetched_bodies: RecordedCell::new(None),
            fetch_controller: GcRefCell::new(None),
        })
    }

    /// https://fetch.spec.whatwg.org/#concept-response-response
    pub(crate) fn record(&self) -> &InfrastructureResponse {
        &self.response
    }

    /// A response of LibFetch's C++ fetch engine with the fields of the response, which C++ reads.
    pub(crate) fn engine_response(&self) -> CppResponseView {
        CppResponseView::materialize(&self.response)
    }

    // https://fetch.spec.whatwg.org/#dom-response
    pub(crate) fn construct(
        cx: &BrandedCallContext<'_>,
        body: Option<BodyInit>,
        init: ResponseInit,
    ) -> WebIdlResult<Self> {
        // 1. Set this’s response to a new response.
        // 2. Set this’s headers to a new Headers object with this’s relevant realm, whose header list is this’s
        //    response’s header list and guard is "response".
        // 3. Let bodyWithType be null.
        // 4. If body is non-null, then set bodyWithType to the result of extracting body.
        let body_with_type = match &body {
            Some(body) => Some(extract_body(cx.realm(), body, false)?),
            None => None,
        };

        // 5. Perform initialize a response given this, init, and bodyWithType.
        Self::initialize(cx.vm(), init, body_with_type)
    }

    // https://fetch.spec.whatwg.org/#dom-response-error
    pub(crate) fn error(cx: &BrandedCallContext<'_>) -> WebIdlResult<Ref<Self>> {
        // The static error() method steps are to return the result of creating a Response object, given a new network
        // error, "immutable", and the current realm.
        Ok(Self::create_with_record(
            cx.vm(),
            InfrastructureResponse::network_error("Response created via `Response.error()`".to_owned()),
            Guard::Immutable,
        ))
    }

    // https://fetch.spec.whatwg.org/#dom-response-redirect
    pub(crate) fn redirect(cx: &BrandedCallContext<'_>, url: UsvString, status: u16) -> WebIdlResult<Ref<Self>> {
        let vm = cx.vm();

        // 1. Let parsedURL be the result of parsing url with current settings object’s API base URL.
        // 2. If parsedURL is failure, then throw a TypeError.
        let Some(parsed_url) = current_settings_object(vm).parse_url(url.as_utf16_string()) else {
            return Err(Exception::type_error("Redirect URL is not valid"));
        };

        // 3. If status is not a redirect status, then throw a RangeError.
        if !is_redirect_status(status) {
            return Err(Exception::range_error(
                "Status must be one of 301, 302, 303, 307, or 308",
            ));
        }

        // NB: Step 4 runs after steps 5 to 7, so the Response object's response is complete when it is created.
        //     Nothing can observe the order.
        let mut response = InfrastructureResponse::new();

        // 5. Set responseObject’s response’s status to status.
        response.status = status;

        // 6. Let value be parsedURL, serialized and isomorphic encoded.
        let value = parsed_url.serialize(ExcludeFragment::No);

        // 7. Append (`Location`, value) to responseObject’s response’s header list.
        response
            .header_list
            .borrow_mut()
            .append(Header::new(b"Location".as_slice(), value.as_bytes()));

        // 4. Let responseObject be the result of creating a Response object, given a new response, "immutable", and
        //    the current realm.
        // 8. Return responseObject.
        Ok(Self::create_with_record(vm, response, Guard::Immutable))
    }

    // https://fetch.spec.whatwg.org/#dom-response-json
    pub(crate) fn json_response<'w>(
        cx: &mut BrandedCallContext<'w>,
        data: world::Value<'w>,
        init: ResponseInit,
    ) -> WebIdlResult<Ref<Self>> {
        let vm = cx.vm();

        // 1. Let bytes the result of running serialize a JavaScript value to JSON bytes on data.
        // 2. Let body be the result of extracting bytes.
        let body = extract_json_body(vm, cx.realm(), data.raw())?;

        // 3. Let responseObject be the result of creating a Response object, given a new response, "response", and
        //    the current realm.
        // 4. Perform initialize a response given responseObject, init, and (body, "application/json").
        let response_object = Self::initialize(
            vm,
            init,
            Some(BodyWithType {
                body,
                r#type: Some(Utf16String::from_ascii(b"application/json")),
            }),
        )?;

        // 5. Return responseObject.
        Ok(allocate(vm, |_| response_object))
    }

    // https://fetch.spec.whatwg.org/#concept-body-body
    pub(crate) fn associated_body(&self) -> Option<&CppBody> {
        // Objects including the Body interface mixin have an associated body (null or a body).
        // A Response object’s body is its response’s body.
        self.response.body.as_ref()
    }

    // https://fetch.spec.whatwg.org/#dom-response-type
    pub(crate) fn r#type(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<ResponseType> {
        // The type getter steps are to return this’s response’s type.
        Ok(ResponseType::from_record(self.response.r#type))
    }

    // https://fetch.spec.whatwg.org/#dom-response-url
    pub(crate) fn url(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<UsvString> {
        // The url getter steps are to return the empty string if this’s response’s URL is null; otherwise this’s
        // response’s URL, serialized with exclude fragment set to true.
        Ok(UsvString::from_ascii(
            self.response
                .url()
                .map_or("", |url| url.serialize(ExcludeFragment::Yes))
                .as_bytes(),
        ))
    }

    // https://fetch.spec.whatwg.org/#dom-response-redirected
    pub(crate) fn redirected(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<bool> {
        // The redirected getter steps are to return true if this’s response’s URL list has more than one item;
        // otherwise false.
        Ok(self.response.url_list.len() > 1)
    }

    // https://fetch.spec.whatwg.org/#dom-response-status
    pub(crate) fn status(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u16> {
        // The status getter steps are to return this’s response’s status.
        Ok(self.response.status)
    }

    // https://fetch.spec.whatwg.org/#dom-response-ok
    pub(crate) fn ok(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<bool> {
        // The ok getter steps are to return true if this’s response’s status is an ok status; otherwise false.
        Ok(is_ok_status(self.response.status))
    }

    // https://fetch.spec.whatwg.org/#dom-response-statustext
    pub(crate) fn status_text(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        // The statusText getter steps are to return this’s response’s status message.
        Ok(Utf16String::from_utf8(&String::from_utf8_lossy(
            &self.response.status_message,
        )))
    }

    // https://fetch.spec.whatwg.org/#dom-response-headers
    pub(crate) fn headers(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Ref<Headers>> {
        // The headers getter steps are to return this’s headers.
        Ok(self.headers)
    }

    // https://fetch.spec.whatwg.org/#dom-response-clone
    pub(crate) fn clone(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<Ref<Self>> {
        // 1. If this is unusable, then throw a TypeError.
        if body::is_unusable(self.associated_body()) {
            return Err(Exception::type_error("Response is unusable"));
        }

        // 2. Let clonedResponse be the result of cloning this’s response.
        let cloned_response = self.response.clone_with_body(|body| body.clone_body(cx.realm()));
        if let (Some(fetched_bodies), Some(body)) = (self.fetched_bodies.get(), self.associated_body()) {
            fetched_bodies.set_response_stream(cx.vm(), body.stream());
        }

        // 3. Return the result of creating a Response object, given clonedResponse, this’s headers’s guard, and this’s
        //    relevant realm.
        Ok(Self::create_with_record(cx.vm(), cloned_response, self.headers.guard()))
    }

    // https://fetch.spec.whatwg.org/#dom-body-body
    pub(crate) fn body(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<Ref<ReadableStream>>> {
        Ok(body::body(self.associated_body()))
    }

    // https://fetch.spec.whatwg.org/#dom-body-bodyused
    pub(crate) fn body_used(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<bool> {
        Ok(body::body_used(self.associated_body()))
    }

    pub(crate) fn consume_body(&self, vm: &Vm, promise: StoredPromise, r#type: ConsumeBodyType) -> WebIdlResult<()> {
        body::consume_body(vm, promise, self.associated_body(), r#type, &self.response.header_list);
        Ok(())
    }

    // https://fetch.spec.whatwg.org/#dom-body-arraybuffer
    pub(crate) fn array_buffer(&self, cx: &BrandedCallContext<'_>, promise: StoredPromise) -> WebIdlResult<()> {
        self.consume_body(cx.vm(), promise, ConsumeBodyType::ArrayBuffer)
    }

    // https://fetch.spec.whatwg.org/#dom-body-blob
    pub(crate) fn blob(&self, cx: &BrandedCallContext<'_>, promise: StoredPromise) -> WebIdlResult<()> {
        self.consume_body(cx.vm(), promise, ConsumeBodyType::Blob)
    }

    // https://fetch.spec.whatwg.org/#dom-body-bytes
    pub(crate) fn bytes(&self, cx: &BrandedCallContext<'_>, promise: StoredPromise) -> WebIdlResult<()> {
        self.consume_body(cx.vm(), promise, ConsumeBodyType::Bytes)
    }

    // https://fetch.spec.whatwg.org/#dom-body-formdata
    pub(crate) fn form_data(&self, cx: &BrandedCallContext<'_>, promise: StoredPromise) -> WebIdlResult<()> {
        self.consume_body(cx.vm(), promise, ConsumeBodyType::FormData)
    }

    // https://fetch.spec.whatwg.org/#dom-body-json
    pub(crate) fn json(&self, cx: &BrandedCallContext<'_>, promise: StoredPromise) -> WebIdlResult<()> {
        self.consume_body(cx.vm(), promise, ConsumeBodyType::Json)
    }

    // https://fetch.spec.whatwg.org/#dom-body-text
    pub(crate) fn text(&self, cx: &BrandedCallContext<'_>, promise: StoredPromise) -> WebIdlResult<()> {
        self.consume_body(cx.vm(), promise, ConsumeBodyType::Text)
    }

    // https://fetch.spec.whatwg.org/#dom-body-textstream
    pub(crate) fn text_stream(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<Ref<ReadableStream>> {
        body::text_stream(cx, self.associated_body())
    }
}

/// A new Response object whose response is the response and whose headers have the guard,
/// https://fetch.spec.whatwg.org/#response-create
///
/// # Safety
///
/// `response` must be a live response.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rust_fetch_response_create(response: *mut c_void, guard: u8) -> *mut c_void {
    let vm = Vm::of_this_thread();
    // SAFETY: The caller passes a live response.
    let response = unsafe { CppResponseView::from_raw(response) };
    cell_into_abi(Response::create(vm, response, Guard::from_abi(guard)))
}

/// The response of LibFetch's C++ fetch engine for the response of the Response object.
#[unsafe(no_mangle)]
pub extern "C" fn web_rust_fetch_response_response(response: &InterfaceCell) -> *mut c_void {
    response.implementation::<Response>().engine_response().as_ptr()
}

/// The names of the values of enumerations that LibFetch has.
const TYPES: &[(RecordResponseType, &str)] = &[
    (RecordResponseType::Basic, "basic"),
    (RecordResponseType::Cors, "cors"),
    (RecordResponseType::Default, "default"),
    (RecordResponseType::Error, "error"),
    (RecordResponseType::Opaque, "opaque"),
    (RecordResponseType::OpaqueRedirect, "opaqueredirect"),
];
const CACHE_STATES: &[(CacheState, &str)] = &[(CacheState::Local, "local"), (CacheState::Validated, "validated")];
const REDIRECT_TAINTS: &[(RedirectTaint, &str)] = &[
    (RedirectTaint::SameOrigin, "same-origin"),
    (RedirectTaint::SameSite, "same-site"),
    (RedirectTaint::CrossSite, "cross-site"),
];

/// https://fetch.spec.whatwg.org/#concept-response, without its body and its internal response.
#[derive(Snapshot)]
struct SavedResponseFields {
    #[snapshot("type")]
    r#type: Utf16String,
    #[snapshot("aborted flag")]
    aborted: bool,
    #[snapshot("URL list")]
    url_list: Vec<SavedUrl>,
    #[snapshot("status")]
    status: u16,
    #[snapshot("status message")]
    status_message: SavedBytes,
    #[snapshot("header list")]
    header_list: SavedHeaderList,
    #[snapshot("cache state")]
    cache_state: Option<Utf16String>,
    #[snapshot("CORS-exposed header-name list")]
    cors_exposed_header_name_list: Vec<SavedBytes>,
    #[snapshot("range-requested flag")]
    range_requested: bool,
    #[snapshot("request-includes-credentials")]
    request_includes_credentials: bool,
    #[snapshot("timing allow passed flag")]
    timing_allow_passed: bool,
    #[snapshot("redirect taint")]
    redirect_taint: Utf16String,
    #[snapshot("padding")]
    padding: Option<u32>,
    #[snapshot("message of the network error")]
    network_error_message: Option<Utf16String>,
}

impl SavedResponseFields {
    fn of<E: Embedder>(response: &RecordResponse<E>) -> Self {
        let RecordResponse {
            r#type,
            aborted,
            url_list,
            status,
            status_message,
            header_list,
            body: _,
            cache_state,
            cors_exposed_header_name_list,
            range_requested,
            request_includes_credentials,
            timing_allow_passed,
            redirect_taint,
            padding,
            network_error_message,
            internal_response: _,
        } = response;
        Self {
            r#type: name_in(TYPES, *r#type),
            aborted: *aborted,
            url_list: url_list.iter().cloned().map(SavedUrl).collect(),
            status: *status,
            status_message: SavedBytes(status_message.clone()),
            header_list: SavedHeaderList::of(&header_list.borrow()),
            cache_state: cache_state.map(|cache_state| name_in(CACHE_STATES, cache_state)),
            cors_exposed_header_name_list: cors_exposed_header_name_list.iter().cloned().map(SavedBytes).collect(),
            range_requested: *range_requested,
            request_includes_credentials: *request_includes_credentials,
            timing_allow_passed: *timing_allow_passed,
            redirect_taint: name_in(REDIRECT_TAINTS, *redirect_taint),
            padding: *padding,
            network_error_message: network_error_message.as_deref().map(Utf16String::from_utf8),
        }
    }

    fn to_response(&self) -> Result<InfrastructureResponse, Refusal> {
        let cache_state = self.cache_state.as_ref();
        Ok(InfrastructureResponse {
            r#type: value_in(TYPES, &self.r#type)?,
            aborted: self.aborted,
            url_list: self.url_list.iter().map(|url| url.0.clone()).collect(),
            status: self.status,
            status_message: self.status_message.0.clone(),
            header_list: self.header_list.to_header_list(),
            body: None,
            cache_state: cache_state.map(|name| value_in(CACHE_STATES, name)).transpose()?,
            cors_exposed_header_name_list: self
                .cors_exposed_header_name_list
                .iter()
                .map(|name| name.0.clone())
                .collect(),
            range_requested: self.range_requested,
            request_includes_credentials: self.request_includes_credentials,
            timing_allow_passed: self.timing_allow_passed,
            redirect_taint: value_in(REDIRECT_TAINTS, &self.redirect_taint)?,
            padding: self.padding,
            network_error_message: self.network_error_message.as_ref().map(Utf16String::to_utf8),
            internal_response: None,
        })
    }
}

/// https://fetch.spec.whatwg.org/#concept-response, with a body of the kind `B`.
#[derive(Snapshot, Trace)]
pub(crate) struct SavedResponseRecord {
    #[gc(untraced)]
    #[snapshot("response")]
    response: SavedResponseFields,
    #[gc(untraced)]
    #[snapshot("internal response")]
    internal_response: Option<SavedResponseFields>,
    /// A filtered response that hides no header has the header list of its internal response.
    #[snapshot("header list is that of the internal response")]
    shares_header_list: bool,
    /// The one of the internal response if there is one.
    #[snapshot("body")]
    body: Option<SavedBody>,
    /// As that of a filtered response can be when its internal response has one.
    #[snapshot("body is null")]
    body_is_null: bool,
}

impl SavedResponseRecord {
    pub(crate) fn of<E: Embedder>(response: &RecordResponse<E>, body: Option<SavedBody>, body_is_null: bool) -> Self {
        let internal_response = response.internal_response.as_deref();
        Self {
            response: SavedResponseFields::of(response),
            internal_response: internal_response.map(SavedResponseFields::of),
            shares_header_list: internal_response
                .is_some_and(|internal_response| Rc::ptr_eq(&response.header_list, &internal_response.header_list)),
            body,
            body_is_null,
        }
    }

    /// The response, whose body is given by `body`.
    pub(crate) fn to_response(&self, body: Option<CppBody>) -> Result<InfrastructureResponse, Refusal> {
        let mut response = self.response.to_response()?;
        response.body = body.clone().filter(|_| !self.body_is_null);
        if let Some(internal_response) = &self.internal_response {
            let mut internal_response = internal_response.to_response()?;
            internal_response.body = body;
            if self.shares_header_list {
                response.header_list = internal_response.header_list.clone();
            }
            response.internal_response = Some(Box::new(internal_response));
        }
        Ok(response)
    }

    pub(crate) fn body(&self) -> Option<&SavedBody> {
        self.body.as_ref()
    }

    pub(crate) fn body_is_null(&self) -> bool {
        self.body_is_null
    }
}

/// https://fetch.spec.whatwg.org/#response-class
#[derive(Snapshot)]
pub(crate) struct SavedResponse {
    #[snapshot("response")]
    response: SavedResponseRecord,
    #[snapshot("headers")]
    headers: Ref<Headers>,
}

impl SavedInterface for Response {
    type Saved = SavedResponse;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self {
            response,
            headers,
            fetched_bodies: made_again!("the stream of the body has what script can tell of it"),
            fetch_controller: made_again!("the stream of the body has what script can tell of it"),
        } = self;
        let body = response.unsafe_response().body.as_ref();
        SavedResponse {
            response: SavedResponseRecord::of(response, body.map(CppBody::to_saved), response.body.is_none()),
            headers: *headers,
        }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        let body = saved.response.body().map(SavedBody::to_body);
        Ok(Self {
            response: saved.response.to_response(body)?,
            headers: saved.headers,
            fetched_bodies: RecordedCell::new(None),
            fetch_controller: GcRefCell::new(None),
        })
    }

    fn after_load(this: Ref<Self>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        this.headers.share_header_list(&this.response.header_list)?;
        after_insertion(loader, Stage::Elements, move |loader| {
            if let Some(body) = this.associated_body() {
                this.fetched_bodies
                    .set(fetched_bodies_of_loaded_stream(loader, body.stream()));
            }
            Ok(())
        });
        Ok(())
    }
}
