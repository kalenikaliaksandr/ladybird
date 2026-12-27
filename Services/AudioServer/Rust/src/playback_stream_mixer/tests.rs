/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::*;
use crate::test_support::FakeDevice;
use libaudio_rust::shared_audio_frame_ring::SharedAudioFrameRingWriter;
use libcore_rust::test_support::{ManuallyPumpedEventLoop, TEST_TIME_LIMIT};
use std::sync::atomic::{AtomicUsize, Ordering};

const SAMPLE_RATE: u32 = FakeDevice::SAMPLE_RATE;
const CHANNEL_COUNT: usize = FakeDevice::CHANNEL_COUNT;
const RING_CAPACITY: usize = 1024;
const AUTHORIZED_GROUP: PlaybackGroupId = PlaybackGroupId::new(1);
const OTHER_GROUP: PlaybackGroupId = PlaybackGroupId::new(2);
const THIRD_GROUP: PlaybackGroupId = PlaybackGroupId::new(3);
const THRESHOLD: f32 = 1.0 / 4096.0;
const NEVER_RELEASED: Duration = Duration::from_seconds(3600);

type LatestDevice = Rc<RefCell<Option<Arc<FakeDevice>>>>;

struct AudibilityReport {
    group: PlaybackGroupId,
    audibility: Audibility,
    reported_at: MonotonicTime,
}

struct MixerFixture {
    event_loop: Arc<ManuallyPumpedEventLoop>,
    latest_device: LatestDevice,
    // Only with a duration of silence that releases the device.
    latest_silent_stream: LatestDevice,
    audibility_reports: Rc<RefCell<Vec<AudibilityReport>>>,
    device_loss_count: Rc<Cell<usize>>,
    mixer: Rc<PlaybackStreamMixer>,
}

impl MixerFixture {
    fn create() -> Self {
        Self::create_with(AUDIBILITY_SMOOTHING, None)
    }

    fn create_with_silent_stream(silence_before_releasing_device: Duration) -> Self {
        Self::create_with(AUDIBILITY_SMOOTHING, Some(silence_before_releasing_device))
    }

    fn create_with(audibility_smoothing: Duration, silence_before_releasing_device: Option<Duration>) -> Self {
        let event_loop = ManuallyPumpedEventLoop::create();
        let latest_device = LatestDevice::default();
        let latest_silent_stream = LatestDevice::default();
        let audibility_reports: Rc<RefCell<Vec<AudibilityReport>>> = Rc::default();
        let device_loss_count: Rc<Cell<usize>> = Rc::default();
        let weak_mixer: Rc<RefCell<Weak<PlaybackStreamMixer>>> = Rc::default();
        let mixer = PlaybackStreamMixer::create(
            event_loop.handle(),
            MixerConfiguration {
                device_target_latency_ms: 100,
                device_stream_factory: Box::new({
                    let latest_device = latest_device.clone();
                    move |callback, completion| {
                        let device = FakeDevice::create(callback);
                        *latest_device.borrow_mut() = Some(device.clone());
                        completion(device);
                    }
                }),
                silent_stream_factory: silence_before_releasing_device.map(|_| -> SilentStreamFactory {
                    let latest_silent_stream = latest_silent_stream.clone();
                    Box::new(move |_, callback| {
                        let silent_stream = FakeDevice::create(callback);
                        *latest_silent_stream.borrow_mut() = Some(silent_stream.clone());
                        silent_stream
                    })
                }),
                audibility_smoothing,
                silence_before_releasing_device: silence_before_releasing_device
                    .unwrap_or(SILENCE_BEFORE_RELEASING_DEVICE),
                on_group_audibility_changed: Box::new({
                    let audibility_reports = audibility_reports.clone();
                    move |group, audibility| {
                        audibility_reports.borrow_mut().push(AudibilityReport {
                            group,
                            audibility,
                            reported_at: MonotonicTime::now(),
                        });
                    }
                }),
                on_device_lost: Box::new({
                    let device_loss_count = device_loss_count.clone();
                    let weak_mixer = weak_mixer.clone();
                    move || {
                        device_loss_count.set(device_loss_count.get() + 1);
                        // The clients are gone by the time the owner hears of it.
                        assert!(!weak_mixer.borrow().upgrade().unwrap().has_clients());
                    }
                }),
            },
        );
        weak_mixer.replace(Rc::downgrade(&mixer));
        mixer.set_group_authorization(AUTHORIZED_GROUP, PlaybackGroupAuthorization::Authorized);
        Self {
            event_loop,
            latest_device,
            latest_silent_stream,
            audibility_reports,
            device_loss_count,
            mixer,
        }
    }

    fn device(&self) -> Arc<FakeDevice> {
        self.latest_device.borrow().clone().unwrap()
    }

    fn silent_stream(&self) -> Arc<FakeDevice> {
        self.latest_silent_stream.borrow().clone().unwrap()
    }

