/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;

use ak::Utf16String;
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::spsc_audio_frame_ring::SpscAudioFrameRing;
use libjs_rust::api::{GcWeak, Trace, Vm};
use libweb_webaudio::rendering::media_stream_destination_render_node::{
    MediaStreamDestinationPipe, create_media_stream_destination_render_node,
};

use super::audio_context::AudioContext;
use super::audio_node::{
    AnyAudioNode, AudioNode, AudioNodeDefaultOptions, AudioNodeOptions, ChannelCountMode, ChannelInterpretation,
};
use super::base_audio_context::{AnyBaseAudioContext, BaseAudioContext};
use crate::bindings::WebIdlResult;
use crate::bindings::event_target::{CppEventTarget, GetTheParent};
use crate::bindings::interface::{Inherits, Ref, Wrappable, allocate, inherits};
use crate::bindings::world::BrandedCallContext;
use crate::media_capture::media_stream::MediaStream;
use crate::media_capture::media_stream_constraints::MediaTrackSettings;
use crate::media_capture::media_stream_track::{AnyMediaStreamTrack, MediaStreamTrack, MediaStreamTrackKind};

// https://webaudio.github.io/web-audio-api/#MediaStreamAudioDestinationNode
#[derive(Trace)]
#[repr(C)]
pub(crate) struct MediaStreamAudioDestinationNode {
    node: AudioNode,

    // https://webaudio.github.io/web-audio-api/#dom-mediastreamaudiodestinationnode-stream
    stream: Ref<MediaStream>,
    track: Ref<MediaStreamTrack>,
    #[gc(untraced)]
    pipe: RefCell<Option<Arc<MediaStreamDestinationPipe>>>,
}

inherits!(MediaStreamAudioDestinationNode, AudioNode, node);

impl Wrappable for MediaStreamAudioDestinationNode {
    fn cpp_parent(&self) -> Option<NonNull<c_void>> {
        self.node.cpp_parent()
    }

    const FINALIZES: bool = true;

    fn finalize(node: Ref<Self>) {
        // Drop the callback — and with it its weak reference to the track — on the control thread.
        // Any drain the render node still has queued becomes a no-op.
        if let Some(pipe) = &*node.pipe.borrow() {
            pipe.set_on_frames(None);
        }
        node.node.finalize_node();
    }
}

impl GetTheParent for MediaStreamAudioDestinationNode {
    fn get_the_parent(&self) -> Option<CppEventTarget> {
        None
    }
}

// The renderer produces audio in bursts of up to ~100 ms (its device buffer target), and
// the control thread drains on a deferred-invoke cadence after each burst; 8192 frames
// (~170 ms at 48 kHz) absorb a full burst plus scheduling jitter.
const RING_CAPACITY_IN_FRAMES: usize = 8192;

// The render thread doesn't say when it rendered what is in the ring, and renders ahead in bursts. So the audio
// is timed on from when it was first drained, by how much of it there has been, and timed anew when it gets
// further ahead of now than a burst would take it. Rendering ahead never puts the audio behind, so audio that
// falls behind after a pause in rendering is timed anew soon, before live playback would drop it as late.
const MAXIMUM_LEAD: Duration = Duration::from_milliseconds(250);
const MAXIMUM_LAG: Duration = Duration::from_milliseconds(50);

struct RenderedAudio {
    sample_rate: u32,
    chunk: Vec<f32>,
    next_captured_at: Option<MonotonicTime>,
}

impl RenderedAudio {
    fn deliver_to(&mut self, track: &MediaStreamTrack, ring: &SpscAudioFrameRing) {
        let duration_of = |frame_count: usize| Duration::from_time_units(frame_count as i64, 1, self.sample_rate);
        let now = MonotonicTime::now();
        let rendered_by_now = now - duration_of(ring.frames_available());
        let mut captured_at = self
            .next_captured_at
            .filter(|captured_at| *captured_at <= now + MAXIMUM_LEAD && rendered_by_now - *captured_at <= MAXIMUM_LAG)
            .unwrap_or(rendered_by_now);

        // Forward the rendered audio to the track in render-quantum-sized chunks — the
        // granularity real-time consumers pace themselves against.
        loop {
            let frame_count = ring.try_pop(&mut self.chunk);
            if frame_count == 0 {
                break;
            }
            let samples = &self.chunk[..frame_count * ring.channel_count() as usize];
            track.deliver_audio_frames(samples, ring.channel_count() as u8, self.sample_rate, captured_at);
            captured_at += duration_of(frame_count);
        }
        self.next_captured_at = Some(captured_at);
    }
}

