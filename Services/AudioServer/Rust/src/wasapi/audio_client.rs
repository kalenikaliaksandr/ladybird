/*
 * Copyright (c) 2025, Ryszard Goc <ryszardgoc@gmail.com>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::ffi::c_void;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_NOPERSIST, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, INFINITE, SetEvent,
    WaitForMultipleObjects,
};
use windows::core::{GUID, Interface, Owned, w};

// An event that wakes one wait, and stays set until it has.
pub(super) struct Event(Owned<HANDLE>);

// SAFETY: Any thread may use an event.
unsafe impl Send for Event {}
// SAFETY: As above.
unsafe impl Sync for Event {}

impl Event {
    pub(super) fn create() -> windows::core::Result<Self> {
        // SAFETY: The new handle is this one's to close.
        Ok(Self(unsafe { Owned::new(CreateEventW(None, false, false, None)?) }))
    }

    pub(super) fn set(&self) {
        // SAFETY: The handle is open for as long as this.
        unsafe { SetEvent(*self.0) }.expect("an event can be set");
    }

    // Returns the index of the event that woke the wait, which is the first of those that are set.
    pub(super) fn wait_for_any<const COUNT: usize>(events: [&Self; COUNT]) -> usize {
        let handles = events.map(|event| *event.0);
        // SAFETY: The handles are open for as long as the events.
        let result = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        let index = result.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
        assert!(index < COUNT);
        index
    }
}

pub(super) fn interleaved_float_format(
    sample_rate: u32,
    channel_count: u16,
    channel_mask: u32,
) -> WAVEFORMATEXTENSIBLE {
    let bytes_per_frame = channel_count.wrapping_mul(size_of::<f32>() as u16);
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: channel_count,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate.wrapping_mul(u32::from(bytes_per_frame)),
            nBlockAlign: bytes_per_frame,
            wBitsPerSample: 32,
            cbSize: const { (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16 },
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: channel_mask,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

// An audio client that shares its endpoint with other processes, with the service that moves its audio.
pub(super) struct SharedAudioClient<Service> {
    pub(super) client: IAudioClient,
    pub(super) service: Service,
    // Set by the system each time that the client has audio to move.
    pub(super) buffer_event: Event,
}

// SAFETY: Every thread is in the multithreaded apartment, as create_device_enumerator() sees to.
unsafe impl<Service> Send for SharedAudioClient<Service> {}

impl<Service: Interface> SharedAudioClient<Service> {
    pub(super) fn initialize(
        client: IAudioClient,
        format: &WAVEFORMATEXTENSIBLE,
        session: Option<&GUID>,
    ) -> windows::core::Result<Self> {
        let stream_flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
            | AUDCLNT_STREAMFLAGS_NOPERSIST;
        let buffer_event = Event::create()?;
        // SAFETY: The format is as long as it says, and the client keeps the event for no longer than it lives.
        unsafe {
            // For event driven buffering we can't specify the buffer duration.
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags,
                0,
                0,
                (&raw const *format).cast(),
                session.map(|session| &raw const *session),
            )?;
            client.SetEventHandle(*buffer_event.0)?;
            Ok(Self {
                service: client.GetService()?,
                client,
                buffer_event,
            })
        }
    }
}

// Has the system schedule the thread ahead of others while it moves audio.
pub(super) fn run_with_pro_audio_priority(work: impl FnOnce()) {
    let mut task_index = 0;
    // SAFETY: The function writes the index.
    let task = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &raw mut task_index) };
    work();
    if let Ok(task) = task {
        // SAFETY: The task is the one that this thread was given.
        let _ = unsafe { AvRevertMmThreadCharacteristics(task) };
    }
}

// Memory that the system allocated for the caller to free.
pub(super) struct TaskMemory<T>(pub(super) *mut T);

impl<T> Drop for TaskMemory<T> {
    fn drop(&mut self) {
        // SAFETY: Whoever makes one hands over the memory.
        unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(self.0.cast::<c_void>())) };
    }
}
