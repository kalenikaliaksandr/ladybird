/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::ffi::c_void;
use core::ptr::NonNull;

use ak::Span;

unsafe extern "C" {
    /// Returns a reference to a new fetch timing info with the start time, which the caller takes over.
    fn web_fetch_timing_info_create(start_time: f64) -> *mut c_void;
    fn web_fetch_timing_info_read(timing_info: *mut c_void, values: *mut FetchTimingInfo);
    fn web_fetch_timing_info_alpn_negotiated_protocol(
        timing_info: *mut c_void,
        context: *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, Span<'_, u8>),
    );
    fn web_fetch_timing_info_for_each_server_timing_header(
        timing_info: *mut c_void,
        context: *mut c_void,
        callback: unsafe extern "C" fn(*mut c_void, Span<'_, u8>),
    );
    fn web_fetch_timing_info_unref(timing_info: *mut c_void);
    fn web_page_snapshot_make_fetch_timing_info(values: *const FetchTimingInfo, protocol: Span<'_, u8>) -> *mut c_void;
    fn web_page_snapshot_add_server_timing_header(timing_info: *mut c_void, header: Span<'_, u8>);
}

/// https://fetch.spec.whatwg.org/#connection-timing-info
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(crate) struct ConnectionTimingInfo {
    pub(crate) domain_lookup_start_time: f64,
    pub(crate) domain_lookup_end_time: f64,
    pub(crate) connection_start_time: f64,
    pub(crate) connection_end_time: f64,
    pub(crate) secure_connection_start_time: f64,
}

/// https://fetch.spec.whatwg.org/#fetch-timing-info
#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(crate) struct FetchTimingInfo {
    pub(crate) start_time: f64,
    pub(crate) redirect_start_time: f64,
    pub(crate) redirect_end_time: f64,
    pub(crate) post_redirect_start_time: f64,
    pub(crate) final_service_worker_start_time: f64,
    pub(crate) final_network_request_start_time: f64,
    pub(crate) first_interim_network_response_start_time: f64,
    pub(crate) final_network_response_start_time: f64,
    pub(crate) end_time: f64,
    final_connection_timing_info: ConnectionTimingInfo,
    has_final_connection_timing_info: bool,
    pub(crate) render_blocking: bool,
}

impl FetchTimingInfo {
    pub(crate) fn final_connection_timing_info(&self) -> Option<ConnectionTimingInfo> {
        self.has_final_connection_timing_info
            .then_some(self.final_connection_timing_info)
    }
}

/// https://fetch.spec.whatwg.org/#fetch-timing-info
pub(crate) struct CppFetchTimingInfo(NonNull<c_void>);

impl CppFetchTimingInfo {
    /// A new fetch timing info whose start time is `start_time`.
    pub(crate) fn with_start_time(start_time: f64) -> Self {
        // SAFETY: LibWeb hands over a reference to the timing info.
        unsafe { Self::adopt(web_fetch_timing_info_create(start_time)) }
    }

    /// # Safety
    ///
    /// `timing_info` must be a fetch timing info that LibWeb hands over a reference to.
    pub(crate) unsafe fn adopt(timing_info: *mut c_void) -> Self {
        Self(NonNull::new(timing_info).expect("LibWeb hands over a fetch timing info"))
    }

    pub(crate) fn read(&self) -> FetchTimingInfo {
        let mut values = FetchTimingInfo::default();
        // SAFETY: This holds a reference to the timing info, and LibWeb writes its values.
        unsafe { web_fetch_timing_info_read(self.0.as_ptr(), &raw mut values) };
        values
    }

    /// https://fetch.spec.whatwg.org/#connection-timing-info-alpn-negotiated-protocol
    pub(crate) fn alpn_negotiated_protocol(&self) -> Vec<u8> {
        unsafe extern "C" fn copy(context: *mut c_void, protocol: Span<'_, u8>) {
            // SAFETY: The context is the protocol below, and LibWeb lends the bytes for the call.
            *unsafe { &mut *context.cast::<Vec<u8>>() } = protocol.as_slice().to_vec();
        }
        let mut protocol = Vec::new();
        // SAFETY: This holds a reference to the timing info, and the protocol outlives the call.
        unsafe { web_fetch_timing_info_alpn_negotiated_protocol(self.0.as_ptr(), (&raw mut protocol).cast(), copy) };
        protocol
    }

    /// https://fetch.spec.whatwg.org/#fetch-timing-info-server-timing-headers
    pub(crate) fn server_timing_headers(&self) -> Vec<Vec<u8>> {
        unsafe extern "C" fn append(context: *mut c_void, header: Span<'_, u8>) {
            // SAFETY: The context is the list below, and LibWeb lends the header for the call.
            unsafe { &mut *context.cast::<Vec<Vec<u8>>>() }.push(header.as_slice().to_vec());
        }
        let mut headers = Vec::new();
        // SAFETY: This holds a reference to the timing info, and the list outlives the call.
        unsafe {
            web_fetch_timing_info_for_each_server_timing_header(self.0.as_ptr(), (&raw mut headers).cast(), append);
        };
        headers
    }
}

impl Drop for CppFetchTimingInfo {
    fn drop(&mut self) {
        // SAFETY: This holds a reference to the timing info, which it lets go of.
        unsafe { web_fetch_timing_info_unref(self.0.as_ptr()) };
    }
}

/// A fetch timing info in a page snapshot. Its times count from the time origin of the document.
#[derive(crate::snapshot::Snapshot)]
pub(crate) struct SavedFetchTimingInfo {
    #[snapshot("times")]
    times: Vec<f64>,
    #[snapshot("connection times")]
    connection_times: Option<Vec<f64>>,
    #[snapshot("ALPN negotiated protocol")]
    protocol: ak::Utf16String,
    #[snapshot("server-timing headers")]
    server_timing_headers: Vec<ak::Utf16String>,
    #[snapshot("render-blocking")]
    render_blocking: bool,
}

fn times_of(values: &mut FetchTimingInfo) -> [&mut f64; 9] {
    [
        &mut values.start_time,
        &mut values.redirect_start_time,
        &mut values.redirect_end_time,
        &mut values.post_redirect_start_time,
        &mut values.final_service_worker_start_time,
        &mut values.final_network_request_start_time,
        &mut values.first_interim_network_response_start_time,
        &mut values.final_network_response_start_time,
        &mut values.end_time,
    ]
}

fn times_of_connection(values: &mut ConnectionTimingInfo) -> [&mut f64; 5] {
    [
        &mut values.domain_lookup_start_time,
        &mut values.domain_lookup_end_time,
        &mut values.connection_start_time,
        &mut values.connection_end_time,
        &mut values.secure_connection_start_time,
    ]
}

impl CppFetchTimingInfo {
    pub(crate) fn saved(&self, time_origin: f64) -> SavedFetchTimingInfo {
        let from_origin = |time: &mut f64| if *time == 0.0 { 0.0 } else { *time - time_origin };
        let text = |bytes: &[u8]| ak::Utf16String::from_utf8(&String::from_utf8_lossy(bytes));
        let mut values = self.read();
        SavedFetchTimingInfo {
            times: times_of(&mut values).into_iter().map(from_origin).collect(),
            connection_times: values.final_connection_timing_info().map(|mut connection| {
                times_of_connection(&mut connection)
                    .into_iter()
                    .map(from_origin)
                    .collect()
            }),
            protocol: text(&self.alpn_negotiated_protocol()),
            server_timing_headers: self.server_timing_headers().iter().map(|header| text(header)).collect(),
            render_blocking: values.render_blocking,
        }
    }

    pub(crate) fn of_saved(saved: &SavedFetchTimingInfo, time_origin: f64) -> Self {
        let to_moment = |time: f64| if time == 0.0 { 0.0 } else { time + time_origin };
        let mut values = FetchTimingInfo {
            render_blocking: saved.render_blocking,
            has_final_connection_timing_info: saved.connection_times.is_some(),
            ..FetchTimingInfo::default()
        };
        for (time, saved) in times_of(&mut values).into_iter().zip(&saved.times) {
            *time = to_moment(*saved);
        }
        let connection_times = saved.connection_times.iter().flatten();
        for (time, saved) in times_of_connection(&mut values.final_connection_timing_info)
            .into_iter()
            .zip(connection_times)
        {
            *time = to_moment(*saved);
        }
        let protocol = crate::snapshot::to_utf8(&saved.protocol);
        // SAFETY: LibWeb copies what it is lent, and hands over a reference to the timing info.
        unsafe {
            let this = Self::adopt(web_page_snapshot_make_fetch_timing_info(
                &raw const values,
                Span::new(protocol.as_bytes()),
            ));
            for header in &saved.server_timing_headers {
                let header = crate::snapshot::to_utf8(header);
                web_page_snapshot_add_server_timing_header(this.0.as_ptr(), Span::new(header.as_bytes()));
            }
            this
        }
    }
}