    // The client side of a ring, registered with the mixer under the id.
    fn add_client_with(&self, id: MixerClientId, gain: f32, group: Option<PlaybackGroupId>) -> TestClient {
        let writer = SharedAudioFrameRingWriter::create(SAMPLE_RATE, CHANNEL_COUNT as u32, RING_CAPACITY).unwrap();
        let reader = SharedAudioFrameRingReader::map(writer.duplicate_ring().unwrap()).unwrap();
        self.mixer.add_client(id, reader, gain, group);
        TestClient { writer }
    }

    fn add_client(&self, id: MixerClientId) -> TestClient {
        self.add_client_with(id, 1.0, Some(AUTHORIZED_GROUP))
    }

    fn drain_client(&self, id: MixerClientId) -> Arc<AtomicUsize> {
        let completions = Arc::new(AtomicUsize::new(0));
        self.mixer.drain_client(id, {
            let completions = completions.clone();
            Box::new(move || {
                completions.fetch_add(1, Ordering::SeqCst);
            })
        });
        completions
    }

    fn authorize(&self, group: PlaybackGroupId) {
        self.mixer
            .set_group_authorization(group, PlaybackGroupAuthorization::Authorized);
    }

    fn revoke(&self, group: PlaybackGroupId) {
        self.mixer
            .set_group_authorization(group, PlaybackGroupAuthorization::Unauthorized);
    }

    fn mute(&self, group: PlaybackGroupId) {
        self.mixer.set_group_mute_state(group, PlaybackGroupMuteState::Muted);
    }

    fn unmute(&self, group: PlaybackGroupId) {
        self.mixer.set_group_mute_state(group, PlaybackGroupMuteState::Unmuted);
    }

    fn expect_render_of(&self, frame_count: usize, expected: f32) {
        assert_eq!(
            self.device().render(frame_count),
            constant_frames(frame_count, expected)
        );
    }

    // Renders the frames, then hands the control thread whatever the render posted to it.
    fn render_and_report(&self, frame_count: usize) {
        self.device().render(frame_count);
        self.pump();
    }

    fn pump(&self) {
        while self.event_loop.pump() > 0 {}
    }

    fn pump_until(&self, condition: impl FnMut() -> bool) -> bool {
        self.event_loop.pump_until(condition, TEST_TIME_LIMIT)
    }

    fn audibility_reports(&self) -> Vec<(PlaybackGroupId, Audibility)> {
        let reports = self.audibility_reports.borrow();
        reports.iter().map(|report| (report.group, report.audibility)).collect()
    }
}

struct TestClient {
    writer: SharedAudioFrameRingWriter,
}

impl TestClient {
    fn push(&self, frame_count: usize, value: f32) {
        assert_eq!(self.writer.try_push(&constant_frames(frame_count, value)), frame_count);
    }

    fn buffered_frames(&self) -> usize {
        RING_CAPACITY - self.writer.frames_free()
    }

    fn frames_played_at(&self, time: MonotonicTime) -> u64 {
        self.writer.estimate_frames_played(time.nanoseconds())
    }

    // The frames that count as played once the client's clock has had all the time it needs. Frames that are still
    // buffered are among them only if the clock keeps running.
    fn frames_played_in_the_end(&self) -> u64 {
        self.frames_played_at(MonotonicTime::now() + Duration::from_seconds(10))
    }
}

fn constant_frames(frame_count: usize, value: f32) -> Vec<f32> {
    vec![value; frame_count * CHANNEL_COUNT]
}

fn is_drained(completions: &AtomicUsize) -> bool {
    completions.load(Ordering::SeqCst) > 0
}

#[test]
fn device_opens_suspended_and_reports_its_format() {
    let fixture = MixerFixture::create();
    assert!(!fixture.device().is_playing());
    let sample_specification = fixture.mixer.device_sample_specification().unwrap();
    assert_eq!(sample_specification.sample_rate(), SAMPLE_RATE);
    assert_eq!(usize::from(sample_specification.channel_count()), CHANNEL_COUNT);
    assert!(!fixture.mixer.has_clients());
}

#[test]
fn playing_clients_are_summed_with_their_gain() {
    let fixture = MixerFixture::create();
    let first = fixture.add_client_with(1, 1.0, Some(AUTHORIZED_GROUP));
    let second = fixture.add_client_with(2, 0.5, Some(AUTHORIZED_GROUP));
    first.push(64, 0.25);
    second.push(64, 1.0);

    fixture.mixer.resume_client(1);
    fixture.mixer.resume_client(2);
    fixture.expect_render_of(64, 0.25 + 0.5);
    assert_eq!(first.buffered_frames(), 0);
    assert_eq!(second.buffered_frames(), 0);
}

