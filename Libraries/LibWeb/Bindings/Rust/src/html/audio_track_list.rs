/*
 * Copyright (c) 2023, Tim Flynn <trflynn89@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! AudioTrackList, https://html.spec.whatwg.org/multipage/media.html#audiotracklist

use core::ffi::c_void;
use core::ptr::NonNull;

use ak::Utf16String;
use libjs_rust::api::{DeferGc, GcRefCell, RecordedCell, Trace, Vm};
use libweb_rust::dom::node_ref::NodeRef;

use crate::bindings::WebIdlResult;
use crate::bindings::cpp_cell::CppCell;
use crate::bindings::event_target::CppEventTarget;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::BrandedCallContext;
use crate::html::audio_track::AudioTrack;
use crate::snapshot::prelude::*;

// https://html.spec.whatwg.org/multipage/media.html#audiotracklist
#[derive(Trace)]
pub(crate) struct AudioTrackList {
    event_target: CppEventTarget,
    this: RecordedCell<Option<Ref<AudioTrackList>>>,
    audio_tracks: GcRefCell<Vec<Ref<AudioTrack>>>,

    /// The media element whose list this is, if any.
    media_element: Option<CppCell>,
}

impl Wrappable for AudioTrackList {
    fn created(this: Ref<Self>, _: &Vm) {
        this.event_target.set_owner(this);
        this.this.set(Some(this));
    }

    fn cpp_parent(&self) -> Option<NonNull<c_void>> {
        self.event_target.as_cpp_parent()
    }
}

impl AudioTrackList {
    /// A new list, of the media element if any.
    pub(crate) fn create(vm: &Vm, media_element: Option<CppCell>) -> Ref<Self> {
        allocate(vm, |_| Self {
            event_target: CppEventTarget::new(),
            this: RecordedCell::new(None),
            audio_tracks: GcRefCell::new(Vec::new()),
            media_element,
        })
    }

    pub(crate) fn event_target(&self) -> &CppEventTarget {
        &self.event_target
    }

    /// Whether this is the list of the media element.
    pub(crate) fn is_list_of(&self, media_element: &CppCell) -> bool {
        self.media_element
            .as_ref()
            .is_some_and(|entry| entry.as_ptr() == media_element.as_ptr())
    }

    fn this(&self) -> Ref<AudioTrackList> {
        self.this.get().expect("a list knows itself once created")
    }

    pub(crate) fn add_track(&self, vm: &Vm, track: Ref<AudioTrack>) {
        self.audio_tracks.borrow_mut(vm).push(track);
        track.add_audio_track_list(vm, self.this());
    }

    pub(crate) fn remove_track(&self, vm: &Vm, track: Ref<AudioTrack>) -> bool {
        {
            let mut tracks = self.audio_tracks.borrow_mut(vm);
            let Some(index) = tracks.iter().position(|entry| entry.as_ptr() == track.as_ptr()) else {
                return false;
            };
            tracks.remove(index);
        }
        track.remove_audio_track_list(vm, self.this());
        true
    }

    pub(crate) fn remove_all_tracks(&self, vm: &Vm) {
        for track in self.audio_tracks.borrow().iter() {
            track.set_enabled_value(vm, false);
            track.remove_audio_track_list(vm, self.this());
        }
        self.audio_tracks.borrow_mut(vm).clear();
    }

    // https://html.spec.whatwg.org/multipage/media.html#dom-audiotracklist-length
    pub(crate) fn length(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u32> {
        Ok(u32::try_from(self.audio_tracks.borrow().len()).expect("a list has fewer tracks than an index can name"))
    }

    pub(crate) fn item(&self, _: &BrandedCallContext<'_>, index: u32) -> WebIdlResult<Ref<AudioTrack>> {
        // To determine the value of an indexed property for a given index index in an AudioTrackList or VideoTrackList
        // object list, the user agent must return the AudioTrack or VideoTrack object that represents the indexth
        // track in list.
        Ok(self.audio_tracks.borrow()[index as usize])
    }

    // https://html.spec.whatwg.org/multipage/media.html#dom-audiotracklist-gettrackbyid
    pub(crate) fn get_track_by_id(
        &self,
        _: &BrandedCallContext<'_>,
        id: Utf16String,
    ) -> WebIdlResult<Option<Ref<AudioTrack>>> {
        // The AudioTrackList getTrackById(id) and VideoTrackList getTrackById(id) methods must return the first
        // AudioTrack or VideoTrack object (respectively) in the AudioTrackList or VideoTrackList object (respectively)
        // whose identifier is equal to the value of the id argument (in the natural order of the list, as defined
        // above).
        // When no tracks match the given argument, the methods must return null.
        Ok(self
            .audio_tracks
            .borrow()
            .iter()
            .find(|track| track.base().id_equals(&id))
            .copied())
    }

    pub(crate) fn audio_tracks(&self) -> core::cell::Ref<'_, Vec<Ref<AudioTrack>>> {
        self.audio_tracks.borrow()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.audio_tracks.borrow().is_empty()
    }

    pub(crate) fn has_enabled_track(&self) -> bool {
        self.audio_tracks.borrow().iter().any(|track| track.enabled_value())
    }
}

impl AudioTrackList {
    pub(crate) fn media_element_of_snapshot(&self) -> Option<NodeRef> {
        // SAFETY: The media element is a live node.
        self.media_element
            .as_ref()
            .map(|element| unsafe { SavedNodeRef::of_cell(element) }.0)
    }

    pub(crate) fn tracks_of_snapshot(&self, _: &DeferGc<'_>) -> Vec<Ref<AudioTrack>> {
        let Self {
            event_target: made_again!("the kind of the list writes it"),
            this: made_again!("the head of the list has the element"),
            audio_tracks,
            media_element: made_again!("the head of the list has the element"),
        } = self;
        audio_tracks.borrow().clone()
    }

    pub(crate) fn restore_tracks(&self, vm: &Vm, _: &DeferGc<'_>, tracks: Vec<Ref<AudioTrack>>) {
        *self.audio_tracks.borrow_mut(vm) = tracks;
    }

    /// Tells the tracks that they are in the list, once they have their state.
    pub(crate) fn after_load_of_snapshot(&self, vm: &Vm) {
        for track in self.audio_tracks.borrow().iter() {
            track.add_audio_track_list(vm, self.this());
        }
    }
}
