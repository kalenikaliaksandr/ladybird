/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::shared_audio_frame_ring::{SharedAudioFrameRingReader, SharedAudioFrameRingWriter};
use ak::time::{Duration, MonotonicTime};

const SAMPLE_RATE: u32 = 48000;
const CHANNEL_COUNT: u32 = 2;

// Encodes a float32-exact stamp for each sample of a frame, so that any reordered, torn,
// or repeated frame is detectable.
fn sample_for_frame(frame_index: u64, channel: u32) -> f32 {
    (frame_index % (1u64 << 20)) as f32 + (channel as f32 * 0.25)
}

fn make_frames(first_frame_index: u64, frame_count: usize) -> Vec<f32> {
    let mut samples = Vec::with_capacity(frame_count * CHANNEL_COUNT as usize);
    for frame in first_frame_index..first_frame_index + frame_count as u64 {
        for channel in 0..CHANNEL_COUNT {
            samples.push(sample_for_frame(frame, channel));
        }
    }
    samples
}

// A second mapping of the same memory, the way the consuming process receives it.
fn map_consumer_side(producer_ring: &SharedAudioFrameRingWriter) -> SharedAudioFrameRingReader {
    SharedAudioFrameRingReader::map(producer_ring.duplicate_ring().unwrap()).unwrap()
}

#[test]
fn capacity_is_rounded_up_to_a_power_of_two() {
    let ring = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 3).unwrap();
    assert_eq!(ring.frame_capacity(), 4);
    assert_eq!(ring.sample_rate(), SAMPLE_RATE);
    assert_eq!(ring.channel_count(), CHANNEL_COUNT);
    assert_eq!(ring.frames_free(), 4);

    let exact_ring = SharedAudioFrameRingWriter::create(SAMPLE_RATE, 1, 8).unwrap();
    assert_eq!(exact_ring.frame_capacity(), 8);
}

#[test]
fn consumer_mapping_sees_the_header_and_the_frames() {
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 16).unwrap();
    let consumer = map_consumer_side(&producer);
    assert_eq!(consumer.sample_rate(), SAMPLE_RATE);
    assert_eq!(consumer.channel_count(), CHANNEL_COUNT);

    assert_eq!(producer.try_push(&make_frames(0, 5)), 5);
    assert_eq!(consumer.frames_available(), 5);

    let mut output = vec![0.0; 5 * CHANNEL_COUNT as usize];
    assert_eq!(consumer.try_pop(&mut output), 5);
    for frame in 0..5u64 {
        for channel in 0..CHANNEL_COUNT {
            assert_eq!(
                output[frame as usize * CHANNEL_COUNT as usize + channel as usize],
                sample_for_frame(frame, channel)
            );
        }
    }
    assert_eq!(producer.frames_free(), 16);
}

#[test]
fn fill_and_drain_wraps_around() {
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 8).unwrap();
    let consumer = map_consumer_side(&producer);

    assert_eq!(producer.try_push(&make_frames(0, 6)), 6);
    let mut output = vec![0.0; 4 * CHANNEL_COUNT as usize];
    assert_eq!(consumer.try_pop(&mut output), 4);

    // Six more frames fit (two remain), and the write straddles the end of the storage.
    assert_eq!(producer.try_push(&make_frames(6, 8)), 6);
    assert_eq!(producer.frames_free(), 0);
    assert_eq!(producer.frames_written(), 12);

    output.resize(8 * CHANNEL_COUNT as usize, 0.0);
    assert_eq!(consumer.try_pop(&mut output), 8);
    for frame in 4..12u64 {
        for channel in 0..CHANNEL_COUNT {
            assert_eq!(
                output[(frame as usize - 4) * CHANNEL_COUNT as usize + channel as usize],
                sample_for_frame(frame, channel)
            );
        }
    }
    assert_eq!(consumer.frames_available(), 0);
}

#[test]
fn mixing_pop_scales_and_accumulates() {
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 8).unwrap();
    let consumer = map_consumer_side(&producer);

    // Push across the wrap point so the mix walks both chunks. The frames are kept within the magnitude that a mixing
    // pop lets through.
    let mut output = vec![0.0; 6 * CHANNEL_COUNT as usize];
    assert_eq!(producer.try_push(&make_frames(0, 6)), 6);
    assert_eq!(consumer.try_pop(&mut output), 6);
    assert_eq!(producer.try_push(&make_frames(6, 4)), 4);

    let mut mix = vec![1.0; 6 * CHANNEL_COUNT as usize];
    assert_eq!(consumer.pop_mixing_into(&mut mix, 0.5), 4);
    for frame in 6..10u64 {
        for channel in 0..CHANNEL_COUNT {
            assert_eq!(
                mix[(frame as usize - 6) * CHANNEL_COUNT as usize + channel as usize],
                1.0 + sample_for_frame(frame, channel) * 0.5
            );
        }
    }
    // Frames the ring could not supply are left alone.
    assert!(mix[4 * CHANNEL_COUNT as usize..].iter().all(|sample| *sample == 1.0));
    assert_eq!(consumer.frames_available(), 0);
}