#[test]
fn clients_outside_an_authorized_group_are_consumed_into_silence() {
    let fixture = MixerFixture::create();
    let authorized = fixture.add_client_with(1, 1.0, Some(AUTHORIZED_GROUP));
    let unauthorized = fixture.add_client_with(2, 1.0, Some(OTHER_GROUP));
    let ungrouped = fixture.add_client_with(3, 1.0, None);
    authorized.push(32, 0.25);
    unauthorized.push(32, 1.0);
    ungrouped.push(32, 1.0);

    for id in 1..=3 {
        fixture.mixer.resume_client(id);
    }
    fixture.expect_render_of(32, 0.25);
    // They play on unheard, at the device's pace.
    assert_eq!(unauthorized.buffered_frames(), 0);
    assert_eq!(ungrouped.buffered_frames(), 0);
}

#[test]
fn a_group_is_heard_from_the_render_after_its_authorization_until_its_revocation() {
    let fixture = MixerFixture::create();
    fixture.add_client_with(1, 1.0, Some(OTHER_GROUP)).push(96, 1.0);
    fixture.mixer.resume_client(1);

    fixture.expect_render_of(32, 0.0);
    fixture.authorize(OTHER_GROUP);
    fixture.expect_render_of(32, 1.0);
    fixture.revoke(OTHER_GROUP);
    fixture.expect_render_of(32, 0.0);
}

#[test]
fn a_client_moved_to_another_group_is_heard_as_part_of_it() {
    let fixture = MixerFixture::create();
    fixture.add_client_with(1, 1.0, Some(OTHER_GROUP)).push(96, 1.0);
    fixture.mixer.resume_client(1);

    fixture.expect_render_of(32, 0.0);
    fixture.mixer.set_client_group(1, Some(AUTHORIZED_GROUP));
    fixture.expect_render_of(32, 1.0);
    fixture.mixer.set_client_group(1, None);
    fixture.expect_render_of(32, 0.0);
}

#[test]
fn a_muted_group_is_consumed_into_silence_until_it_is_unmuted() {
    let fixture = MixerFixture::create();
    let client = fixture.add_client(1);
    client.push(64, 1.0);
    fixture.mixer.resume_client(1);

    fixture.mute(AUTHORIZED_GROUP);
    fixture.expect_render_of(32, 0.0);
    assert_eq!(client.buffered_frames(), 32);
    fixture.unmute(AUTHORIZED_GROUP);
    fixture.expect_render_of(32, 1.0);
}

#[test]
fn muting_and_authorizing_a_group_are_independent() {
    let fixture = MixerFixture::create();
    fixture.add_client_with(1, 1.0, Some(OTHER_GROUP)).push(128, 1.0);
    fixture.mixer.resume_client(1);

    // Authorizing a muted group leaves it muted.
    fixture.mute(OTHER_GROUP);
    fixture.authorize(OTHER_GROUP);
    fixture.expect_render_of(32, 0.0);
    fixture.unmute(OTHER_GROUP);
    fixture.expect_render_of(32, 1.0);

    // Unmuting a revoked group leaves it unauthorized.
    fixture.revoke(OTHER_GROUP);
    fixture.mute(OTHER_GROUP);
    fixture.unmute(OTHER_GROUP);
    fixture.expect_render_of(32, 0.0);
}

#[test]
fn suspended_clients_are_not_consumed() {
    let fixture = MixerFixture::create();
    let playing = fixture.add_client(1);
    let suspended = fixture.add_client(2);
    playing.push(32, 1.0);
    suspended.push(32, 1.0);

    fixture.mixer.resume_client(1);
    fixture.expect_render_of(32, 1.0);
    assert_eq!(playing.buffered_frames(), 0);
    assert_eq!(suspended.buffered_frames(), 32);
}

#[test]
fn starved_client_leaves_silence_and_stops_its_clock() {
    let fixture = MixerFixture::create();
    let client = fixture.add_client(1);
    client.push(16, 1.0);
    fixture.mixer.resume_client(1);

    let expected = [constant_frames(16, 1.0), constant_frames(16, 0.0)].concat();
    assert_eq!(fixture.device().render(32), expected);

    // Nothing is left to consume, so the clock stands at what was, whatever is pushed after the callback.
    fixture.device().render(32);
    client.push(16, 1.0);
    assert_eq!(client.frames_played_in_the_end(), 16);
}

#[test]
fn a_clients_clock_runs_on_while_it_plays() {
    let fixture = MixerFixture::create();
    let client = fixture.add_client(1);
    client.push(16, 1.0);
    fixture.mixer.resume_client(1);
    fixture.device().render(32);
    client.push(16, 1.0);
    assert_eq!(client.frames_played_in_the_end(), 32);
}

#[test]
fn frames_count_as_played_when_the_device_plays_them() {
    let fixture = MixerFixture::create();
    let latency = Duration::from_milliseconds(100);
    fixture.device().state().latency = latency;
    let client = fixture.add_client(1);
    client.push(32, 1.0);
    fixture.mixer.resume_client(1);

    let before_render = MonotonicTime::now();
    fixture.device().render(32);
    let after_render = MonotonicTime::now();

    // The device holds 100 ms ahead of this buffer, so the 32 frames have played once the latency and the buffer
    // have passed.
    let buffer_duration = Duration::from_time_units(32, 1, SAMPLE_RATE);
    assert_eq!(client.frames_played_at(before_render + latency), 0);
    assert_eq!(client.frames_played_at(after_render + latency + buffer_duration), 32);
}