impl MediaStreamAudioDestinationNode {
    // https://webaudio.github.io/web-audio-api/#dom-mediastreamaudiodestinationnode-mediastreamaudiodestinationnode
    pub(crate) fn create(
        cx: &BrandedCallContext<'_>,
        context: Ref<AudioContext>,
        options: &AudioNodeOptions,
    ) -> WebIdlResult<Ref<Self>> {
        // https://webaudio.github.io/web-audio-api/#dom-mediastreamaudiodestinationnode-stream
        // A MediaStream containing a single MediaStreamTrack with the same number of channels as
        // the node itself, and whose kind attribute has the value "audio".
        // NB: The track is deviceless — it carries no deviceId, so registering audio sinks on it
        //     never opens a capture stream; it is fed exclusively by this node's render node.
        let track = MediaStreamTrack::create(
            cx.vm(),
            MediaStreamTrackKind::Audio,
            Utf16String::from_ascii(b"MediaStreamAudioDestinationNode"),
            false,
        );
        let stream = MediaStream::create(cx.vm());
        stream.add_track_steps(cx.vm(), AnyMediaStreamTrack::MediaStreamTrack(track));

        // 1. Initialize the AudioNode this, with context and options as arguments.
        let node = allocate(cx.vm(), |defer_gc| Self {
            node: AudioNode::new(defer_gc, AnyBaseAudioContext::AudioContext(context), 2),
            stream,
            track,
            pipe: RefCell::new(None),
        });
        node.node.set_this(AnyAudioNode::MediaStreamAudioDestinationNode(node));
        node.node.event_target().set_owner(node);

        // https://webaudio.github.io/web-audio-api/#MediaStreamAudioDestinationNode
        let default_options = AudioNodeDefaultOptions {
            channel_count: 2,
            channel_count_mode: ChannelCountMode::Explicit,
            channel_interpretation: ChannelInterpretation::Speakers,
        };
        node.node.initialize_audio_node_options(cx, options, &default_options)?;
        let sample_rate = context.parent().sample_rate_value() as u32;
        // Advertise the delivery format in the track's settings so downstream consumers (e.g. a
        // MediaStreamAudioSourceNode built on this track) can size their pipelines for it.
        // FIXME: Changing the node's channelCount after construction should change the track's
        //        channel count as well; the ring's layout is currently fixed at creation.
        track.set_settings(MediaTrackSettings {
            sample_rate: Some(sample_rate),
            channel_count: Some(node.node.channel_count_value()),
            ..Default::default()
        });
        let pipe = MediaStreamDestinationPipe::new(RING_CAPACITY_IN_FRAMES, node.node.channel_count_value());
        pipe.set_on_frames(Some(Self::deliver_to_track(
            cx.vm(),
            track,
            node.node.channel_count_value(),
            sample_rate,
        )));
        *node.pipe.borrow_mut() = Some(pipe.clone());
        node.node
            .queue_render_node_creation(create_media_stream_destination_render_node(
                node.node.node_id(),
                BaseAudioContext::RENDER_QUANTUM_SIZE as usize,
                pipe,
            ));
        Ok(node)
    }

    // The callback holds the track weakly, as the node keeps the track alive: a root would keep alive all that the
    // track's listeners reach, which can be the node, whose finalizer clears the callback.
    fn deliver_to_track(
        vm: &Vm,
        track: Ref<MediaStreamTrack>,
        channel_count: u32,
        sample_rate: u32,
    ) -> Rc<dyn Fn(&SpscAudioFrameRing)> {
        let track = GcWeak::new(vm.heap(), track);
        let rendered_audio = RefCell::new(RenderedAudio {
            sample_rate,
            chunk: vec![0.; BaseAudioContext::RENDER_QUANTUM_SIZE as usize * channel_count as usize],
            next_captured_at: None,
        });
        Rc::new(move |ring| {
            if let Some(track) = track.get() {
                rendered_audio.borrow_mut().deliver_to(&track, ring);
            }
        })
    }

    pub(crate) fn construct(
        cx: &BrandedCallContext<'_>,
        context: Ref<AudioContext>,
        options: AudioNodeOptions,
    ) -> WebIdlResult<Ref<Self>> {
        Self::create(cx, context, &options)
    }

    // https://webaudio.github.io/web-audio-api/#dom-mediastreamaudiodestinationnode-stream
    pub(crate) fn stream(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Ref<MediaStream>> {
        Ok(self.stream)
    }
}
