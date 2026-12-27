/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

mod mix;
#[cfg(test)]
mod tests;

use crate::backend::{OutputStream, RenderCallback};
use ak::error::Error;
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::audibility::Audibility;
use libaudio_rust::playback_group_id::PlaybackGroupId;
use libaudio_rust::sample_specification::SampleSpecification;
use libaudio_rust::shared_audio_frame_ring::SharedAudioFrameRingReader;
use libcore_rust::event_loop_handle::{EventLoopHandle, LoopBoundWeak, OwnerLoopWeak, Timer};
use mix::{Client, ClientState, MixState, Output};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub type MixerClientId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackGroupAuthorization {
    Unauthorized,
    Authorized,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackGroupMuteState {
    Unmuted,
    Muted,
}

// How long a group goes on counting as audible after its sound stops, so a pause between sounds isn't reported as one
// sound ending and another starting.
pub const AUDIBILITY_SMOOTHING: Duration = Duration::from_milliseconds(500);

// How long the device stream keeps playing a mix that has become inaudible, before it is released.
pub const SILENCE_BEFORE_RELEASING_DEVICE: Duration = Duration::from_seconds(30);

// Opens a device's stream, which starts out suspended. The completion is called as an OutputStreamCreationCompletion is.
pub type DeviceStreamFactory = Box<dyn Fn(RenderCallback, Box<dyn FnOnce(Arc<dyn OutputStream>) + Send>)>;

// Makes a suspended stream in the device's format that discards what it is given.
pub type SilentStreamFactory = Box<dyn Fn(SampleSpecification, RenderCallback) -> Arc<dyn OutputStream>>;

// Gets the device's format.
pub type DeviceReadyCallback = Box<dyn FnOnce(SampleSpecification)>;

// Runs on the control thread once the ring has played out, or at once if the drain is made moot.
pub type DrainCompletion = Box<dyn FnOnce() + Send>;

pub struct MixerConfiguration {
    pub device_target_latency_ms: u32,
    pub device_stream_factory: DeviceStreamFactory,
    pub silent_stream_factory: Option<SilentStreamFactory>,
    pub audibility_smoothing: Duration,
    pub silence_before_releasing_device: Duration,
    // A group becomes audible as soon as it is heard, and inaudible once the smoothing has passed since it last was, or at
    // once when it is revoked or the mixer is let go of.
    pub on_group_audibility_changed: Box<dyn Fn(PlaybackGroupId, Audibility)>,
    // The device stream was lost and every client was removed with it, since the rings are in its format; a new device
    // stream is opening, which new clients wait for in when_device_ready().
    pub on_device_lost: Box<dyn Fn()>,
}

struct Device {
    stream: Arc<dyn OutputStream>,
    silent_stream: Option<Arc<dyn OutputStream>>,
}

// Mixes the shared rings of one tab's client streams into one output device stream, which plays only while some
// client is playing or draining. With a silent stream, the device stream plays only while the mix is audible as well;
// the silent stream takes the mix at the same pace the rest of the time, so that the clients' clocks keep running.
// Everything but the callbacks of the streams runs on the control thread, which is that of the event loop.
pub struct PlaybackStreamMixer {
    weak_self: LoopBoundWeak<PlaybackStreamMixer>,
    event_loop: EventLoopHandle,
    configuration: MixerConfiguration,
    state: Arc<MixState>,

    // None while the stream is opening.
    device: RefCell<Option<Device>>,
    device_ready_callbacks: RefCell<Vec<DeviceReadyCallback>>,
    device_is_playing: Cell<bool>,
    // Changes with every device and every request to play or suspend it.
    device_state_generation: Cell<u64>,
    silent_stream_is_playing: Cell<bool>,

    next_client_id: Cell<MixerClientId>,
    active_client_count: Cell<usize>,
    drain_timers: RefCell<HashMap<MixerClientId, Timer>>,

    audible_groups: RefCell<HashSet<PlaybackGroupId>>,
    // Runs when the earliest audible group's smoothing would pass, which the device need not be playing for.
    audibility_timer: Timer,
}

impl PlaybackStreamMixer {
    // The device stream opens suspended through the factory.
    pub fn create(event_loop: EventLoopHandle, configuration: MixerConfiguration) -> Rc<Self> {
        let mixer = Rc::new_cyclic(|mixer: &Weak<Self>| {
            let weak_self = LoopBoundWeak::new(event_loop.clone(), mixer.clone());
            let audibility_timer = Timer::create_single_shot(event_loop.clone(), Duration::zero(), {
                let mixer = weak_self.clone();
                move || {
                    if let Some(mixer) = mixer.upgrade() {
                        mixer.expire_audibility();
                    }
                }
            });
            Self {
                state: Arc::new(MixState::new(
                    OwnerLoopWeak::new(event_loop.clone(), mixer.clone()),
                    configuration.silence_before_releasing_device,
                )),
                weak_self,
                event_loop,
                configuration,
                device: RefCell::new(None),
                device_ready_callbacks: RefCell::new(Vec::new()),
                device_is_playing: Cell::new(false),
                device_state_generation: Cell::new(0),
                silent_stream_is_playing: Cell::new(false),
                next_client_id: Cell::new(1),
                active_client_count: Cell::new(0),
                drain_timers: RefCell::new(HashMap::new()),
                audible_groups: RefCell::new(HashSet::new()),
                audibility_timer,
            }
        });
        mixer.open_device_stream();
        mixer
    }

    fn open_device_stream(&self) {
        let mixer = self.weak_self.clone();
        let state = self.state.clone();
        (self.configuration.device_stream_factory)(
            Arc::new(move |buffer, buffer_starts_playing_at| {
                state.mix_into(buffer, buffer_starts_playing_at, Output::Device);
            }),
            Box::new(move |stream| {
                if let Some(mixer) = mixer.upgrade() {
                    mixer.device_stream_opened(stream);
                }
            }),
        );
    }

    fn device_stream_opened(&self, stream: Arc<dyn OutputStream>) {
        let sample_specification = stream.sample_specification();
        let mixer = self.weak_self.clone();
        stream.set_on_lost(Some(Box::new(move || {
            if let Some(mixer) = mixer.upgrade() {
                mixer.device_stream_lost();
            }
        })));
        let silent_stream = self.configuration.silent_stream_factory.as_ref().map(|factory| {
            let state = self.state.clone();
            factory(
                sample_specification,
                Arc::new(move |buffer, buffer_starts_playing_at| {
                    state.mix_into(buffer, buffer_starts_playing_at, Output::Silent);
                }),
            )
        });
        self.state.device_opened(sample_specification, silent_stream.is_some());
        self.device.replace(Some(Device { stream, silent_stream }));
        self.run_device_ready_callbacks();
    }

    fn device_stream_lost(&self) {
        let lost_device = self.device.take();
        self.device_state_generation
            .set(self.device_state_generation.get().wrapping_add(1));
        self.device_is_playing.set(false);
        self.silent_stream_is_playing.set(false);
        self.active_client_count.set(0);
        self.drain_timers.take();
        let settled_drains = self.state.remove_every_client();
        drop(lost_device);
        self.report_every_group_inaudible();

        self.open_device_stream();
        for completion in settled_drains {
            completion();
        }
        (self.configuration.on_device_lost)();
    }

    // Runs once the device stream is open; at once if it is already.
    pub fn when_device_ready(&self, callback: DeviceReadyCallback) {
        self.device_ready_callbacks.borrow_mut().push(callback);
        self.run_device_ready_callbacks();
    }

    fn run_device_ready_callbacks(&self) {
        let Some(sample_specification) = self.device_sample_specification() else {
            return;
        };
        for callback in self.device_ready_callbacks.take() {
            callback(sample_specification);
        }
    }

    pub fn device_sample_specification(&self) -> Option<SampleSpecification> {
        self.device
            .borrow()
            .as_ref()
            .map(|device| device.stream.sample_specification())
    }

    pub fn device_target_latency_ms(&self) -> u32 {
        self.configuration.device_target_latency_ms
    }

    pub fn allocate_client_id(&self) -> MixerClientId {
        let id = self.next_client_id.get();
        self.next_client_id.set(id.wrapping_add(1));
        id
    }

    // Rings must be in the device format. A client is mixed only while its group is authorized and unmuted; otherwise, and
    // while it has no group, its frames are consumed into nothing.
    pub fn add_client(
        &self,
        id: MixerClientId,
        ring: SharedAudioFrameRingReader,
        gain: f32,
        group: Option<PlaybackGroupId>,
    ) {
        let sample_specification = self.device_sample_specification().expect("the device is open");
        assert!(ring.sample_rate() == sample_specification.sample_rate());
        assert!(ring.channel_count() == u32::from(sample_specification.channel_count()));
        self.state.add_client(id, Client::new(ring, gain, group));
    }

    pub fn set_client_group(&self, id: MixerClientId, group: Option<PlaybackGroupId>) {
        self.state.with_client(id, |client| client.group = group);
    }

    pub fn set_client_gain(&self, id: MixerClientId, gain: f32) {
        self.state.with_client(id, |client| client.gain = gain);
    }

    pub fn set_group_authorization(&self, group: PlaybackGroupId, authorization: PlaybackGroupAuthorization) {
        self.state.set_group_authorization(group, authorization);
        if authorization == PlaybackGroupAuthorization::Unauthorized {
            self.report_group_inaudible(group);
        }
    }

    pub fn set_group_mute_state(&self, group: PlaybackGroupId, mute_state: PlaybackGroupMuteState) {
        self.state.set_group_mute_state(group, mute_state);
    }

    pub fn remove_client(&self, id: MixerClientId) {
        if let Some(client) = self.state.remove_client(id) {
            self.finish_change(client.state, ClientState::Suspended, client.drain_completions);
        }
    }

    pub fn resume_client(&self, id: MixerClientId) {
        self.change_client(id, ClientState::Playing, |_| {});
    }

    pub fn discard_client(&self, id: MixerClientId) {
        self.change_client(id, ClientState::Suspended, |client| {
            client.ring.discard_all();
            client
                .ring
                .publish_consumption(MonotonicTime::now().nanoseconds(), false);
        });
    }

    // Any drain of the client is made moot by the new state.
    fn change_client(&self, id: MixerClientId, new_state: ClientState, change: impl FnOnce(&mut Client)) {
        let changed = self.state.with_client(id, |client| {
            change(client);
            let old_state = std::mem::replace(&mut client.state, new_state);
            (old_state, std::mem::take(&mut client.drain_completions))
        });
        if let Some((old_state, moot_drains)) = changed {
            self.finish_change(old_state, new_state, moot_drains);
        }
    }

    fn finish_change(&self, old_state: ClientState, new_state: ClientState, moot_drains: Vec<DrainCompletion>) {
        match (old_state == ClientState::Suspended, new_state == ClientState::Suspended) {
            (true, false) => self.client_became_active(),
            (false, true) => self.client_became_inactive(),
            _ => {}
        }
        for completion in moot_drains {
            completion();
        }
    }

    pub fn drain_client(&self, id: MixerClientId, on_drained: DrainCompletion) {
        let already_suspended = self.state.with_client(id, |client| match client.state {
            ClientState::Suspended => Some(on_drained),
            ClientState::Playing | ClientState::Draining | ClientState::Drained => {
                if client.state == ClientState::Playing {
                    client.state = ClientState::Draining;
                }
                client.drain_completions.push(on_drained);
                None
            }
        });
        if let Some(Some(on_drained)) = already_suspended {
            on_drained();
        }
    }

    pub fn has_clients(&self) -> bool {
        self.state.has_clients()
    }

    pub fn active_client_count(&self) -> usize {
        self.active_client_count.get()
    }

    fn client_became_active(&self) {
        self.active_client_count
            .set(self.active_client_count.get().wrapping_add(1));
        if self.active_client_count.get() != 1 {
            return;
        }
        // The silent stream takes the mix until it is found to be audible, so that the device is never played for clients
        // that are not heard. A device that failed to play gets another chance each time playback starts.
        self.state.return_to_silent_stream(false);
        self.update_playing_output();
    }

    fn client_became_inactive(&self) {
        let active_client_count = self
            .active_client_count
            .get()
            .checked_sub(1)
            .expect("a client was active");
        self.active_client_count.set(active_client_count);
        if active_client_count == 0 {
            self.update_playing_output();
        }
    }

    // Plays the output the mix asks for while a client is active, and neither otherwise.
    fn update_playing_output(&self) {
        let (stream, silent_stream) = match &*self.device.borrow() {
            Some(device) => (device.stream.clone(), device.silent_stream.clone()),
            None => return,
        };
        let playing_output = (self.active_client_count.get() > 0).then(|| self.state.output());
        let device_should_play = playing_output == Some(Output::Device);
        let silent_stream_should_play = playing_output == Some(Output::Silent);

        if let Some(silent_stream) = silent_stream
            && self.silent_stream_is_playing.replace(silent_stream_should_play) != silent_stream_should_play
        {
            let warn_of_failure = Box::new(|result: Result<(), Error>| {
                if let Err(error) = result {
                    ak::warnln!("Unexpected error while changing the state of the mixer's silent stream: {error}");
                }
            });
            if silent_stream_should_play {
                silent_stream.resume(warn_of_failure);
            } else {
                silent_stream.drain_and_suspend(warn_of_failure);
            }
        }

        if self.device_is_playing.replace(device_should_play) == device_should_play {
            return;
        }
        // A resume that fails after the device has been suspended or resumed again says nothing about the device now.
        let generation = self.device_state_generation.get().wrapping_add(1);
        self.device_state_generation.set(generation);
        if !device_should_play {
            stream.drain_and_suspend(Box::new(|result| {
                if let Err(error) = result {
                    ak::warnln!("Unexpected error while suspending the mixer's device stream: {error}");
                }
            }));
            return;
        }
        let mixer = self.state.mixer.clone();
        stream.resume(Box::new(move |result| {
            if let Err(error) = result {
                ak::warnln!("Unexpected error while resuming the mixer's device stream: {error}");
                mixer.post(move |mixer| {
                    if mixer.device_state_generation.get() == generation {
                        mixer.device_failed_to_resume();
                    }
                });
            }
        }));
    }

    fn device_failed_to_resume(&self) {
        // A device that cannot play would leave the clients' clocks stopped, so the silent stream takes over for good.
        if self.state.return_to_silent_stream(true) {
            self.update_playing_output();
        }
    }

    // The ring ran empty; the drain is done once the device has played what it took.
    fn finish_drain_once_played(&self, id: MixerClientId, played_at: MonotonicTime) {
        let remaining = played_at - MonotonicTime::now();
        if remaining <= Duration::zero() {
            self.finish_drain(id);
            return;
        }
        let mixer = self.weak_self.clone();
        let timer = Timer::create_single_shot(self.event_loop.clone(), remaining, move || {
            if let Some(mixer) = mixer.upgrade() {
                let timer = mixer.drain_timers.borrow_mut().remove(&id);
                drop(timer);
                mixer.finish_drain(id);
            }
        });
        timer.start();
        self.drain_timers.borrow_mut().insert(id, timer);
    }

    fn finish_drain(&self, id: MixerClientId) {
        let is_drained = self
            .state
            .with_client(id, |client| client.state == ClientState::Drained)
            .unwrap_or(false);
        if is_drained {
            self.change_client(id, ClientState::Suspended, |_| {});
        }
    }

    fn group_became_audible(&self, group: PlaybackGroupId) {
        // The group may have been revoked since it was heard.
        if !self.state.group_counts_as_audible(group) || !self.audible_groups.borrow_mut().insert(group) {
            return;
        }
        (self.configuration.on_group_audibility_changed)(group, Audibility::Audible);
        self.expire_audibility();
    }

    fn expire_audibility(&self) {
        let now = MonotonicTime::now();
        let (expired_groups, next_expiry) = self
            .state
            .expire_audibility(now, self.configuration.audibility_smoothing);
        for group in expired_groups {
            self.report_group_inaudible(group);
        }
        if let Some(next_expiry) = next_expiry {
            self.audibility_timer.restart_with_interval(next_expiry - now);
        }
    }

    fn report_group_inaudible(&self, group: PlaybackGroupId) {
        let was_audible = self.audible_groups.borrow_mut().remove(&group);
        if was_audible {
            (self.configuration.on_group_audibility_changed)(group, Audibility::Inaudible);
        }
    }

    pub fn report_every_group_inaudible(&self) {
        self.state.forget_audibility();
        self.audibility_timer.stop();
        for group in self.audible_groups.take() {
            (self.configuration.on_group_audibility_changed)(group, Audibility::Inaudible);
        }
    }
}

impl Drop for PlaybackStreamMixer {
    fn drop(&mut self) {
        if let Some(device) = self.device.get_mut() {
            device.stream.set_on_lost(None);
        }
    }
}