#[test]
fn drain_completes_only_once_the_device_has_played_the_tail() {
    let fixture = MixerFixture::create();
    fixture.device().state().latency = Duration::from_milliseconds(60);
    fixture.add_client(1).push(32, 1.0);
    fixture.mixer.resume_client(1);

    let completions = fixture.drain_client(1);
    let emptied_at = MonotonicTime::now();
    fixture.render_and_report(32);
    // The ring is empty, but the device still has to play those frames out.
    assert!(!is_drained(&completions));
    assert_eq!(fixture.mixer.active_client_count(), 1);
    assert!(fixture.pump_until(|| is_drained(&completions)));
    assert!(MonotonicTime::now() - emptied_at >= Duration::from_milliseconds(55));
    assert_eq!(fixture.mixer.active_client_count(), 0);
}

#[test]
fn device_plays_only_while_a_client_is_active() {
    let fixture = MixerFixture::create();
    let _client = fixture.add_client(1);
    assert_eq!(fixture.device().state().resume_count, 0);

    fixture.mixer.resume_client(1);
    assert!(fixture.device().is_playing());
    assert_eq!(fixture.device().state().resume_count, 1);
    assert_eq!(fixture.mixer.active_client_count(), 1);

    // A second active client does not resume the device again.
    let _other = fixture.add_client(2);
    fixture.mixer.resume_client(2);
    assert_eq!(fixture.device().state().resume_count, 1);
    assert_eq!(fixture.mixer.active_client_count(), 2);

    fixture.mixer.discard_client(2);
    assert!(fixture.device().is_playing());
    fixture.mixer.discard_client(1);
    assert!(!fixture.device().is_playing());
    assert_eq!(fixture.device().state().drain_count, 1);
    assert_eq!(fixture.mixer.active_client_count(), 0);

    // Resuming again reopens.
    fixture.mixer.resume_client(1);
    assert!(fixture.device().is_playing());
    assert_eq!(fixture.device().state().resume_count, 2);
}

#[test]
fn drain_completes_once_the_ring_has_played_out() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(48, 1.0);
    fixture.mixer.resume_client(1);

    let completions = fixture.drain_client(1);
    fixture.pump();
    assert!(!is_drained(&completions));
    assert!(fixture.device().is_playing());

    // The first callback takes 32 of the 48 frames: still draining.
    fixture.expect_render_of(32, 1.0);
    fixture.pump();
    assert!(!is_drained(&completions));

    // The second takes the remaining 16 and completes the drain once they have played; the device then goes idle.
    let expected = [constant_frames(16, 1.0), constant_frames(16, 0.0)].concat();
    assert_eq!(fixture.device().render(32), expected);
    assert!(fixture.pump_until(|| is_drained(&completions)));
    assert_eq!(fixture.mixer.active_client_count(), 0);
    assert!(!fixture.device().is_playing());
}

#[test]
fn losing_the_device_removes_every_client_and_opens_another() {
    let fixture = MixerFixture::create();
    let _playing = fixture.add_client(1);
    fixture.mixer.resume_client(1);
    let draining = fixture.add_client(2);
    draining.push(32, 1.0);
    fixture.mixer.resume_client(2);
    let completions = fixture.drain_client(2);
    let _suspended = fixture.add_client(3);
    assert!(fixture.device().is_playing());

    let lost_device = fixture.device();
    lost_device.lose_output();
    assert_eq!(fixture.device_loss_count.get(), 1);
    assert!(is_drained(&completions));
    assert!(!fixture.mixer.has_clients());
    assert_eq!(fixture.mixer.active_client_count(), 0);

    // The replacement opens suspended, and new clients play on it.
    assert!(!Arc::ptr_eq(&fixture.device(), &lost_device));
    assert!(!fixture.device().is_playing());
    assert!(fixture.mixer.device_sample_specification().is_some());
    fixture.add_client(4).push(32, 0.5);
    fixture.mixer.resume_client(4);
    assert!(fixture.device().is_playing());
    fixture.expect_render_of(32, 0.5);
}

#[test]
fn draining_a_suspended_client_completes_at_once() {
    let fixture = MixerFixture::create();
    let _client = fixture.add_client(1);
    assert!(is_drained(&fixture.drain_client(1)));
    assert!(!fixture.device().is_playing());
}

#[test]
fn resuming_during_a_drain_cancels_it_and_completes_the_request() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(16, 1.0);
    fixture.mixer.resume_client(1);

    let completions = fixture.drain_client(1);
    fixture.mixer.resume_client(1);
    assert_eq!(completions.load(Ordering::SeqCst), 1);

    // The client keeps playing; the callback now consumes its frames without finishing a drain.
    fixture.render_and_report(32);
    assert_eq!(completions.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.mixer.active_client_count(), 1);
    assert!(fixture.device().is_playing());
}

