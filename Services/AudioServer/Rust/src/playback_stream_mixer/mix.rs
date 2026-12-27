/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::{DrainCompletion, MixerClientId, PlaybackGroupAuthorization, PlaybackGroupMuteState, PlaybackStreamMixer};
use ak::time::{Duration, MonotonicTime};
use libaudio_rust::playback_group_id::PlaybackGroupId;
use libaudio_rust::sample_specification::SampleSpecification;
use libaudio_rust::shared_audio_frame_ring::SharedAudioFrameRingReader;
use libcore_rust::event_loop_handle::OwnerLoopWeak;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard};

// The peak, about -72 dBFS, at which an authorized group's combined sound counts as audible, after its streams' gain
// and whether or not the group is muted.
const AUDIBLE_PEAK: f32 = 1.0 / 4096.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClientState {
    Suspended,
    Playing,
    Draining,
    // The ring ran empty; the client stays active until the device has played what it took.
    Drained,
}

// The stream that takes the mix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Output {
    Device,
    Silent,
}

pub(super) struct Client {
    pub(super) ring: SharedAudioFrameRingReader,
    pub(super) gain: f32,
    pub(super) group: Option<PlaybackGroupId>,
    pub(super) state: ClientState,
    pub(super) drain_completions: Vec<DrainCompletion>,
    // When the device will have played the last frame consumed from this ring.
    played_at: MonotonicTime,
    // The silent stream took frames from this ring that the device has yet to play.
    awaits_device: bool,
    // How the client took part in the current mix, if it did.
    part_in_mix: Option<PartInMix>,
}

struct PartInMix {
    consumed_frames: bool,
    is_playing: bool,
}

impl Client {
    pub(super) fn new(ring: SharedAudioFrameRingReader, gain: f32, group: Option<PlaybackGroupId>) -> Self {
        Self {
            ring,
            gain,
            group,
            state: ClientState::Suspended,
            drain_completions: Vec::new(),
            played_at: MonotonicTime::default(),
            awaits_device: false,
            part_in_mix: None,
        }
    }
}

// The combined sound of an authorized group's streams in the current device buffer, and its peak.
#[derive(Default)]
struct GroupMix {
    samples: Vec<f32>,
    has_samples: bool,
    peak: f32,
}

#[derive(Default)]
struct Groups {
    authorized: BTreeSet<PlaybackGroupId>,
    muted: BTreeSet<PlaybackGroupId>,
    mixes: BTreeMap<PlaybackGroupId, GroupMix>,
    // When the device plays the last buffer in which each group was heard, while it still counts as audible.
    audible_until: BTreeMap<PlaybackGroupId, MonotonicTime>,
}

struct Mix {
    clients: BTreeMap<MixerClientId, Client>,
    groups: Groups,

    silence_before_releasing_device: Duration,
    // The device is the only output unless there is a silent stream to take its place.
    has_silent_stream: bool,
    device_is_unusable: bool,
    output: Output,
    sample_rate: u32,
    channel_count: usize,
    // When the device plays the last buffer whose mix was audible.
    output_audible_until: MonotonicTime,
    // The audible mix the silent stream took before the device took over, which the device plays first.
    mix_for_device: Vec<f32>,
}

// What the control thread has to do about a mix.
#[derive(Default)]
struct MixOutcome {
    output_changed: bool,
    drained_clients: Vec<(MixerClientId, MonotonicTime)>,
    newly_audible_groups: Vec<PlaybackGroupId>,
}

// Shared with the callbacks of the streams, which may still be running while the mixer is torn down.
pub(super) struct MixState {
    pub(super) mixer: OwnerLoopWeak<PlaybackStreamMixer>,
    mix: Mutex<Mix>,
}

fn peak_of(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0, |peak, sample| peak.max(sample.abs()))
}

