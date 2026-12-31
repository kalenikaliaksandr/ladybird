/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Video and audio elements, their tracks, media sessions, and what a window has of the devices of the user.

use core::marker::PhantomData;

use ak::{Utf16FlyString, Utf16String};
use libjs_rust::api::{DeferGc, Realm, Trace, Vm};
use libsnapshot_rust::in_part;
use libweb_rust::dom::fullscreen::{fullscreen_elements_for_snapshot, tell_page_of_end_of_fullscreen};
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedMedia, SavedSourceSelection, media_state_of_name};

use super::groups::{Group, NOTHING, object};
use super::interfaces::{self, interface, interface_by_hand};
use super::parts::{EventTargetState, NodePart, fly_to_utf8, page_listens_for, part};
use super::prelude::*;
use super::window::{WindowPart, window_of};
use super::{document_for, nodes};
use crate::bindings::dom_node::DomNode;
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::interface::{Interface, Ref, interface_object_ref};
use crate::bindings::world::{StoredPromise, on_main_thread, with_call_context};
use crate::gamepad::navigator_gamepad::NavigatorGamepadRef;
use crate::geolocation::geolocation::{self, Geolocation, SavedGeolocation};
use crate::html::audio_track::AudioTrack;
use crate::html::audio_track_list::AudioTrackList;
use crate::html::media_error::MediaError;
use crate::html::navigator::Navigator;
use crate::html::text_track::TextTrack;
use crate::html::text_track_list::{SavedTextTrackList, TextTrackList};
use crate::html::video_track::VideoTrack;
use crate::html::video_track_list::VideoTrackList;
use crate::media_capture::media_devices::{MediaDevices, SavedMediaDevices};
use crate::media_session::media_session::{MediaSession, SavedMediaSession};
use crate::notifications_api::notification::Notification;
use crate::pointer_lock;
use crate::web_audio::audio_context::{self, AudioContext};
use crate::web_audio::audio_destination_node::AudioDestinationNode;
use crate::web_audio::audio_listener::AudioListener;
use crate::web_audio::audio_param::AudioParam;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface_by_hand::<AudioContext, audio_context::AudioContextKind>(),
        interface_by_hand::<AudioDestinationNode, audio_context::AudioDestinationNodeKind>(),
        interface_by_hand::<AudioListener, audio_context::AudioListenerKind>(),
        interface_by_hand::<AudioParam, audio_context::AudioParamKind>(),
        interface::<AudioTrack>("AudioTrack"),
        interface_by_hand::<AudioTrackList, TrackListKind<AudioTrackList>>(),
        interface::<crate::media_session::chapter_information::ChapterInformation>("ChapterInformation"),
        interface::<crate::geolocation::geolocation_coordinates::GeolocationCoordinates>("GeolocationCoordinates"),
        interface::<crate::geolocation::geolocation_position::GeolocationPosition>("GeolocationPosition"),
        interface::<crate::geolocation::geolocation_position_error::GeolocationPositionError>(
            "GeolocationPositionError",
        ),
        interface::<crate::media_capture::media_device_info::MediaDeviceInfo>("MediaDeviceInfo"),
        interface::<MediaError>("MediaError"),
        interface::<crate::media_session::media_metadata::MediaMetadata>("MediaMetadata"),
        interface::<crate::media_capture::media_stream::MediaStream>("MediaStream"),
        interface::<crate::media_capture::media_stream_track::MediaStreamTrack>("MediaStreamTrack"),
        interface::<Notification>("Notification"),
        interface::<crate::speech::speech_synthesis_utterance::SpeechSynthesisUtterance>("SpeechSynthesisUtterance"),
        interface::<TextTrack>("TextTrack"),
        interface::<crate::html::text_track_cue_list::TextTrackCueList>("TextTrackCueList"),
        interface_by_hand::<TextTrackList, TrackListKind<TextTrackList>>(),
        interface::<crate::html::time_ranges::TimeRanges>("TimeRanges"),
        interface::<crate::web_vtt::vtt_cue::VTTCue>("VTTCue"),
        interface::<crate::web_vtt::vtt_region::VTTRegion>("VTTRegion"),
        interface::<VideoTrack>("VideoTrack"),
        interface_by_hand::<VideoTrackList, TrackListKind<VideoTrackList>>(),
    ],
    node_parts: &[part::<MediaState>(), part::<TextTrackOfElement>()],
    window_parts: &[
        WindowPart {
            name: "fullscreen and pointer lock",
            wire: || Wire::optional(LostWithDevice::wire()),
            write: |writer, _| LostWithDevice::of_page(writer).write(writer),
            read: |loader, wire| {
                if let Some(lost) = Option::<LostWithDevice>::read(loader, wire)? {
                    once_loaded(loader, move |vm, defer_gc| lost.tell_page(vm, defer_gc));
                }
                Ok(())
            },
        },
        WindowPart {
            name: "geolocation",
            wire: || Wire::optional(SavedGeolocation::wire()),
            write: |writer, _| {
                let geolocation = navigator_of(writer.vm(), writer.realm()).geolocation_if_any();
                let saved = geolocation.map(|geolocation| geolocation.to_saved(writer));
                saved.write(writer);
            },
            read: |loader, wire| {
                if let Some(saved) = Option::<SavedGeolocation>::read(loader, wire)? {
                    let geolocation = geolocation_of(loader.vm(), loader.realm())?;
                    once_loaded(loader, move |vm, defer_gc| {
                        Geolocation::restore(geolocation, vm, defer_gc, saved);
                    });
                }
                Ok(())
            },
        },
        WindowPart {
            name: "media devices",
            wire: || Wire::optional(SavedMediaDevices::wire()),
            write: |writer, _| {
                let media_devices = window_of(writer.realm()).media_devices_if_created();
                let saved = media_devices.and_then(|media_devices| media_devices.to_saved(writer));
                saved.write(writer);
            },
            read: |loader, wire| {
                if let Some(saved) = Option::<SavedMediaDevices>::read(loader, wire)? {
                    let media_devices = window_of(loader.realm()).media_devices();
                    media_devices.restore(saved);
                    once_loaded(loader, move |vm, _| MediaDevices::go_on_after_load(media_devices, vm));
                }
                Ok(())
            },
        },
        WindowPart {
            name: "media session",
            wire: || Wire::optional(SavedMediaSession::wire()),
            write: |writer, _| {
                let session = navigator_of(writer.vm(), writer.realm()).media_session_if_any();
                let saved = session.map(|session| session.to_saved(writer));
                saved.write(writer);
            },
            read: |loader, wire| {
                if let Some(saved) = Option::<SavedMediaSession>::read(loader, wire)? {
                    let session = navigator_of(loader.vm(), loader.realm()).associated_media_session(loader.vm());
                    after_insertion(loader, Stage::Interaction, move |loader| {
                        MediaSession::restore(session, loader.vm(), loader.defer_gc(), saved);
                        Ok(())
                    });
                }
                Ok(())
            },
        },
    ],
    made_again: &[
        "AudioContext",
        // NB: These three are made with their context. The other nodes are refused by their names.
        "AudioDestinationNode",
        "AudioListener",
        "AudioParam",
        // NB: The state of a media element has its lists, unless they are as new.
        "AudioTrackList",
        "Geolocation",
        "GeolocationPositionRequest",
        "GeolocationVisibilityWait",
        "MediaSession",
        "NavigatorGamepad",
        // NB: The icon of a Notification that the user sees, which a loaded page has no more.
        "NotificationIcon",
        "PictureInPictureController",
        "PointerLocks",
        "SpeechSynthesis",
        "TextTrackList",
        "TimeRanges",
        // NB: A track has it, and says that its source has ended.
        "TrackMedia",
        "VideoTrackList",
    ],
    what_would_be_lost: &[
        ("AudioContext", |cell| {
            object::<AudioContext>(cell).what_would_be_lost().map(str::to_string)
        }),
        ("GeolocationPositionRequest", |cell| {
            // SAFETY: The name is that of the class.
            let request = unsafe { cell.cast_unchecked() };
            geolocation::what_would_be_lost_of_request(request).map(str::to_string)
        }),
        ("NavigatorGamepad", |cell| {
            // SAFETY: The name is that of the class.
            let gamepads: NavigatorGamepadRef = unsafe { cell.cast_unchecked() };
            gamepads.what_would_be_lost().map(str::to_string)
        }),
        ("GeolocationVisibilityWait", |cell| {
            geolocation::what_would_be_lost_of_visibility_wait(cell).map(str::to_string)
        }),
    ],
    ..NOTHING
};