#[test]
fn discarding_during_a_drain_completes_the_request() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(16, 1.0);
    fixture.mixer.resume_client(1);

    let completions = fixture.drain_client(1);
    fixture.mixer.discard_client(1);
    assert_eq!(completions.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.mixer.active_client_count(), 0);
    assert!(!fixture.device().is_playing());
}

#[test]
fn discard_drops_buffered_frames() {
    let fixture = MixerFixture::create();
    let client = fixture.add_client(1);
    client.push(100, 1.0);
    fixture.mixer.resume_client(1);
    fixture.mixer.discard_client(1);
    assert_eq!(client.buffered_frames(), 0);
    assert_eq!(client.writer.frames_written(), 100);
    fixture.expect_render_of(32, 0.0);
}

#[test]
fn removing_an_active_client_releases_the_device() {
    let fixture = MixerFixture::create();
    let _client = fixture.add_client(1);
    fixture.mixer.resume_client(1);
    assert!(fixture.device().is_playing());
    fixture.mixer.remove_client(1);
    assert!(!fixture.device().is_playing());
    assert!(!fixture.mixer.has_clients());
}

#[test]
fn gain_changes_apply_to_the_next_callback() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(64, 1.0);
    fixture.mixer.resume_client(1);
    fixture.mixer.set_client_gain(1, 0.25);
    fixture.expect_render_of(64, 0.25);
}

#[test]
fn the_mix_is_clipped_to_what_devices_play() {
    let fixture = MixerFixture::create();
    let first = fixture.add_client(1);
    let second = fixture.add_client(2);
    fixture.mixer.resume_client(1);
    fixture.mixer.resume_client(2);

    let expect_mix = |first_sample, second_sample, expected| {
        first.push(64, first_sample);
        second.push(64, second_sample);
        fixture.expect_render_of(64, expected);
    };
    expect_mix(0.75, 0.75, 1.0);
    expect_mix(-0.75, -0.75, -1.0);
    expect_mix(0.25, 0.5, 0.75);

    // Sound beyond the range can still be cancelled out by the rest of the mix.
    expect_mix(1.5, -1.0, 0.5);
}

#[test]
fn resuming_a_client_whose_ring_ran_empty_does_not_count_it_twice() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(16, 1.0);
    fixture.mixer.resume_client(1);

    let completions = fixture.drain_client(1);
    // The callback empties the ring, but its completion has not reached the control thread yet.
    fixture.device().render(32);
    fixture.mixer.resume_client(1);
    assert!(is_drained(&completions));
    fixture.pump();
    assert_eq!(fixture.mixer.active_client_count(), 1);

    fixture.mixer.discard_client(1);
    assert_eq!(fixture.mixer.active_client_count(), 0);
    assert!(!fixture.device().is_playing());
}

#[test]
fn discarding_a_client_whose_ring_ran_empty_stops_the_device() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(16, 1.0);
    fixture.mixer.resume_client(1);

    let completions = fixture.drain_client(1);
    fixture.device().render(32);
    fixture.mixer.discard_client(1);
    assert!(is_drained(&completions));
    fixture.pump();
    assert_eq!(fixture.mixer.active_client_count(), 0);
    assert!(!fixture.device().is_playing());

    // The same for a client that leaves altogether.
    fixture.add_client(2).push(16, 1.0);
    fixture.mixer.resume_client(2);
    fixture.drain_client(2);
    fixture.device().render(32);
    fixture.mixer.remove_client(2);
    fixture.pump();
    assert_eq!(fixture.mixer.active_client_count(), 0);
    assert!(!fixture.device().is_playing());
}

#[test]
fn a_second_drain_request_completes_along_with_the_first() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(16, 1.0);
    fixture.mixer.resume_client(1);

    let first_completions = fixture.drain_client(1);
    let second_completions = fixture.drain_client(1);
    fixture.device().render(32);
    assert!(fixture.pump_until(|| is_drained(&first_completions) && is_drained(&second_completions)));
    assert_eq!(fixture.mixer.active_client_count(), 0);
    assert!(!fixture.device().is_playing());
}

#[test]
fn a_group_is_audible_from_the_first_buffer_that_reaches_the_threshold() {
    let fixture = MixerFixture::create();
    let client = fixture.add_client(1);
    client.push(32, THRESHOLD * 0.99);
    client.push(32, -THRESHOLD);
    fixture.mixer.resume_client(1);

    fixture.render_and_report(32);
    assert_eq!(fixture.audibility_reports(), []);
    fixture.render_and_report(32);
    assert_eq!(fixture.audibility_reports(), [(AUTHORIZED_GROUP, Audibility::Audible)]);
}

