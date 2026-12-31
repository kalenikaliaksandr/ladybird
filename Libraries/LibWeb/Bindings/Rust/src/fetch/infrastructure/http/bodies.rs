/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::ffi::c_void;
use std::borrow::Cow;

use libjs_rust::api::{Gc, Realm, Trace, Vm};

use crate::bindings::cpp_cell::CppCell;
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::bindings::interface::{Ref, cell_from_abi, cell_into_abi};
use crate::bindings::promise::{pending_steps, run_pending_steps};
use crate::bindings::world::with_call_context;
use crate::dom::document::CppDocument;
use crate::file_api::blob::AnyBlob;
use crate::snapshot::prelude::*;
use crate::streams::algorithms::FlushAlgorithm;
use crate::streams::readable_stream::ReadableStream;
use crate::streams::transform_stream::TransformStream;

unsafe extern "C" {
    fn web_fetch_body_length(body: *mut c_void, out_length: *mut u64) -> bool;
    fn web_fetch_body_sniff_bytes(body: *mut c_void, out_bytes: &mut ak::Span<'_, u8>);
    /// Runs `steps` with `cell` once the resource header of the body is available, which can be before this returns.
    fn web_fetch_body_wait_for_sniff_bytes(
        body: *mut c_void,
        document: *mut c_void,
        cell: *mut c_void,
        steps: unsafe extern "C" fn(*mut c_void),
    );
    fn web_fetch_body_stream(body: *mut c_void) -> *mut c_void;
    fn web_fetch_body_lend_source(
        body: *mut c_void,
        bytes: *mut c_void,
        on_bytes: unsafe extern "C" fn(*mut c_void, ak::Span<'_, u8>),
    ) -> bool;
    fn web_fetch_body_has_source(body: *mut c_void) -> bool;
    fn web_fetch_body_create_with_stream(body: *mut c_void, stream: *mut c_void) -> *mut c_void;
    fn web_fetch_body_clone(settings_object: *mut c_void, body: *mut c_void) -> *mut c_void;
    fn web_fetch_body_create(
        stream: *mut c_void,
        blob_source: *mut c_void,
        byte_sequence_source: Option<&ak::Span<'_, u8>>,
        has_length: bool,
        length: u64,
    ) -> *mut c_void;
}

/// https://fetch.spec.whatwg.org/#concept-body-source
pub(crate) enum BodySource<'a> {
    ByteSequence(Cow<'a, [u8]>),
    Blob(&'a AnyBlob),
}

/// Appends bytes that LibWeb lends for the call to the Vec<u8> of the caller.
///
/// # Safety
///
/// `bytes` must be a Vec<u8> that nothing else uses.
pub(crate) unsafe extern "C" fn append_bytes(bytes: *mut c_void, lent: ak::Span<'_, u8>) {
    // SAFETY: Guaranteed by the caller.
    unsafe { (*bytes.cast::<Vec<u8>>()).extend_from_slice(lent.as_slice()) };
}

/// https://fetch.spec.whatwg.org/#concept-body
#[derive(Clone, Trace)]
pub(crate) struct CppBody(CppCell);

/// https://fetch.spec.whatwg.org/#concept-body
#[derive(Snapshot, Trace)]
pub(crate) struct SavedBody {
    #[snapshot("stream")]
    stream: Ref<ReadableStream>,
    #[gc(untraced)]
    #[snapshot("source")]
    source: Option<SavedBytes>,
    #[snapshot("length")]
    length: Option<u64>,
}

impl SavedBody {
    pub(crate) fn to_body(&self) -> CppBody {
        let source = self.source.as_ref();
        let source = source.map(|bytes| BodySource::ByteSequence(Cow::Borrowed(&bytes.0)));
        CppBody::create(self.stream, source.as_ref(), self.length)
    }
}

impl CppBody {
    /// # Safety
    ///
    /// `body` must be a live body.
    pub(crate) unsafe fn from_raw(body: *mut c_void) -> Self {
        // SAFETY: The caller passes a live body.
        Self(unsafe { CppCell::from_raw(body) })
    }

    /// A body whose stream is `stream`, source is `source`, and length is `length`.
    pub(crate) fn create(stream: Ref<ReadableStream>, source: Option<&BodySource<'_>>, length: Option<u64>) -> Self {
        let (blob_source, byte_sequence_source) = match source {
            None => (core::ptr::null_mut(), None),
            Some(BodySource::Blob(blob)) => ((*blob).clone().cell_into_abi(), None),
            Some(BodySource::ByteSequence(bytes)) => (core::ptr::null_mut(), Some(ak::Span::new(bytes))),
        };
        // SAFETY: The stream and the blob are live, LibWeb copies the bytes, and it returns a live body.
        unsafe {
            Self::from_raw(web_fetch_body_create(
                cell_into_abi(stream),
                blob_source,
                byte_sequence_source.as_ref(),
                length.is_some(),
                length.unwrap_or(0),
            ))
        }
    }

    pub(crate) fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    /// https://fetch.spec.whatwg.org/#concept-body-stream
    pub(crate) fn stream(&self) -> Ref<ReadableStream> {
        // SAFETY: The body is live, and LibWeb returns its live stream.
        unsafe { cell_from_abi(web_fetch_body_stream(self.as_ptr())) }
    }

    pub(crate) fn to_saved(&self) -> SavedBody {
        let mut source = Vec::new();
        // SAFETY: The body is live, and LibWeb lends the bytes for the call.
        let has_source = unsafe { web_fetch_body_lend_source(self.as_ptr(), (&raw mut source).cast(), append_bytes) };
        SavedBody {
            stream: self.stream(),
            source: has_source.then_some(SavedBytes(source)),
            length: self.length(),
        }
    }

    /// https://fetch.spec.whatwg.org/#concept-body-source
    pub(crate) fn has_source(&self) -> bool {
        // SAFETY: The body is live.
        unsafe { web_fetch_body_has_source(self.as_ptr()) }
    }

    /// A new body whose stream is a proxy of the stream of this body, https://streams.spec.whatwg.org/#readablestream-create-a-proxy
    /// NB: The proxy keeps the source and the length of this body, so that it can still be transmitted and recreated
    ///     like this body.
    pub(crate) fn create_proxy(&self, vm: &Vm, realm: Gc<Realm>) -> Self {
        // 1. Let identityTransform be the result of creating an identity TransformStream.
        let identity_transform = with_call_context(vm, realm, |cx| {
            TransformStream::create_identity(cx, FlushAlgorithm::ReturnsResolvedUndefined)
        });

        // 2. Return the result of stream piped through identityTransform.
        let stream = ReadableStream::piped_through(self.stream(), vm, identity_transform, false, false, false, None);
        // SAFETY: The body and the stream are live, and LibWeb returns a live body.
        unsafe { Self::from_raw(web_fetch_body_create_with_stream(self.as_ptr(), cell_into_abi(stream))) }
    }

    /// https://fetch.spec.whatwg.org/#concept-body-clone
    pub(crate) fn clone_body(&self, realm: Gc<Realm>) -> Self {
        let settings_object = settings_object_of_realm(Vm::of_this_thread(), realm);
        // SAFETY: The settings object and the body are live, and LibWeb returns a live body.
        unsafe { Self::from_raw(web_fetch_body_clone(settings_object.as_ptr(), self.as_ptr())) }
    }

    /// https://fetch.spec.whatwg.org/#concept-body-total-bytes
    pub(crate) fn length(&self) -> Option<u64> {
        let mut length = 0;
        // SAFETY: The body is live, and the length outlives the call.
        unsafe { web_fetch_body_length(self.as_ptr(), &raw mut length) }.then_some(length)
    }

    /// The bytes of the resource header, which must be available.
    pub(crate) fn sniff_bytes(&self) -> Vec<u8> {
        let mut bytes = ak::Span::default();
        // SAFETY: The body is live, and keeps the bytes it lends for longer than it takes to copy them.
        unsafe { web_fetch_body_sniff_bytes(self.as_ptr(), &mut bytes) };
        bytes.as_slice().to_vec()
    }

    /// Runs the steps with the captures at once if the resource header is available, and otherwise from a networking
    /// task of the document.
    pub(crate) fn wait_for_sniff_bytes<C: Trace + Clone + 'static>(
        &self,
        vm: &Vm,
        document: &CppDocument,
        captures: C,
        steps: fn(&Vm, C),
    ) {
        let cell = pending_steps(vm, captures, steps);
        // SAFETY: The body, the document and the cell are live.
        unsafe { web_fetch_body_wait_for_sniff_bytes(self.as_ptr(), document.as_ptr(), cell, run_pending_steps) };
    }
}
