/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Fetching: requests, responses, streams, blobs, and signals that abort.
//!
//! What the network brought is in the streams of the bodies. A request that is under way is waited for if it is young.
//! An older one is a stream or a long poll: the loaded page hears that its connection is lost, as it would if the network
//! had failed. The cells with which the engine fetches are of no use to the loaded page, which has no such connection.

use std::collections::{HashMap, HashSet, VecDeque};

use libjs_rust::api::snapshot::{GcCell, HiddenObject};
use libjs_rust::api::{DeferGc, EmbedderCell};

use super::groups::{Group, KeptByStandard, NOTHING, object};
use super::interfaces::{host_data, interface, internal, internal_and_set_up};
use super::name_of_cell;
use super::prelude::*;
use super::window::WindowPart;
#[cfg(web_idl_bindings)]
use crate::bindings::async_iterable::DefaultAsyncIterator;
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::interface::{Interface, Ref, Wrapped};
use crate::bindings::intrinsics::{ensure_iterator_prototype_object, existing_iterator_prototype_object};
use crate::bindings::promise::{PendingSteps, StepsAreOf};
use crate::bindings::world::StoredPromise;
use crate::fetch::body::IncrementalRead;
use crate::fetch::fetch_method::{
    AbortStepsOfFetches, FetchedBodies, SavedAbortStepsOfFetch, promises_of_lost_fetches, tell_lost_fetches,
};
use crate::fetch::headers::SavedHeaderList;
use crate::fetch::infrastructure::fetch_controller::CppFetchController;
use crate::file_api::blob_url_store::{SavedBlobUrlEntry, bring_back_blob_url_entries, saved_blob_url_entries};
use crate::file_system::file_system_directory_handle::FileSystemDirectoryHandle;
use crate::html::event_source::EventSource;
use crate::streams::read_request::ChunkIsFor;
use crate::streams::readable_stream::{ReadableStream, streams_that_the_network_keeps};
use crate::web_authentication::ceremony::{PendingCeremony, SavedConditionalRequest};
use crate::web_sockets::web_socket::WebSocket;
use crate::xhr::xml_http_request::XMLHttpRequest;

/// What the group keeps while a page is written.
pub(crate) struct FetchWriter<'a> {
    _defer_gc: &'a DeferGc<'a>,
    pub(crate) abort_steps_of_fetches: Option<AbortStepsOfFetches>,
}

/// What the group keeps while a page is loaded. The queues are in the order of the records of a kind, as an object is made
/// before it can be referred to.
pub(crate) struct FetchLoader<'a> {
    _defer_gc: &'a DeferGc<'a>,
    pub(crate) abort_steps_of_fetch: VecDeque<Vec<SavedAbortStepsOfFetch>>,
    pub(crate) header_lists: VecDeque<SavedHeaderList>,
    /// By the address of the stream of the response's body.
    pub(crate) fetched_bodies: HashMap<usize, Gc<EmbedderCell<FetchedBodies>>>,
}

thread_local! {
    /// The controllers of the fetches that a record speaks for, by their addresses.
    static FETCHES_THAT_ARE_KNOWN: core::cell::RefCell<HashSet<usize>> = core::cell::RefCell::default();
}

impl<'a> FetchLoader<'a> {
    pub(super) fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        Self {
            _defer_gc: defer_gc,
            abort_steps_of_fetch: VecDeque::new(),
            header_lists: VecDeque::new(),
            fetched_bodies: HashMap::new(),
        }
    }
}

impl<'a> FetchWriter<'a> {
    pub(super) fn new(defer_gc: &'a DeferGc<'a>) -> Self {
        FETCHES_THAT_ARE_KNOWN.with_borrow_mut(HashSet::clear);
        Self {
            _defer_gc: defer_gc,
            abort_steps_of_fetches: None,
        }
    }

    /// Says that a record has what becomes of the fetch.
    pub(crate) fn know_fetch_of(&self, controller: &CppFetchController) {
        FETCHES_THAT_ARE_KNOWN.with_borrow_mut(|known| known.insert(controller.as_ptr().addr()));
    }
}

