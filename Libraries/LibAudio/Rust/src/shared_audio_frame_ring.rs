/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::audio_frame_ring::{
    AtomicSample, AudioFrameRingCounters, AudioFrameRingView, CacheAligned, SYSTEM_CACHE_ALIGNMENT_SIZE,
};
use ak::error::{Error, ErrorOr};
use ak::seq_lock::SeqLock;
use ak::tearable_atomic::Tearable;
use ak::time::{Duration, MonotonicTime};
use libcore_rust::anonymous_buffer::{AnonymousBuffer, WritableSharedMemoryMapping, duplicate_anonymous_buffer};
use libipc_rust::wire::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

// Capture times this close to where contiguous frames would put them are taken to follow on, which keeps timing
// jitter from splitting up audio that has none of its frames missing.
const CAPTURE_TIME_TOLERANCE: Duration = Duration::from_milliseconds(5);

// Where the consumer stood at its last device callback, and when the device will have played that far.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct ConsumptionAnchor {
    frames_consumed: u64,
    played_at_ns: i64,
    playing: u8,
    padding: [u8; 7],
}

// SAFETY: The fields leave no padding, and every bit pattern is valid for each.
unsafe impl Tearable for ConsumptionAnchor {}

// The capture time of a frame that the frames after it follow on from, until the next anchor.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct CaptureTimeAnchor {
    frame_index: u64,
    captured_at_ns: i64,
}

impl CaptureTimeAnchor {
    fn capture_time_of(&self, frame_index: u64, sample_rate: u32) -> MonotonicTime {
        let captured_at = MonotonicTime::from_nanoseconds(self.captured_at_ns);
        let distance_to =
            |later: u64, earlier: u64| Duration::from_time_units(later.wrapping_sub(earlier) as i64, 1, sample_rate);
        if frame_index >= self.frame_index {
            captured_at + distance_to(frame_index, self.frame_index)
        } else {
            captured_at - distance_to(self.frame_index, frame_index)
        }
    }
}

// The anchors of the frames still in the ring, oldest first. Each times the frames up to the next one.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct CaptureTimeAnchors {
    anchors: [CaptureTimeAnchor; CaptureTimeAnchors::CAPACITY],
    count: u8,
    padding: [u8; 7],
}

// SAFETY: The fields leave no padding, and every bit pattern is valid for each.
unsafe impl Tearable for CaptureTimeAnchors {}

impl CaptureTimeAnchors {
    const CAPACITY: usize = 8;

    // The other side of the ring can write to the shared header, so there is nothing if the count is impossible.
    fn as_slice(&self) -> Option<&[CaptureTimeAnchor]> {
        self.anchors.get(..usize::from(self.count))
    }

    fn from_slice(anchors: &[CaptureTimeAnchor]) -> Self {
        let mut result = Self {
            count: anchors.len() as u8,
            ..Self::default()
        };
        result.anchors[..anchors.len()].copy_from_slice(anchors);
        result
    }
}

// Whichever of the anchors, oldest first, is the last at or before the frame; the oldest if none is.
fn index_of_anchor_for(anchors: &[CaptureTimeAnchor], frame_index: u64) -> usize {
    anchors
        .iter()
        .skip(1)
        .take_while(|anchor| anchor.frame_index <= frame_index)
        .count()
}

#[repr(C)]
struct Header {
    channel_count: AtomicU32,
    frame_capacity: AtomicU64,
    counters: AudioFrameRingCounters,
    sample_rate: AtomicU32,
    consumption: CacheAligned<SeqLock<ConsumptionAnchor>>,
    capture_time: CacheAligned<SeqLock<CaptureTimeAnchors>>,
}

const SAMPLES_OFFSET: usize = size_of::<Header>().next_multiple_of(SYSTEM_CACHE_ALIGNMENT_SIZE);

