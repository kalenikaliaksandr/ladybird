/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#![allow(clippy::needless_range_loop)]
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::audio_bus::AudioBus;
use super::render_graph::RenderGraph;
use super::render_node::*;
use super::render_nodes::{NodeProcessor, node_handle};
use crate::control_thread::{ControlThread, ControlThreadCell};
use libaudio_rust::spsc_audio_frame_ring::SpscAudioFrameRing;

type OnFrames = Rc<dyn Fn(&SpscAudioFrameRing)>;

// The render thread only touches the ring and pending flag; the control thread owns the callback that takes the frames
// out of the ring, so what it captures never crosses threads.
pub struct MediaStreamDestinationPipe {
    ring: SpscAudioFrameRing,

    // Set by the rendering thread when it schedules a drain on the control thread and cleared
    // by the control thread when the drain runs, coalescing the notifications down to one
    // wakeup per rendered burst.
    drain_pending: AtomicBool,
    control_thread: ControlThread,
    on_frames: ControlThreadCell<Option<OnFrames>>,
}

impl MediaStreamDestinationPipe {
    pub fn new(minimum_frame_capacity: usize, channel_count: u32) -> Arc<Self> {
        Arc::new(Self {
            ring: SpscAudioFrameRing::new(minimum_frame_capacity, channel_count),
            drain_pending: AtomicBool::new(false),
            control_thread: ControlThread::current(),
            on_frames: ControlThreadCell::new(None),
        })
    }

    pub fn set_on_frames(&self, on_frames: Option<OnFrames>) {
        self.on_frames.replace(on_frames);
    }

    // Coalesced render→control notification, following the renderer's ended-sources pattern:
    // at most one queued drain per rendered burst, so the control thread wakes up ~10 times
    // per second rather than once per quantum.
    fn schedule_drain(self: &Arc<Self>) {
        if self.drain_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let pipe = Arc::clone(self);
        self.control_thread.post(move || {
            pipe.drain_pending.store(false, Ordering::Release);
            if let Some(on_frames) = pipe.on_frames.get() {
                on_frames(&pipe.ring);
            }
        });
    }
}

// https://webaudio.github.io/web-audio-api/#MediaStreamAudioDestinationNode
struct MediaStreamDestinationRenderNode {
    pipe: Arc<MediaStreamDestinationPipe>,
    mix_bus: AudioBus,
    interleaved_scratch: Vec<f32>,
}

impl NodeProcessor for MediaStreamDestinationRenderNode {
    unsafe fn process(&mut self, data: &RenderNodeData, graph: &RenderGraph, context: &RenderContext) {
        unsafe {
            let input = &*data.pull_input(graph, context, 0);

            // Mix the input to the track's channel count and interleave it into the shared ring. If
            // the control thread has stalled and the ring is full, the newest frames are dropped; the
            // consumer resynchronizes when it drains.
            self.mix_bus.zero();
            self.mix_bus.sum_from(
                input,
                data.channel_interpretation.get() == ChannelInterpretation::Speakers,
            );
            let channel_count = self.mix_bus.channel_count();
            for frame in 0..context.quantum_size {
                for channel_index in 0..channel_count {
                    self.interleaved_scratch[frame * channel_count + channel_index] =
                        self.mix_bus.channel(channel_index)[frame];
                }
            }
            self.pipe.ring.try_push(&self.interleaved_scratch);
            self.pipe.schedule_drain();
        }
    }
}

pub fn create_media_stream_destination_render_node(
    node_id: u64,
    quantum_size: usize,
    pipe: Arc<MediaStreamDestinationPipe>,
) -> Box<NodeHandle> {
    let channel_count = pipe.ring.channel_count() as usize;
    let data = RenderNodeData::new(node_id, 1, 0, quantum_size, channel_count);

    // NB: The control thread queues SetChannelConfig before AddNode and messages addressed to
    //     unknown nodes are dropped, so the constructor must establish the node's channel
    //     configuration itself.
    // https://webaudio.github.io/web-audio-api/#MediaStreamAudioDestinationNode
    data.channel_count.set(channel_count);
    data.channel_count_mode.set(ChannelCountMode::Explicit);
    data.channel_interpretation.set(ChannelInterpretation::Speakers);
    node_handle(
        data,
        MediaStreamDestinationRenderNode {
            pipe,
            mix_bus: AudioBus::new(channel_count, quantum_size),
            interleaved_scratch: vec![0.; quantum_size * channel_count],
        },
    )
}