impl MixState {
    pub(super) fn new(mixer: OwnerLoopWeak<PlaybackStreamMixer>, silence_before_releasing_device: Duration) -> Self {
        Self {
            mixer,
            mix: Mutex::new(Mix {
                clients: BTreeMap::new(),
                groups: Groups::default(),
                silence_before_releasing_device,
                has_silent_stream: false,
                device_is_unusable: false,
                output: Output::Device,
                sample_rate: 0,
                channel_count: 0,
                output_audible_until: MonotonicTime::default(),
                mix_for_device: Vec::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Mix> {
        self.mix.lock().unwrap()
    }

    pub(super) fn device_opened(&self, sample_specification: SampleSpecification, has_silent_stream: bool) {
        let mut mix = self.lock();
        mix.has_silent_stream = has_silent_stream;
        mix.device_is_unusable = false;
        // The device only becomes the output once a mix has been found to be audible.
        mix.output = if has_silent_stream {
            Output::Silent
        } else {
            Output::Device
        };
        mix.sample_rate = sample_specification.sample_rate();
        mix.channel_count = usize::from(sample_specification.channel_count());
        mix.mix_for_device.clear();
    }

    pub(super) fn output(&self) -> Output {
        self.lock().output
    }

    // Does nothing, and says so, if the device is the only output.
    pub(super) fn return_to_silent_stream(&self, device_is_unusable: bool) -> bool {
        let mut mix = self.lock();
        if !mix.has_silent_stream {
            return false;
        }
        mix.device_is_unusable = device_is_unusable;
        mix.output = Output::Silent;
        mix.mix_for_device.clear();
        true
    }

    pub(super) fn add_client(&self, id: MixerClientId, client: Client) {
        let replaced_client = self.lock().clients.insert(id, client);
        assert!(replaced_client.is_none());
    }

    pub(super) fn with_client<R>(&self, id: MixerClientId, callback: impl FnOnce(&mut Client) -> R) -> Option<R> {
        self.lock().clients.get_mut(&id).map(callback)
    }

    pub(super) fn remove_client(&self, id: MixerClientId) -> Option<Client> {
        self.lock().clients.remove(&id)
    }

    // Returns what waits for the drains of the clients.
    pub(super) fn remove_every_client(&self) -> Vec<DrainCompletion> {
        let clients = {
            let mut mix = self.lock();
            mix.groups.mixes.clear();
            std::mem::take(&mut mix.clients)
        };
        clients
            .into_values()
            .flat_map(|client| client.drain_completions)
            .collect()
    }

    pub(super) fn has_clients(&self) -> bool {
        !self.lock().clients.is_empty()
    }

    pub(super) fn set_group_authorization(&self, group: PlaybackGroupId, authorization: PlaybackGroupAuthorization) {
        let groups = &mut self.lock().groups;
        match authorization {
            PlaybackGroupAuthorization::Authorized => {
                groups.authorized.insert(group);
            }
            PlaybackGroupAuthorization::Unauthorized => {
                groups.authorized.remove(&group);
                groups.mixes.remove(&group);
                groups.audible_until.remove(&group);
            }
        }
    }

    pub(super) fn set_group_mute_state(&self, group: PlaybackGroupId, mute_state: PlaybackGroupMuteState) {
        let groups = &mut self.lock().groups;
        match mute_state {
            PlaybackGroupMuteState::Muted => groups.muted.insert(group),
            PlaybackGroupMuteState::Unmuted => groups.muted.remove(&group),
        };
    }

    pub(super) fn group_counts_as_audible(&self, group: PlaybackGroupId) -> bool {
        self.lock().groups.audible_until.contains_key(&group)
    }

    pub(super) fn forget_audibility(&self) {
        self.lock().groups.audible_until.clear();
    }

    // Returns the groups that no longer count as audible, and when the next one would not.
    pub(super) fn expire_audibility(
        &self,
        now: MonotonicTime,
        smoothing: Duration,
    ) -> (Vec<PlaybackGroupId>, Option<MonotonicTime>) {
        let audible_until = &mut self.lock().groups.audible_until;
        let expired_groups = audible_until
            .extract_if(.., |_, audible_until| *audible_until + smoothing <= now)
            .map(|(group, _)| group)
            .collect();
        let next_expiry = audible_until
            .values()
            .min()
            .map(|audible_until| *audible_until + smoothing);
        (expired_groups, next_expiry)
    }

    // The stream that is not the current output gets silence and consumes nothing.
    pub(super) fn mix_into(&self, output_buffer: &mut [f32], buffer_starts_playing_at: MonotonicTime, output: Output) {
        output_buffer.fill(0.0);
        let mut outcome = MixOutcome::default();
        {
            let mut mix = self.lock();
            if output != mix.output {
                return;
            }
            mix.mix_into(output_buffer, buffer_starts_playing_at, &mut outcome);
        }

        if outcome.output_changed {
            self.mixer.post(|mixer| mixer.update_playing_output());
        }
        for (id, played_at) in outcome.drained_clients {
            self.mixer
                .post(move |mixer| mixer.finish_drain_once_played(id, played_at));
        }
        for group in outcome.newly_audible_groups {
            self.mixer.post(move |mixer| mixer.group_became_audible(group));
        }
    }
}

impl Mix {
    fn duration_of_frames(&self, frame_count: usize) -> Duration {
        Duration::from_time_units(frame_count as i64, 1, self.sample_rate)
    }

    // The buffer holds silence.
    fn mix_into(
        &mut self,
        output_buffer: &mut [f32],
        output_starts_playing_at: MonotonicTime,
        outcome: &mut MixOutcome,
    ) {
        let mut buffer = output_buffer;
        let mut buffer_starts_playing_at = output_starts_playing_at;
        let mut played_mix_for_device = false;
        if self.output == Output::Device && !self.mix_for_device.is_empty() {
            let sample_count = self.mix_for_device.len().min(buffer.len());
            buffer[..sample_count].copy_from_slice(&self.mix_for_device[..sample_count]);
            self.mix_for_device.drain(..sample_count);
            buffer = &mut buffer[sample_count..];
            buffer_starts_playing_at += self.duration_of_frames(sample_count.checked_div(self.channel_count).unwrap());
            played_mix_for_device = true;
            // The clients are next taken from once what the silent stream took from them has been played.
            if buffer.is_empty() {
                self.output_audible_until = output_starts_playing_at;
                return;
            }
        }

        self.take_from_clients(buffer.len(), buffer_starts_playing_at, outcome);
        let output_peak = self.groups.play_into(buffer, buffer_starts_playing_at, outcome);

        if self.has_silent_stream {
            // Groups that are audible on their own may still cancel each other out.
            let mix_is_audible = output_peak >= AUDIBLE_PEAK || played_mix_for_device;
            if mix_is_audible {
                self.output_audible_until = output_starts_playing_at;
            }
            match self.output {
                Output::Silent if mix_is_audible && !self.device_is_unusable => {
                    self.hand_over_to_device(buffer, outcome);
                }
                Output::Device
                    if !mix_is_audible
                        && output_starts_playing_at - self.output_audible_until
                            >= self.silence_before_releasing_device =>
                {
                    self.output = Output::Silent;
                    outcome.output_changed = true;
                }
                Output::Device | Output::Silent => {}
            }
        }

        // The clients' consumption is published once the output is known, as it is not played if the device takes over.
        for client in self.clients.values_mut() {
            if let Some(part_in_mix) = client.part_in_mix.take() {
                client
                    .ring
                    .publish_consumption(client.played_at.nanoseconds(), part_in_mix.is_playing);
            }
        }
    }

    // Mixes each active client into its group's mix.
    fn take_from_clients(
        &mut self,
        sample_count: usize,
        buffer_starts_playing_at: MonotonicTime,
        outcome: &mut MixOutcome,
    ) {
        for group_mix in self.groups.mixes.values_mut() {
            group_mix.has_samples = false;
        }

        let sample_rate = self.sample_rate;
        for (id, client) in &mut self.clients {
            if matches!(client.state, ClientState::Suspended | ClientState::Drained) {
                continue;
            }
            let playing_group = client.group.filter(|group| self.groups.authorized.contains(group));
            let consumed_frame_count = if let Some(group) = playing_group {
                let group_mix = self.groups.mixes.entry(group).or_default();
                if !group_mix.has_samples {
                    group_mix.samples.clear();
                    group_mix.samples.resize(sample_count, 0.0);
                    group_mix.has_samples = true;
                }
                client.ring.pop_mixing_into(&mut group_mix.samples, client.gain)
            } else {
                client
                    .ring
                    .discard(sample_count.checked_div(self.channel_count).unwrap())
            };
            if consumed_frame_count > 0 {
                client.played_at =
                    buffer_starts_playing_at + Duration::from_time_units(consumed_frame_count as i64, 1, sample_rate);
            }
            if std::mem::take(&mut client.awaits_device) {
                // What the silent stream took from this client has been played by now, and no earlier.
                client.played_at = client.played_at.max(buffer_starts_playing_at);
            }
            if client.state == ClientState::Draining && client.ring.frames_available() == 0 {
                client.state = ClientState::Drained;
                outcome.drained_clients.push((*id, client.played_at));
            }
            client.part_in_mix = Some(PartInMix {
                consumed_frames: consumed_frame_count > 0,
                is_playing: client.state == ClientState::Playing && consumed_frame_count > 0,
            });
        }
    }

    // The device plays what was taken here first, so that the start of the sound is not lost.
    fn hand_over_to_device(&mut self, mixed_samples: &[f32], outcome: &mut MixOutcome) {
        self.mix_for_device.extend_from_slice(mixed_samples);
        self.output = Output::Device;
        outcome.output_changed = true;
        // The clients taken from here are not played, or drained, before the device has played this mix.
        // Their clocks hold until then, rather than run ahead of what is heard while the device starts.
        for (id, client) in &mut self.clients {
            let Some(part_in_mix) = &mut client.part_in_mix else {
                continue;
            };
            if !part_in_mix.consumed_frames {
                continue;
            }
            client.awaits_device = true;
            part_in_mix.is_playing = false;
            if client.state == ClientState::Drained {
                client.state = ClientState::Draining;
                outcome.drained_clients.retain(|(drained, _)| drained != id);
            }
        }
    }
}

impl Groups {
    // Adds the mixes of the unmuted groups to the buffer, and returns the peak of their sum before it is clipped.
    fn play_into(
        &mut self,
        buffer: &mut [f32],
        buffer_starts_playing_at: MonotonicTime,
        outcome: &mut MixOutcome,
    ) -> f32 {
        // A group is heard unless it is muted, and measured either way.
        let mut an_unmuted_group_is_audible = false;
        for (group, group_mix) in &mut self.mixes {
            if !group_mix.has_samples {
                continue;
            }
            group_mix.peak = peak_of(&group_mix.samples);
            if self.muted.contains(group) {
                continue;
            }
            for (mixed, sample) in buffer.iter_mut().zip(&group_mix.samples) {
                *mixed += sample;
            }
            an_unmuted_group_is_audible |= group_mix.peak >= AUDIBLE_PEAK;
        }

        // Unmuted groups too quiet to be audible on their own are all audible while what they play together is, so
        // that sound split between groups is still noticed.
        let output_peak = peak_of(buffer);
        let quiet_groups_are_audible_together = !an_unmuted_group_is_audible && output_peak >= AUDIBLE_PEAK;
        for (group, group_mix) in &self.mixes {
            let is_audible = group_mix.peak >= AUDIBLE_PEAK
                || (quiet_groups_are_audible_together && group_mix.peak > 0.0 && !self.muted.contains(group));
            if group_mix.has_samples
                && is_audible
                && self.audible_until.insert(*group, buffer_starts_playing_at).is_none()
            {
                outcome.newly_audible_groups.push(*group);
            }
        }

        // The mix is clipped to the [-1, 1] that devices play, rather than leaving sound beyond it to each platform.
        for sample in buffer {
            *sample = sample.clamp(-1.0, 1.0);
        }
        output_peak
    }
}
