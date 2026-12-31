/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Media elements as page snapshots have them. A file says what the page knew of the media resource, and not the
//! resource: a loaded page fetches it again and goes on at the same position. Until the resource is back, the element
//! tells the page what it told it before, and what the page has heard of it is not said again.

use core::cell::Cell;
use core::ffi::c_void;
use core::ptr::NonNull;
use libsnapshot_rust::Obstacle;
use std::rc::Rc;

use ak::Utf16String;
use libmedia_rust::playback_states::playback_state::PlaybackState;

use super::html_video_element;
use super::media::{
    HAVE_CURRENT_DATA, HAVE_ENOUGH_DATA, HAVE_FUTURE_DATA, HAVE_METADATA, HAVE_NOTHING, MEDIA_CAN_AUTOPLAY,
    MEDIA_CURRENT_RESOURCE_SELECTION_IS_EXPLICIT, MEDIA_ENDED, MEDIA_ERROR_NONE, MEDIA_HAS_FIRED_LOADEDDATA,
    MEDIA_HAS_SOURCE_SELECTION, MEDIA_HAS_STARTED_PLAYBACK, MEDIA_MUTED, MEDIA_MUTED_STATE_IS_SET,
    MEDIA_PLAYS_MEDIA_STREAM, MEDIA_SEEKING, MEDIA_SHOW_POSTER, MEDIA_SOURCE_SELECTION_IS_WAITING, MediaProviderKind,
    NETWORK_EMPTY, NETWORK_IDLE, NETWORK_LOADING, NETWORK_NO_SOURCE, append_pending_play_promise, buffered_ranges,
    current_time, has_playback_manager, media_core, pause_element, playback_manager_state, queue_firing_an_event,
    set_current_src, set_paused,
};
use super::media_controls;
use super::media_data::{FailureSteps, load_url_resource};
use crate::dom::node_class::NodeClassId;
use crate::dom::node_ref::NodeRef;
use crate::dom::promise::PromiseRef;
use crate::dom::trace::InterfaceObjectRef;
use crate::html::event_loop::task::{TaskRetention, queue_a_media_element_task};
use crate::stage::MainThread;

/// What the page knows of the media resource that an element of a loaded page had, until the resource is back.
pub(crate) struct ResourceOfSavedPage {
    network_state: u8,
    ready_state: u8,
    /// The duration that the page has been told last.
    duration: Cell<f64>,
    buffered: Vec<(f64, f64)>,
    has_ended: Cell<bool>,
    /// Whether the element plays on, of which the page has had the playing event.
    plays_on: Cell<bool>,
    page_has_sought: Cell<bool>,
    /// The size of the newest frame that was shown on the way back to where the element was.
    video_dimensions_on_the_way: Cell<Option<(u32, u32)>>,
    /// Whether the element is where it was, so that only the end of the download is no news.
    is_back: Cell<bool>,
}

pub(crate) fn resource_of_saved_page(element: &NodeRef) -> Option<Rc<ResourceOfSavedPage>> {
    media_core(element).state.get()?.resource_of_saved_page.borrow().clone()
}

/// The resource while the page is told what it was told before.
fn resource_that_is_not_back(element: &NodeRef) -> Option<Rc<ResourceOfSavedPage>> {
    resource_of_saved_page(element).filter(|resource| !resource.is_back.get())
}

pub(crate) fn is_yet_to_come_back(element: &NodeRef) -> bool {
    resource_that_is_not_back(element).is_some()
}

pub(crate) fn fetches_again_what_it_had(element: &NodeRef) -> bool {
    resource_that_is_not_back(element).is_some_and(|resource| resource.network_state != NETWORK_LOADING)
}

pub(crate) fn forget_resource_of_saved_page(element: NodeRef) {
    if let Some(state) = media_core(&element).state.get() {
        state.resource_of_saved_page.replace(None);
    }
}

/// Whether the tracks of the media resource are those that the element has.
pub(crate) fn has_tracks_of_saved_page(element: &NodeRef) -> bool {
    resource_of_saved_page(element).is_some_and(|resource| resource.ready_state >= HAVE_METADATA)
}

