/*
 * Copyright (c) 2025, Luke Wilde <lukew@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! PerformanceResourceTiming, https://w3c.github.io/resource-timing/#dom-performanceresourcetiming

use core::ffi::c_void;

use ak::Utf16String;
use libfetch_rust::infrastructure::http::response;
use libjs_rust::api::{Gc, MarkedVec, Realm, Trace, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::conversions::{ByteString, FrozenArray};
use crate::bindings::cpp_cell::{LentCppCell, cpp_class};
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::bindings::environment_settings_object::{CppEnvironmentSettingsObject, relevant_settings_object};
use crate::bindings::interface::{Wrappable, allocate, inherits};
use crate::bindings::lent_string::LentUtf16FlyString;
use crate::bindings::world::BrandedCallContext;
use crate::css::font_loader::FontLoader;
use crate::dom::document::CppDocument;
use crate::fetch::infrastructure::fetch_timing_info::CppFetchTimingInfo;
use crate::fetch::infrastructure::fetch_timing_info::SavedFetchTimingInfo;
use crate::performance_timeline::performance_entry::SavedPerformanceEntry;
use crate::performance_timeline::performance_entry::{AnyPerformanceEntry, PerformanceEntry};
use crate::performance_timeline::performance_timeline::PerformanceTimeline;
use crate::server_timing::performance_server_timing::parse_a_server_timing_header_field;
use crate::snapshot::interfaces::for_each_embedder_cell;
use crate::snapshot::prelude::*;

/// https://w3c.github.io/resource-timing/#dom-renderblockingstatustype
#[derive(Clone, Copy)]
pub(crate) enum RenderBlockingStatusType {
    Blocking,
    NonBlocking,
}

/// https://fetch.spec.whatwg.org/#concept-response-cache-state
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheState {
    Local,
    Validated,
}

impl CacheState {
    pub(crate) fn from_abi(cache_state: u8) -> Option<Self> {
        match cache_state {
            0 => None,
            1 => Some(Self::Local),
            2 => Some(Self::Validated),
            _ => unreachable!("C++ passes a cache state"),
        }
    }
}

/// https://fetch.spec.whatwg.org/#response-body-info
pub(crate) struct ResponseBodyInfo {
    pub(crate) encoded_size: u64,
    pub(crate) decoded_size: u64,
    pub(crate) content_type: Utf16String,
}

#[repr(C)]
pub(crate) struct ResponseBodyInfoAbi {
    encoded_size: u64,
    decoded_size: u64,
    content_type: usize,
}

impl ResponseBodyInfoAbi {
    /// # Safety
    ///
    /// The content type must be a raw string that C++ hands over.
    pub(crate) unsafe fn into_body_info(self) -> ResponseBodyInfo {
        ResponseBodyInfo {
            encoded_size: self.encoded_size,
            decoded_size: self.decoded_size,
            // SAFETY: The caller hands over the string.
            content_type: unsafe { Utf16String::from_raw_owned(self.content_type) },
        }
    }
}

impl From<response::CacheState> for CacheState {
    fn from(cache_state: response::CacheState) -> Self {
        match cache_state {
            response::CacheState::Local => Self::Local,
            response::CacheState::Validated => Self::Validated,
        }
    }
}

/// https://w3c.github.io/resource-timing/#dom-performanceresourcetiming
#[derive(Trace)]
#[repr(C)]
pub(crate) struct PerformanceResourceTiming {
    entry: PerformanceEntry,
    initiator_type: Utf16String,
    #[gc(untraced)]
    timing_info: CppFetchTimingInfo,
    time_origin: f64,
    #[gc(untraced)]
    response_body_info: ResponseBodyInfo,
    #[gc(untraced)]
    cache_mode: Option<CacheState>,
    response_status: u16,
    delivery_type: Utf16String,
}

impl Wrappable for PerformanceResourceTiming {}

inherits!(PerformanceResourceTiming, PerformanceEntry, entry);

// https://w3c.github.io/resource-timing/#dfn-convert-fetch-timestamp
pub(crate) fn convert_fetch_timestamp(time_stamp: f64, time_origin: f64) -> f64 {
    // 1. If ts is zero, return zero.
    if time_stamp == 0.0 {
        return 0.0;
    }

    // 2. Otherwise, return the relative high resolution coarse time given ts and global.
    time_stamp - time_origin
}

impl PerformanceResourceTiming {
    // https://w3c.github.io/resource-timing/#dfn-setup-the-resource-timing-entry
    #[expect(clippy::too_many_arguments, reason = "these are the inputs of the algorithm")]
    pub(crate) fn setup_the_resource_timing_entry(
        realm: Gc<Realm>,
        initiator_type: Utf16String,
        requested_url: Utf16String,
        timing_info: CppFetchTimingInfo,
        cache_mode: Option<CacheState>,
        body_info: ResponseBodyInfo,
        response_status: u16,
        mut delivery_type: Utf16String,
    ) -> Self {
        // 1. Assert that cacheMode is the empty string, "local", or "validated".

        // 2. Let global be entry's relevant global object.
        // NB: The realm is that of global.
        let time_origin = relevant_settings_object(realm.global_object()).time_origin();

        // 3. Initialize entry given the result of converting timingInfo's start time given global, "resource",
        //    requestedURL, and the result of converting timingInfo's end time given global.
        let timing = timing_info.read();
        let entry = PerformanceEntry::initialize(
            convert_fetch_timestamp(timing.start_time, time_origin),
            Utf16String::from_utf8("resource"),
            requested_url,
            convert_fetch_timestamp(timing.end_time, time_origin),
        );

        // 4. Set entry's initiator type to initiatorType.
        // 5. Set entry's requested URL to requestedURL.
        // NB: The entry's name, which step 3 initialized, is its requested URL.
        // 6. Set entry's timing info to timingInfo.
        // 7. Set entry's resource info to bodyInfo.
        // 8. Set entry's cache mode to cacheMode.
        // 9. Set entry's response status to responseStatus.

        // 10. If deliveryType is the empty string and cacheMode is not, then set deliveryType to "cache".
        if delivery_type.is_empty() && cache_mode.is_some() {
            delivery_type = Utf16String::from_utf8("cache");
        }

        // 11. Set entry's delivery type to deliveryType.
        Self {
            entry,
            initiator_type,
            timing_info,
            time_origin,
            response_body_info: body_info,
            cache_mode,
            response_status,
            delivery_type,
        }
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-initiatortype
    pub(crate) fn initiator_type(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        // The initiatorType getter steps are to return the initiator type for this.
        Ok(self.initiator_type.clone())
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-deliverytype
    pub(crate) fn delivery_type(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        // The deliveryType getter steps are to return the delivery type for this.
        Ok(self.delivery_type.clone())
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-nexthopprotocol
    pub(crate) fn next_hop_protocol(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<ByteString> {
        // The nextHopProtocol getter steps are to isomorphic decode this's timing info's final connection timing info's
        // ALPN negotiated protocol. See Recording connection timing info for more info.
        // NOTE: "final connection timing info" can be null, e.g. if this is the timing of a cross-origin resource and
        //       the Timing-Allow-Origin check fails. We return empty string in this case.
        Ok(ByteString::from_bytes(self.timing_info.alpn_negotiated_protocol()))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-workerstart
    pub(crate) fn worker_start(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The workerStart getter steps are to convert fetch timestamp for this's timing info's final service worker start
        // time and the relevant global object for this. See HTTP fetch for more info.
        Ok(convert_fetch_timestamp(
            self.timing_info.read().final_service_worker_start_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-redirectstart
    pub(crate) fn redirect_start(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        if let AnyPerformanceEntry::PerformanceNavigationTiming(entry) = self.entry.object() {
            return Ok(entry.redirect_start());
        }
        Ok(self.resource_timing_redirect_start())
    }

    pub(crate) fn resource_timing_redirect_start(&self) -> f64 {
        // The redirectStart getter steps are to convert fetch timestamp for this's timing info's redirect start time and
        // the relevant global object for this. See HTTP-redirect fetch for more info.
        convert_fetch_timestamp(self.timing_info.read().redirect_start_time, self.time_origin)
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-redirectend
    pub(crate) fn redirect_end(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        if let AnyPerformanceEntry::PerformanceNavigationTiming(entry) = self.entry.object() {
            return Ok(entry.redirect_end());
        }
        Ok(self.resource_timing_redirect_end())
    }

    pub(crate) fn resource_timing_redirect_end(&self) -> f64 {
        // The redirectEnd getter steps are to convert fetch timestamp for this's timing info's redirect end time and the
        // relevant global object for this. See HTTP-redirect fetch for more info.
        convert_fetch_timestamp(self.timing_info.read().redirect_end_time, self.time_origin)
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-fetchstart
    pub(crate) fn fetch_start(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The fetchStart getter steps are to convert fetch timestamp for this's timing info's post-redirect start time and
        // the relevant global object for this. See HTTP fetch for more info.
        Ok(convert_fetch_timestamp(
            self.timing_info.read().post_redirect_start_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-domainlookupstart
    pub(crate) fn domain_lookup_start(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The domainLookupStart getter steps are to convert fetch timestamp for this's timing info's final connection
        // timing info's domain lookup start time and the relevant global object for this. See Recording connection timing
        // info for more info.
        // NOTE: "final connection timing info" can be null, e.g. if this is the timing of a cross-origin resource and
        //       the Timing-Allow-Origin check fails. We return 0.0 in this case.
        let Some(connection_timing_info) = self.timing_info.read().final_connection_timing_info() else {
            return Ok(0.0);
        };

        Ok(convert_fetch_timestamp(
            connection_timing_info.domain_lookup_start_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-domainlookupend
    pub(crate) fn domain_lookup_end(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The domainLookupEnd getter steps are to convert fetch timestamp for this's timing info's final connection timing
        // info's domain lookup end time and the relevant global object for this. See Recording connection timing info for
        // more info.
        // NOTE: "final connection timing info" can be null, e.g. if this is the timing of a cross-origin resource and
        //       the Timing-Allow-Origin check fails. We return 0.0 in this case.
        let Some(connection_timing_info) = self.timing_info.read().final_connection_timing_info() else {
            return Ok(0.0);
        };

        Ok(convert_fetch_timestamp(
            connection_timing_info.domain_lookup_end_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-connectstart
    pub(crate) fn connect_start(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The connectStart getter steps are to convert fetch timestamp for this's timing info's final connection timing
        // info's connection start time and the relevant global object for this. See Recording connection timing info for
        // more info.
        // NOTE: "final connection timing info" can be null, e.g. if this is the timing of a cross-origin resource and
        //       the Timing-Allow-Origin check fails. We return 0.0 in this case.
        let Some(connection_timing_info) = self.timing_info.read().final_connection_timing_info() else {
            return Ok(0.0);
        };

        Ok(convert_fetch_timestamp(
            connection_timing_info.connection_start_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-connectend
    pub(crate) fn connect_end(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The connectEnd getter steps are to convert fetch timestamp for this's timing info's final connection timing
        // info's connection end time and the relevant global object for this. See Recording connection timing info for
        // more info.
        // NOTE: "final connection timing info" can be null, e.g. if this is the timing of a cross-origin resource and
        //       the Timing-Allow-Origin check fails. We return 0.0 in this case.
        let Some(connection_timing_info) = self.timing_info.read().final_connection_timing_info() else {
            return Ok(0.0);
        };

        Ok(convert_fetch_timestamp(
            connection_timing_info.connection_end_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-secureconnectionstart
    pub(crate) fn secure_connection_start(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The secureConnectionStart getter steps are to convert fetch timestamp for this's timing info's final connection
        // timing info's secure connection start time and the relevant global object for this. See Recording connection
        // timing info for more info.
        // NOTE: "final connection timing info" can be null, e.g. if this is the timing of a cross-origin resource and
        //       the Timing-Allow-Origin check fails. We return 0.0 in this case.
        let Some(connection_timing_info) = self.timing_info.read().final_connection_timing_info() else {
            return Ok(0.0);
        };

        Ok(convert_fetch_timestamp(
            connection_timing_info.secure_connection_start_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-requeststart
    pub(crate) fn request_start(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The requestStart getter steps are to convert fetch timestamp for this's timing info's final network-request
        // start time and the relevant global object for this. See HTTP fetch for more info.
        Ok(convert_fetch_timestamp(
            self.timing_info.read().final_network_request_start_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-finalresponseheadersstart
    pub(crate) fn final_response_headers_start(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The finalResponseHeadersStart getter steps are to convert fetch timestamp for this's timing info's final
        // network-response start time and the relevant global object for this. See HTTP fetch for more info.
        Ok(convert_fetch_timestamp(
            self.timing_info.read().final_network_response_start_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-firstinterimresponsestart
    pub(crate) fn first_interim_response_start(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The firstInterimResponseStart getter steps are to convert fetch timestamp for this's timing info's first interim
        // network-response start time and the relevant global object for this. See HTTP fetch for more info.
        Ok(convert_fetch_timestamp(
            self.timing_info.read().first_interim_network_response_start_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-responsestart
    pub(crate) fn response_start(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The responseStart getter steps are to return this's firstInterimResponseStart if it is not 0;
        // Otherwise this's finalResponseHeadersStart.
        let first_interim_response_start_time = self.first_interim_response_start(cx)?;
        if first_interim_response_start_time != 0.0 {
            return Ok(first_interim_response_start_time);
        }

        self.final_response_headers_start(cx)
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-responseend
    pub(crate) fn response_end(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        // The responseEnd getter steps are to convert fetch timestamp for this's timing info's end time and the relevant
        // global object for this. See fetch for more info.
        Ok(convert_fetch_timestamp(
            self.timing_info.read().end_time,
            self.time_origin,
        ))
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-encodedbodysize
    pub(crate) fn encoded_body_size(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u64> {
        // The encodedBodySize getter steps are to return this's resource info's encoded size.
        Ok(self.response_body_info.encoded_size)
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-decodedbodysize
    pub(crate) fn decoded_body_size(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u64> {
        // The decodedBodySize getter steps are to return this's resource info's decoded size.
        Ok(self.response_body_info.decoded_size)
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-transfersize
    pub(crate) fn transfer_size(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u64> {
        if let Some(cache_mode) = self.cache_mode {
            // 1. If this's cache mode is "local", then return 0.
            if cache_mode == CacheState::Local {
                return Ok(0);
            }

            // 2. If this's cache mode is "validated", then return 300.
            if cache_mode == CacheState::Validated {
                return Ok(300);
            }
        }

        // 3. Return this's response body info's encoded size plus 300.
        // Spec Note: The constant number added to transferSize replaces exposing the total byte size of the HTTP headers,
        //            as that may expose the presence of certain cookies. See this issue: https://github.com/w3c/resource-timing/issues/238
        Ok(self.response_body_info.encoded_size + 300)
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-responsestatus
    pub(crate) fn response_status(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u16> {
        // The responseStatus getter steps are to return this's response status.
        // Spec Note: responseStatus is determined in Fetch. For a cross-origin no-cors request it would be 0 because the
        // response would be an opaque filtered response.
        Ok(self.response_status)
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-renderblockingstatus
    pub(crate) fn render_blocking_status(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<RenderBlockingStatusType> {
        // The renderBlockingStatus getter steps are to return blocking if this's timing info's render-blocking is true;
        // otherwise non-blocking.
        if self.timing_info.read().render_blocking {
            return Ok(RenderBlockingStatusType::Blocking);
        }
        Ok(RenderBlockingStatusType::NonBlocking)
    }

    // https://w3c.github.io/resource-timing/#dom-performanceresourcetiming-contenttype
    pub(crate) fn content_type(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        // The contentType getter steps are to return this's resource info's content type.
        Ok(self.response_body_info.content_type.clone())
    }

    // https://w3c.github.io/server-timing/#dom-performanceresourcetiming-servertiming
    pub(crate) fn server_timing(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<FrozenArray> {
        // The serverTiming getter steps are the following:
        // 1. Let entries be a new list.
        let entries = MarkedVec::new(cx.vm());

        // 2. For each field in this’s timing info’s server-timing headers:
        for field in self.timing_info.server_timing_headers() {
            // 1. Let metric be the result of parsing field.
            let metric = parse_a_server_timing_header_field(&field);

            // 2. If metric is not null, append metric to entries.
            if let Some(metric) = metric {
                entries.push(allocate(cx.vm(), |_| metric));
            }
        }

        // 3. Return entries.
        FrozenArray::from_values(cx, entries)
    }
}

/// Appends a serialized URL to a Vec<Utf16String>.
pub(crate) type AppendUrl = unsafe extern "C" fn(urls: *mut c_void, url: *const u8, length: usize);

pub(crate) unsafe extern "C" fn append_url(urls: *mut c_void, url: *const u8, length: usize) {
    // SAFETY: The caller lends the list and the URL, which is ASCII.
    let (urls, url) = unsafe {
        (
            &mut *urls.cast::<Vec<Utf16String>>(),
            ak::slice_from_raw_parts(url, length),
        )
    };
    urls.push(Utf16String::from_ascii(url));
}

#[derive(Default)]
struct ImageUrls {
    fetched: Vec<Utf16String>,
    fetching: Vec<Utf16String>,
}

unsafe extern "C" fn append_image_url(urls: *mut c_void, url: *const u8, length: usize, is_fetching: bool) {
    // SAFETY: The caller lends the lists and the URL.
    unsafe {
        let url_has_entries = ak::slice_from_raw_parts(url, length).starts_with(b"http");
        if !url_has_entries {
            return;
        }
        let urls = &mut *urls.cast::<ImageUrls>();
        let list = if is_fetching {
            &mut urls.fetching
        } else {
            &mut urls.fetched
        };
        append_url((&raw mut *list).cast(), url, length);
    }
}

unsafe extern "C" {
    fn web_resource_timing_for_each_image_request(
        document: *mut c_void,
        urls: *mut c_void,
        callback: unsafe extern "C" fn(urls: *mut c_void, url: *const u8, length: usize, is_fetching: bool),
    );
}

/// The URLs of the images and fonts that the document has fetched, and fetches again after it was saved and loaded.
/// `had_entry_before` says of an image whose fetch has not ended whether the page had an entry of it already.
pub(crate) fn images_and_fonts_that_were_fetched(
    writer: &mut Writer<'_>,
    document: &CppDocument,
    had_entry_before: impl Fn(&Utf16String) -> bool,
) -> Vec<Utf16String> {
    let mut images = ImageUrls::default();
    // SAFETY: The document is live, and the lists are lent for the call.
    unsafe {
        web_resource_timing_for_each_image_request(document.as_ptr(), (&raw mut images).cast(), append_image_url);
    }
    let mut urls = images.fetched;
    urls.extend(images.fetching.into_iter().filter(had_entry_before));
    for_each_embedder_cell::<FontLoader>(writer, |_, loader| {
        if loader.is_of_document(document) && !loader.has_failed() {
            urls.extend(loader.fetched_urls());
        }
    });
    urls.extend(document.font_computer().urls_fetched_for_fonts_of_saved_page());
    urls
}

fn is_initiator_type_of_what_is_fetched_again(initiator_type: &Utf16String) -> bool {
    ["css", "image", "img", "input", "script", "video"]
        .iter()
        .any(|name| *initiator_type == Utf16String::from_ascii(name.as_bytes()))
}

// https://w3c.github.io/resource-timing/#dfn-mark-resource-timing
#[expect(clippy::too_many_arguments, reason = "these are the inputs of the algorithm")]
fn mark_resource_timing(
    vm: &Vm,
    timing_info: CppFetchTimingInfo,
    requested_url: Utf16String,
    initiator_type: Utf16String,
    realm: Gc<Realm>,
    cache_mode: Option<CacheState>,
    body_info: ResponseBodyInfo,
    response_status: u16,
    delivery_type: Utf16String,
) {
    let timeline = PerformanceTimeline::of(vm, realm);
    // NB: The page had its entry before it was saved.
    if is_initiator_type_of_what_is_fetched_again(&initiator_type)
        && timeline.take_resource_that_loads_again_unnoticed(&requested_url)
    {
        return;
    }

    // 1. Create a PerformanceResourceTiming object entry in global's realm.
    // 2. Setup the resource timing entry for entry, given initiatorType, requestedURL, timingInfo, cacheMode, bodyInfo,
    //    responseStatus, and deliveryType.
    let entry = PerformanceResourceTiming::setup_the_resource_timing_entry(
        realm,
        initiator_type,
        requested_url,
        timing_info,
        cache_mode,
        body_info,
        response_status,
        delivery_type,
    );
    let entry = allocate(vm, |_| entry);
    let entry = AnyPerformanceEntry::PerformanceResourceTiming(entry);
    entry.entry().set_object(entry);

    // 3. Queue entry.
    timeline.queue_performance_entry(vm, &entry);

    // 4. Add entry to global's performance entry buffer.
    timeline.add_resource_timing_entry(vm, &entry);
}

/// https://w3c.github.io/resource-timing/#dfn-mark-resource-timing
///
/// # Safety
///
/// `global_settings_object` must be the relevant settings object of the global object, `timing_info` a fetch timing
/// info that LibWeb hands over a reference to, `requested_url` and the content type of `body_info` raw AK::Utf16Strings
/// that LibWeb hands over, and `initiator_type` and `delivery_type` raw AK::Utf16FlyStrings that LibWeb lends for the
/// call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rust_resource_timing_mark_resource_timing(
    global_settings_object: &LentCppCell<cpp_class::EnvironmentSettingsObject>,
    timing_info: *mut c_void,
    requested_url: Utf16String,
    initiator_type: LentUtf16FlyString<'_>,
    cache_mode: u8,
    body_info: ResponseBodyInfoAbi,
    response_status: u16,
    delivery_type: LentUtf16FlyString<'_>,
) {
    let vm = global_settings_object.vm();
    let realm = CppEnvironmentSettingsObject::from_lent(global_settings_object).realm();
    // SAFETY: The caller hands over a reference to the timing info and the strings, and lends the fly strings.
    unsafe {
        mark_resource_timing(
            vm,
            CppFetchTimingInfo::adopt(timing_info),
            requested_url,
            initiator_type.to_utf16_fly_string().into(),
            realm,
            CacheState::from_abi(cache_mode),
            body_info.into_body_info(),
            response_status,
            delivery_type.to_utf16_fly_string().into(),
        );
    }
}

/// https://w3c.github.io/resource-timing/#dom-performanceresourcetiming
#[derive(Snapshot)]
pub(crate) struct SavedResourceTiming {
    #[snapshot("entry")]
    entry: SavedPerformanceEntry,
    #[snapshot("initiatorType")]
    initiator_type: Utf16String,
    #[snapshot("timing info")]
    timing_info: SavedFetchTimingInfo,
    #[snapshot("encoded size")]
    encoded_size: u64,
    #[snapshot("decoded size")]
    decoded_size: u64,
    #[snapshot("content type")]
    content_type: Utf16String,
    /// "", "local" or "validated".
    #[snapshot("cache mode")]
    cache_mode: Utf16String,
    #[snapshot("responseStatus")]
    response_status: u32,
    #[snapshot("deliveryType")]
    delivery_type: Utf16String,
}

impl PerformanceResourceTiming {
    pub(crate) fn set_object_of_snapshot(&self, object: AnyPerformanceEntry) {
        self.entry.set_object(object);
    }
}

impl SavedInterface for PerformanceResourceTiming {
    type Saved = SavedResourceTiming;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self {
            entry,
            initiator_type,
            timing_info,
            time_origin,
            response_body_info:
                ResponseBodyInfo {
                    encoded_size,
                    decoded_size,
                    content_type,
                },
            cache_mode,
            response_status,
            delivery_type,
        } = self;
        SavedResourceTiming {
            entry: entry.saved(),
            initiator_type: initiator_type.clone(),
            timing_info: timing_info.saved(*time_origin),
            encoded_size: *encoded_size,
            decoded_size: *decoded_size,
            content_type: content_type.clone(),
            cache_mode: Utf16String::from_utf8(match cache_mode {
                None => "",
                Some(CacheState::Local) => "local",
                Some(CacheState::Validated) => "validated",
            }),
            response_status: u32::from(*response_status),
            delivery_type: delivery_type.clone(),
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        let time_origin = settings_object_of_realm(loader.vm(), loader.realm()).time_origin();
        Ok(Self {
            entry: PerformanceEntry::of_saved(saved.entry),
            initiator_type: saved.initiator_type,
            timing_info: CppFetchTimingInfo::of_saved(&saved.timing_info, time_origin),
            time_origin,
            response_body_info: ResponseBodyInfo {
                encoded_size: saved.encoded_size,
                decoded_size: saved.decoded_size,
                content_type: saved.content_type,
            },
            cache_mode: match crate::snapshot::to_utf8(&saved.cache_mode).as_str() {
                "" => None,
                "local" => Some(CacheState::Local),
                "validated" => Some(CacheState::Validated),
                other => return Err(Refusal::unknown_choice("cache mode", other)),
            },
            response_status: u16::try_from(saved.response_status)
                .map_err(|_| Refusal::damaged("a response status is too large"))?,
            delivery_type: saved.delivery_type,
        })
    }

    fn after_load(this: crate::bindings::interface::Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        this.set_object_of_snapshot(AnyPerformanceEntry::PerformanceResourceTiming(this));
        Ok(())
    }
}