#[test]
fn mixing_pop_wraps_with_six_channels() {
    // Eight frames of six channels hold 48 samples, which is not a power of two.
    const SIX_CHANNELS: usize = 6;
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, SIX_CHANNELS as u32, 8).unwrap();
    let consumer = map_consumer_side(&producer);
    let frames = |range: std::ops::Range<usize>| -> Vec<f32> {
        range
            .flat_map(|frame| (0..SIX_CHANNELS).map(move |channel| frame as f32 + channel as f32 * 0.125))
            .collect()
    };

    assert_eq!(producer.try_push(&frames(0..5)), 5);
    assert_eq!(consumer.try_pop(&mut [0.0; 5 * SIX_CHANNELS]), 5);
    assert_eq!(producer.try_push(&frames(5..13)), 8);

    let mut mix = [0.0; 8 * SIX_CHANNELS];
    assert_eq!(consumer.pop_mixing_into(&mut mix, 1.0), 8);
    assert_eq!(mix.as_slice(), frames(5..13));
}

#[test]
fn mixing_pop_keeps_the_mix_finite() {
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 8).unwrap();
    let consumer = map_consumer_side(&producer);
    let samples = [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        0.5,
        f32::MAX,
        f32::MIN,
        f32::MAX,
        f32::MIN,
    ];
    assert_eq!(producer.try_push(&samples), 4);

    // Non-finite samples add nothing, and the rest pass through.
    let mut mix = [0.0; 2 * CHANNEL_COUNT as usize];
    assert_eq!(consumer.pop_mixing_into(&mut mix, 1.0), 2);
    assert_eq!(mix, [0.0, 0.0, 0.0, 0.5]);

    // Huge samples are bounded, so adding two of them up stays finite.
    let mut mix = [0.0; CHANNEL_COUNT as usize];
    assert_eq!(consumer.pop_mixing_into(&mut mix, 1.0), 1);
    assert_eq!(consumer.pop_mixing_into(&mut mix, 1.0), 1);
    assert!(mix[0].is_finite() && mix[0] > 0.0);
    assert!(mix[1].is_finite() && mix[1] < 0.0);
}

fn time_after_frames(start: MonotonicTime, frame_count: i64) -> MonotonicTime {
    start + Duration::from_time_units(frame_count, 1, SAMPLE_RATE)
}

#[test]
fn captured_frames_are_read_back_with_the_time_of_their_first_frame() {
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 64).unwrap();
    let consumer = map_consumer_side(&producer);
    let start = MonotonicTime::now();

    // Frames that follow on from the ones before, give or take a little jitter, are one run.
    assert_eq!(producer.try_push_captured(&make_frames(0, 10), start), 10);
    let with_jitter = time_after_frames(start, 10) + Duration::from_milliseconds(1);
    assert_eq!(producer.try_push_captured(&make_frames(10, 10), with_jitter), 10);
    // A gap starts another.
    let after_gap = time_after_frames(start, 20) + Duration::from_milliseconds(100);
    assert_eq!(producer.try_push_captured(&make_frames(20, 10), after_gap), 10);

    let mut output = vec![0.0; 64 * CHANNEL_COUNT as usize];
    let first = consumer.try_pop_captured(&mut output);
    assert_eq!((first.frame_count, first.captured_at), (20, start));

    // A pop that takes only part of a run is timed from the first frame that it takes.
    let part = consumer.try_pop_captured(&mut output[..4 * CHANNEL_COUNT as usize]);
    assert_eq!((part.frame_count, part.captured_at), (4, after_gap));
    let rest = consumer.try_pop_captured(&mut output);
    assert_eq!(
        (rest.frame_count, rest.captured_at),
        (6, time_after_frames(after_gap, 4))
    );
    assert_eq!(output[0], sample_for_frame(24, 0));
}

#[test]
fn every_run_still_in_the_ring_keeps_its_capture_time() {
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 64).unwrap();
    let consumer = map_consumer_side(&producer);
    let start = MonotonicTime::now();
    let run_start = |run: u64| start + Duration::from_milliseconds(run as i64 * 100);
    for run in 0..3 {
        assert_eq!(
            producer.try_push_captured(&make_frames(run * 10, 10), run_start(run)),
            10
        );
    }

    let mut output = vec![0.0; 64 * CHANNEL_COUNT as usize];
    for run in 0..3 {
        let popped = consumer.try_pop_captured(&mut output);
        assert_eq!((popped.frame_count, popped.captured_at), (10, run_start(run)));
        assert_eq!(output[0], sample_for_frame(run * 10, 0));
    }
}

