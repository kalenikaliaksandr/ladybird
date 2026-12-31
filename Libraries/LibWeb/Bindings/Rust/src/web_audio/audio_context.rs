/*
 * Copyright (c) 2023, Luke Wilde <lukew@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;

use libjs_rust::api::{CellHeader, CellRoot, EmbedderCell, Gc, GcRefCell, Trace, Vm};
use libweb_webaudio::rendering::realtime_audio_renderer::{RealtimeAudioRenderer, RealtimeAudioRendererClient};

use super::audio_destination_node::AudioDestinationNode;
use super::audio_listener::AudioListener;
use super::audio_node::AudioNodeOptions;
use super::audio_param::AudioParam;
use super::base_audio_context::{AnyBaseAudioContext, AudioContextState, BaseAudioContext};
use super::media_element_audio_source_node::MediaElementAudioSourceNode;
use super::media_stream_audio_destination_node::MediaStreamAudioDestinationNode;
use super::media_stream_audio_source_node::{MediaStreamAudioSourceNode, MediaStreamAudioSourceOptions};
use crate::bindings::conversions::CppInterface;
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::interface::with_temporary_execution_context_and_callbacks;
use crate::bindings::interface::{Ref, Wrappable, Wrapped, allocate, inherits};
use crate::bindings::world::BrandedCallContext;
use crate::bindings::world::{self, StoredPromise, with_call_context};
use crate::bindings::{Exception, WebIdlResult};
use crate::html::autoplay::system_allows_media_playback;
use crate::media_capture::media_stream::MediaStream;
use crate::snapshot::interfaces;
use crate::snapshot::parts::EventTargetState;
use crate::snapshot::prelude::*;

#[derive(Clone, Copy)]
pub(crate) enum AudioContextLatencyCategory {
    Balanced,
    Interactive,
    Playback,
}

#[allow(dead_code, reason = "the C++ constructor ignores latencyHint")]
pub(crate) enum AudioContextLatencyCategoryOrDouble {
    AudioContextLatencyCategory(AudioContextLatencyCategory),
    Double(f64),
}

pub(crate) struct AudioContextOptions {
    #[allow(dead_code, reason = "the C++ constructor ignores latencyHint")]
    pub latency_hint: AudioContextLatencyCategoryOrDouble,
    pub sample_rate: Option<f32>,
}

pub(crate) struct AudioTimestamp {
    pub context_time: Option<f64>,
    pub performance_time: Option<f64>,
}

// https://webaudio.github.io/web-audio-api/#AudioContext
#[derive(Trace)]
#[repr(C)]
pub(crate) struct AudioContext {
    context: BaseAudioContext,
    base_latency: f64,
    output_latency: f64,
    // FIXME: Reject these promises with InvalidStateError when the document unloads.
    // https://webaudio.github.io/web-audio-api/#unloading-a-document
    pending_resume_promises: GcRefCell<Vec<StoredPromise>>,
    suspended_by_user: Cell<bool>,
    #[gc(untraced)]
    renderer: RefCell<Option<Arc<RealtimeAudioRenderer>>>,
}

inherits!(AudioContext, BaseAudioContext, context);

impl Wrappable for AudioContext {
    fn created(this: Ref<Self>, vm: &Vm) {
        this.context.initialize(vm, AnyBaseAudioContext::AudioContext(this));
        this.context.event_target().set_owner(this);
    }

    const TRACED_ON_OWNER_THREAD_ONLY: bool = true;
    fn cpp_parent(&self) -> Option<NonNull<c_void>> {
        self.context.cpp_parent()
    }

    const FINALIZES: bool = true;

    fn finalize(context: Ref<Self>) {
        context.context.shutdown_audio_worklet();
        if let Some(renderer) = &*context.renderer.borrow() {
            renderer.stop();
            renderer.set_client(None);
        }
    }
}

struct RendererClient {
    vm: NonNull<Vm>,
    context: CellRoot<EmbedderCell<Wrapped<AudioContext>>>,
}

impl RealtimeAudioRendererClient for RendererClient {
    fn sources_ended(&self, nodes: &[u64]) {
        // SAFETY: The VM of the control thread outlives its audio contexts.
        let vm = unsafe { self.vm.as_ref() };
        self.context.cell().context.handle_ended_sources(vm, nodes);
    }
}

impl AudioContext {
    fn this(&self) -> Ref<Self> {
        let AnyBaseAudioContext::AudioContext(context) = self.context.this() else {
            unreachable!()
        };
        context
    }

    // https://webaudio.github.io/web-audio-api/#dom-audiocontext-audiocontext
    pub(crate) fn construct(
        cx: &BrandedCallContext<'_>,
        context_options: AudioContextOptions,
    ) -> WebIdlResult<Ref<Self>> {
        let window =
            window_from_global_object(cx.realm().global_object()).expect("an AudioContext is constructed on a Window");

        // If the current settings object’s responsible document is NOT fully active, throw an InvalidStateError and abort these steps.
        if !window.associated_document().is_fully_active() {
            return Err(Exception::dom("InvalidStateError", "Document is not fully active"));
        }

        // AD-HOC: The spec doesn't currently require the sample rate to be validated here,
        //         but other browsers do perform a check and there is a WPT test that expects this.
        if let Some(sample_rate) = context_options.sample_rate {
            BaseAudioContext::verify_sample_rate(sample_rate)?;
        }

        // 1. Let context be a new AudioContext object.
        let context = allocate(cx.vm(), |defer_gc| Self {
            context: BaseAudioContext::new(defer_gc, window, 0.),
            base_latency: 0.,
            output_latency: 0.,
            pending_resume_promises: GcRefCell::new(Vec::new()),
            suspended_by_user: Cell::new(false),
            renderer: RefCell::new(None),
        });
        context.context.listener.set(Some(AudioListener::create(
            cx.vm(),
            AnyBaseAudioContext::AudioContext(context),
        )));
        context.context.destination.set(Some(AudioDestinationNode::create(
            cx,
            AnyBaseAudioContext::AudioContext(context),
            2,
        )?));

        // 2. Set a [[control thread state]] to suspended on context.
        context.context.set_control_state(AudioContextState::Suspended);

        // 3. Set a [[rendering thread state]] to suspended on context.
        context.context.set_rendering_state(AudioContextState::Suspended);

        // FIXME: 4. Let messageChannel be a new MessageChannel.
        // FIXME: 5. Let controlSidePort be the value of messageChannel’s port1 attribute.
        // FIXME: 6. Let renderingSidePort be the value of messageChannel’s port2 attribute.
        // FIXME: 7. Let serializedRenderingSidePort be the result of StructuredSerializeWithTransfer(renderingSidePort, « renderingSidePort »).
        // FIXME: 8. Set this audioWorklet's port to controlSidePort.
        // FIXME: 9. Queue a control message to set the MessagePort on the AudioContextGlobalScope, with serializedRenderingSidePort.
        // 10. If contextOptions is given, apply the options:
        // 1. If sinkId is specified, let sinkId be the value of contextOptions.sinkId and run the following substeps:
        // 2. Set the internal latency of context according to contextOptions.latencyHint, as described in latencyHint.
        // FIXME: Determine optimal settings for contextOptions.latencyHint.
        // 3: If contextOptions.sampleRate is specified, set the sampleRate of context to this value.
        if let Some(sample_rate) = context_options.sample_rate {
            context.context.set_sample_rate(sample_rate);
        } else {
            // Otherwise, follow these substeps:
            // FIXME: 1. If sinkId is the empty string or a type of AudioSinkOptions, use the sample rate of the default output device. Abort these substeps.
            // FIXME: 2. If sinkId is a DOMString, use the sample rate of the output device identified by sinkId. Abort these substeps.
            // If contextOptions.sampleRate differs from the sample rate of the output device, the user agent MUST resample the audio output to match the sample rate of the output device.
            context.context.set_sample_rate(44100.);
        }

        // AD-HOC: Ensure a sample rate is always set, even when no options were passed at all.
        if context.context.sample_rate_value() == 0. {
            context.context.set_sample_rate(44100.);
        }

        // 11. If context is allowed to start, send a control message to start processing.
        if context.allowed_to_start() {
            // AD-HOC: Record startup now so a source started before the statechange task cannot request it again.
            context.context.set_control_state(AudioContextState::Running);

            // FIXME: 1. Let document be the current settings object's relevant global object's associated Document.
            // 2. Attempt to acquire system resources to use a following audio output device based on [[sink ID]] for
            //    rendering.
            context.start_rendering_audio_graph(cx.vm());

            // 2. Set this [[rendering thread state]] to running on the AudioContext.
            context.context.set_rendering_state(AudioContextState::Running);

            // 3. Queue a media element task to execute the following steps:
            context
                .context
                .queue_a_media_element_task(cx.vm(), context, |_, context| {
                    // 1. Set the state attribute of the AudioContext to "running".
                    context.context.set_state(AudioContextState::Running);

                    // 2. Fire an event named statechange at the AudioContext.
                    context.context.dispatch_statechange();
                });
        }

        // 12. Return context.
        Ok(context)
    }

    pub(crate) fn document_became_inactive(&self) {
        // Release the audio output device and the GC roots held by the renderer's callbacks, so a context belonging to a
        // navigated-away document stops playing and can eventually be collected.
        self.context.shutdown_audio_worklet();
        if let Some(renderer) = &*self.renderer.borrow() {
            renderer.stop();
            renderer.set_client(None);
        }
    }

    // https://webaudio.github.io/web-audio-api/#dom-baseaudiocontext-currenttime
    pub(crate) fn current_time_value(&self) -> f64 {
        // This is the time in seconds of the sample frame immediately following the last sample-frame in the block of
        // audio most recently processed by the context's rendering graph.
        if let Some(renderer) = &*self.renderer.borrow() {
            return renderer.frames_rendered() as f64 / f64::from(self.context.sample_rate_value());
        }
        0.
    }

    pub(crate) fn base_latency(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.base_latency)
    }

    pub(crate) fn output_latency(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.output_latency)
    }

    // https://webaudio.github.io/web-audio-api/#dom-audiocontext-getoutputtimestamp
    pub(crate) fn get_output_timestamp(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<AudioTimestamp> {
        let renderer = self.renderer.borrow();

        // If the context's rendering graph has not yet processed a block of audio, then
        // getOutputTimestamp call returns an AudioTimestamp instance with both members
        // containing zero.
        if renderer.as_ref().is_none_or(|renderer| renderer.frames_rendered() == 0) {
            return Ok(AudioTimestamp {
                context_time: Some(0.),
                performance_time: Some(0.),
            });
        }

        // FIXME: performanceTime should be the moment the sample frame at contextTime was rendered by the output device.
        //        We sample performance.now() when getOutputTimestamp() is called instead of caching a timestamp when the
        //        renderer produced that block, so the returned pair does not describe a single output instant.
        Ok(AudioTimestamp {
            context_time: Some(renderer.as_ref().unwrap().output_time_played()),
            performance_time: Some(
                self.context
                    .window()
                    .relevant_settings_object()
                    .current_high_resolution_time(),
            ),
        })
    }

    // https://webaudio.github.io/web-audio-api/#allowed-to-start
    pub(crate) fn allowed_to_start(&self) -> bool {
        // NB: Autoplay permission governs the first start of this context. A realtime audio graph can become audible at
        //     any time.
        self.renderer.borrow().is_some()
            || system_allows_media_playback(Vm::of_this_thread(), &self.context.document(), true)
    }

    // https://webaudio.github.io/web-audio-api/#dom-audiocontext-resume
    pub(crate) fn resume(&self, cx: &BrandedCallContext<'_>, promise: StoredPromise) -> WebIdlResult<()> {
        // 1. If this’s relevant global object’s associated Document is not fully active then return a promise rejected with "InvalidStateError" DOMException.
        if !self.context.document_is_fully_active() {
            return Err(Exception::dom("InvalidStateError", "Document is not fully active"));
        }

        // 2. Let promise be a new Promise.
        // NB: The bindings create the promise.

        // 3. If the [[control thread state]] on the AudioContext is closed reject the promise with InvalidStateError, abort these steps, returning promise.
        if self.context.control_state() == AudioContextState::Closed {
            promise.reject_with_exception(
                cx.vm(),
                Exception::dom("InvalidStateError", "Audio context is already closed."),
            );
            return Ok(());
        }

        // 4. Set [[suspended by user]] to false.
        self.suspended_by_user.set(false);

        // FIXME: 5. If the context’s state attribute is "suspended" and the context’s [[control thread state]] is "interrupted", then:
        // FIXME: 5.1. Queue a media element task to execute the following steps:
        // FIXME: 5.1.1. Set the state attribute of the AudioContext to "interrupted".
        // FIXME: 5.1.2. Set the [[state before interruption]] slot to "running".
        // FIXME: 5.1.3. Queue a media element task to fire an event named statechange at the AudioContext.
        // FIXME: 5.2. Reject the promise with InvalidStateError, abort these steps, returning promise.

        // 6. If the context is not allowed to start, append promise to [[pending promises]] and [[pending resume promises]] and abort these steps, returning promise.
        if !self.allowed_to_start() {
            self.context.pending_promises.borrow_mut(cx.vm()).push(promise);
            self.pending_resume_promises.borrow_mut(cx.vm()).push(promise);
            return Ok(());
        }

        // 7. Set the [[control thread state]] on the AudioContext to running.
        self.context.set_control_state(AudioContextState::Running);

        // 8. Queue a control message to resume the AudioContext with promise.
        self.run_control_message_to_resume(cx.vm(), Some(promise));

        // 9. Return promise.
        Ok(())
    }

    pub(crate) fn suspended_by_user(&self) -> bool {
        self.suspended_by_user.get()
    }

    fn settle_pending_resume_promises(&self, vm: &Vm, mut settle: impl FnMut(StoredPromise)) {
        let mut resumes = self.pending_resume_promises.borrow_mut(vm);
        if resumes.is_empty() {
            return;
        }
        for &promise in resumes.iter() {
            settle(promise);
            let mut pending = self.context.pending_promises.borrow_mut(vm);
            if let Some(index) = pending.iter().position(|pending| *pending == promise) {
                pending.remove(index);
            }
        }
        resumes.clear();
    }

    pub(crate) fn run_control_message_to_resume(&self, vm: &Vm, promise: Option<StoredPromise>) {
        // 1. Let promise be the promise passed into this algorithm.

        // 2. Attempt to acquire system resources.
        // NB: The renderer acquires resources when starting the graph in step 4.
        // 3. Set the [[rendering thread state]] on the AudioContext to running.
        self.context.set_rendering_state(AudioContextState::Running);

        // 4. Start rendering the audio graph.
        let started = self.start_rendering_audio_graph(vm);

        // 5. In case of failure, queue a media element task to execute the following steps:
        if !started {
            self.context.queue_a_media_element_task(vm, self.this(), |vm, context| {
                // 5.1. Reject all promises from [[pending resume promises]] in order, then clear [[pending resume promises]].
                for promise in &*context.pending_resume_promises.borrow() {
                    with_temporary_execution_context_and_callbacks(promise.realm(), || {
                        promise.reject(vm, world::Value::NULL);
                    });

                    // 5.2. Additionally, remove those promises from [[pending promises]].
                    let mut pending = context.context.pending_promises.borrow_mut(vm);
                    if let Some(index) = pending.iter().position(|pending| pending == promise) {
                        pending.remove(index);
                    }
                }
                context.pending_resume_promises.borrow_mut(vm).clear();
            });
        }

        // 6. queue a media element task to execute the following steps:
        self.context
            .queue_a_media_element_task(vm, (self.this(), promise), |vm, (context, promise)| {
                // 6.1. If the [[render quantum size]] of the AudioContext is 0, set it to the actual hardware render quantum size chosen during resource acquisition.
                // NB: This implementation always uses a fixed quantum size.

                // 6.2. Resolve all promises from [[pending resume promises]] in order.
                // 6.3. Clear [[pending resume promises]]. Additionally, remove those promises from [[pending promises]].
                with_temporary_execution_context_and_callbacks(context.context.realm(), || {
                    context.settle_pending_resume_promises(vm, |promise| promise.resolve(vm, world::Value::UNDEFINED));

                    // 6.4. Resolve promise.
                    if let Some(promise) = promise {
                        promise.resolve(vm, world::Value::UNDEFINED);
                    }

                    // 6.5. If the state attribute of the AudioContext is not already "running":
                    if context.context.state_value() != AudioContextState::Running {
                        // 6.5.1. Set the state attribute of the AudioContext to "running".
                        context.context.set_state(AudioContextState::Running);

                        // 6.5.2. Queue a media element task to fire an event named statechange at the AudioContext.
                        context.context.queue_a_media_element_task(vm, context, |_, context| {
                            context.context.dispatch_statechange();
                        });
                    }
                });
            });
    }

    // https://webaudio.github.io/web-audio-api/#dom-audiocontext-suspend
    pub(crate) fn suspend(&self, cx: &BrandedCallContext<'_>, promise: StoredPromise) -> WebIdlResult<()> {
        // 1. If this’s relevant global object’s associated Document is not fully active then return a promise rejected with "InvalidStateError" DOMException.
        if !self.context.document_is_fully_active() {
            return Err(Exception::dom("InvalidStateError", "Document is not fully active"));
        }

        // 2. Let promise be a new Promise.
        // NB: The bindings create the promise.

        // 3. If the [[control thread state]] on the AudioContext is closed reject the promise with InvalidStateError, abort these steps, returning promise.
        if self.context.control_state() == AudioContextState::Closed {
            promise.reject_with_exception(
                cx.vm(),
                Exception::dom("InvalidStateError", "Audio context is already closed."),
            );
            return Ok(());
        }

        // 4. Append promise to [[pending promises]].
        self.context.pending_promises.borrow_mut(cx.vm()).push(promise);

        // 5. Set [[suspended by user]] to true.
        self.suspended_by_user.set(true);

        // 6. Set the [[control thread state]] on the AudioContext to suspended.
        self.context.set_control_state(AudioContextState::Suspended);

        // 7. Queue a control message to suspend the AudioContext with promise.
        self.run_control_message_to_suspend(cx.vm(), promise);

        // 8. Return promise.
        Ok(())
    }

    fn run_control_message_to_suspend(&self, vm: &Vm, promise: StoredPromise) {
        // 1. Let promise be the promise passed into this algorithm.

        // 2. Attempt to release system resources.
        if let Some(renderer) = &*self.renderer.borrow() {
            renderer.suspend();
            renderer.set_client(None);
        }

        // FIXME: 3. If the [[rendering thread state]] on the AudioContext is "interrupted", queue a media element task to set the [[state before interruption]] slot to "suspended".

        // 4. Set the [[rendering thread state]] on the AudioContext to "suspended".
        self.context.set_rendering_state(AudioContextState::Suspended);

        // 5. Queue a media element task to execute the following steps:
        self.context
            .queue_a_media_element_task(vm, (self.this(), promise), |vm, (context, promise)| {
                with_temporary_execution_context_and_callbacks(promise.realm(), || {
                    // 5.1. Resolve promise.
                    promise.resolve(vm, world::Value::UNDEFINED);

                    // AD-HOC: The spec omits removing a settled suspension promise from [[pending promises]].
                    context
                        .context
                        .pending_promises
                        .borrow_mut(vm)
                        .retain(|pending| *pending != promise);

                    // 5.2. If the state attribute of the AudioContext is not already "suspended":
                    if context.context.state_value() != AudioContextState::Suspended {
                        // 5.2.1. Set the state attribute of the AudioContext to "suspended".
                        context.context.set_state(AudioContextState::Suspended);

                        // 5.2.2. Queue a media element task to fire an event named statechange at the AudioContext.
                        context.context.queue_a_media_element_task(vm, context, |_, context| {
                            context.context.dispatch_statechange();
                        });
                    }
                });
            });
    }

    // https://webaudio.github.io/web-audio-api/#dom-audiocontext-close
    pub(crate) fn close(&self, cx: &BrandedCallContext<'_>, promise: StoredPromise) -> WebIdlResult<()> {
        // 1. If this’s relevant global object’s associated Document is not fully active then return a promise rejected with "InvalidStateError" DOMException.
        if !self.context.document_is_fully_active() {
            return Err(Exception::dom("InvalidStateError", "Document is not fully active"));
        }

        // 2. Let promise be a new Promise.
        // NB: The bindings create the promise.

        // 3. If the [[control thread state]] flag on the AudioContext is closed reject the promise with InvalidStateError, abort these steps, returning promise.
        if self.context.control_state() == AudioContextState::Closed {
            promise.reject_with_exception(
                cx.vm(),
                Exception::dom("InvalidStateError", "Audio context is already closed."),
            );
            return Ok(());
        }

        // 4. Set the [[control thread state]] flag on the AudioContext to closed.
        self.context.set_control_state(AudioContextState::Closed);

        // 5. Queue a control message to close the AudioContext.
        self.run_control_message_to_close(cx.vm(), promise);

        // 6. Return promise.
        Ok(())
    }

    fn run_control_message_to_close(&self, vm: &Vm, promise: StoredPromise) {
        // 1. Attempt to release system resources.
        self.context.shutdown_audio_worklet();
        if let Some(renderer) = &*self.renderer.borrow() {
            renderer.stop();
            renderer.set_client(None);
        }

        // 2. Set the [[rendering thread state]] to suspended.
        // NOTE: This will stop rendering.
        self.context.set_rendering_state(AudioContextState::Suspended);

        // 3. If this control message is being run in a reaction to the document being unloaded, abort this algorithm.
        // NOTE: There is no need to notify the control thread in this case.
        // NB: Document teardown releases the renderer directly.
        // 4. queue a media element task to execute the following steps:
        self.context
            .queue_a_media_element_task(vm, (self.this(), promise), |vm, (context, promise)| {
                with_temporary_execution_context_and_callbacks(promise.realm(), || {
                    // AD-HOC: As in Chromium and Firefox, reject resumes still waiting for autoplay permission.
                    // This context can no longer start once it closes.
                    context.settle_pending_resume_promises(vm, |promise| {
                        promise.reject_with_exception(
                            vm,
                            Exception::dom("InvalidStateError", "Audio context closed before it could resume."),
                        );
                    });

                    // 4.1. Resolve promise.
                    promise.resolve(vm, world::Value::UNDEFINED);

                    // 4.2. If the state attribute of the AudioContext is not already "closed":
                    if context.context.state_value() != AudioContextState::Closed {
                        // 4.2.1. Set the state attribute of the AudioContext to "closed".
                        context.context.set_state(AudioContextState::Closed);

                        // 4.2.2. queue a media element task to fire an event named statechange at the AudioContext.
                        context.context.queue_a_media_element_task(vm, context, |_, context| {
                            context.context.dispatch_statechange();
                        });
                    }
                });
            });
    }

    fn start_rendering_audio_graph(&self, vm: &Vm) -> bool {
        if let Some(renderer) = &*self.renderer.borrow() {
            self.set_renderer_client(vm, renderer);
            renderer.resume();
            return true;
        }

        let playback_group = self.context.window().page_client().audio_context_playback_group();
        let renderer = RealtimeAudioRenderer::new(
            Arc::clone(self.context.control_message_queue()),
            self.context.destination_value().node_id(),
            self.context.sample_rate_value(),
            BaseAudioContext::RENDER_QUANTUM_SIZE as usize,
            playback_group,
        );
        self.set_renderer_client(vm, &renderer);
        *self.renderer.borrow_mut() = Some(Arc::clone(&renderer));
        renderer.start_rendering();
        true
    }

    // The renderer's callback captures a GC root on this context, keeping it alive while it renders. That root is released
    // by clearing the callbacks when the context is suspended, closed, or its document becomes inactive, so this is called
    // again to re-establish it whenever rendering resumes.
    fn set_renderer_client(&self, vm: &Vm, renderer: &RealtimeAudioRenderer) {
        renderer.set_client(Some(Rc::new(RendererClient {
            vm: NonNull::from(vm),
            context: CellRoot::new(self.this()),
        })));
    }

    // https://webaudio.github.io/web-audio-api/#dom-audiocontext-createmediaelementsource
    pub(crate) fn create_media_element_source(
        &self,
        cx: &BrandedCallContext<'_>,
        media_element: CppInterface,
    ) -> WebIdlResult<Ref<MediaElementAudioSourceNode>> {
        MediaElementAudioSourceNode::create(cx, self.this(), media_element)
    }

    // https://webaudio.github.io/web-audio-api/#dom-audiocontext-createmediastreamsource
    pub(crate) fn create_media_stream_source(
        &self,
        cx: &BrandedCallContext<'_>,
        media_stream: Ref<MediaStream>,
    ) -> WebIdlResult<Ref<MediaStreamAudioSourceNode>> {
        MediaStreamAudioSourceNode::create(cx, self.this(), &MediaStreamAudioSourceOptions { media_stream })
    }

    // https://webaudio.github.io/web-audio-api/#dom-audiocontext-createmediastreamdestination
    pub(crate) fn create_media_stream_destination(
        &self,
        cx: &BrandedCallContext<'_>,
    ) -> WebIdlResult<Ref<MediaStreamAudioDestinationNode>> {
        MediaStreamAudioDestinationNode::create(cx, self.this(), &AudioNodeOptions::default())
    }
}

/// https://webaudio.github.io/web-audio-api/#AudioContext
/// One that has not run yet, as contexts are that wait for the user.
#[derive(Snapshot, Trace)]
struct SavedAudioContext {
    #[snapshot("closed")]
    is_closed: bool,
    #[snapshot("[[suspended by user]]")]
    suspended_by_user: bool,
    #[snapshot("[[pending promises]]")]
    pending_promises: Vec<StoredPromise>,
    #[snapshot("[[pending resume promises]]")]
    pending_resume_promises: Vec<StoredPromise>,
}

impl AudioContext {
    fn to_saved(&self, writer: &mut Writer<'_>) -> SavedAudioContext {
        let Self {
            context,
            base_latency: made_again!("a constant"),
            output_latency: made_again!("a constant"),
            pending_resume_promises,
            suspended_by_user,
            renderer,
        } = self;
        if let Some(what) = context.what_a_snapshot_lacks() {
            writer.refuse(what);
        } else if renderer.borrow().is_some() {
            writer.refuse("an AudioContext that has run");
        }
        SavedAudioContext {
            is_closed: context.control_state() == AudioContextState::Closed,
            suspended_by_user: suspended_by_user.get(),
            pending_promises: context.pending_promises.borrow().clone(),
            pending_resume_promises: pending_resume_promises.borrow().clone(),
        }
    }

    /// Whether script or the user would miss a context that nothing refers to.
    pub(crate) fn what_would_be_lost(&self) -> Option<&'static str> {
        let has_promises = !self.context.pending_promises.borrow().is_empty();
        let lacks = self.context.what_a_snapshot_lacks();
        lacks.or_else(|| has_promises.then_some("an AudioContext that a promise waits for"))
    }

    fn new_for_snapshot(loader: &mut Loader<'_>, sample_rate: f32) -> Result<Ref<Self>, Refusal> {
        let window = window_from_global_object(loader.realm().global_object()).expect("the page has a window");
        let context = allocate(loader.vm(), |defer_gc| Self {
            context: BaseAudioContext::new(defer_gc, window, sample_rate),
            base_latency: 0.,
            output_latency: 0.,
            pending_resume_promises: GcRefCell::new(Vec::new()),
            suspended_by_user: Cell::new(false),
            renderer: RefCell::new(None),
        });
        let any = AnyBaseAudioContext::AudioContext(context);
        context
            .context
            .listener
            .set(Some(AudioListener::create(loader.vm(), any)));
        let destination = with_call_context(loader.vm(), loader.realm(), |cx| {
            AudioDestinationNode::create(cx, any, 2)
        });
        let destination = destination.map_err(|_| Refusal::new("an AudioContext cannot be made"))?;
        context.context.destination.set(Some(destination));
        Ok(context)
    }
}

/// The kinds of the context, and of what comes with one: its destination, its listener and the parameters of that.
fn write_head_and_target(
    writer: &mut Writer<'_>,
    write: impl FnOnce(&mut Writer<'_>),
    event_target: Option<&CppEventTarget>,
) {
    writer.write_head(write);
    if let Some(event_target) = event_target {
        writer.enter_field("event target");
        EventTargetState::of_target(writer, event_target.cell()).write(writer);
    }
}

fn restore_event_target(
    loader: &mut Loader<'_>,
    wire: &Wire,
    event_target: impl FnOnce() -> CppEventTarget + 'static,
) -> Result<(), Refusal> {
    if let Some(state) = Option::<EventTargetState>::read(loader, wire)? {
        after_insertion(loader, Stage::Listeners, move |loader| {
            state.restore_to(loader, event_target().cell());
            Ok(())
        });
    }
    Ok(())
}

fn context_of_head(loader: &mut Loader<'_>) -> Result<Ref<AudioContext>, Refusal> {
    loader.read_gc::<EmbedderCell<Wrapped<AudioContext>>>()
}

fn is_of_audio_context(context: AnyBaseAudioContext) -> Option<Ref<AudioContext>> {
    match context {
        AnyBaseAudioContext::AudioContext(context) => Some(context),
        _ => None,
    }
}

pub(crate) struct AudioContextKind;

impl KindByHand for AudioContextKind {
    const NAME: &'static str = "AudioContext";
    const FIELD_COUNT: usize = 2;

    /// The sample rate.
    fn head() -> Wire {
        Wire::Double
    }

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("event target", Wire::optional(EventTargetState::wire())));
        fields.push(Field::new("state", SavedAudioContext::wire()));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        // SAFETY: The kind is that of contexts.
        let context: Ref<AudioContext> = unsafe { cell.cast_unchecked() };
        let sample_rate = f64::from(context.context.sample_rate_value());
        let event_target = context.context.event_target().clone();
        write_head_and_target(writer, |writer| writer.write_double(sample_rate), Some(&event_target));
        writer.enter_field("state");
        context.to_saved(writer).write(writer);
        let (destination, listener) = (context.context.destination_value(), context.context.listener_value());
        if !destination.is_as_new_destination() {
            writer.refuse(CHANGED_DESTINATION);
        }
        if !listener.params().iter().all(|param| param.is_as_new_one_of_listener()) {
            writer.refuse(MOVED_LISTENER);
        }
        interfaces::refer_to_wrapper(&**context, writer);
        interfaces::refer_to_wrapper(&**destination, writer);
        interfaces::refer_to_wrapper(&**listener, writer);
        for param in listener.params() {
            interfaces::refer_to_wrapper(&**param, writer);
        }
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        #[expect(clippy::cast_possible_truncation, reason = "the number was of the type")]
        let sample_rate = loader.read_double()? as f32;
        if BaseAudioContext::verify_sample_rate(sample_rate).is_err() {
            return Err(Refusal::damaged("the sample rate of an AudioContext is none"));
        }
        AudioContext::new_for_snapshot(loader, sample_rate).map(Gc::upcast)
    }

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        // SAFETY: The kind is that of contexts.
        let context: Ref<AudioContext> = unsafe { cell.cast_unchecked() };
        if index == 0 {
            return restore_event_target(loader, wire, move || context.context.event_target().clone());
        }
        let saved = SavedAudioContext::read(loader, wire)?;
        if saved.is_closed {
            context.context.set_state(AudioContextState::Closed);
            context.context.set_control_state(AudioContextState::Closed);
            context.context.set_rendering_state(AudioContextState::Closed);
        }
        context.suspended_by_user.set(saved.suspended_by_user);
        *context.context.pending_promises.borrow_mut(loader.vm()) = saved.pending_promises;
        *context.pending_resume_promises.borrow_mut(loader.vm()) = saved.pending_resume_promises;
        Ok(())
    }
}

pub(crate) struct AudioDestinationNodeKind;

impl KindByHand for AudioDestinationNodeKind {
    const NAME: &'static str = "AudioDestinationNode";
    const FIELD_COUNT: usize = 1;

    /// The context.
    fn head() -> Wire {
        Wire::Reference
    }

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("event target", Wire::optional(EventTargetState::wire())));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        // SAFETY: The kind is that of destinations.
        let node: Ref<AudioDestinationNode> = unsafe { cell.cast_unchecked() };
        let Some(context) = is_of_audio_context(node.context_value()) else {
            writer.refuse("the destination of an OfflineAudioContext");
            return;
        };
        if !node.is_as_new_destination() {
            writer.refuse(CHANGED_DESTINATION);
        }
        let event_target = node.event_target().clone();
        write_head_and_target(
            writer,
            |writer| writer.write_cell(context.upcast()),
            Some(&event_target),
        );
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        Ok(context_of_head(loader)?.context.destination_value().upcast())
    }

    fn read_field(cell: Gc<CellHeader>, _: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        // SAFETY: The kind is that of destinations.
        let node: Ref<AudioDestinationNode> = unsafe { cell.cast_unchecked() };
        restore_event_target(loader, wire, move || node.event_target().clone())
    }
}

pub(crate) struct AudioListenerKind;

impl KindByHand for AudioListenerKind {
    const NAME: &'static str = "AudioListener";
    const FIELD_COUNT: usize = 0;

    /// The context.
    fn head() -> Wire {
        Wire::Reference
    }

    fn fields(_: &mut Vec<Field>) {}

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        // SAFETY: The kind is that of listeners.
        let listener: Ref<AudioListener> = unsafe { cell.cast_unchecked() };
        let Some(context) = is_of_audio_context(listener.forward_x.context_value()) else {
            writer.refuse("the listener of an OfflineAudioContext");
            return;
        };
        if !listener.params().iter().all(|param| param.is_as_new_one_of_listener()) {
            writer.refuse(MOVED_LISTENER);
        }
        write_head_and_target(writer, |writer| writer.write_cell(context.upcast()), None);
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        Ok(context_of_head(loader)?.context.listener_value().upcast())
    }

    fn read_field(_: Gc<CellHeader>, _: usize, _: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        Ok(())
    }
}

pub(crate) struct AudioParamKind;

impl KindByHand for AudioParamKind {
    const NAME: &'static str = "AudioParam";
    const FIELD_COUNT: usize = 0;

    fn head() -> Wire {
        Wire::Record(vec![
            Field::new("context", Wire::Reference),
            Field::new("attribute of the listener", Wire::Text),
        ])
    }

    fn fields(_: &mut Vec<Field>) {}

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        // SAFETY: The kind is that of parameters.
        let param: Ref<AudioParam> = unsafe { cell.cast_unchecked() };
        let context = is_of_audio_context(param.context_value());
        let position = context.and_then(|context| {
            let listener = context.context.listener_value();
            listener.params().iter().position(|other| *other == param)
        });
        let (Some(context), Some(position)) = (context, position) else {
            writer.refuse("an AudioParam of a node");
            return;
        };
        if !param.is_as_new_one_of_listener() {
            writer.refuse(MOVED_LISTENER);
        }
        write_head_and_target(
            writer,
            |writer| {
                writer.write_cell(context.upcast());
                writer.write_text(ak::Utf16String::from_utf8(PARAMS_OF_LISTENER[position]).as_units());
            },
            None,
        );
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let context = context_of_head(loader)?;
        let name = to_utf8(&loader.read_text()?);
        let position = PARAMS_OF_LISTENER.iter().position(|other| *other == name);
        let position = position.ok_or_else(|| Refusal::unknown_choice("parameter of an AudioListener", &name))?;
        Ok(context.context.listener_value().params()[position].upcast())
    }

    fn read_field(_: Gc<CellHeader>, _: usize, _: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        Ok(())
    }
}

const CHANGED_DESTINATION: &str = "an AudioDestinationNode with channels that script chose";
const MOVED_LISTENER: &str = "an AudioListener that script has moved";

/// The attributes of an AudioListener in the order of AudioListener::params().
const PARAMS_OF_LISTENER: [&str; 9] = [
    "forwardX",
    "forwardY",
    "forwardZ",
    "positionX",
    "positionY",
    "positionZ",
    "upX",
    "upY",
    "upZ",
];