const _: () = assert!(size_of::<ConsumptionAnchor>() == 24);
const _: () = assert!(align_of::<ConsumptionAnchor>() == 8);
const _: () = assert!(offset_of!(ConsumptionAnchor, frames_consumed) == 0);
const _: () = assert!(offset_of!(ConsumptionAnchor, played_at_ns) == 8);
const _: () = assert!(offset_of!(ConsumptionAnchor, playing) == 16);
const _: () = assert!(size_of::<CaptureTimeAnchor>() == 16);
const _: () = assert!(offset_of!(CaptureTimeAnchor, frame_index) == 0);
const _: () = assert!(offset_of!(CaptureTimeAnchor, captured_at_ns) == 8);
const _: () = assert!(size_of::<CaptureTimeAnchors>() == 136);
const _: () = assert!(align_of::<CaptureTimeAnchors>() == 8);
const _: () = assert!(offset_of!(CaptureTimeAnchors, anchors) == 0);
const _: () = assert!(offset_of!(CaptureTimeAnchors, count) == 128);
const _: () = assert!(size_of::<SeqLock<ConsumptionAnchor>>() == 32);
const _: () = assert!(size_of::<SeqLock<CaptureTimeAnchors>>() == 144);
const _: () = assert!(offset_of!(Header, channel_count) == 0);
const _: () = assert!(offset_of!(Header, frame_capacity) == 8);
const _: () = assert!(offset_of!(Header, counters.tail) == SYSTEM_CACHE_ALIGNMENT_SIZE);
const _: () = assert!(offset_of!(Header, counters.head) == 2 * SYSTEM_CACHE_ALIGNMENT_SIZE);
const _: () = assert!(offset_of!(Header, sample_rate) == 3 * SYSTEM_CACHE_ALIGNMENT_SIZE);
const _: () = assert!(offset_of!(Header, consumption) == 4 * SYSTEM_CACHE_ALIGNMENT_SIZE);
const _: () = assert!(offset_of!(Header, capture_time) == 5 * SYSTEM_CACHE_ALIGNMENT_SIZE);
const _: () = assert!(
    SAMPLES_OFFSET
        == 5 * SYSTEM_CACHE_ALIGNMENT_SIZE
            + size_of::<SeqLock<CaptureTimeAnchors>>().next_multiple_of(SYSTEM_CACHE_ALIGNMENT_SIZE)
);

// A single-producer, single-consumer ring of interleaved float frames in shared memory, with the consumption anchor.
#[derive(Debug)]
pub struct SharedAudioFrameRing {
    buffer: AnonymousBuffer,
    sample_rate: u32,
    channel_count: u32,
    frame_capacity: usize,
}

impl SharedAudioFrameRing {
    // From a buffer received over IPC. Fails unless the header agrees with the buffer's size.
    pub fn create(buffer: AnonymousBuffer) -> ErrorOr<SharedAudioFrameRing> {
        if buffer.shared_memory.is_none() || buffer.size() < SAMPLES_OFFSET as u64 {
            return Err(Error::from_string_literal(
                "Audio frame ring buffer is too small for its header",
            ));
        }
        let mapping = buffer.map_read_only().map_err(|error| match error.raw_os_error() {
            Some(code) => Error::from_errno(code),
            None => Error::from_string_literal("Anonymous buffer is smaller than its claimed size"),
        })?;

        let read_header_field = |offset: usize, field: &mut [u8]| {
            mapping
                .copy_to(offset, field)
                .expect("the header is within the mapping");
        };
        // Each dimension is read once: the other side of the ring can rewrite the header at any time.
        let mut sample_rate = [0; size_of::<u32>()];
        read_header_field(offset_of!(Header, sample_rate), &mut sample_rate);
        let sample_rate = u32::from_ne_bytes(sample_rate);
        let mut channel_count = [0; size_of::<u32>()];
        read_header_field(offset_of!(Header, channel_count), &mut channel_count);
        let channel_count = u32::from_ne_bytes(channel_count);
        let mut frame_capacity = [0; size_of::<u64>()];
        read_header_field(offset_of!(Header, frame_capacity), &mut frame_capacity);
        let frame_capacity = u64::from_ne_bytes(frame_capacity);
        if sample_rate == 0 || channel_count == 0 {
            return Err(Error::from_string_literal(
                "Audio frame ring has an invalid sample specification",
            ));
        }
        if frame_capacity == 0 || !frame_capacity.is_power_of_two() {
            return Err(Error::from_string_literal(
                "Audio frame ring has an invalid frame capacity",
            ));
        }
        // Divided rather than multiplied, so that no claimed capacity can wrap the size it needs.
        let maximum_frame_capacity = buffer
            .size()
            .wrapping_sub(SAMPLES_OFFSET as u64)
            .checked_div(u64::from(channel_count).wrapping_mul(size_of::<f32>() as u64))
            .expect("the channel count is not zero");
        if frame_capacity > maximum_frame_capacity {
            return Err(Error::from_string_literal(
                "Audio frame ring buffer is too small for its frame capacity",
            ));
        }
        drop(mapping);
        Ok(SharedAudioFrameRing {
            buffer,
            sample_rate,
            channel_count,
            frame_capacity: frame_capacity as usize,
        })
    }