#[test]
fn a_groups_streams_are_measured_together() {
    let fixture = MixerFixture::create();
    let first = fixture.add_client(1);
    let second = fixture.add_client(2);
    first.push(32, THRESHOLD * 2.0);
    second.push(32, -THRESHOLD * 2.0);
    first.push(32, THRESHOLD * 0.6);
    second.push(32, THRESHOLD * 0.6);
    fixture.mixer.resume_client(1);
    fixture.mixer.resume_client(2);

    // Streams that cancel each other out are silent together, and streams too quiet on their own are not.
    fixture.render_and_report(32);
    assert_eq!(fixture.audibility_reports(), []);
    fixture.render_and_report(32);
    assert_eq!(fixture.audibility_reports(), [(AUTHORIZED_GROUP, Audibility::Audible)]);
}

#[test]
fn a_group_is_measured_after_its_streams_gain_and_muted_or_not() {
    let fixture = MixerFixture::create();
    let client = fixture.add_client_with(1, 0.5, Some(AUTHORIZED_GROUP));
    client.push(32, THRESHOLD * 1.5);
    client.push(32, THRESHOLD * 4.0);
    fixture.mute(AUTHORIZED_GROUP);
    fixture.mixer.resume_client(1);

    fixture.render_and_report(32);
    assert_eq!(fixture.audibility_reports(), []);
    fixture.expect_render_of(32, 0.0);
    fixture.pump();
    assert_eq!(fixture.audibility_reports(), [(AUTHORIZED_GROUP, Audibility::Audible)]);
}

#[test]
fn groups_too_quiet_on_their_own_are_audible_while_their_total_is() {
    let fixture = MixerFixture::create();
    fixture.authorize(OTHER_GROUP);
    fixture.authorize(THIRD_GROUP);
    fixture.add_client(1).push(32, THRESHOLD * 2.0);
    fixture
        .add_client_with(2, 1.0, Some(OTHER_GROUP))
        .push(64, THRESHOLD * 0.6);
    fixture
        .add_client_with(3, 1.0, Some(THIRD_GROUP))
        .push(64, THRESHOLD * 0.6);
    for id in 1..=3 {
        fixture.mixer.resume_client(id);
    }

    // While a group is audible on its own, the quiet ones are not counted.
    fixture.render_and_report(32);
    assert_eq!(fixture.audibility_reports(), [(AUTHORIZED_GROUP, Audibility::Audible)]);
    fixture.render_and_report(32);
    assert_eq!(
        fixture.audibility_reports(),
        [
            (AUTHORIZED_GROUP, Audibility::Audible),
            (OTHER_GROUP, Audibility::Audible),
            (THIRD_GROUP, Audibility::Audible)
        ]
    );
}

// Two unmuted groups too quiet on their own, and a muted group, which plays nothing.
fn reports_of_two_quiet_groups_alongside_a_muted_one(muted_sample: f32) -> Vec<(PlaybackGroupId, Audibility)> {
    let fixture = MixerFixture::create();
    fixture.authorize(OTHER_GROUP);
    fixture.authorize(THIRD_GROUP);
    fixture.mute(THIRD_GROUP);
    fixture.add_client(1).push(32, THRESHOLD * 0.75);
    fixture
        .add_client_with(2, 1.0, Some(OTHER_GROUP))
        .push(32, THRESHOLD * 0.75);
    fixture
        .add_client_with(3, 1.0, Some(THIRD_GROUP))
        .push(32, muted_sample);
    for id in 1..=3 {
        fixture.mixer.resume_client(id);
    }
    fixture.render_and_report(32);
    fixture.audibility_reports()
}

#[test]
fn an_audible_muted_group_does_not_hide_quiet_groups_heard_together() {
    assert_eq!(
        reports_of_two_quiet_groups_alongside_a_muted_one(THRESHOLD * 2.0),
        [
            (AUTHORIZED_GROUP, Audibility::Audible),
            (OTHER_GROUP, Audibility::Audible),
            (THIRD_GROUP, Audibility::Audible)
        ]
    );
}

#[test]
fn a_muted_group_does_not_cancel_what_quiet_groups_play_together() {
    assert_eq!(
        reports_of_two_quiet_groups_alongside_a_muted_one(-THRESHOLD * 0.75),
        [
            (AUTHORIZED_GROUP, Audibility::Audible),
            (OTHER_GROUP, Audibility::Audible)
        ]
    );
}

#[test]
fn a_group_stays_audible_until_the_smoothing_has_passed_since_it_was_last_heard() {
    const SMOOTHING: Duration = Duration::from_milliseconds(200);
    let fixture = MixerFixture::create_with(SMOOTHING, None);
    let client = fixture.add_client(1);
    fixture.mixer.resume_client(1);

    let heard_since = MonotonicTime::now();
    let mut last_heard_at = heard_since;
    let mut checked_report_count = 0;
    let mut check_new_reports = |last_heard_at: MonotonicTime| {
        for report in &fixture.audibility_reports.borrow()[checked_report_count..] {
            // Where the loop stalls for longer than the smoothing, the group is inaudible in between.
            assert!(report.audibility == Audibility::Audible || report.reported_at - last_heard_at >= SMOOTHING);
            checked_report_count += 1;
        }
    };
    while MonotonicTime::now() - heard_since < SMOOTHING + SMOOTHING {
        client.writer.try_push(&constant_frames(32, 1.0));
        let previously_heard_at = std::mem::replace(&mut last_heard_at, MonotonicTime::now());
        fixture.render_and_report(32);
        check_new_reports(previously_heard_at);
    }
    assert_eq!(fixture.audibility_reports()[0], (AUTHORIZED_GROUP, Audibility::Audible));

    // Nothing more is rendered, as when the device has stopped.
    let is_inaudible = || fixture.audibility_reports().last() == Some(&(AUTHORIZED_GROUP, Audibility::Inaudible));
    assert!(fixture.pump_until(is_inaudible));
    check_new_reports(last_heard_at);
}

