/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[cfg(target_arch = "aarch64")]
pub(crate) const SYSTEM_CACHE_ALIGNMENT_SIZE: usize = 256;
#[cfg(not(target_arch = "aarch64"))]
pub(crate) const SYSTEM_CACHE_ALIGNMENT_SIZE: usize = 64;

#[repr(C)]
#[cfg_attr(target_arch = "aarch64", repr(align(256)))]
#[cfg_attr(not(target_arch = "aarch64"), repr(align(64)))]
pub(crate) struct CacheAligned<T>(pub(crate) T);

const _: () = assert!(align_of::<CacheAligned<u64>>() == SYSTEM_CACHE_ALIGNMENT_SIZE);

// Far above anything a device can play, yet small enough that mixing bounded samples from any realistic number of
// streams, with gains of at most 1, stays finite.
const MAXIMUM_SAMPLE_MAGNITUDE: f32 = 16.0;

// Invariants:
// - head and tail are monotonically increasing frame counters, with tail >= head.
// - tail is only written by the producer; head is only written by the consumer.
// - tail - head is the number of frames in the ring, at most its capacity.
#[repr(C)]
pub(crate) struct AudioFrameRingCounters {
    pub(crate) tail: CacheAligned<AtomicU64>,
    pub(crate) head: CacheAligned<AtomicU64>,
}

// The bits of a float32 sample. The other side of a shared ring can write to any sample at any time, and an analyser
// drops frames from the producer's side of its ring, so the samples are only accessed atomically.
pub(crate) type AtomicSample = AtomicU32;

// The lock-free single-producer/single-consumer discipline of a ring of interleaved float32 frames, over counters and
// samples that the owner of the ring lends. The number of samples is the channel count times a power of two.
#[derive(Clone, Copy)]
pub(crate) struct AudioFrameRingView<'a> {
    pub(crate) counters: &'a AudioFrameRingCounters,
    pub(crate) samples: &'a [AtomicSample],
    pub(crate) channel_count: usize,
}

impl AudioFrameRingView<'_> {
    fn frame_capacity(&self) -> u64 {
        self.samples.len().checked_div(self.channel_count).unwrap() as u64
    }

    // The other side of a shared ring can write anything into its counter, so the difference is bounded.
    fn frames_between(&self, head: u64, tail: u64) -> u64 {
        tail.wrapping_sub(head).min(self.frame_capacity())
    }

    // The samples of the frames from the counter on, which wrap around the end of the storage at most once.
    fn samples_from(&self, first_frame: u64, frame_count: u64) -> impl Iterator<Item = &AtomicSample> {
        let first_frame_index = first_frame & self.frame_capacity().wrapping_sub(1);
        let first_sample_index = (first_frame_index as usize).wrapping_mul(self.channel_count);
        let sample_count = (frame_count as usize).wrapping_mul(self.channel_count);
        let (wrapped_samples, first_samples) = self.samples.split_at(first_sample_index);
        first_samples.iter().chain(wrapped_samples).take(sample_count)
    }

    fn whole_frame_count(&self, interleaved_samples: &[f32]) -> u64 {
        assert!(interleaved_samples.len().is_multiple_of(self.channel_count));
        interleaved_samples.len().checked_div(self.channel_count).unwrap() as u64
    }

    // Consumer only. Returns the counter of the next frame, and how many frames follow from there up to a maximum.
    fn next_frames(&self, maximum_frame_count: u64) -> (u64, u64) {
        let head = self.counters.head.0.load(Ordering::Relaxed);
        let tail = self.counters.tail.0.load(Ordering::Acquire);
        (head, self.frames_between(head, tail).min(maximum_frame_count))
    }

    // Consumer only.
    fn finish_pop(&self, head: u64, frame_count: u64) -> usize {
        let new_head = head.wrapping_add(frame_count);
        self.counters.head.0.store(new_head, Ordering::Release);
        frame_count as usize
    }

    // Producer only. Writes as many whole frames as fit and returns the number of frames
    // actually written; the caller decides what to do with any frames that did not fit.
    pub(crate) fn try_push(&self, interleaved_samples: &[f32]) -> usize {
        let tail = self.counters.tail.0.load(Ordering::Relaxed);
        let frame_count = self
            .whole_frame_count(interleaved_samples)
            .min(self.frames_free() as u64);
        for (destination, sample) in self.samples_from(tail, frame_count).zip(interleaved_samples) {
            destination.store(sample.to_bits(), Ordering::Relaxed);
        }
        let new_tail = tail.wrapping_add(frame_count);
        self.counters.tail.0.store(new_tail, Ordering::Release);
        frame_count as usize
    }

    // Consumer only. Reads as many whole frames as there is room for and returns the number of frames actually read.
    pub(crate) fn try_pop(&self, interleaved_samples: &mut [f32]) -> usize {
        let (head, frame_count) = self.next_frames(self.whole_frame_count(interleaved_samples));
        for (sample, source) in interleaved_samples.iter_mut().zip(self.samples_from(head, frame_count)) {
            *sample = f32::from_bits(source.load(Ordering::Relaxed));
        }
        self.finish_pop(head, frame_count)
    }

    // Consumer only. Adds the next frames, scaled by gain, into the mix and returns how many frames it added.
    pub(crate) fn pop_mixing_into(&self, mix: &mut [f32], gain: f32) -> usize {
        let (head, frame_count) = self.next_frames(self.whole_frame_count(mix));
        for (mixed, source) in mix.iter_mut().zip(self.samples_from(head, frame_count)) {
            // The producer can write anything into the samples, so each is made finite and bounded.
            let sample = f32::from_bits(source.load(Ordering::Relaxed));
            let sample = if sample.is_finite() { sample } else { 0.0 };
            *mixed += sample.clamp(-MAXIMUM_SAMPLE_MAGNITUDE, MAXIMUM_SAMPLE_MAGNITUDE) * gain;
        }
        self.finish_pop(head, frame_count)
    }

    // Consumer only. Drops up to the given number of the next frames and returns how many it dropped.
    pub(crate) fn discard(&self, maximum_frame_count: usize) -> usize {
        let (head, frame_count) = self.next_frames(maximum_frame_count as u64);
        self.finish_pop(head, frame_count)
    }

    // Consumer only.
    pub(crate) fn discard_all(&self) {
        let tail = self.counters.tail.0.load(Ordering::Acquire);
        self.counters.head.0.store(tail, Ordering::Release);
    }

    // Conservative on the consumer thread: at least this many frames can be popped.
    pub(crate) fn frames_available(&self) -> usize {
        self.next_frames(u64::MAX).1 as usize
    }

    // Conservative on the producer thread: at least this many frames can be pushed.
    pub(crate) fn frames_free(&self) -> usize {
        let tail = self.counters.tail.0.load(Ordering::Relaxed);
        let head = self.counters.head.0.load(Ordering::Acquire);
        self.frame_capacity().wrapping_sub(self.frames_between(head, tail)) as usize
    }
}