/// What a promise waits for that an operation in the background settles, such as a digest or a decoded image.
pub(super) const STEPS_ARE_WAITING: &str = "PendingSteps: steps of a standard that wait";

/// The prototypes of the asynchronous iterators of interfaces, which only the iterators lead to.
/// https://webidl.spec.whatwg.org/#es-asynchronous-iterator-prototype-object
pub(super) fn hidden_prototypes() -> Vec<HiddenObject> {
    fn prototype_of_iterators_of<T: Interface>() -> HiddenObject {
        HiddenObject {
            name: format!("{} AsyncIterator prototype", T::NAME),
            find: Box::new(|vm, realm, may_make| match may_make {
                true => Some(ensure_iterator_prototype_object(vm, realm, T::INTERFACE_NAME)),
                false => existing_iterator_prototype_object(vm, realm, T::INTERFACE_NAME),
            }),
        }
    }
    vec![
        prototype_of_iterators_of::<FileSystemDirectoryHandle>(),
        prototype_of_iterators_of::<ReadableStream>(),
    ]
}

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<crate::dom::abort_controller::AbortController>("AbortController"),
        interface::<crate::dom::abort_signal::AbortSignal>("AbortSignal"),
        interface::<crate::file_api::blob::Blob>("Blob"),
        interface::<crate::streams::byte_length_queuing_strategy::ByteLengthQueuingStrategy>(
            "ByteLengthQueuingStrategy",
        ),
        internal::<crate::compression::compression_stream::CompressionContext>("compression context"),
        interface::<crate::compression::compression_stream::CompressionStream>("CompressionStream"),
        interface::<crate::streams::count_queuing_strategy::CountQueuingStrategy>("CountQueuingStrategy"),
        internal::<crate::encoding::text_decoder_stream::Decoder>("decoder of a TextDecoderStream"),
        internal::<crate::compression::decompression_stream::DecompressionContext>("decompression context"),
        interface::<crate::compression::decompression_stream::DecompressionStream>("DecompressionStream"),
        internal::<crate::encoding::text_encoder_stream::Encoder>("encoder of a TextEncoderStream"),
        interface::<crate::html::event_source::EventSource>("EventSource"),
        interface::<crate::file_api::file::File>("File"),
        interface::<crate::xhr::form_data::FormData>("FormData"),
        interface::<crate::fetch::headers::Headers>("Headers"),
        internal::<crate::streams::readable_stream_pipe_to::PipeTo>("pipe of ReadableStreamPipeTo"),
        internal::<crate::streams::readable_stream_default_reader::ReadLoop>("read-loop"),
        internal::<crate::streams::readable_byte_stream_controller::PullIntoDescriptor>("pull-into descriptor"),
        internal_and_set_up::<crate::streams::readable_stream_tee::ByteTeeBYOBReadRequest>(
            "read-into request of ReadableByteStreamTee",
        ),
        interface::<crate::streams::readable_byte_stream_controller::ReadableByteStreamController>(
            "ReadableByteStreamController",
        ),
        internal_and_set_up::<crate::streams::readable_stream_tee::ByteTeeState>("ReadableByteStreamTee"),
        #[cfg(web_idl_bindings)]
        host_data::<DefaultAsyncIterator<crate::streams::readable_stream::ReadableStream>>(
            "ReadableStream async iterator",
        ),
        interface::<crate::streams::readable_stream::ReadableStream>("ReadableStream"),
        interface::<crate::streams::readable_stream_byob_reader::ReadableStreamBYOBReader>("ReadableStreamBYOBReader"),
        interface::<crate::streams::readable_stream_byob_request::ReadableStreamBYOBRequest>(
            "ReadableStreamBYOBRequest",
        ),
        interface::<crate::streams::readable_stream_default_controller::ReadableStreamDefaultController>(
            "ReadableStreamDefaultController",
        ),
        interface::<crate::streams::readable_stream_default_reader::ReadableStreamDefaultReader>(
            "ReadableStreamDefaultReader",
        ),
        internal_and_set_up::<crate::streams::readable_stream_tee::DefaultTeeState>("ReadableStreamDefaultTee"),
        interface::<crate::fetch::request::Request>("Request"),
        interface::<crate::fetch::response::Response>("Response"),
        interface::<crate::encoding::text_decoder_stream::TextDecoderStream>("TextDecoderStream"),
        interface::<crate::encoding::text_encoder_stream::TextEncoderStream>("TextEncoderStream"),
        interface::<crate::streams::transform_stream::TransformStream>("TransformStream"),
        interface::<crate::streams::transform_stream_default_controller::TransformStreamDefaultController>(
            "TransformStreamDefaultController",
        ),
        interface::<crate::web_sockets::web_socket::WebSocket>("WebSocket"),
        interface::<crate::streams::writable_stream::WritableStream>("WritableStream"),
        interface::<crate::streams::writable_stream_default_controller::WritableStreamDefaultController>(
            "WritableStreamDefaultController",
        ),
        interface::<crate::streams::writable_stream_default_writer::WritableStreamDefaultWriter>(
            "WritableStreamDefaultWriter",
        ),
        interface::<crate::xhr::xml_http_request::XMLHttpRequest>("XMLHttpRequest"),
        interface::<crate::xhr::xml_http_request_upload::XMLHttpRequestUpload>("XMLHttpRequestUpload"),
    ],
    window_parts: &[
        WindowPart {
            name: "blob URL store",
            wire: Vec::<SavedBlobUrlEntry>::wire,
            write: |writer, _| {
                let entries = saved_blob_url_entries(writer);
                entries.write(writer);
            },
            read: |loader, wire| {
                let entries = Vec::<SavedBlobUrlEntry>::read(loader, wire)?;
                after_insertion(loader, Stage::Elements, move |loader| {
                    bring_back_blob_url_entries(loader, entries)
                });
                Ok(())
            },
        },
        WindowPart {
            name: "streams that script waits for the network with",
            wire: Vec::<Ref<ReadableStream>>::wire,
            write: |writer, _| streams_that_the_network_keeps(writer, writer.realm()).write(writer),
            // NB: The task that tells a stream of the end of its transmission keeps it until then.
            read: |loader, wire| Vec::<Ref<ReadableStream>>::read(loader, wire).map(drop),
        },
        WindowPart {
            name: "requests for passkeys with conditional mediation",
            wire: Vec::<SavedConditionalRequest>::wire,
            write: |writer, _| {
                let requests = SavedConditionalRequest::all_of_page(writer);
                requests.write(writer);
            },
            read: |loader, wire| {
                let window = window_from_global_object(loader.realm().global_object()).expect("the page has a window");
                for request in Vec::<SavedConditionalRequest>::read(loader, wire)? {
                    request.ask_again(loader, window.clone());
                }
                Ok(())
            },
        },
        WindowPart {
            name: "fetch() calls whose connection is lost",
            wire: Vec::<StoredPromise>::wire,
            write: |writer, _| {
                let promises = promises_of_lost_fetches(writer);
                promises.write(writer);
            },
            read: |loader, wire| {
                let promises = Vec::<StoredPromise>::read(loader, wire)?;
                after_insertion(loader, Stage::Observers, move |loader| {
                    tell_lost_fetches(loader.vm(), loader.defer_gc(), promises);
                    Ok(())
                });
                Ok(())
            },
        },
    ],
    kept_by_standards: &[
        KeptByStandard {
            class: || <EmbedderCell<Wrapped<EventSource>> as GcCell>::CLASS,
            is_kept: |cell| object::<EventSource>(cell).is_kept_alive_by_its_connection(),
        },
        KeptByStandard {
            class: || <EmbedderCell<Wrapped<WebSocket>> as GcCell>::CLASS,
            is_kept: |cell| object::<WebSocket>(cell).is_kept_alive_by_its_connection(),
        },
        KeptByStandard {
            class: || <EmbedderCell<Wrapped<XMLHttpRequest>> as GcCell>::CLASS,
            is_kept: |cell| object::<XMLHttpRequest>(cell).is_kept_alive_by_its_request(),
        },
    ],
    // NB: The engine keeps these for fetches. What script can reach of them was met.
    made_again: &[
        "AbortSignal",
        "Body",
        "BodyStreamPullSource",
        "FetchAlgorithms",
        "FetchCall",
        "FetchController",
        "FetchIncrementalRead",
        "FetchProcessBody",
        "FetchProcessResponse",
        "FetchProcessResponseConsumeBody",
        "FetchRecord",
        "FetchResponseBodyForwarding",
        "FetchedBodies",
        "Headers",
        // Of the reactions to the promises of pulls, which end with the connection. Whoever else in the engine keeps a promise
        // that script waits for has a class of its own.
        "JobCallbackHostDefined",
        "PendingCeremony",
        "PendingSteps",
        "ReadableByteStreamController",
        "ReadableStream",
        "ReadableStreamDefaultReader",
        "Request",
        "Response",
        "ResponseView",
        "SharedResponse",
        "WebSocketConnection",
        "XMLHttpRequest",
        // The flags of a send() that is over, as one that waits is on the stack.
        "XMLHttpRequestSyncSend",
        "XMLHttpRequestUpload",
    ],
    what_would_be_lost: &[
        ("XMLHttpRequest", |cell| {
            object::<XMLHttpRequest>(cell)
                .has_young_request()
                .then(|| "an XMLHttpRequest that is still under way, and that script does not listen to".to_string())
        }),
        ("FetchController", |cell| {
            // SAFETY: The class is that of fetch controllers.
            let controller = unsafe { CppFetchController::from_raw(cell.as_ptr().cast()) };
            let is_known = FETCHES_THAT_ARE_KNOWN.with_borrow(|known| known.contains(&controller.as_ptr().addr()));
            (controller.is_under_way() && !is_known).then(|| "FetchController: a fetch that is under way".to_string())
        }),
        ("FetchIncrementalRead", |cell| {
            // SAFETY: The name is that of the class of the cell.
            let read: Gc<EmbedderCell<IncrementalRead>> = unsafe { cell.cast_unchecked() };
            (!read.belongs_to_object_of_script())
                .then(|| "FetchIncrementalRead: a body that the engine is reading".to_string())
        }),
        ("PendingCeremony", |cell| {
            // SAFETY: The name is that of the class of the cell.
            let ceremony: Gc<EmbedderCell<PendingCeremony>> = unsafe { cell.cast_unchecked() };
            ceremony
                .would_be_lost()
                .then(|| "a request for a public key credential that is still under way".to_string())
        }),
        ("PendingSteps", |cell| {
            // SAFETY: The name is that of the class of the cell.
            let steps: Gc<EmbedderCell<PendingSteps>> = unsafe { cell.cast_unchecked() };
            // NB: The timers of the window have the timeouts of signals.
            (steps.are_of() == StepsAreOf::SomethingElse && !steps.have_run()).then(|| STEPS_ARE_WAITING.to_string())
        }),
        ("ReadableStream", |cell| {
            match object::<ReadableStream>(cell).next_chunk_is_for() {
                None | Some(ChunkIsFor::Object | ChunkIsFor::ForwardedStream) => None,
                Some(ChunkIsFor::Script | ChunkIsFor::Engine) => {
                    Some("ReadableStream: one that the engine is reading".to_string())
                }
            }
        }),
    ],
    ..NOTHING
};

/// Whether the cell is an object that the walk did not meet, but whose listeners nothing calls any more: a request that is
/// over, or a signal that no script and no timeout can abort.
pub(super) fn hears_nothing_any_more(cell: Gc<CellHeader>) -> bool {
    match name_of_cell(cell).as_str() {
        "AbortSignal" | "XMLHttpRequestUpload" => true,
        "XMLHttpRequest" => !object::<XMLHttpRequest>(cell).is_under_way(),
        _ => false,
    }
}