    pub fn buffer(&self) -> &AnonymousBuffer {
        &self.buffer
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channel_count(&self) -> u32 {
        self.channel_count
    }

    pub fn frame_capacity(&self) -> usize {
        self.frame_capacity
    }
}

impl Encode for SharedAudioFrameRing {
    fn encode(&self, encoder: &mut Encoder) -> Result<(), EncodeError> {
        encoder.encode(self.buffer())
    }

    fn encode_owned(self, encoder: &mut Encoder) -> Result<(), EncodeError> {
        encoder.encode_owned(self.buffer)
    }
}

impl Decode for SharedAudioFrameRing {
    const MIN_ENCODED_SIZE: usize = AnonymousBuffer::MIN_ENCODED_SIZE;

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        let buffer = decoder.decode::<AnonymousBuffer>()?;
        SharedAudioFrameRing::create(buffer).map_err(|error| {
            if error.is_errno() {
                return DecodeError::Attachment(error.to_string());
            }
            DecodeError::InvalidValue(error.string_literal())
        })
    }
}

fn round_up_to_a_power_of_two(value: u64) -> ErrorOr<u64> {
    value
        .checked_next_power_of_two()
        .ok_or(Error::from_string_literal("Audio frame ring is too large"))
}

fn buffer_size_for(frame_capacity: u64, channel_count: u32) -> ErrorOr<usize> {
    let too_large = Error::from_string_literal("Audio frame ring is too large");
    let sample_byte_count = usize::try_from(frame_capacity)
        .map_err(|_| too_large)?
        .checked_mul(channel_count as usize)
        .and_then(|sample_count| sample_count.checked_mul(size_of::<f32>()))
        .ok_or(too_large)?;
    SAMPLES_OFFSET.checked_add(sample_byte_count).ok_or(too_large)
}

fn frames_in_nanoseconds(nanoseconds: i64, sample_rate: u32) -> u64 {
    let whole_seconds = nanoseconds.checked_div(1_000_000_000).unwrap();
    let remainder_ns = nanoseconds.checked_rem(1_000_000_000).unwrap();
    whole_seconds.saturating_mul(i64::from(sample_rate)).saturating_add(
        remainder_ns
            .saturating_mul(i64::from(sample_rate))
            .checked_div(1_000_000_000)
            .unwrap(),
    ) as u64
}

// A ring in this process's memory. One side of it is this one, and the other may be in another process.
struct MappedRing {
    ring: SharedAudioFrameRing,
    mapping: WritableSharedMemoryMapping,
}

// SAFETY: The mapping stays until this is dropped, and is only accessed as atomics.
unsafe impl Sync for MappedRing {}

impl MappedRing {
    fn header(&self) -> &Header {
        // SAFETY: The page-aligned mapping holds the whole header for as long as this lives, all of it atomics.
        unsafe { &*self.mapping.as_ptr().cast::<Header>() }
    }

    fn view(&self) -> AudioFrameRingView<'_> {
        let channel_count = self.ring.channel_count as usize;
        let sample_count = self.ring.frame_capacity.wrapping_mul(channel_count);
        // SAFETY: The samples follow the header in the mapping, which holds as many as the ring's dimensions say, and
        // are only accessed as atomics.
        let samples = unsafe {
            ak::slice_from_raw_parts(
                self.mapping.as_ptr().add(SAMPLES_OFFSET).cast::<AtomicSample>(),
                sample_count,
            )
        };
        AudioFrameRingView {
            counters: &self.header().counters,
            samples,
            channel_count,
        }
    }

    fn publish_consumption(&self, played_at_ns: i64, playing: bool) {
        let header = self.header();
        header.consumption.0.store(ConsumptionAnchor {
            frames_consumed: header.counters.head.0.load(Ordering::Relaxed),
            played_at_ns,
            playing: u8::from(playing),
            padding: [0; 7],
        });
    }
}

// The producer's side of a ring.
pub struct SharedAudioFrameRingWriter {
    mapped: MappedRing,
    last_estimated_frames_played: AtomicU64,
}

