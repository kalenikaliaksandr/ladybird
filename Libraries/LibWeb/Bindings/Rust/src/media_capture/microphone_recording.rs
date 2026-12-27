/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the tracks of a microphone record, through the AudioServer.

use core::cell::RefCell;
use core::ffi::c_void;
use core::ptr::NonNull;

use ak::time::MonotonicTime;
use libaudio_rust::record_stream::{RecordStream, RecordStreamEnd};
use libaudio_rust::record_stream_failure::RecordStreamFailure;
use libaudio_rust::sample_specification::SampleSpecification;
use libcore_rust::event_loop_handle::ThreadBound;
use libipc_rust::wire::ByteString;
use libjs_rust::api::{CellRoot, EmbedderCell, GcWeak, Vm};

use super::media_devices::{DeviceAccess, MediaDevices, MicrophoneOpening, platform_device_id};
use super::media_stream_track::MediaStreamTrack;
use crate::bindings::cpp_cell::CppCell;
use crate::bindings::interface::{InterfaceCell, Ref};
use crate::bindings::promise::deferred_invoke;
use crate::web_audio::audio_context::playback_group_of;

unsafe extern "C" {
    fn web_media_devices_of_track(track_media: *mut c_void) -> *mut c_void;

    fn web_track_media_audio_fanout(track_media: *mut c_void) -> *mut c_void;
    fn web_audio_frame_fanout_deliver(
        fanout: *mut c_void,
        interleaved_samples: ak::Span<'_, f32>,
        channel_count: u8,
        sample_rate: u32,
        captured_at_in_nanoseconds: i64,
    );
    fn web_audio_frame_fanout_release(fanout: *mut c_void);
}

/// A reference to the Web::MediaCapture::AudioFrameFanout of a track, which gives its audio to its sinks.
pub(crate) struct AudioFrameFanout(NonNull<c_void>);

// SAFETY: The fan-out counts its references atomically, and takes audio on any thread.
unsafe impl Send for AudioFrameFanout {}

impl AudioFrameFanout {
    pub(crate) fn of(track_media: &CppCell) -> Self {
        // SAFETY: The media is live, and LibWeb hands over a reference.
        let fanout = unsafe { web_track_media_audio_fanout(track_media.as_ptr()) };
        Self(NonNull::new(fanout).expect("a track has a fan-out"))
    }

    /// The samples are whole frames, whose first was captured at the given time.
    pub(crate) fn deliver(&self, samples: &[f32], channel_count: u8, sample_rate: u32, captured_at: MonotonicTime) {
        // SAFETY: This holds a reference to the fan-out.
        unsafe {
            web_audio_frame_fanout_deliver(
                self.0.as_ptr(),
                ak::Span::new(samples),
                channel_count,
                sample_rate,
                captured_at.nanoseconds(),
            );
        }
    }
}

impl Drop for AudioFrameFanout {
    fn drop(&mut self) {
        // SAFETY: This gives up its reference.
        unsafe { web_audio_frame_fanout_release(self.0.as_ptr()) };
    }
}

/// What a track records, if it is of a microphone.
#[derive(Default)]
pub(super) struct MicrophoneRecording(RefCell<Option<RecordStream>>);

impl MicrophoneRecording {
    pub(super) fn stop(&self) {
        // NB: Every track of a device holds a stream of it, and the process keeps the device's capture open while any does.
        let stream = self.0.take();
        drop(stream);
    }

    /// Records from the microphone that the track is tied to until the track ends, whether or not anything consumes it.
    /// Without an opening to finish, a device that won't open ends the track.
    pub(super) fn start(
        track: Ref<MediaStreamTrack>,
        vm: &Vm,
        opening: Option<CellRoot<EmbedderCell<MicrophoneOpening>>>,
    ) {
        // A track of a device is tied to the mediaDevices that made it, and records for its window's page. Another realm
        // can keep the track once that window is gone, as after its iframe is removed, and then it has no page to record
        // for.
        let Some(media_devices) = media_devices_of(&track) else {
            match opening {
                Some(opening) => {
                    MediaDevices::finish_opening_microphone(vm, &opening.cell(), DeviceAccess::NotReadable);
                }
                None => track.stop_steps(),
            }
            return;
        };
        let device_id =
            platform_device_id(&track).map_or_else(String::new, |id| String::from_utf16_lossy(&id.to_utf16()));

        // NB: The stream is delivered on a thread of its own, which the track may be collected during, so what it is
        //     delivered to is only the fan-out.
        let fanout = AudioFrameFanout::of(track.media());
        let on_frames = move |samples: &[f32], specification: SampleSpecification, captured_at| {
            fanout.deliver(
                samples,
                specification.channel_count(),
                specification.sample_rate(),
                captured_at,
            );
        };

        // NB: Only an opening keeps the track alive, so one that nothing else holds can be collected while its device
        //     opens, and then there is nothing left to record.
        let weak_track = ThreadBound::new(GcWeak::new(vm.heap(), track));
        let on_ended = move |end| {
            let Some(track) = weak_track.get().get() else {
                return;
            };
            let vm = Vm::of_this_thread();
            match end {
                // The server behind the stream is gone for good; a fresh stream picks the recording up again.
                RecordStreamEnd::Lost => {
                    track.microphone_recording().stop();
                    Self::start(track, vm, None);
                }
                RecordStreamEnd::Revoked => end_track(track, vm),
            }
        };
        let context = ThreadBound::new((GcWeak::new(vm.heap(), track), opening));
        let on_created = move |stream: Result<RecordStream, RecordStreamFailure>| {
            let (weak_track, opening) = context.into_inner();
            let Some(track) = weak_track.get().filter(|track| track.is_live()) else {
                return;
            };
            let access = match &stream {
                Ok(_) => DeviceAccess::Granted,
                Err(RecordStreamFailure::Refused) => DeviceAccess::NotPermitted,
                Err(RecordStreamFailure::DeviceUnavailable) => DeviceAccess::NotReadable,
            };
            track.microphone_recording().0.replace(stream.ok());

            let vm = Vm::of_this_thread();
            match opening {
                // NB: The connection to the AudioServer hears nothing more until this returns, so the page, which can spin
                //     the event loop, does not run in here.
                Some(opening) => deferred_invoke(vm, (opening.cell(), access), |vm, (opening, access)| {
                    MediaDevices::finish_opening_microphone(vm, &opening, access);
                }),
                None if access == DeviceAccess::Granted => {}
                // A device that the track can't record from again has permanently ended production of live samples.
                None => end_track(track, vm),
            }
        };
        RecordStream::create(
            ByteString(device_id.into_bytes()),
            playback_group_of(media_devices.window()),
            Box::new(on_frames),
            Box::new(on_ended),
            Box::new(on_created),
        );
    }
}

fn media_devices_of(track: &MediaStreamTrack) -> Option<Ref<MediaDevices>> {
    // SAFETY: The track's media is live, and so is the cell that LibWeb returns, if any.
    unsafe {
        let media_devices = web_media_devices_of_track(track.media().as_ptr());
        (!media_devices.is_null()).then(|| InterfaceCell::from_raw(media_devices).object())
    }
}

fn end_track(track: Ref<MediaStreamTrack>, vm: &Vm) {
    if let Some(media_devices) = media_devices_of(&track) {
        media_devices.end_track(vm, track);
    }
}