/// Whether an event of the type, the raw word of an interned string, would only repeat what the page has heard.
pub(crate) fn page_has_heard(element: &NodeRef, event_type: usize) -> bool {
    let Some(resource) = resource_of_saved_page(element) else {
        return false;
    };
    let is_back = resource.is_back.get();
    match event_type {
        ak::fly_string_raw!("progress") | ak::fly_string_raw!("suspend") => true,
        ak::fly_string_raw!("loadstart") => !is_back,
        ak::fly_string_raw!("loadedmetadata") => !is_back && resource.ready_state >= HAVE_METADATA,
        ak::fly_string_raw!("loadeddata") => !is_back && resource.ready_state >= HAVE_CURRENT_DATA,
        // NB: At its end the element has no future data any more, but had it.
        ak::fly_string_raw!("canplay") => {
            !is_back && (resource.ready_state >= HAVE_FUTURE_DATA || resource.has_ended.get())
        }
        ak::fly_string_raw!("canplaythrough") => {
            !is_back && (resource.ready_state >= HAVE_ENOUGH_DATA || resource.has_ended.get())
        }
        ak::fly_string_raw!("seeking") | ak::fly_string_raw!("seeked") | ak::fly_string_raw!("timeupdate") => {
            !is_back && !resource.page_has_sought.get()
        }
        ak::fly_string_raw!("playing") => resource.plays_on.get(),
        ak::fly_string_raw!("ended") => !is_back && resource.has_ended.get(),
        _ => false,
    }
}

/// Whether the page need not hear that the duration is known now. What a resource is estimated to last while its first
/// bytes come in is no news.
pub(crate) fn page_knows_duration(element: &NodeRef, duration: f64) -> bool {
    resource_of_saved_page(element)
        .is_some_and(|resource| !resource.is_back.get() || resource.duration.replace(duration) == duration)
}

/// The resource of a video that has the size that it had for the page, until it is where it was.
fn resource_of_video_with_known_dimensions(video: &NodeRef) -> Option<Rc<ResourceOfSavedPage>> {
    resource_that_is_not_back(video).filter(|resource| resource.ready_state >= HAVE_METADATA)
}

pub(super) fn keeps_video_dimensions_for_page(video: &NodeRef) -> bool {
    resource_of_video_with_known_dimensions(video).is_some()
}

/// Notes the size of a frame that is shown. A video can have frames of several sizes, and may show others before that of
/// the position where it was.
pub(super) fn note_dimensions_of_shown_frame(video: &NodeRef, dimensions: Option<(u32, u32)>) {
    if let Some(resource) = resource_of_video_with_known_dimensions(video) {
        resource.video_dimensions_on_the_way.set(dimensions);
    }
}

/// Notes that the element does not simply play on: it was paused, or the page has been told that it plays.
pub(crate) fn note_end_of_playing_on(element: NodeRef) {
    if let Some(resource) = resource_of_saved_page(&element) {
        resource.plays_on.set(false);
    }
}

/// Notes that script or the user seeks, which the page then hears of.
pub(crate) fn note_seek_of_page(element: NodeRef) {
    if let Some(resource) = resource_that_is_not_back(&element) {
        resource.page_has_sought.set(true);
        resource.has_ended.set(false);
    }
}

/// Where the resource has to be sought to once its metadata is known, although the page asked for the start.
pub(crate) fn has_to_seek_to_start(element: &NodeRef) -> bool {
    resource_that_is_not_back(element).is_some_and(|resource| resource.page_has_sought.get())
}

/// Whether play() has to start over, as the page knows that playback has ended.
pub(crate) fn has_ended_for_page(element: &NodeRef) -> bool {
    resource_that_is_not_back(element).is_some_and(|resource| resource.has_ended.get())
}

