/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::audio_frame_ring::{AtomicSample, AudioFrameRingCounters, AudioFrameRingView, CacheAligned};
use std::sync::atomic::AtomicU64;

// A lock-free, allocation-free single-producer/single-consumer ring of interleaved float32 frames that owns its
// storage, for a producer and a consumer on different threads of this process.
pub struct SpscAudioFrameRing {
    counters: AudioFrameRingCounters,
    samples: Box<[AtomicSample]>,
    channel_count: u32,
}

impl SpscAudioFrameRing {
    // The frame capacity is rounded up to the next power of two.
    pub fn new(minimum_frame_capacity: usize, channel_count: u32) -> Self {
        assert!(minimum_frame_capacity > 0);
        assert!(channel_count > 0);
        let sample_count = minimum_frame_capacity
            .next_power_of_two()
            .checked_mul(channel_count as usize)
            .unwrap();
        Self {
            counters: AudioFrameRingCounters {
                tail: CacheAligned(AtomicU64::new(0)),
                head: CacheAligned(AtomicU64::new(0)),
            },
            samples: (0..sample_count).map(|_| AtomicSample::new(0)).collect(),
            channel_count,
        }
    }

    fn view(&self) -> AudioFrameRingView<'_> {
        AudioFrameRingView {
            counters: &self.counters,
            samples: &self.samples,
            channel_count: self.channel_count as usize,
        }
    }

    pub fn channel_count(&self) -> u32 {
        self.channel_count
    }

    // Producer only. Writes as many whole frames as fit and returns the number of frames actually written.
    pub fn try_push(&self, interleaved_samples: &[f32]) -> usize {
        self.view().try_push(interleaved_samples)
    }

    // Consumer only. Reads as many whole frames as there is room for and returns the number of frames actually read.
    pub fn try_pop(&self, interleaved_samples: &mut [f32]) -> usize {
        self.view().try_pop(interleaved_samples)
    }

    // Conservative on the consumer thread: at least this many frames can be popped.
    pub fn frames_available(&self) -> usize {
        self.view().frames_available()
    }

    // Conservative on the producer thread: at least this many frames can be pushed.
    pub fn frames_free(&self) -> usize {
        self.view().frames_free()
    }
}
