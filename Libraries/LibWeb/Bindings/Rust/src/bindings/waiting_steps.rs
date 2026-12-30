/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Algorithms that wait for a promise, a signal, a timer or another process.
//! The name belongs to the algorithm in the standard. Only that name survives a build.

use libjs_rust::api::native_steps::{Answer, Kept, Listed, Lose};

macro_rules! answer_of {
    // The encoder bound for all written steps belongs here.
    (written, $steps:expr) => {
        Answer::Written
    };
    (lost, $steps:expr) => {
        Answer::Lost($steps as &dyn Lose)
    };
    (made_again $owner:literal, $steps:expr) => {
        Answer::MadeAgain($owner)
    };
    (waited_for, $steps:expr) => {
        Answer::WaitedFor
    };
    (refused $reason:literal, $steps:expr) => {
        Answer::Refused($reason)
    };
}

macro_rules! waiting_steps {
    ($(
        $id:ident = $name:literal, $([$param:ident : $bound:path])? $steps:path:
            $word:ident $($detail:literal)? $(, captures $nested:ident)? $(, owner $owner:ident)?;
    )*) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub(crate) enum StepsId { $($id),* }

        impl StepsId {
            const NAMES: &'static [&'static str] = &[$($name),*];

            fn name(self) -> &'static str {
                Self::NAMES[self as usize]
            }
        }

        $(
            impl $(<$param: $bound + 'static>)? Listed for $steps {
                type Id = StepsId;
                const ID: StepsId = StepsId::$id;
            }

            impl $(<$param: $bound + 'static>)? Kept for $steps {
                fn name(&self) -> &'static str {
                    Self::ID.name()
                }

                fn answer(&self) -> Answer<'_> {
                    answer_of!($word $($detail)?, self)
                }

                $(fn captured_steps(&self) -> Option<&dyn Kept> {
                    self.$nested()
                })?

                $(fn owner(&self) -> Option<&str> {
                    Some(self.$owner())
                })?
            }
        )*

        const _: () = {
            let names = StepsId::NAMES;
            let mut i = 0;
            while i < names.len() {
                let mut j = i + 1;
                while j < names.len() {
                    assert!(!same(names[i], names[j]), "two kinds of steps have the same name");
                    j += 1;
                }
                i += 1;
            }
        };
    };
}

const fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

