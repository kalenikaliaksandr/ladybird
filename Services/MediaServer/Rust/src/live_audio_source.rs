/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::audio::audio_converter::AudioConverter;
use crate::audio_encoder::AudioEncoder;
use crate::decoders::ffi::FFmpegAudioConverter;
use crate::live_demuxer::LiveDemuxer;
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::channel_map::ChannelMap;
use libaudio_rust::sample_specification::SampleSpecification;
use libaudio_rust::shared_audio_frame_ring::{CAPTURE_TIME_TOLERANCE, SharedAudioFrameRingReader};
use libcore_rust::event_loop_handle::Timer;
use libmedia_rust::audio_block::AudioBlock;
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub(crate) struct AudioPlayback(Arc<LiveDemuxer>);

struct Output {
    format: SampleSpecification,
    converter: FFmpegAudioConverter,
    playbacks: Vec<Weak<AudioPlayback>>,
}

impl Output {
    fn has_playbacks(&mut self) -> bool {
        self.playbacks.retain(|playback| playback.strong_count() != 0);
        !self.playbacks.is_empty()
    }

    fn play(&mut self, input: &AudioBlock, captured_at: MonotonicTime) {
        if self.converter.push_block(input).is_err() {
            return;
        }
        let mut block = AudioBlock::default();
        while self.converter.retrieve_block(&mut block).is_ok() {
            let mut samples = vec![0.0; block.sample_count()];
            block.copy_to_interleaved(&mut samples, 0);
            let samples: Arc<[f32]> = samples.into();
            let start = captured_at + (block.media_time_start() - input.media_time_start());
            for playback in self.playbacks.iter().filter_map(Weak::upgrade) {
                playback.0.push_audio_samples(samples.clone(), start);
            }
        }
    }
}

// The AudioServer captures in fragments of this length, so there is no need to look more often.
pub(crate) const MICROPHONE_READ_PERIOD: Duration = Duration::from_milliseconds(20);

struct Microphone {
    ring: SharedAudioFrameRingReader,
    next_captured_at: Option<MonotonicTime>,
    samples: Vec<f32>,
    _read_timer: Timer,
}

#[derive(Default)]
pub(crate) struct LiveAudioSource {
    outputs: Vec<Output>,
    encoders: Vec<Weak<AudioEncoder>>,
    microphone: Option<Microphone>,
    microphone_position: Duration,
    is_silenced: bool,
}

impl LiveAudioSource {
    pub(crate) fn add_playback(&mut self, demuxer: Arc<LiveDemuxer>) -> Option<Rc<AudioPlayback>> {
        self.outputs.retain_mut(Output::has_playbacks);
        let format = demuxer.audio_data().sample_specification;
        let playback = Rc::new(AudioPlayback(demuxer));
        if let Some(output) = self.outputs.iter_mut().find(|output| output.format == format) {
            output.playbacks.push(Rc::downgrade(&playback));
        } else {
            let mut converter = FFmpegAudioConverter::try_create().ok()?;
            converter.set_output_sample_specification(format).ok()?;
            self.outputs.push(Output {
                format,
                converter,
                playbacks: vec![Rc::downgrade(&playback)],
            });
        }
        Some(playback)
    }

    pub(crate) fn add_encoder(&mut self, encoder: &Rc<AudioEncoder>) {
        self.encoders.retain(|encoder| encoder.strong_count() != 0);
        self.encoders.push(Rc::downgrade(encoder));
    }

    pub(crate) fn set_silenced(&mut self, is_silenced: bool) {
        self.is_silenced = is_silenced;
    }

    // The timer calls read_microphone() for as long as the source keeps it.
    pub(crate) fn set_microphone(&mut self, ring: SharedAudioFrameRingReader, read_timer: Timer) {
        self.microphone = Some(Microphone {
            ring,
            next_captured_at: None,
            samples: Vec::new(),
            _read_timer: read_timer,
        });
    }

    pub(crate) fn read_microphone(&mut self) {
        let Some(mut microphone) = self.microphone.take() else {
            return;
        };
        let sample_rate = microphone.ring.sample_rate();
        let channel_count = microphone.ring.channel_count();
        // Frames captured while these are given wait for the next read.
        let mut frames_to_read = microphone.ring.frames_available();
        while frames_to_read > 0 {
            microphone
                .samples
                .resize(frames_to_read.wrapping_mul(channel_count as usize), 0.0);
            let Some(captured) = microphone.ring.try_pop_captured(&mut microphone.samples) else {
                break;
            };
            frames_to_read = frames_to_read.saturating_sub(captured.frame_count);
            microphone
                .samples
                .truncate(captured.frame_count.wrapping_mul(channel_count as usize));

            let captured_at = captured.first_frame_captured_at;
            let duration = Duration::from_time_units(captured.frame_count as i64, 1, sample_rate);
            if let Some(expected) = microphone.next_captured_at.replace(captured_at + duration)
                && captured_at - expected > CAPTURE_TIME_TOLERANCE
            {
                self.microphone_position += captured_at - expected;
            }
            let start_time = self.microphone_position;
            self.microphone_position += duration;
            self.add_samples(
                captured_at,
                start_time,
                sample_rate,
                channel_count as u8,
                &microphone.samples,
            );
        }
        self.microphone = Some(microphone);
    }

    pub(crate) fn add_samples(
        &mut self,
        captured_at: MonotonicTime,
        start_time: Duration,
        sample_rate: u32,
        channel_count: u8,
        samples: &[f32],
    ) {
        self.outputs.retain_mut(Output::has_playbacks);
        self.encoders.retain(|encoder| encoder.strong_count() != 0);
        let channels = usize::from(channel_count);
        let layout = if channels == 1 {
            ChannelMap::mono()
        } else {
            ChannelMap::stereo()
        };
        let format = SampleSpecification::new(sample_rate, layout);
        let frames_per_block = (sample_rate as usize / 50).min(AudioBlock::max_frame_count(2));
        let mut offset = 0;
        for chunk in samples.chunks(frames_per_block.wrapping_mul(channels)) {
            let elapsed = Duration::from_time_units(offset, 1, sample_rate);
            let mut block = AudioBlock::default();
            let frames = chunk.len().checked_div(channels).unwrap();
            block.initialize_at_media_time(format, start_time + elapsed, frames);
            for (frame, input) in chunk.chunks_exact(channels).enumerate() {
                for (channel, sample) in input.iter().take(2).enumerate() {
                    let is_heard = sample.is_finite() && !self.is_silenced;
                    block.set_sample(channel, frame, if is_heard { *sample } else { 0.0 });
                }
            }
            for output in &mut self.outputs {
                output.play(&block, captured_at + elapsed);
            }
            // https://w3c.github.io/webrtc-pc/#dom-rtcrtpsender-track
            // A disabled, muted or ended track sends nothing. Its sample clock keeps running.
            if !self.encoders.is_empty() && !self.is_silenced {
                let block = Arc::new(block);
                for encoder in self.encoders.iter().filter_map(Weak::upgrade) {
                    encoder.add_block(block.clone());
                }
            }
            offset = offset.wrapping_add(frames as i64);
        }
    }
}