/// How far the resource selection algorithm of an element without a resource has got with the source elements.
#[derive(Snapshot, Trace)]
struct SourceSelection {
    /// Whether it is at its waiting step.
    #[snapshot("is waiting")]
    is_waiting: bool,
    #[snapshot("candidate")]
    candidate: Option<SavedNodeRef>,
    #[snapshot("node before pointer")]
    node_before_pointer: Option<SavedNodeRef>,
}

/// A video or audio element, https://html.spec.whatwg.org/multipage/media.html#htmlmediaelement
/// The media resource is not in the file. It loads again, of which the page hears only what is new.
#[derive(Snapshot, Trace)]
struct MediaState {
    #[snapshot("currentSrc")]
    current_src: Utf16String,
    #[snapshot("networkState")]
    network_state: Utf16FlyString,
    #[snapshot("readyState")]
    ready_state: Utf16FlyString,
    #[snapshot("error")]
    error: Option<Ref<MediaError>>,
    #[snapshot("official playback position")]
    current_time: f64,
    #[snapshot("default playback start position")]
    default_playback_start_position: f64,
    #[snapshot("duration")]
    duration: f64,
    #[snapshot("timeline offset")]
    timeline_offset: f64,
    #[snapshot("buffered")]
    buffered: Vec<(f64, f64)>,
    #[snapshot("paused")]
    paused: bool,
    #[snapshot("ended")]
    ended: bool,
    #[snapshot("defaultPlaybackRate")]
    default_playback_rate: f64,
    #[snapshot("playbackRate")]
    playback_rate: f64,
    #[snapshot("volume")]
    volume: f64,
    #[snapshot("muted")]
    muted: bool,
    #[snapshot("muted state is not default")]
    muted_state_is_set: bool,
    #[snapshot("can autoplay flag")]
    can_autoplay: bool,
    #[snapshot("show poster flag")]
    show_poster: bool,
    #[snapshot("loadeddata was fired")]
    has_fired_loadeddata: bool,
    #[snapshot("playing was fired")]
    has_fired_playing: bool,
    #[snapshot("videoWidth and videoHeight")]
    video_dimensions: Option<(u32, u32)>,
    #[snapshot("resource selection among source elements")]
    source_selection: Option<SourceSelection>,
    #[snapshot("list of pending play promises")]
    pending_play_promises: Vec<StoredPromise>,
    #[snapshot("audioTracks")]
    audio_tracks: Option<Ref<AudioTrackList>>,
    #[snapshot("videoTracks")]
    video_tracks: Option<Ref<VideoTrackList>>,
    #[snapshot("textTracks")]
    text_tracks: Option<Ref<TextTrackList>>,
}