/// Whether the element is at the end that it had played to, where it stays until it is played or sought.
fn stands_where_it_had_ended(element: &NodeRef, resource: &ResourceOfSavedPage) -> bool {
    let core = media_core(element);
    resource.has_ended.get()
        && core.ready_state.get() >= resource.ready_state
        && core.network_state.get() == resource.network_state
        && core.default_playback_start_position.get() == 0.0
        && !core.has(MEDIA_SEEKING)
}

/// Looks whether the element got as far as it was.
pub(crate) fn look_whether_resource_is_back(main_thread: &mut MainThread<'_>, element: NodeRef) {
    let Some(resource) = resource_of_saved_page(&element) else {
        return;
    };
    let core = media_core(&element);
    if !resource.is_back.get() {
        let is_at_end = !resource.has_ended.get()
            || has_playback_manager(main_thread, element)
                && playback_manager_state(main_thread, element) == PlaybackState::Ended;
        // NB: The default playback start position is where the resource is sought to once its metadata is known.
        let is_at_position = resource.ready_state == HAVE_NOTHING || core.default_playback_start_position.get() == 0.0;
        let is_ready = core.ready_state.get() >= resource.ready_state && is_at_position;
        resource.is_back.set(is_ready && is_at_end && !core.has(MEDIA_SEEKING));
        let duration = core.duration.get();
        if resource.is_back.get() && !duration.is_nan() && resource.duration.replace(duration) != duration {
            queue_firing_an_event(main_thread, element, ak::fly_string_raw!("durationchange"));
        }
        if resource.is_back.get() {
            if let Some(dimensions) = resource.video_dimensions_on_the_way.take() {
                html_video_element::set_intrinsic_video_dimensions(main_thread, element, Some(dimensions));
            }
            // NB: The controls follow the events that the page is spared.
            media_controls::update(main_thread, element);
        }
    }
    if resource.is_back.get() && (resource.network_state != NETWORK_IDLE || core.network_state.get() == NETWORK_IDLE) {
        forget_resource_of_saved_page(element);
    }
}

pub(crate) fn network_state_for_page(element: &NodeRef) -> u8 {
    resource_of_saved_page(element).map_or_else(
        || media_core(element).network_state.get(),
        |resource| resource.network_state,
    )
}

pub(crate) fn ready_state_for_page(element: &NodeRef) -> u8 {
    resource_that_is_not_back(element).map_or_else(
        || media_core(element).ready_state.get(),
        |resource| resource.ready_state,
    )
}

pub(crate) fn is_seeking_for_page(element: &NodeRef) -> bool {
    resource_that_is_not_back(element).map_or_else(
        || media_core(element).has(MEDIA_SEEKING),
        |resource| resource.page_has_sought.get(),
    )
}

pub(crate) fn ended_for_page(element: &NodeRef) -> bool {
    resource_that_is_not_back(element).map_or_else(
        || media_core(element).has(MEDIA_ENDED),
        |resource| resource.has_ended.get(),
    )
}

pub(crate) fn duration_for_page(element: &NodeRef) -> f64 {
    resource_that_is_not_back(element).map_or_else(
        || media_core(element).duration.get(),
        |resource| resource.duration.get(),
    )
}

pub(crate) fn buffered_ranges_for_page(main_thread: &mut MainThread<'_>, element: NodeRef) -> Vec<(f64, f64)> {
    match resource_that_is_not_back(&element) {
        Some(resource) => resource.buffered.clone(),
        None => buffered_ranges(main_thread, element),
    }
}

const NETWORK_STATES: [(u8, &str); 4] = [
    (NETWORK_EMPTY, "NETWORK_EMPTY"),
    (NETWORK_IDLE, "NETWORK_IDLE"),
    (NETWORK_LOADING, "NETWORK_LOADING"),
    (NETWORK_NO_SOURCE, "NETWORK_NO_SOURCE"),
];

const READY_STATES: [(u8, &str); 5] = [
    (HAVE_NOTHING, "HAVE_NOTHING"),
    (HAVE_METADATA, "HAVE_METADATA"),
    (HAVE_CURRENT_DATA, "HAVE_CURRENT_DATA"),
    (HAVE_FUTURE_DATA, "HAVE_FUTURE_DATA"),
    (HAVE_ENOUGH_DATA, "HAVE_ENOUGH_DATA"),
];

