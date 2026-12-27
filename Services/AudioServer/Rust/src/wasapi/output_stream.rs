/*
 * Copyright (c) 2025, Ryszard Goc <ryszardgoc@gmail.com>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::audio_client::{
    Event, SharedAudioClient, TaskMemory, interleaved_float_format, run_with_pro_audio_priority,
};
use crate::backend::{OutputStream, RenderCallback};
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::channel_map::ChannelMap;
use libaudio_rust::playback_stream::PlaybackStreamRequestCompletion;
use libaudio_rust::sample_specification::SampleSpecification;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, WAVEFORMATEXTENSIBLE, eConsole,
    eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::core::GUID;

// GUID for the playback session. That way all render streams have a single volume slider in the OS interface.
const PLAYBACK_SESSION: GUID = GUID::from_u128(0x22f2ca89_210a_492c_a0aa_f25b1d2f33a1);

enum Request {
    Resume(PlaybackStreamRequestCompletion),
    DrainAndSuspend(PlaybackStreamRequestCompletion),
    Close,
}

// Renders on a thread of its own, which is all that uses this.
struct Renderer {
    audio_client: SharedAudioClient<IAudioRenderClient>,
    callback: RenderCallback,
    requests: Receiver<Request>,
    request_event: Arc<Event>,
    sample_rate: u32,
    channel_count: u16,
    buffer_frame_count: u32,
    stream_latency: Duration,
    is_playing: bool,
}

impl Renderer {
    fn run(mut self) {
        // SAFETY: Each period that begins here ends below.
        assert!(unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR);
        run_with_pro_audio_priority(|| {
            loop {
                let woken_by_request = Event::wait_for_any([&self.request_event, &self.audio_client.buffer_event]) == 0;
                if !woken_by_request {
                    if self.is_playing {
                        self.render();
                    }
                    continue;
                }
                while let Ok(request) = self.requests.try_recv() {
                    match request {
                        Request::Resume(completion) => {
                            self.start();
                            completion(Ok(()));
                        }
                        Request::DrainAndSuspend(completion) => {
                            self.play_buffer_and_stop();
                            completion(Ok(()));
                        }
                        Request::Close => return,
                    }
                }
            }
        });
        // SAFETY: As above.
        assert!(unsafe { timeEndPeriod(1) } == TIMERR_NOERROR);
    }

    fn start(&mut self) {
        if self.is_playing {
            return;
        }
        // SAFETY: The client is initialized.
        unsafe { self.audio_client.client.Start() }.expect("the audio client starts");
        self.is_playing = true;
    }

    fn frames_left_to_play(&self) -> u32 {
        // SAFETY: The client is initialized.
        unsafe { self.audio_client.client.GetCurrentPadding() }.expect("the audio client tells what it holds")
    }

    fn play_buffer_and_stop(&mut self) {
        self.is_playing = false;
        let milliseconds_to_play =
            Duration::from_time_units(i64::from(self.frames_left_to_play()), 1, self.sample_rate).to_milliseconds();
        if milliseconds_to_play > 0 {
            std::thread::sleep(
                (Duration::from_milliseconds(milliseconds_to_play) - Duration::from_milliseconds(1)).to_std_duration(),
            );
        }
        while self.frames_left_to_play() > 0 {
            std::hint::spin_loop();
        }
        // SAFETY: The client is initialized.
        unsafe { self.audio_client.client.Stop() }.expect("the audio client stops");
    }

    fn render(&mut self) {
        // TODO: Try to handle some of the errors.
        let frames_left_to_play = self.frames_left_to_play();
        let frame_count = self.buffer_frame_count.saturating_sub(frames_left_to_play);
        if frame_count == 0 {
            return;
        }
        let starts_playing_at = MonotonicTime::now()
            + Duration::from_time_units(i64::from(frames_left_to_play), 1, self.sample_rate)
            + self.stream_latency;
        let sample_count = (frame_count as usize).wrapping_mul(usize::from(self.channel_count));
        let render_client = &self.audio_client.service;
        // SAFETY: The buffer has room for as many frames as were asked for, until it is released.
        unsafe {
            let buffer = render_client
                .GetBuffer(frame_count)
                .expect("the audio client has a buffer");
            (self.callback)(
                ak::slice_from_raw_parts_mut(buffer.cast::<f32>(), sample_count),
                starts_playing_at,
            );
            render_client
                .ReleaseBuffer(frame_count, 0)
                .expect("the audio client takes its buffer");
        }
    }
}

pub(super) struct WasapiOutputStream {
    sample_specification: SampleSpecification,
    requests: Sender<Request>,
    request_event: Arc<Event>,
}

fn mix_format_of(client: &IAudioClient) -> windows::core::Result<WAVEFORMATEXTENSIBLE> {
    // SAFETY: The system hands over a format that is as long as its tag says.
    unsafe {
        let format = TaskMemory(client.GetMixFormat()?);
        assert!(u32::from((*format.0).wFormatTag) == WAVE_FORMAT_EXTENSIBLE);
        Ok(format.0.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned())
    }
}

impl WasapiOutputStream {
    pub(super) fn open(enumerator: &IMMDeviceEnumerator, callback: RenderCallback) -> windows::core::Result<Self> {
        // SAFETY: The endpoint and its client live as long as they are used.
        let client: IAudioClient = unsafe {
            enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)?
                .Activate(CLSCTX_ALL, None)?
        };

        // Set up a 32bit float pcm stream with whatever sample rate and channels we were given.
        let mix_format = mix_format_of(&client)?;
        let (sample_rate, channel_count, channel_mask) = (
            mix_format.Format.nSamplesPerSec,
            mix_format.Format.nChannels,
            mix_format.dwChannelMask,
        );
        assert!(usize::from(channel_count) <= ChannelMap::capacity());
        assert!(channel_mask.count_ones() == u32::from(channel_count));
        let channel_map =
            ChannelMap::from_windows_channel_mask(channel_mask).expect("the channel mask names every channel");
        let format = interleaved_float_format(sample_rate, channel_count, channel_mask);

        // TODO: check the actual format of the engine and use it if possible to reduce overhead
        let mut closest_match = TaskMemory(null_mut());
        // SAFETY: The format is as long as it says, and the function hands over the one that it writes.
        let support = unsafe {
            client.IsFormatSupported(
                AUDCLNT_SHAREMODE_SHARED,
                (&raw const format).cast(),
                Some(&raw mut closest_match.0),
            )
        };
        support.ok()?;
        assert!(
            support == S_OK,
            "The system cannot mix floats at {sample_rate} Hz on {channel_count} channels"
        );

        let audio_client = SharedAudioClient::initialize(client, &format, Some(&PLAYBACK_SESSION))?;
        // SAFETY: The client is initialized.
        let (buffer_frame_count, stream_latency_in_hundreds_of_nanoseconds) = unsafe {
            (
                audio_client.client.GetBufferSize()?,
                audio_client.client.GetStreamLatency()?,
            )
        };
        let request_event = Arc::new(Event::create()?);
        let (sender, receiver) = mpsc::channel();
        let renderer = Renderer {
            audio_client,
            callback,
            requests: receiver,
            request_event: request_event.clone(),
            sample_rate,
            channel_count,
            buffer_frame_count,
            stream_latency: Duration::from_nanoseconds(stream_latency_in_hundreds_of_nanoseconds.saturating_mul(100)),
            is_playing: false,
        };
        std::thread::Builder::new()
            .name("Audio Render".into())
            .spawn(move || renderer.run())
            .expect("the audio render thread starts");
        Ok(Self {
            sample_specification: SampleSpecification::new(sample_rate, channel_map),
            requests: sender,
            request_event,
        })
    }

    fn send(&self, request: Request) {
        // The thread only ends once it is told that the stream closes.
        let _ = self.requests.send(request);
        self.request_event.set();
    }
}

impl Drop for WasapiOutputStream {
    fn drop(&mut self) {
        self.send(Request::Close);
    }
}

impl OutputStream for WasapiOutputStream {
    fn sample_specification(&self) -> SampleSpecification {
        self.sample_specification
    }

    fn resume(&self, completion: PlaybackStreamRequestCompletion) {
        self.send(Request::Resume(completion));
    }

    fn drain_and_suspend(&self, completion: PlaybackStreamRequestCompletion) {
        self.send(Request::DrainAndSuspend(completion));
    }
}