waiting_steps! {
    CppPromiseSettled = "bridge for C++", crate::webidl::promise::CppPromiseSettled: refused "WebDriverSession", owner cpp_owner;
    WriteRepresentation = "clipboard/Clipboard.write()/representationDataPromise", crate::clipboard::clipboard::WriteRepresentation: refused "ClipboardWrite";
    GetRepresentation = "clipboard/ClipboardItem.getType()/representationDataPromise", crate::clipboard::clipboard_item::GetRepresentation: written;
    FontFacesLoaded = "css-font-loading/FontFaceSet.load()/all", crate::css::font_face_set::FontFacesLoaded: written;
    EndFontDisplayPeriod = "css-fonts/font display period", crate::css::font_face::EndFontDisplayPeriod: made_again "FontFace";
    UpdateCallbackSettled = "css-view-transitions/call the update callback", crate::view_transition::view_transition::UpdateCallbackSettled: waited_for;
    SkippedTransition = "css-view-transitions/skip the view transition", crate::view_transition::view_transition::SkippedTransition: written;
    ImageResourceLoaded = "css/image decode", crate::css::image_resources::ImageResourceLoaded: waited_for;
    ViewportScrolled = "cssom-view/perform a scroll of the viewport", crate::html::navigable_scrolling::perform::ViewportScrolled: waited_for;
    TargetScrolled = "cssom-view/scroll a target into view", crate::html::navigable_scrolling::scroll_into_view::TargetScrolled: waited_for;
    CSSPropertyGetter = "cssom/CSSStyleProperties/get", crate::css::css_style_properties::CSSPropertyGetter: made_again "CSSStyleProperties";
    CSSPropertySetter = "cssom/CSSStyleProperties/set", crate::css::css_style_properties::CSSPropertySetter: made_again "CSSStyleProperties";
    ScrollDeadline = "deadlines of a scroll gesture", crate::html::navigable_scrolling::ScrollDeadline: waited_for;
    QuerySelector = "devtools/console/$", crate::html::devtools_console::QuerySelector: refused "DevTools";
    QuerySelectorAll = "devtools/console/$$", crate::html::devtools_console::QuerySelectorAll: refused "DevTools";
    InspectedNode = "devtools/console/$0", crate::html::devtools_console::InspectedNode: refused "DevTools";
    MostRecentResult = "devtools/console/$_", crate::html::devtools_console::MostRecentResult: refused "DevTools";
    TimeoutOfSignal = "dom/AbortSignal.timeout()", crate::dom::abort_signal::TimeoutOfSignal: written;
    RemoveEventListener = "dom/add an event listener/signal", crate::dom::abort_signal::RemoveEventListener: written;
    AsyncWaitTimeout = "ecma262/Atomics.waitAsync/timeout", crate::html::async_wait_hooks::AsyncWaitTimeout: written;
    AbortOfFetchCall = "fetch/fetch()/abort", crate::fetch::fetch_method::AbortOfFetchCall: lost;
    AbortFetchedBodies = "fetch/fetch()/abort after the response", crate::dom::abort_signal::AbortFetchedBodies: written;
    BlobArrayBuffer = "file-api/read a Blob/arrayBuffer()", crate::file_api::blob::BlobArrayBuffer: waited_for;
    BlobBytes = "file-api/read a Blob/bytes()", crate::file_api::blob::BlobBytes: waited_for;
    BlobText = "file-api/read a Blob/text()", crate::file_api::blob::BlobText: waited_for;
    ChunkPromiseSettled = "file-api/read operation/chunkPromise", crate::file_api::file_reader::ChunkPromiseSettled: waited_for;
    FadeFindDim = "find in page, animation", crate::page::find_in_page::FadeFindDim: waited_for;
    BounceCurrentMatch = "find in page, animation/bounce", crate::page::find_in_page::BounceCurrentMatch: waited_for;
    DelayedBounce = "find in page, delayed bounce", crate::page::find_in_page::DelayedBounce: waited_for;
    EndHapticEffect = "gamepad/playEffect()/duration", crate::gamepad::gamepad_haptic_actuator::EndHapticEffect: waited_for;
    StartHapticEffect = "gamepad/playEffect()/start delay", crate::gamepad::gamepad_haptic_actuator::StartHapticEffect: waited_for;
    PositionTimeout = "geolocation/acquire a position/timeout", crate::geolocation::geolocation::PositionTimeout: made_again "Geolocation";
    PermissionTimeout = "geolocation/acquire a position/timeout before permission", crate::geolocation::geolocation::PermissionTimeout: made_again "Geolocation";
    DestroyCloseWatcher = "html/CloseWatcher constructor/signal", crate::dom::abort_signal::DestroyCloseWatcher: written;
    DecodeFetchFinished = "html/HTMLImageElement.decode()/fetch complete", crate::html::html_image_element::DecodeFetchFinished: waited_for;
    DecodeFetchFailed = "html/HTMLImageElement.decode()/fetch failed", crate::html::html_image_element::DecodeFetchFailed: waited_for;
    ContinueImageUpdate = "html/HTMLImageElement.update the image data", crate::html::html_image_element::ContinueImageUpdate: waited_for;
    EnvironmentFetchFailed = "html/HTMLImageElement.update the image data/environment fetch failed", crate::html::html_image_element::EnvironmentFetchFailed: waited_for;
    BitmapDecoded = "html/createImageBitmap()/image decode", crate::html::create_image_bitmap::BitmapDecoded: waited_for;
    ModuleGraphLoaded = "html/fetch the descendants of and link a module script/loadingPromise", crate::html::module_loading::ModuleGraphLoaded: waited_for;
    ResolveModuleSpecifier = "html/import.meta.resolve()", crate::html::import_meta::ResolveModuleSpecifier: written;
    LazyLoadObserver = "html/lazy load intersection observer", crate::intersection_observer::intersection_observer_entry::LazyLoadObserver: made_again "Document";
    ActiveTimer = "html/map of active timers", crate::html::timers::ActiveTimer: written;
    InterceptHandlersSettled = "html/navigate event/intercept handlers/promisesList", crate::html::navigation::InterceptHandlersSettled: written;
    PrecommitHandlersSettled = "html/navigate event/precommit handlers", crate::html::navigation::PrecommitHandlersSettled: written;
    Microtask = "html/queue a microtask", [C: libjs_rust::api::Trace] crate::bindings::promise::Microtask<C>: waited_for;
    ReconnectEventSource = "html/reestablish the connection/delay", crate::html::event_source::ReconnectEventSource: made_again "EventSource";
    ModuleEvaluated = "html/run a module script/evaluationPromise", crate::html::running_scripts::ModuleEvaluated: written;
    WorkerAnimationFrame = "html/run the animation frame callbacks of a worker", crate::html::dedicated_worker_global_scope::WorkerAnimationFrame: made_again "DedicatedWorkerGlobalScope";
    WheelSettled = "internals.wheel()", crate::internals::input::WheelSettled: refused "Internals";
    TestRequestSettled = "internals/settle pending request", crate::internals::internals::TestRequestSettled: refused "Internals";
    ExposeDeviceInformation = "mediacapture-main/device information can be exposed", crate::media_capture::media_devices::ExposeDeviceInformation: made_again "MediaDevices";
    UserMediaSettled = "mediacapture-main/getUserMedia() with callbacks", crate::webidl::promise::UserMediaSettled: written;
    CameraListReady = "mediacapture-main/getUserMedia()/camera list", crate::media_capture::media_devices::CameraListReady: refused "UserIsAsked";
    FreshCameraListReady = "mediacapture-main/getUserMedia()/fresh camera list", crate::media_capture::media_devices::FreshCameraListReady: refused "UserIsAsked";
    MicrophoneListReady = "mediacapture-main/getUserMedia()/microphone list", crate::media_capture::media_devices::MicrophoneListReady: refused "UserIsAsked";
    MirrorFulfilled = "mirror of a promise in another world", crate::bindings::world::MirrorFulfilled: refused "ExtensionWorld";
    MirrorRejected = "mirror of a promise in another world/rejected", crate::bindings::world::MirrorRejected: refused "ExtensionWorld";
    IconFetchTimeout = "notifications/icon fetch", crate::notifications_api::notification::IconFetchTimeout: waited_for;
    IdleCallbackTimeout = "requestidlecallback/invoke idle callback timeout algorithm", crate::request_idle_callback::idle_callbacks::IdleCallbackTimeout: written;
    CacheAddSettled = "service-workers/Cache.add()", crate::service_worker::cache::CacheAddSettled: waited_for;
    ResponsesSettled = "service-workers/Cache.addAll()/responsePromises", crate::service_worker::cache::ResponsesSettled: waited_for;
    CacheMatchSettled = "service-workers/Cache.match()", crate::service_worker::cache::CacheMatchSettled: waited_for;
    BodyReadSettled = "service-workers/Cache.put()/body read", crate::service_worker::cache::BodyReadSettled: waited_for;
    LifetimePromiseSettled = "service-workers/ExtendableEvent.waitUntil()", crate::service_worker::extendable_event::LifetimePromiseSettled: refused "ServiceWorker";
    ResponseSettled = "service-workers/FetchEvent.respondWith()", crate::service_worker::fetch_event::ResponseSettled: refused "ServiceWorker";
    LifecyclePromisesSettled = "service-workers/install or activate/extend lifetime promises", crate::service_worker::lifecycle_events::LifecyclePromisesSettled: refused "ServiceWorker";
    ByteStreamPullSettled = "streams/ReadableByteStreamControllerCallPullIfNeeded/pullPromise", crate::streams::readable_byte_stream_controller::ByteStreamPullSettled: written;
    ForwardReaderError = "streams/ReadableByteStreamTee/forwardReaderError", crate::streams::readable_stream_tee::ForwardReaderError: written;
    SourceCancelSettled = "streams/ReadableStreamCancel/sourceCancelPromise", crate::streams::readable_stream::SourceCancelSettled: written;
    DefaultPullSettled = "streams/ReadableStreamDefaultControllerCallPullIfNeeded/pullPromise", crate::streams::readable_stream_default_controller::DefaultPullSettled: written;
    TeeReaderClosed = "streams/ReadableStreamDefaultTee/reader closed", crate::streams::readable_stream_tee::TeeReaderClosed: written;
    IteratorReturnSettled = "streams/ReadableStreamFromIterable/cancelAlgorithm/returnPromise", crate::streams::readable_stream::IteratorReturnSettled: written;
    IteratorNextSettled = "streams/ReadableStreamFromIterable/pullAlgorithm/nextPromise", crate::streams::readable_stream::IteratorNextSettled: written;
    AbortPipe = "streams/ReadableStreamPipeTo/abortAlgorithm", crate::streams::readable_stream_pipe_to::AbortPipe: written;
    DestinationClosed = "streams/ReadableStreamPipeTo/dest closed or errored", crate::streams::readable_stream_pipe_to::DestinationClosed: written;
    ShutdownActionSettled = "streams/ReadableStreamPipeTo/shutdown with an action/p", crate::streams::readable_stream_pipe_to::ShutdownActionSettled: written;
    LastWriteSettled = "streams/ReadableStreamPipeTo/shutdown/last write", crate::streams::readable_stream_pipe_to::LastWriteSettled: written;
    SourceClosed = "streams/ReadableStreamPipeTo/source closed or errored", crate::streams::readable_stream_pipe_to::SourceClosed: written;
    WriterReady = "streams/ReadableStreamPipeTo/writer is ready", crate::streams::readable_stream_pipe_to::WriterReady: written;
    ReadablePortMessage = "streams/SetUpCrossRealmTransformReadable/message", crate::streams::cross_realm_transform::ReadablePortMessage: made_again "ReadableStream";
    ReadablePortMessageError = "streams/SetUpCrossRealmTransformReadable/messageerror", crate::streams::cross_realm_transform::ReadablePortMessageError: made_again "ReadableStream";
    WritablePortMessage = "streams/SetUpCrossRealmTransformWritable/message", crate::streams::cross_realm_transform::WritablePortMessage: made_again "WritableStream";
    WritablePortMessageError = "streams/SetUpCrossRealmTransformWritable/messageerror", crate::streams::cross_realm_transform::WritablePortMessageError: made_again "WritableStream";
    BackpressureSettled = "streams/SetUpCrossRealmTransformWritable/writeAlgorithm/backpressurePromise", crate::streams::cross_realm_transform::BackpressureSettled: written;
    ByteStreamStartSettled = "streams/SetUpReadableByteStreamController/startPromise", crate::streams::readable_byte_stream_controller::ByteStreamStartSettled: written;
    DefaultStartSettled = "streams/SetUpReadableStreamDefaultController/startPromise", crate::streams::readable_stream_default_controller::DefaultStartSettled: written;
    SinkStartSettled = "streams/SetUpWritableStreamDefaultController/startPromise", crate::streams::writable_stream_default_controller::SinkStartSettled: written;
    TransformSettled = "streams/TransformStreamDefaultControllerPerformTransform/transformPromise", crate::streams::transform_stream_default_controller::TransformSettled: written;
    SinkCancelSettled = "streams/TransformStreamDefaultSinkAbortAlgorithm/cancelPromise", crate::streams::transform_stream::SinkCancelSettled: written;
    FlushSettled = "streams/TransformStreamDefaultSinkCloseAlgorithm/flushPromise", crate::streams::transform_stream::FlushSettled: written;
    BackpressureChangeSettled = "streams/TransformStreamDefaultSinkWriteAlgorithm/backpressureChangePromise", crate::streams::transform_stream::BackpressureChangeSettled: written;
    SourceCancelAlgorithmSettled = "streams/TransformStreamDefaultSourceCancelAlgorithm/cancelPromise", crate::streams::transform_stream::SourceCancelAlgorithmSettled: written;
    SinkCloseSettled = "streams/WritableStreamDefaultControllerProcessClose/sinkClosePromise", crate::streams::writable_stream_default_controller::SinkCloseSettled: written;
    SinkWriteSettled = "streams/WritableStreamDefaultControllerProcessWrite/sinkWritePromise", crate::streams::writable_stream_default_controller::SinkWriteSettled: written;
    AbortRequestSettled = "streams/WritableStreamFinishErroring/abort algorithm", crate::streams::writable_stream::AbortRequestSettled: written;
    ThrottleChainedTimers = "throttling of timers of hidden pages", crate::html::timers::ThrottleChainedTimers: made_again "WindowOrWorkerGlobalScope";
    UnusedPreloads = "warning about unused preloads", crate::html::preload_entry::UnusedPreloads: made_again "MapOfPreloadedResources";
    ResponseBodySettled = "wasm-js-api/compile a potential WebAssembly response/bodyPromise", crate::web_assembly::web_assembly::ResponseBodySettled: written;
    ResponseSourceSettled = "wasm-js-api/compile a potential WebAssembly response/source", crate::web_assembly::web_assembly::ResponseSourceSettled: written;
    ExportedFunction = "wasm-js-api/exported function", crate::web_assembly::exported_function::ExportedFunction: written;
    InnerPromiseSettled = "wasm-js-api/instantiate a promise of a module/innerPromise", crate::web_assembly::web_assembly::InnerPromiseSettled: written;
    ModulePromiseSettled = "wasm-js-api/instantiate a promise of a module/promiseOfModule", crate::web_assembly::web_assembly::ModulePromiseSettled: written;
    PromisingFunction = "wasm-jspi/promising function", crate::web_assembly::promise_integration::PromisingFunction: written;
    SuspendedCallFulfilled = "wasm-jspi/suspended call", crate::web_assembly::promise_integration::SuspendedCallFulfilled: refused "SuspendedWebAssemblyCall";
    SuspendedCallRejected = "wasm-jspi/suspended call/rejected", crate::web_assembly::promise_integration::SuspendedCallRejected: refused "SuspendedWebAssemblyCall";
    WaitingPromiseOfLock = "web-locks/lock/waiting promise", crate::web_locks::lock_manager::WaitingPromiseOfLock: written;
    SignalOfLockRequest = "web-locks/signal to abort the request", crate::web_locks::lock_manager::SignalOfLockRequest: made_again "LockRequest";
    AbortCeremony = "webauthn/signal of a ceremony", crate::web_authentication::ceremony::AbortCeremony: made_again "PendingCeremony";
    ChannelProperties = "webdriver-bidi/emit a script message", crate::webdriver::bidi::ChannelProperties: refused "WebDriverSession";
    EvaluationSettled = "webdriver-bidi/script.evaluate", crate::webdriver::bidi::EvaluationSettled: refused "WebDriverSession";
    TickActionsSettled = "webdriver/dispatch tick actions", crate::webdriver::action_dispatch::TickActionsSettled: refused "WebDriverSession";
    ScriptResultSettled = "webdriver/execute a function body", crate::webdriver::execute_script::ScriptResultSettled: refused "WebDriverSession";
    ExecutionSettled = "webdriver/execute a function body/completion", crate::webdriver::execute_script::ExecutionSettled: refused "WebDriverSession";
    ImplicitWait = "webdriver/implicit wait", crate::webdriver::element_location_strategies::ImplicitWait: refused "WebDriverSession";
    PauseAction = "webdriver/pause action", crate::webdriver::action_dispatch::PauseAction: refused "WebDriverSession";
    ScriptTimeout = "webdriver/script timeout", crate::webdriver::execute_script::ScriptTimeout: refused "WebDriverSession";
    XPCNativeWrapperSteps = "webextensions/XPCNativeWrapper", crate::web_extensions::page_access::XPCNativeWrapperSteps: refused "ExtensionWorld";
    CloneIntoSteps = "webextensions/cloneInto", crate::web_extensions::page_access::CloneIntoSteps: refused "ExtensionWorld";
    ExtensionControlFilter = "webextensions/control_filter", crate::web_extensions::extension_api::ExtensionControlFilter: refused "ExtensionWorld";
    ExtensionCurrentWindowId = "webextensions/current_window_id", crate::web_extensions::extension_api::ExtensionCurrentWindowId: refused "ExtensionWorld";
    ExtensionDecodeMessage = "webextensions/decode_message", crate::web_extensions::extension_api::ExtensionDecodeMessage: refused "ExtensionWorld";
    DefineGlobalsSteps = "webextensions/defineGlobals", crate::web_extensions::user_scripts::DefineGlobalsSteps: refused "ExtensionWorld";
    ExtensionEncodeMessage = "webextensions/encode_message", crate::web_extensions::extension_api::ExtensionEncodeMessage: refused "ExtensionWorld";
    ExportSteps = "webextensions/export", crate::web_extensions::user_scripts::ExportSteps: refused "ExtensionWorld";
    ExportFunctionSteps = "webextensions/exportFunction", crate::web_extensions::page_access::ExportFunctionSteps: refused "ExtensionWorld";
    ExtensionNextMenuItemId = "webextensions/next_menu_item_id", crate::web_extensions::extension_api::ExtensionNextMenuItemId: refused "ExtensionWorld";
    OpaqueGet = "webextensions/opaque handler/get", crate::web_extensions::page_access::OpaqueGet: refused "ExtensionWorld";
    ExtensionPublicSuffix = "webextensions/public_suffix", crate::web_extensions::extension_api::ExtensionPublicSuffix: refused "ExtensionWorld";
    ExtensionReply = "webextensions/reply", crate::web_extensions::extension_api::ExtensionReply: refused "ExtensionWorld";
    InjectedScriptSettled = "webextensions/result of an injected script", crate::html::running_scripts::InjectedScriptSettled: refused "ExtensionWorld";
    ExtensionSend = "webextensions/send", crate::web_extensions::extension_api::ExtensionSend: refused "ExtensionWorld";
    ExtensionSetHandler = "webextensions/set_handler", crate::web_extensions::extension_api::ExtensionSetHandler: refused "ExtensionWorld";
    TabUrlFilter = "webextensions/tabs.onUpdated/URL filter", crate::web_extensions::extension_api::TabUrlFilter: refused "ExtensionWorld";
    ExtensionTargetId = "webextensions/target_id", crate::web_extensions::extension_api::ExtensionTargetId: refused "ExtensionWorld";
    UnwrapSteps = "webextensions/unwrap", crate::web_extensions::page_access::UnwrapSteps: refused "ExtensionWorld";
    PromiseMirror = "webextensions/user script", crate::web_extensions::user_scripts::PromiseMirror: refused "ExtensionWorld";
    ExportedUserFunction = "webextensions/user script/exported function", crate::web_extensions::user_scripts::ExportedUserFunction: refused "ExtensionWorld";
    FunctionShadow = "webextensions/user script/function shadow", crate::web_extensions::user_scripts::FunctionShadow: refused "ExtensionWorld";
    PageFunction = "webextensions/user script/page function", crate::web_extensions::user_scripts::PageFunction: refused "ExtensionWorld";
    TrapOfHandles = "webextensions/user script/trap", crate::web_extensions::user_scripts::TrapOfHandles: refused "ExtensionWorld";
    ExtensionViews = "webextensions/views", crate::web_extensions::extension_api::ExtensionViews: refused "ExtensionWorld";
    WrappedObjectGetter = "webextensions/wrappedJSObject/get", crate::web_extensions::page_access::WrappedObjectGetter: refused "ExtensionWorld";
    NextAfterOngoing = "webidl/asynchronous iterator prototype object/next/ongoing promise", [T: crate::bindings::async_iterable::DefaultAsyncIteratorClasses] crate::bindings::async_iterable::NextAfterOngoing<T>: written;
    ReturnAfterOngoing = "webidl/asynchronous iterator prototype object/return/ongoing promise", [T: crate::bindings::async_iterable::DefaultAsyncIteratorClasses] crate::bindings::async_iterable::ReturnAfterOngoing<T>: written;
    ReturnIterationResult = "webidl/asynchronous iterator prototype object/return/ongoing promise/fulfilled", crate::bindings::async_iterable::ReturnIterationResult: written;
    NextIterationResult = "webidl/get the next iteration result/nextPromise", [T: crate::bindings::async_iterable::DefaultAsyncIteratorClasses] crate::bindings::async_iterable::NextIterationResult<T>: written;
    RejectIterationResult = "webidl/get the next iteration result/nextPromise/rejected", [T: crate::bindings::async_iterable::DefaultAsyncIteratorClasses] crate::bindings::async_iterable::RejectIterationResult<T>: written;
    DocumentCallback = "webidl/native callback/Document", crate::webidl::callback_type::DocumentCallback: made_again "Document";
    InputCallback = "webidl/native callback/HTMLInputElement", crate::webidl::callback_type::InputCallback: made_again "HTMLInputElement";
    MediaCallback = "webidl/native callback/HTMLMediaElement", crate::webidl::callback_type::MediaCallback: made_again "HTMLMediaElement";
    PdfCallback = "webidl/native callback/PdfViewer", crate::webidl::callback_type::PdfCallback: refused "PdfViewer";
    OtherCallback = "webidl/native callback/other", crate::webidl::callback_type::OtherCallback: refused "CppCallback", owner cpp_owner;
    PromiseReaction = "webidl/react to a promise", [S: Listed] crate::bindings::promise::PromiseReaction<S>: written, captures callbacks;
    WorldReaction = "webidl/react to a promise/convert to wrapper world", [S: Listed] crate::bindings::world::WorldReaction<S>: written, captures callbacks;
    WaitForAllFulfilled = "webidl/wait for all/fulfillment", crate::bindings::promise::WaitForAllFulfilled: written, captures callbacks;
    WaitForAllRejected = "webidl/wait for all/rejection", crate::bindings::promise::WaitForAllRejected: written, captures callbacks;
    PreviousOperationSettled = "webrtc-pc/chain an operation", crate::web_rtc::rtc_peer_connection::PreviousOperationSettled: refused "PeerConnectionOpen";
    LocalDescriptionGenerated = "webrtc-pc/setLocalDescription()", crate::web_rtc::rtc_peer_connection::LocalDescriptionGenerated: refused "PeerConnectionOpen";
    SyncRequestTimeout = "xhr/timeout", crate::xhr::xml_http_request::SyncRequestTimeout: lost;
    RequestTimeout = "xhr/timeout, set while the request runs", crate::xhr::xml_http_request::RequestTimeout: lost;
}