fn name_of(states: &'static [(u8, &'static str)], state: u8) -> &'static str {
    let name = states.iter().find(|(value, _)| *value == state);
    name.expect("every state has a name").1
}

/// The resource selection algorithm in its children mode, while it may still choose another source element.
/// https://html.spec.whatwg.org/multipage/media.html#concept-media-load-algorithm
pub struct SavedSourceSelection {
    pub is_waiting: bool,
    pub candidate: Option<NodeRef>,
    pub node_before_pointer: Option<NodeRef>,
}

/// The state of a media element.
/// https://html.spec.whatwg.org/multipage/media.html#htmlmediaelement
pub struct SavedMedia {
    pub current_src: Utf16String,
    pub network_state: &'static str,
    pub ready_state: &'static str,
    pub error: Option<InterfaceObjectRef>,
    pub error_code: u8,
    pub current_time: f64,
    pub default_playback_start_position: f64,
    pub duration: f64,
    pub timeline_offset: f64,
    pub buffered: Vec<(f64, f64)>,
    pub paused: bool,
    pub ended: bool,
    pub default_playback_rate: f64,
    pub playback_rate: f64,
    pub volume: f64,
    pub muted: bool,
    pub muted_state_is_set: bool,
    pub can_autoplay: bool,
    pub show_poster: bool,
    pub has_fired_loadeddata: bool,
    pub has_fired_playing: bool,
    pub video_dimensions: Option<(u32, u32)>,
    pub source_selection: Option<SavedSourceSelection>,
    pub pending_play_promises: Vec<PromiseRef>,
}

/// The names of a network state and a ready state as SavedMedia has them.
pub fn media_state_of_name(name: &str) -> Option<&'static str> {
    let mut states = NETWORK_STATES.iter().chain(&READY_STATES);
    states.find(|(_, other)| *other == name).map(|(_, name)| *name)
}