impl NodePart for MediaState {
    const NAME: &'static str = "video or audio element";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let SavedMedia {
            current_src,
            network_state,
            ready_state,
            error,
            error_code: in_part!("MediaState: error"),
            current_time,
            default_playback_start_position,
            duration,
            timeline_offset,
            buffered,
            paused,
            ended,
            default_playback_rate,
            playback_rate,
            volume,
            muted,
            muted_state_is_set,
            can_autoplay,
            show_poster,
            has_fired_loadeddata,
            has_fired_playing,
            video_dimensions,
            source_selection,
            pending_play_promises,
        } = match dom_snapshot::saved_media(on_main_thread(writer.vm()), node.cell())? {
            Ok(saved) => saved,
            Err(what) => {
                writer.refuse(what);
                return None;
            }
        };
        Some(Self {
            current_src,
            network_state: Utf16FlyString::from_utf8(network_state),
            ready_state: Utf16FlyString::from_utf8(ready_state),
            error: error.map(|error| crate::bindings::interface::interface_cell(&error).object()),
            current_time,
            default_playback_start_position,
            duration,
            timeline_offset,
            buffered,
            paused,
            ended,
            default_playback_rate,
            playback_rate,
            volume,
            muted,
            muted_state_is_set,
            can_autoplay,
            show_poster,
            has_fired_loadeddata,
            has_fired_playing,
            video_dimensions,
            source_selection: source_selection.map(|selection| SourceSelection {
                is_waiting: selection.is_waiting,
                candidate: selection.candidate.map(SavedNodeRef),
                node_before_pointer: selection.node_before_pointer.map(SavedNodeRef),
            }),
            pending_play_promises: pending_play_promises.into_iter().map(StoredPromise::from).collect(),
            audio_tracks: list_that_is_not_as_new(writer, node),
            video_tracks: list_that_is_not_as_new(writer, node),
            text_tracks: list_that_is_not_as_new(writer, node),
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if !node.class_id().is_a(NodeClassId::HTMLMediaElement) {
            return Err(Refusal::damaged(
                "the state of a video or audio element is of something else",
            ));
        }
        let state_of = |name: &Utf16FlyString| {
            let name = fly_to_utf8(name);
            media_state_of_name(&name).ok_or_else(|| Refusal::unknown_choice("state of a media element", &name))
        };
        let saved = SavedMedia {
            current_src: self.current_src,
            network_state: state_of(&self.network_state)?,
            ready_state: state_of(&self.ready_state)?,
            error: self.error.map(interface_object_ref),
            error_code: 0,
            current_time: self.current_time,
            default_playback_start_position: self.default_playback_start_position,
            duration: self.duration,
            timeline_offset: self.timeline_offset,
            buffered: self.buffered,
            paused: self.paused,
            ended: self.ended,
            default_playback_rate: self.default_playback_rate,
            playback_rate: self.playback_rate,
            volume: self.volume,
            muted: self.muted,
            muted_state_is_set: self.muted_state_is_set,
            can_autoplay: self.can_autoplay,
            show_poster: self.show_poster,
            has_fired_loadeddata: self.has_fired_loadeddata,
            has_fired_playing: self.has_fired_playing,
            video_dimensions: self.video_dimensions,
            source_selection: self.source_selection.map(|selection| SavedSourceSelection {
                is_waiting: selection.is_waiting,
                candidate: selection.candidate.map(|node| node.0),
                node_before_pointer: selection.node_before_pointer.map(|node| node.0),
            }),
            pending_play_promises: self.pending_play_promises.into_iter().map(Into::into).collect(),
        };
        let (error, audio_tracks) = (self.error, self.audio_tracks);
        after_insertion(loader, Stage::Elements, move |loader| {
            let error_code = error.map_or(Ok(0), |error| u8::try_from(error.code));
            let saved = SavedMedia {
                error_code: error_code.map_err(|_| Refusal::damaged("the code of a MediaError is none"))?,
                ..saved
            };
            let has_enabled_audio_track = audio_tracks.is_some_and(|tracks| tracks.has_enabled_track());
            dom_snapshot::restore_media(
                on_main_thread(loader.vm()),
                node.cell(),
                &saved,
                has_enabled_audio_track,
            );
            Ok(())
        });
        Ok(())
    }
}