impl SharedAudioFrameRingWriter {
    // The frame capacity is rounded up to the next power of two.
    pub fn create(sample_rate: u32, channel_count: u32, minimum_frame_capacity: usize) -> ErrorOr<Self> {
        assert!(sample_rate > 0);
        assert!(channel_count > 0);
        assert!(minimum_frame_capacity > 0);

        let frame_capacity = round_up_to_a_power_of_two(minimum_frame_capacity as u64)?;
        let buffer = AnonymousBuffer::create(buffer_size_for(frame_capacity, channel_count)?)?;
        let mapping = buffer.map_read_write()?;
        let writer = Self {
            mapped: MappedRing {
                ring: SharedAudioFrameRing {
                    buffer,
                    sample_rate,
                    channel_count,
                    frame_capacity: frame_capacity as usize,
                },
                mapping,
            },
            last_estimated_frames_played: AtomicU64::new(0),
        };
        let header = writer.mapped.header();
        header.channel_count.store(channel_count, Ordering::Relaxed);
        header.frame_capacity.store(frame_capacity, Ordering::Relaxed);
        header.sample_rate.store(sample_rate, Ordering::Relaxed);
        Ok(writer)
    }

    pub fn duplicate_ring(&self) -> ErrorOr<SharedAudioFrameRing> {
        let ring = &self.mapped.ring;
        Ok(SharedAudioFrameRing {
            buffer: duplicate_anonymous_buffer(&ring.buffer)?,
            sample_rate: ring.sample_rate,
            channel_count: ring.channel_count,
            frame_capacity: ring.frame_capacity,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.mapped.ring.sample_rate()
    }

    pub fn channel_count(&self) -> u32 {
        self.mapped.ring.channel_count()
    }

    pub fn frame_capacity(&self) -> usize {
        self.mapped.ring.frame_capacity()
    }

    // Writes as many whole frames as fit and returns the number of frames actually written; the caller decides what to
    // do with any frames that did not fit.
    pub fn try_push(&self, interleaved_samples: &[f32]) -> usize {
        self.mapped.view().try_push(interleaved_samples)
    }

    // Like try_push(), for frames whose first was captured at the given time.
    pub fn try_push_captured(&self, interleaved_samples: &[f32], captured_at: MonotonicTime) -> usize {
        // Frames that didn't fit leave the ones after them out of step with the frames before, which needs a new anchor.
        let frame_index = self.frames_written();
        let header = self.mapped.header();
        let previous_anchors = header.capture_time.0.read().unwrap_or_default();
        let anchors = previous_anchors.as_slice().unwrap_or_default();
        let follows_on = frame_index > 0
            && anchors.last().is_some_and(|anchor| {
                let expected = anchor.capture_time_of(frame_index, self.sample_rate());
                captured_at.max(expected) - captured_at.min(expected) <= CAPTURE_TIME_TOLERANCE
            });
        // A full ring takes none of the frames, which need no anchor then.
        if !follows_on && self.frames_free() > 0 {
            // An anchor is needed until the frames up to the next one have been read. Past the capacity, the oldest
            // anchor's frames are timed by the anchor before them instead.
            let head = header.counters.head.0.load(Ordering::Acquire);
            let needed_anchors = &anchors[index_of_anchor_for(anchors, head)..];
            let kept_anchor_count = needed_anchors.len().min(CaptureTimeAnchors::CAPACITY.wrapping_sub(1));
            let mut new_anchors =
                CaptureTimeAnchors::from_slice(&needed_anchors[needed_anchors.len().wrapping_sub(kept_anchor_count)..]);
            new_anchors.anchors[kept_anchor_count] = CaptureTimeAnchor {
                frame_index,
                captured_at_ns: captured_at.nanoseconds(),
            };
            new_anchors.count = new_anchors.count.wrapping_add(1);
            header.capture_time.0.store(new_anchors);
        }
        self.try_push(interleaved_samples)
    }

    // At least this many frames can be pushed.
    pub fn frames_free(&self) -> usize {
        self.mapped.view().frames_free()
    }

    pub fn frames_written(&self) -> u64 {
        self.mapped.header().counters.tail.0.load(Ordering::Relaxed)
    }

    // Monotonic and never past what was written; extrapolates from the anchor while the consumer was playing. Any
    // thread.
    pub fn estimate_frames_played(&self, monotonic_ns: i64) -> u64 {
        let previous_estimate = self.last_estimated_frames_played.load(Ordering::Relaxed);
        let Some(anchor) = self.mapped.header().consumption.0.read() else {
            return previous_estimate;
        };

        let mut estimate = anchor.frames_consumed;
        if monotonic_ns < anchor.played_at_ns {
            // The device still holds the tail of what it consumed.
            let pending_frames =
                frames_in_nanoseconds(anchor.played_at_ns.saturating_sub(monotonic_ns), self.sample_rate());
            estimate = estimate.saturating_sub(pending_frames);
        } else if anchor.playing != 0 {
            estimate = estimate.wrapping_add(frames_in_nanoseconds(
                monotonic_ns.saturating_sub(anchor.played_at_ns),
                self.sample_rate(),
            ));
        }
        estimate = estimate.min(self.frames_written());

        // Only ever raise the published estimate, whichever thread gets there first.
        self.last_estimated_frames_played
            .fetch_max(estimate, Ordering::Relaxed)
            .max(estimate)
    }

    // Stops the clock of a ring whose consumer is gone: nothing more of it is played than was by the given time.
    pub fn stop_consumption(&self, stopped_at_ns: i64) {
        self.mapped.publish_consumption(stopped_at_ns, false);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapturedFrames {
    pub frame_count: usize,
    pub captured_at: MonotonicTime,
}

// The consumer's side of a ring.
pub struct SharedAudioFrameRingReader {
    mapped: MappedRing,
}

impl SharedAudioFrameRingReader {
    pub fn map(ring: SharedAudioFrameRing) -> ErrorOr<Self> {
        let mapping = ring.buffer.map_read_write()?;
        Ok(Self {
            mapped: MappedRing { ring, mapping },
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.mapped.ring.sample_rate()
    }

    pub fn channel_count(&self) -> u32 {
        self.mapped.ring.channel_count()
    }

    // Reads as many whole frames as there is room for and returns the number of frames actually read.
    pub fn try_pop(&self, interleaved_samples: &mut [f32]) -> usize {
        self.mapped.view().try_pop(interleaved_samples)
    }

    // Like try_pop(), for frames pushed with try_push_captured(). Stops where the frames stop following on from the
    // first, so that the time of the first is the time of all of them.
    pub fn try_pop_captured(&self, interleaved_samples: &mut [f32]) -> CapturedFrames {
        let nothing = CapturedFrames {
            frame_count: 0,
            captured_at: MonotonicTime::now(),
        };
        // The tail is read first, so the anchors are at least as new as the frames that can be popped.
        let frames_available = self.frames_available();
        if frames_available == 0 {
            return nothing;
        }
        let header = self.mapped.header();
        // The frames wait for anchors that are being written, rather than being timed when they are read.
        let anchors = header.capture_time.0.read();
        let Some(anchors) = anchors.as_ref().and_then(CaptureTimeAnchors::as_slice) else {
            return nothing;
        };
        if anchors.is_empty() {
            return CapturedFrames {
                frame_count: self.try_pop(interleaved_samples),
                ..nothing
            };
        }

        // The frames are timed by the last anchor at or before them, and are taken only up to the next one.
        let head = header.counters.head.0.load(Ordering::Relaxed);
        let anchor_index = index_of_anchor_for(anchors, head);
        let channel_count = self.channel_count() as usize;
        let mut frame_count = frames_available.min(interleaved_samples.len().checked_div(channel_count).unwrap());
        if let Some(next_anchor) = anchors.get(anchor_index.wrapping_add(1)) {
            let frames_until_next_anchor = next_anchor.frame_index.wrapping_sub(head);
            frame_count = frame_count.min(usize::try_from(frames_until_next_anchor).unwrap_or(usize::MAX));
        }
        CapturedFrames {
            captured_at: anchors[anchor_index].capture_time_of(head, self.sample_rate()),
            frame_count: self.try_pop(&mut interleaved_samples[..frame_count.wrapping_mul(channel_count)]),
        }
    }

    // Adds the next frames, scaled by gain, into the mix and returns how many frames it added.
    pub fn pop_mixing_into(&self, mix: &mut [f32], gain: f32) -> usize {
        self.mapped.view().pop_mixing_into(mix, gain)
    }

    // Drops up to the given number of the next frames and returns how many it dropped.
    pub fn discard(&self, maximum_frame_count: usize) -> usize {
        self.mapped.view().discard(maximum_frame_count)
    }

    pub fn discard_all(&self) {
        self.mapped.view().discard_all();
    }

    // At least this many frames can be popped.
    pub fn frames_available(&self) -> usize {
        self.mapped.view().frames_available()
    }

    // `played_at_ns` is when the device will have played everything consumed so far.
    pub fn publish_consumption(&self, played_at_ns: i64, playing: bool) {
        self.mapped.publish_consumption(played_at_ns, playing);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RATE: u32 = 48000;
    const CHANNEL_COUNT: u32 = 2;

    fn write_header(buffer: &AnonymousBuffer, sample_rate: u32, channel_count: u32, frame_capacity: u64) {
        let mapping = buffer.map_read_write().unwrap();
        mapping
            .copy_from(offset_of!(Header, sample_rate), &sample_rate.to_ne_bytes())
            .unwrap();
        mapping
            .copy_from(offset_of!(Header, channel_count), &channel_count.to_ne_bytes())
            .unwrap();
        mapping
            .copy_from(offset_of!(Header, frame_capacity), &frame_capacity.to_ne_bytes())
            .unwrap();
    }

    fn buffer_size_for(frame_capacity: usize, channel_count: u32) -> usize {
        SAMPLES_OFFSET
            .checked_add(
                frame_capacity
                    .checked_mul(channel_count as usize)
                    .unwrap()
                    .checked_mul(size_of::<f32>())
                    .unwrap(),
            )
            .unwrap()
    }

    fn create_producer_buffer(sample_rate: u32, channel_count: u32, frame_capacity: usize) -> AnonymousBuffer {
        let buffer = AnonymousBuffer::create(buffer_size_for(frame_capacity, channel_count)).unwrap();
        write_header(&buffer, sample_rate, channel_count, frame_capacity as u64);
        buffer
    }

    fn claiming_size(buffer: &AnonymousBuffer, size: u64) -> AnonymousBuffer {
        let (_, fd) = buffer.shared_memory.as_ref().unwrap();
        AnonymousBuffer {
            shared_memory: Some((size, fd.try_clone().unwrap())),
        }
    }

    fn decode_error_of(buffer: AnonymousBuffer) -> DecodeError {
        let mut encoder = Encoder::new();
        encoder.encode_owned(buffer).unwrap();
        let (bytes, attachments) = encoder.finish();
        Decoder::new(&bytes, attachments)
            .decode::<SharedAudioFrameRing>()
            .unwrap_err()
    }

    #[test]
    fn rings_go_as_their_buffer() {
        let buffer = create_producer_buffer(SAMPLE_RATE, CHANNEL_COUNT, 16);
        let size = buffer_size_for(16, CHANNEL_COUNT) as u64;
        let ring = SharedAudioFrameRing::create(buffer).unwrap();

        let mut expected = Vec::new();
        expected.push(1u8);
        expected.extend_from_slice(&size.to_ne_bytes());

        let mut encoder = Encoder::new();
        encoder.encode(&ring).unwrap();
        let (bytes, attachments) = encoder.finish();
        assert_eq!(bytes, expected);
        assert_eq!(attachments.len(), 1);

        let mut decoder = Decoder::new(&expected, attachments);
        let decoded = decoder.decode::<SharedAudioFrameRing>().unwrap();
        assert!(decoder.is_at_end());
        assert_eq!(decoder.remaining_attachments(), 0);
        assert_eq!(decoded.buffer().size(), size);
        assert_eq!(decoded.sample_rate(), SAMPLE_RATE);
        assert_eq!(decoded.channel_count(), CHANNEL_COUNT);
        assert_eq!(decoded.frame_capacity(), 16);

        let mut encoder = Encoder::new();
        encoder.encode_owned(decoded).unwrap();
        let (bytes, attachments) = encoder.finish();
        assert_eq!(bytes, expected);
        assert_eq!(attachments.len(), 1);
    }

    #[test]
    fn consumer_mapping_sees_the_header() {
        let producer = create_producer_buffer(SAMPLE_RATE, CHANNEL_COUNT, 16);
        let consumer = SharedAudioFrameRing::create(claiming_size(&producer, producer.size())).unwrap();
        assert_eq!(consumer.frame_capacity(), 16);
        assert_eq!(consumer.sample_rate(), SAMPLE_RATE);
        assert_eq!(consumer.channel_count(), CHANNEL_COUNT);
        assert_eq!(consumer.buffer().size(), producer.size());
    }

    #[test]
    fn rejects_buffers_that_do_not_match_their_header() {
        let producer = create_producer_buffer(SAMPLE_RATE, CHANNEL_COUNT, 64);

        // A mapping that claims fewer bytes than the header's capacity needs.
        let truncated = claiming_size(&producer, 512);
        assert!(SharedAudioFrameRing::create(truncated).is_err());

        // A buffer with no header to speak of.
        let zeroed = AnonymousBuffer::create(4096).unwrap();
        assert!(SharedAudioFrameRing::create(zeroed).is_err());

        // A power-of-two capacity whose size in bytes wraps around to nothing.
        let overflowing = claiming_size(&producer, producer.size());
        overflowing
            .map_read_write()
            .unwrap()
            .copy_from(offset_of!(Header, frame_capacity), &(1u64 << 61).to_ne_bytes())
            .unwrap();
        assert!(SharedAudioFrameRing::create(overflowing).is_err());
    }

    #[test]
    fn an_empty_buffer_is_refused() {
        let expected = [0u8];
        let mut encoder = Encoder::new();
        encoder.encode(&AnonymousBuffer::empty()).unwrap();
        assert_eq!(encoder.finish().0, expected);
        assert_eq!(
            Decoder::new(&expected, [])
                .decode::<SharedAudioFrameRing>()
                .unwrap_err(),
            DecodeError::InvalidValue("Audio frame ring buffer is too small for its header")
        );
    }

    #[test]
    fn a_buffer_smaller_than_the_header_is_refused() {
        let buffer = AnonymousBuffer::create(SAMPLES_OFFSET).unwrap();
        write_header(&buffer, SAMPLE_RATE, CHANNEL_COUNT, 1);
        let short_claim = claiming_size(&buffer, SAMPLES_OFFSET as u64 - 1);
        assert_eq!(
            decode_error_of(short_claim),
            DecodeError::InvalidValue("Audio frame ring buffer is too small for its header")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_buffer_claiming_more_than_its_memory_is_refused() {
        let buffer = create_producer_buffer(SAMPLE_RATE, CHANNEL_COUNT, 16);
        // The system rounds the memory up to whole pages, so the claim goes well past them.
        let lying = claiming_size(&buffer, buffer.size() + (1 << 20));
        assert_eq!(
            decode_error_of(lying),
            DecodeError::InvalidValue("Anonymous buffer is smaller than its claimed size")
        );
    }

    #[test]
    fn a_header_without_a_sample_specification_is_refused() {
        for (sample_rate, channel_count) in [(0, CHANNEL_COUNT), (SAMPLE_RATE, 0), (0, 0)] {
            let buffer = create_producer_buffer(SAMPLE_RATE, CHANNEL_COUNT, 16);
            write_header(&buffer, sample_rate, channel_count, 16);
            assert_eq!(
                decode_error_of(buffer),
                DecodeError::InvalidValue("Audio frame ring has an invalid sample specification")
            );
        }
    }

    #[test]
    fn a_header_with_an_invalid_frame_capacity_is_refused() {
        for frame_capacity in [0, 3, 12, u64::MAX] {
            let buffer = create_producer_buffer(SAMPLE_RATE, CHANNEL_COUNT, 16);
            write_header(&buffer, SAMPLE_RATE, CHANNEL_COUNT, frame_capacity);
            assert_eq!(
                decode_error_of(buffer),
                DecodeError::InvalidValue("Audio frame ring has an invalid frame capacity")
            );
        }
    }

    #[test]
    fn a_frame_capacity_past_the_buffer_is_refused() {
        for frame_capacity in [32, 1 << 61, 1 << 63] {
            let buffer = create_producer_buffer(SAMPLE_RATE, CHANNEL_COUNT, 16);
            write_header(&buffer, SAMPLE_RATE, CHANNEL_COUNT, frame_capacity);
            assert_eq!(
                decode_error_of(buffer),
                DecodeError::InvalidValue("Audio frame ring buffer is too small for its frame capacity")
            );
        }
    }

    #[test]
    fn a_buffer_larger_than_its_frames_need_is_accepted() {
        let buffer = AnonymousBuffer::create(buffer_size_for(16, CHANNEL_COUNT) + 3).unwrap();
        write_header(&buffer, SAMPLE_RATE, CHANNEL_COUNT, 16);
        let ring = SharedAudioFrameRing::create(buffer).unwrap();
        assert_eq!(ring.frame_capacity(), 16);
    }
}