#[test]
fn revoking_an_audible_group_makes_it_inaudible_at_once() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(32, 1.0);
    fixture.mixer.resume_client(1);
    fixture.render_and_report(32);

    fixture.revoke(AUTHORIZED_GROUP);
    assert_eq!(
        fixture.audibility_reports(),
        [
            (AUTHORIZED_GROUP, Audibility::Audible),
            (AUTHORIZED_GROUP, Audibility::Inaudible)
        ]
    );
}

#[test]
fn a_group_revoked_before_its_sound_is_reported_is_never_reported_audible() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(32, 1.0);
    fixture.mixer.resume_client(1);
    fixture.device().render(32);

    fixture.revoke(AUTHORIZED_GROUP);
    fixture.pump();
    assert_eq!(fixture.audibility_reports(), []);
}

#[test]
fn only_authorized_groups_are_measured() {
    let fixture = MixerFixture::create();
    fixture.add_client_with(1, 1.0, Some(OTHER_GROUP)).push(32, 1.0);
    fixture.add_client_with(2, 1.0, None).push(32, 1.0);
    fixture.mixer.resume_client(1);
    fixture.mixer.resume_client(2);
    fixture.render_and_report(32);
    assert_eq!(fixture.audibility_reports(), []);
}

#[test]
fn letting_go_of_the_mixer_reports_every_audible_group_inaudible() {
    let fixture = MixerFixture::create();
    fixture.add_client(1).push(32, 1.0);
    fixture.mixer.resume_client(1);
    fixture.render_and_report(32);

    fixture.mixer.report_every_group_inaudible();
    assert_eq!(
        fixture.audibility_reports(),
        [
            (AUTHORIZED_GROUP, Audibility::Audible),
            (AUTHORIZED_GROUP, Audibility::Inaudible)
        ]
    );
}

#[test]
fn clients_that_are_not_heard_never_play_the_device() {
    let fixture = MixerFixture::create_with_silent_stream(NEVER_RELEASED);
    fixture.authorize(OTHER_GROUP);
    fixture.mute(OTHER_GROUP);
    let silenced = fixture.add_client_with(1, 0.0, Some(AUTHORIZED_GROUP));
    let muted = fixture.add_client_with(2, 1.0, Some(OTHER_GROUP));
    let quiet = fixture.add_client(3);
    silenced.push(32, 1.0);
    muted.push(32, 1.0);
    quiet.push(32, 0.0);

    for id in 1..=3 {
        fixture.mixer.resume_client(id);
    }
    assert!(fixture.silent_stream().is_playing());
    assert!(!fixture.device().is_playing());

    // The silent stream consumes the clients, so that their clocks run.
    fixture.silent_stream().render(32);
    fixture.pump();
    for client in [&silenced, &muted, &quiet] {
        assert_eq!(client.buffered_frames(), 0);
    }
    assert!(fixture.silent_stream().is_playing());
    assert_eq!(fixture.device().state().resume_count, 0);

    for id in 1..=3 {
        fixture.mixer.discard_client(id);
    }
    assert!(!fixture.silent_stream().is_playing());
}

#[test]
fn the_device_takes_over_with_the_first_audible_mix() {
    let fixture = MixerFixture::create_with_silent_stream(NEVER_RELEASED);
    let client = fixture.add_client(1);
    client.push(32, 0.5);
    fixture.mixer.resume_client(1);
    assert!(!fixture.device().is_playing());

    fixture.silent_stream().render(32);
    // The silent stream takes nothing more once the mix is the device's.
    client.push(16, 0.25);
    assert_eq!(fixture.silent_stream().render(16), constant_frames(16, 0.0));
    assert_eq!(client.buffered_frames(), 16);
    // The client's time holds at what was taken until the device plays it.
    assert_eq!(client.frames_played_in_the_end(), 32);

    fixture.pump();
    assert!(fixture.device().is_playing());
    assert!(!fixture.silent_stream().is_playing());

    // The device first plays what the silent stream took, and then goes on from there.
    let expected = [
        constant_frames(32, 0.5),
        constant_frames(16, 0.25),
        constant_frames(16, 0.0),
    ]
    .concat();
    assert_eq!(fixture.device().render(64), expected);

    // It keeps playing through silence shorter than what releases it.
    fixture.render_and_report(32);
    assert!(fixture.device().is_playing());
    assert!(!fixture.silent_stream().is_playing());
}