/// https://html.spec.whatwg.org/multipage/media.html#dom-track-track
#[derive(Snapshot)]
struct TextTrackOfElement {
    #[snapshot("track")]
    text_track: Ref<TextTrack>,
}

impl NodePart for TextTrackOfElement {
    const NAME: &'static str = "track element";

    fn of(_: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let cell = dom_snapshot::text_track_of(node)?;
        // SAFETY: A track element keeps its TextTrack alive.
        let text_track = unsafe { Gc::<CellHeader>::from_non_null(cell.cast()).cast_unchecked() };
        Some(Self { text_track })
    }

    fn restore(self, _: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        if dom_snapshot::text_track_of(node).is_none() {
            return Err(Refusal::damaged("the state of a track element is of something else"));
        }
        dom_snapshot::restore_text_track(node, interface_object_ref(self.text_track));
        Ok(())
    }
}

/// What a loaded page does not have any more, and is told so by the events that pages know.
#[derive(Snapshot, Trace)]
struct LostWithDevice {
    /// Each with whether it was made fullscreen through the prefixed API.
    /// https://fullscreen.spec.whatwg.org/#fullscreen-element
    #[snapshot("elements in fullscreen")]
    fullscreen_elements: Vec<(SavedNodeRef, bool)>,
    /// https://w3c.github.io/pointerlock/#dfn-pointer-lock-target
    #[snapshot("node document of the pointer-lock target")]
    document_of_pointer_lock: Option<SavedNodeRef>,
}