pub(crate) fn saved_media(main_thread: &mut MainThread<'_>, element: NodeRef) -> Result<SavedMedia, Obstacle> {
    let core = media_core(&element);
    let (network_state, ready_state) = (network_state_for_page(&element), ready_state_for_page(&element));
    if core.has(MEDIA_PLAYS_MEDIA_STREAM) || core.has_media_stream_provider() {
        return Err("a video or audio element that plays a MediaStream".into());
    }
    if core.assigned_media_provider_object_kind.get() == MediaProviderKind::Blob {
        return Err("a video or audio element that plays a Blob".into());
    }
    if core.assigned_media_provider_object.get().is_some() || core.attached_media_source.get().is_some() {
        return Err("a video or audio element that plays a MediaSource".into());
    }
    let current_src = core.current_src.to_utf16_string();
    let is_of_page = current_src
        .to_utf16()
        .starts_with(&"blob:".encode_utf16().collect::<Vec<_>>());
    if is_of_page && network_state != NETWORK_EMPTY && network_state != NETWORK_NO_SOURCE {
        return Err("a video or audio element that plays a Blob".into());
    }
    let is_still_to_arrive =
        resource_that_is_not_back(&element).is_some_and(|resource| !stands_where_it_had_ended(&element, &resource));
    if is_still_to_arrive || network_state == NETWORK_LOADING && ready_state == HAVE_NOTHING {
        return Err(Obstacle::that_passes("a video or audio element that is about to load"));
    }
    if core.has(MEDIA_SEEKING) {
        return Err(Obstacle::that_passes(
            "a video or audio element that is about to load the media at a position that it seeks to",
        ));
    }
    let has_error = core.error_code.get() != MEDIA_ERROR_NONE;
    if has_error && network_state != NETWORK_NO_SOURCE {
        return Err("a video or audio element whose media broke off".into());
    }
    let has_source_selection = core.has(MEDIA_HAS_SOURCE_SELECTION);
    let waits_for_source_element = has_source_selection && core.has(MEDIA_SOURCE_SELECTION_IS_WAITING);
    if network_state == NETWORK_NO_SOURCE && !has_error && !waits_for_source_element {
        return Err(Obstacle::that_passes("a video or audio element that is about to load"));
    }
    let duration = core.duration.get();
    if duration.is_infinite() {
        return Err("a video or audio element that plays a live stream".into());
    }
    if element.class_id() == NodeClassId::HTMLVideoElement {
        html_video_element::what_a_snapshot_lacks(element).map_or(Ok(()), |what| Err(Obstacle::from(what)))?;
    }
    // NB: Once the element has the metadata of a resource, a failure ends the algorithm.
    let may_choose_another_source_element = has_source_selection && ready_state == HAVE_NOTHING;
    // SAFETY: The element keeps the nodes alive.
    let source_selection = may_choose_another_source_element.then(|| unsafe {
        SavedSourceSelection {
            is_waiting: waits_for_source_element,
            candidate: NodeRef::from_member(&core.source_candidate),
            node_before_pointer: NodeRef::from_member(&core.node_before_pointer),
        }
    });
    let pending_play_promises = core.state.get().map(|state| state.pending_play_promises_for_snapshot());
    Ok(SavedMedia {
        current_src,
        network_state: name_of(&NETWORK_STATES, network_state),
        ready_state: name_of(&READY_STATES, ready_state),
        error: core.error.get(),
        error_code: core.error_code.get(),
        current_time: current_time(main_thread, element),
        default_playback_start_position: core.default_playback_start_position.get(),
        duration,
        timeline_offset: core.timeline_offset.get(),
        buffered: buffered_ranges(main_thread, element),
        paused: core.paused(),
        ended: core.has(MEDIA_ENDED) || has_ended_for_page(&element),
        default_playback_rate: core.default_playback_rate.get(),
        playback_rate: core.playback_rate.get(),
        volume: core.volume.get(),
        muted: core.has(MEDIA_MUTED),
        muted_state_is_set: core.has(MEDIA_MUTED_STATE_IS_SET),
        can_autoplay: core.has(MEDIA_CAN_AUTOPLAY),
        show_poster: core.has(MEDIA_SHOW_POSTER),
        has_fired_loadeddata: core.has(MEDIA_HAS_FIRED_LOADEDDATA),
        has_fired_playing: core.has(MEDIA_HAS_STARTED_PLAYBACK),
        video_dimensions: (element.class_id() == NodeClassId::HTMLVideoElement)
            .then(|| html_video_element::intrinsic_video_dimensions(element))
            .flatten(),
        source_selection,
        pending_play_promises: pending_play_promises.unwrap_or_default(),
    })
}