#[test]
fn the_device_is_released_once_the_mix_has_been_silent_for_long_enough() {
    let fixture = MixerFixture::create_with_silent_stream(Duration::zero());
    let client = fixture.add_client(1);
    client.push(32, 0.5);
    fixture.mixer.resume_client(1);
    fixture.silent_stream().render(32);
    fixture.pump();
    assert!(fixture.device().is_playing());

    fixture.expect_render_of(32, 0.5);
    fixture.pump();
    assert!(fixture.device().is_playing());

    fixture.expect_render_of(32, 0.0);
    fixture.pump();
    assert!(!fixture.device().is_playing());
    assert!(fixture.silent_stream().is_playing());
    assert_eq!(fixture.mixer.active_client_count(), 1);

    // Sound brings the device back.
    client.push(32, 0.5);
    fixture.silent_stream().render(32);
    fixture.pump();
    assert!(fixture.device().is_playing());
    assert!(!fixture.silent_stream().is_playing());
    fixture.expect_render_of(32, 0.5);
}

#[test]
fn a_device_that_fails_to_resume_leaves_the_mix_to_the_silent_stream() {
    let fixture = MixerFixture::create_with_silent_stream(NEVER_RELEASED);
    fixture.device().state().fails_to_resume = true;
    let client = fixture.add_client(1);
    client.push(32, 0.5);
    fixture.mixer.resume_client(1);
    fixture.silent_stream().render(32);
    fixture.pump();
    assert_eq!(fixture.device().state().resume_count, 1);
    assert_eq!(fixture.silent_stream().state().resume_count, 2);
    assert!(fixture.silent_stream().is_playing());
    assert!(!fixture.device().is_playing());

    // The clients' clocks keep running, and the device is not tried again.
    client.push(32, 0.5);
    fixture.silent_stream().render(32);
    fixture.pump();
    assert_eq!(client.buffered_frames(), 0);
    assert_eq!(fixture.device().state().resume_count, 1);

    // It is tried again the next time playback starts.
    fixture.mixer.discard_client(1);
    fixture.device().state().fails_to_resume = false;
    fixture.mixer.resume_client(1);
    client.push(32, 0.5);
    fixture.silent_stream().render(32);
    fixture.pump();
    assert!(fixture.device().is_playing());
    fixture.expect_render_of(32, 0.5);
}

#[test]
fn a_sound_the_silent_stream_took_whole_is_drained_once_the_device_has_played_it() {
    let fixture = MixerFixture::create_with_silent_stream(NEVER_RELEASED);
    fixture.add_client(1).push(32, 0.5);
    fixture.mixer.resume_client(1);
    let completions = fixture.drain_client(1);

    fixture.silent_stream().render(32);
    fixture.pump();
    assert!(fixture.device().is_playing());
    assert!(!is_drained(&completions));
    assert_eq!(fixture.mixer.active_client_count(), 1);

    // A callback that the sound fills does not end the drain, as the device has only now been given it.
    fixture.expect_render_of(32, 0.5);
    fixture.pump();
    assert!(!is_drained(&completions));
    assert!(fixture.device().is_playing());

    fixture.expect_render_of(32, 0.0);
    assert!(fixture.pump_until(|| is_drained(&completions)));
    assert!(!fixture.device().is_playing());
}

#[test]
fn playback_that_was_heard_before_does_not_resume_on_the_device() {
    let fixture = MixerFixture::create_with_silent_stream(NEVER_RELEASED);
    let client = fixture.add_client(1);
    client.push(32, 0.5);
    fixture.mixer.resume_client(1);
    fixture.silent_stream().render(32);
    fixture.pump();
    fixture.expect_render_of(32, 0.5);

    fixture.mixer.discard_client(1);
    assert!(!fixture.device().is_playing());
    assert!(!fixture.silent_stream().is_playing());

    // What plays next may not be heard, such as when the group was muted in the meantime.
    fixture.mute(AUTHORIZED_GROUP);
    client.push(32, 0.5);
    fixture.mixer.resume_client(1);
    assert!(!fixture.device().is_playing());
    assert!(fixture.silent_stream().is_playing());
    fixture.silent_stream().render(32);
    fixture.pump();
    assert_eq!(fixture.device().state().resume_count, 1);
}

#[test]
fn groups_that_cancel_each_other_out_do_not_play_the_device() {
    let fixture = MixerFixture::create_with_silent_stream(NEVER_RELEASED);
    fixture.authorize(OTHER_GROUP);
    fixture.add_client(1).push(32, 0.5);
    fixture.add_client_with(2, 1.0, Some(OTHER_GROUP)).push(32, -0.5);
    fixture.mixer.resume_client(1);
    fixture.mixer.resume_client(2);

    fixture.silent_stream().render(32);
    fixture.pump();
    assert!(fixture.silent_stream().is_playing());
    assert_eq!(fixture.device().state().resume_count, 0);
}