impl LostWithDevice {
    fn of_page(writer: &mut Writer<'_>) -> Option<Self> {
        let document = document_for(writer, writer.realm())?;
        let fullscreen_elements = fullscreen_elements_for_snapshot(on_main_thread(writer.vm()), document.cell());
        for (element, is_prefixed) in &fullscreen_elements {
            let event_type = if *is_prefixed {
                "webkitfullscreenchange"
            } else {
                "fullscreenchange"
            };
            if !page_listens_for(writer, *element, event_type) {
                writer.refuse("an element in fullscreen whose page does not listen for its end");
            }
        }
        let document_of_pointer_lock = pointer_lock::document_of_pointer_lock().unwrap_or_else(|what| {
            writer.refuse(what);
            None
        });
        let document_of_pointer_lock = document_of_pointer_lock.and_then(|document| {
            let document = nodes::as_node(nodes::cell_of(document.cell()))?;
            if !page_listens_for(writer, document, "pointerlockchange") {
                writer.refuse("a locked pointer whose page does not listen for its end");
            }
            Some(SavedNodeRef(document))
        });
        (!fullscreen_elements.is_empty() || document_of_pointer_lock.is_some()).then(|| Self {
            fullscreen_elements: fullscreen_elements
                .into_iter()
                .map(|(element, is_prefixed)| (SavedNodeRef(element), is_prefixed))
                .collect(),
            document_of_pointer_lock,
        })
    }

    fn tell_page(self, vm: &Vm, _: &DeferGc<'_>) {
        for (element, is_prefixed) in self.fullscreen_elements {
            tell_page_of_end_of_fullscreen(on_main_thread(vm), element.0.cell(), is_prefixed);
        }
        if let Some(document) = self.document_of_pointer_lock {
            pointer_lock::tell_page_of_end_of_pointer_lock(vm, DomNode::from(document.0.cell()));
        }
    }
}

fn navigator_of(vm: &Vm, realm: Gc<Realm>) -> Ref<Navigator> {
    Navigator::of_window(vm, &window_of(realm))
}

fn geolocation_of(vm: &Vm, realm: Gc<Realm>) -> Result<Ref<Geolocation>, Refusal> {
    let navigator = navigator_of(vm, realm);
    with_call_context(vm, realm, |cx| navigator.geolocation(cx))
        .map_err(|_| Refusal::new("this build has no navigator.geolocation"))
}

/// A list of tracks that a media element makes with itself.
trait TrackList: Interface {
    const NAME_IN_FILES: &'static str;
    /// Its position among those of dom_snapshot::media_track_lists().
    const POSITION: usize;
    type Saved: SnapshotField;

    fn media_element(&self) -> Option<NodeRef>;
    fn is_as_new(&self) -> bool;
    fn event_target(&self) -> &CppEventTarget;
    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved;
    fn restore(&self, vm: &Vm, defer_gc: &DeferGc<'_>, saved: Self::Saved);
    fn after_load(&self, vm: &Vm);
}

impl TrackList for AudioTrackList {
    const NAME_IN_FILES: &'static str = "AudioTrackList";
    const POSITION: usize = 0;
    type Saved = Vec<Ref<AudioTrack>>;

    fn media_element(&self) -> Option<NodeRef> {
        self.media_element_of_snapshot()
    }

    fn is_as_new(&self) -> bool {
        self.audio_tracks().is_empty()
    }

    fn event_target(&self) -> &CppEventTarget {
        self.event_target()
    }

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        self.tracks_of_snapshot(writer.defer_gc())
    }

    fn restore(&self, vm: &Vm, defer_gc: &DeferGc<'_>, saved: Self::Saved) {
        self.restore_tracks(vm, defer_gc, saved);
    }

    fn after_load(&self, vm: &Vm) {
        self.after_load_of_snapshot(vm);
    }
}

impl TrackList for VideoTrackList {
    const NAME_IN_FILES: &'static str = "VideoTrackList";
    const POSITION: usize = 1;
    type Saved = Vec<Ref<VideoTrack>>;

    fn media_element(&self) -> Option<NodeRef> {
        self.media_element_of_snapshot()
    }

    fn is_as_new(&self) -> bool {
        self.video_tracks().is_empty()
    }