/// Gives a media element of a page that is being loaded the state that layout and script see at once.
pub(crate) fn restore_media(main_thread: &mut MainThread<'_>, element: NodeRef, saved: &SavedMedia) {
    let state_of = |states: &[(u8, &str)], name: &str| {
        let state = states.iter().find(|(_, other)| *other == name);
        state.map_or(0, |(state, _)| *state)
    };
    let network_state = state_of(&NETWORK_STATES, saved.network_state);
    let ready_state = state_of(&READY_STATES, saved.ready_state);
    let core = media_core(&element);
    set_current_src(element, saved.current_src.clone());
    core.network_state.set(network_state);
    core.volume.set(saved.volume);
    core.playback_rate.set(saved.playback_rate);
    core.default_playback_rate.set(saved.default_playback_rate);
    for (flag, is_set) in [
        (MEDIA_MUTED, saved.muted),
        (MEDIA_MUTED_STATE_IS_SET, saved.muted_state_is_set),
        (MEDIA_CAN_AUTOPLAY, saved.can_autoplay),
        (MEDIA_SHOW_POSTER, saved.show_poster),
        (MEDIA_HAS_FIRED_LOADEDDATA, saved.has_fired_loadeddata),
        (MEDIA_HAS_SOURCE_SELECTION, saved.source_selection.is_some()),
        (
            MEDIA_SOURCE_SELECTION_IS_WAITING,
            saved
                .source_selection
                .as_ref()
                .is_some_and(|selection| selection.is_waiting),
        ),
        (
            MEDIA_CURRENT_RESOURCE_SELECTION_IS_EXPLICIT,
            ready_state != HAVE_NOTHING,
        ),
    ] {
        core.set(flag, is_set);
    }
    if let Some(selection) = &saved.source_selection {
        core.source_candidate.set(selection.candidate.map(NodeRef::pointer));
        core.node_before_pointer
            .set(selection.node_before_pointer.map(NodeRef::pointer));
    }
    if let Some(error) = saved.error {
        core.error.set(error);
        core.error_code.set(saved.error_code);
    }
    for promise in &saved.pending_play_promises {
        append_pending_play_promise(element, *promise);
    }
    core.default_playback_start_position
        .set(if ready_state == HAVE_NOTHING {
            saved.default_playback_start_position
        } else {
            saved.current_time
        });
    core.timeline_offset.set(saved.timeline_offset);
    if element.class_id() == NodeClassId::HTMLVideoElement && saved.video_dimensions.is_some() {
        html_video_element::restore_intrinsic_video_dimensions(main_thread, element, saved.video_dimensions);
    }
    if network_state != NETWORK_IDLE && network_state != NETWORK_LOADING {
        return;
    }
    core.state
        .ensure()
        .resource_of_saved_page
        .replace(Some(Rc::new(ResourceOfSavedPage {
            network_state,
            ready_state,
            duration: Cell::new(saved.duration),
            buffered: saved.buffered.clone(),
            has_ended: Cell::new(saved.ended),
            plays_on: Cell::new(!saved.paused && saved.has_fired_playing),
            page_has_sought: Cell::new(false),
            video_dimensions_on_the_way: Cell::new(None),
            is_back: Cell::new(false),
        })));
    if !saved.paused {
        set_paused(main_thread, element, false);
    }
}

/// Fetches the media resource of an element of a loaded page again, once the page is loaded.
pub(crate) fn load_media_again(main_thread: &mut MainThread<'_>, element: NodeRef, is_audible: bool) {
    if element.class_id() == NodeClassId::HTMLVideoElement {
        html_video_element::determine_poster_frame_again(main_thread, element);
    }
    media_controls::update(main_thread, element);
    if resource_of_saved_page(&element).is_none() {
        return;
    }
    // NB: Nobody wants a page to begin to sound when it comes back, so the user agent pauses it and says so.
    if is_audible && !media_core(&element).paused() {
        pause_element(main_thread, element);
    }
    queue_a_media_element_task(
        main_thread,
        element,
        TaskRetention::KeptUntilNodeDocumentIsFullyActive,
        |main_thread, element| {
            let core = media_core(&element);
            let current_src = String::from_utf16_lossy(&core.current_src.to_utf16_string().to_utf16());
            let url = liburl_rust::basic_parse(&current_src, liburl_rust::BasicParseOptions::new());
            if let (Some(url), Some(_)) = (url, resource_of_saved_page(&element)) {
                let failure_steps = if core.has(MEDIA_HAS_SOURCE_SELECTION) {
                    FailureSteps::Elements(core.source_selection.get())
                } else {
                    FailureSteps::Attribute
                };
                load_url_resource(main_thread, element, url, failure_steps);
            }
        },
    );
}

/// Whether the element would be heard if it had an audio track.
pub(crate) fn is_loud(element: NodeRef) -> bool {
    media_core(&element).effective_media_volume() > 0.0
}

/// The cells of the track lists of a media element: audioTracks, videoTracks and textTracks.
pub(crate) fn track_lists(element: NodeRef) -> [Option<NonNull<c_void>>; 3] {
    let core = media_core(&element);
    [&core.audio_tracks, &core.video_tracks, &core.text_tracks].map(|list| list.get().map(InterfaceObjectRef::cell))
}