#[test]
fn frames_that_did_not_fit_leave_the_next_ones_timed_anew() {
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 8).unwrap();
    let consumer = map_consumer_side(&producer);
    let start = MonotonicTime::now();

    // Only 8 of these fit, so the 1000 after them are lost, and the next frames are timed from when they were captured.
    assert_eq!(producer.try_push_captured(&make_frames(0, 1008), start), 8);
    let mut output = vec![0.0; 8 * CHANNEL_COUNT as usize];
    assert_eq!(consumer.try_pop_captured(&mut output).frame_count, 8);
    let after_loss = time_after_frames(start, 1008);
    assert_eq!(producer.try_push_captured(&make_frames(1008, 4), after_loss), 4);
    let popped = consumer.try_pop_captured(&mut output);
    assert_eq!((popped.frame_count, popped.captured_at), (4, after_loss));
}

#[test]
fn discard_all_empties_the_ring() {
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 8).unwrap();
    let consumer = map_consumer_side(&producer);
    assert_eq!(producer.try_push(&make_frames(0, 7)), 7);
    consumer.discard_all();
    assert_eq!(consumer.frames_available(), 0);
    assert_eq!(producer.frames_free(), 8);
    assert_eq!(producer.frames_written(), 7);
}

#[test]
fn played_frames_follow_the_consumption_anchor() {
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 1024).unwrap();
    let consumer = map_consumer_side(&producer);

    // Nothing published yet: nothing played.
    assert_eq!(producer.estimate_frames_played(1_000_000), 0);

    assert_eq!(producer.try_push(&make_frames(0, 600)), 600);
    let mut output = vec![0.0; 480 * CHANNEL_COUNT as usize];
    assert_eq!(consumer.try_pop(&mut output), 480);
    // The device will have played those 480 frames at 10 ms.
    consumer.publish_consumption(10_000_000, true);

    // 1 ms before that, 48 of them are still in the device.
    assert_eq!(producer.estimate_frames_played(9_000_000), 432);
    // At the anchor instant, exactly the consumed frames have played.
    assert_eq!(producer.estimate_frames_played(10_000_000), 480);
    // Extrapolation at the sample rate: 1 ms later is 48 more frames.
    assert_eq!(producer.estimate_frames_played(11_000_000), 528);
    // Never past what was written.
    assert_eq!(producer.estimate_frames_played(1_000_000_000), 600);
    // Never decreasing, even if asked about an earlier instant afterwards.
    assert_eq!(producer.estimate_frames_played(10_500_000), 600);

    // A non-playing anchor still plays out what the device holds, then freezes at its consumed count.
    let fresh_producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 1024).unwrap();
    let fresh_consumer = map_consumer_side(&fresh_producer);
    assert_eq!(fresh_producer.try_push(&make_frames(0, 600)), 600);
    assert_eq!(fresh_consumer.try_pop(&mut output), 480);
    fresh_consumer.publish_consumption(10_000_000, false);
    assert_eq!(fresh_producer.estimate_frames_played(5_000_000), 240);
    assert_eq!(fresh_producer.estimate_frames_played(20_000_000), 480);

    // A device holding more than was ever consumed from this ring has played none of it.
    let late_producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 1024).unwrap();
    let late_consumer = map_consumer_side(&late_producer);
    assert_eq!(late_producer.try_push(&make_frames(0, 48)), 48);
    assert_eq!(late_consumer.try_pop(&mut output), 48);
    late_consumer.publish_consumption(10_000_000, true);
    assert_eq!(late_producer.estimate_frames_played(1_000_000), 0);
}

#[test]
fn concurrent_producer_and_consumer_preserve_frame_order() {
    const TOTAL_FRAMES: u64 = 200_000;
    let producer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT, 256).unwrap();
    let consumer = map_consumer_side(&producer);

    let producer_thread = std::thread::spawn(move || {
        let mut next_frame = 0u64;
        while next_frame < TOTAL_FRAMES {
            let frame_count = 37u64.min(TOTAL_FRAMES - next_frame);
            let frames = make_frames(next_frame, frame_count as usize);
            let mut pushed_frames = 0usize;
            while (pushed_frames as u64) < frame_count {
                let remaining = &frames[pushed_frames * CHANNEL_COUNT as usize..];
                pushed_frames += producer.try_push(remaining);
            }
            next_frame += frame_count;
        }
        producer
    });

    let mut output = vec![0.0; 53 * CHANNEL_COUNT as usize];
    let mut next_expected_frame = 0u64;
    let mut all_in_order = true;
    while next_expected_frame < TOTAL_FRAMES {
        let popped_frames = consumer.try_pop(&mut output);
        for frame in 0..popped_frames {
            for channel in 0..CHANNEL_COUNT {
                if output[frame * CHANNEL_COUNT as usize + channel as usize]
                    != sample_for_frame(next_expected_frame, channel)
                {
                    all_in_order = false;
                }
            }
            next_expected_frame += 1;
        }
    }
    drop(producer_thread.join().unwrap());
    assert!(all_in_order);
    assert_eq!(consumer.frames_available(), 0);
}