    fn event_target(&self) -> &CppEventTarget {
        self.event_target()
    }

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        self.tracks_of_snapshot(writer.defer_gc())
    }

    fn restore(&self, vm: &Vm, defer_gc: &DeferGc<'_>, saved: Self::Saved) {
        self.restore_tracks(vm, defer_gc, saved);
    }

    fn after_load(&self, vm: &Vm) {
        self.after_load_of_snapshot(vm);
    }
}

impl TrackList for TextTrackList {
    const NAME_IN_FILES: &'static str = "TextTrackList";
    const POSITION: usize = 2;
    type Saved = SavedTextTrackList;

    fn media_element(&self) -> Option<NodeRef> {
        self.media_element_of_snapshot()
    }

    fn is_as_new(&self) -> bool {
        self.is_as_new()
    }

    fn event_target(&self) -> &CppEventTarget {
        self.event_target()
    }

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        self.to_saved(writer)
    }

    fn restore(&self, vm: &Vm, defer_gc: &DeferGc<'_>, saved: Self::Saved) {
        self.restore(vm, defer_gc, saved);
    }

    fn after_load(&self, _: &Vm) {
        // NB: A text track has its list in its record.
    }
}

/// The list of the element, whose cell is one of the class.
fn list_of<L: TrackList>(element: NodeRef) -> Option<Ref<L>> {
    let cell = dom_snapshot::media_track_lists(element)[L::POSITION]?;
    // SAFETY: The element keeps its lists alive, and each is in its place.
    Some(unsafe { Gc::<CellHeader>::from_non_null(cell.cast()).cast_unchecked() })
}

fn list_that_is_not_as_new<L: TrackList>(writer: &mut Writer<'_>, element: NodeRef) -> Option<Ref<L>> {
    let list = list_of::<L>(element)?;
    let has_listeners = EventTargetState::of_target(writer, TrackList::event_target(&***list).cell()).is_some();
    (has_listeners || !TrackList::is_as_new(&***list) || list.main_world_wrapper().is_some()).then_some(list)
}

/// The list of tracks of a video or audio element, which has it from the start.
struct TrackListKind<L>(PhantomData<L>);

impl<L: TrackList> KindByHand for TrackListKind<L> {
    const NAME: &'static str = L::NAME_IN_FILES;
    const FIELD_COUNT: usize = 2;

    /// The media element.
    fn head() -> Wire {
        Wire::Reference
    }

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("tracks", L::Saved::wire()));
        fields.push(Field::new("event target", Wire::optional(EventTargetState::wire())));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        // SAFETY: The kind has cells of the class only.
        let list: Ref<L> = unsafe { cell.cast_unchecked() };
        let Some(element) = TrackList::media_element(&***list) else {
            writer.refuse("a track list of a SourceBuffer");
            return;
        };
        if writer.is_searching() {
            writer.enter_field("media element");
        }
        writer.write_head(|writer| nodes::write_reference(writer, element.cell()));
        writer.enter_field("tracks");
        TrackList::to_saved(&***list, writer).write(writer);
        writer.enter_field("event target");
        EventTargetState::of_target(writer, TrackList::event_target(&***list).cell()).write(writer);
        interfaces::refer_to_wrapper(&**list, writer);
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let element = nodes::read_reference(loader)?;
        let list = element
            .class_id()
            .is_a(NodeClassId::HTMLMediaElement)
            .then(|| list_of::<L>(element))
            .flatten()
            .ok_or_else(|| Refusal::damaged("the element of a track list has none"))?;
        Ok(list.upcast())
    }

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        // SAFETY: The kind has cells of the class only.
        let list: Ref<L> = unsafe { cell.cast_unchecked() };
        if index == 0 {
            let saved = L::Saved::read(loader, wire)?;
            TrackList::restore(&***list, loader.vm(), loader.defer_gc(), saved);
        } else if let Some(state) = Option::<EventTargetState>::read(loader, wire)? {
            after_insertion(loader, Stage::Listeners, move |loader| {
                state.restore_to(loader, TrackList::event_target(&***list).cell());
                Ok(())
            });
        }
        Ok(())
    }

    fn after_load(cell: Gc<CellHeader>, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        // SAFETY: The kind has cells of the class only.
        let list: Ref<L> = unsafe { cell.cast_unchecked() };
        TrackList::after_load(&***list, loader.vm());
        Ok(())
    }
}
