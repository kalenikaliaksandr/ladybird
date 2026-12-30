/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Video and audio elements, their tracks, and media sessions.

use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedMedia};

use super::groups::{Group, NOTHING};
use super::parts::{NodePart, part};
use super::prelude::*;
use crate::bindings::world::on_main_thread;

pub(super) const GROUP: Group = Group {
    node_parts: &[part::<MediaState>()],
    made_again: &[
        "AudioTrack",
        "AudioTrackList",
        "PictureInPictureController",
        "TextTrackList",
        "TimeRanges",
        "VideoTrack",
        "VideoTrackList",
    ],
    ..NOTHING
};

/// A video or audio element that has not played. https://html.spec.whatwg.org/multipage/media.html#htmlmediaelement
// FIXME: The media resource loads again.
#[derive(Snapshot)]
struct MediaState {
    #[snapshot("volume")]
    volume: f64,
    #[snapshot("playbackRate")]
    playback_rate: f64,
    #[snapshot("defaultPlaybackRate")]
    default_playback_rate: f64,
    #[snapshot("muted")]
    muted: bool,
    #[snapshot("muted was set")]
    muted_state_is_set: bool,
    #[snapshot("can autoplay")]
    can_autoplay: bool,
    #[snapshot("show poster")]
    show_poster: bool,
    #[snapshot("has a media resource")]
    has_resource: bool,
}

impl NodePart for MediaState {
    const NAME: &'static str = "video or audio element";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        let SavedMedia {
            volume,
            playback_rate,
            default_playback_rate,
            muted,
            muted_state_is_set,
            can_autoplay,
            show_poster,
            has_resource,
        } = dom_snapshot::saved_media(on_main_thread(writer.vm()), node.cell())?;
        Some(Self {
            volume,
            playback_rate,
            default_playback_rate,
            muted,
            muted_state_is_set,
            can_autoplay,
            show_poster,
            has_resource,
        })
    }

    fn restore(self, _: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        dom_snapshot::restore_media_later(
            node,
            SavedMedia {
                volume: self.volume,
                playback_rate: self.playback_rate,
                default_playback_rate: self.default_playback_rate,
                muted: self.muted,
                muted_state_is_set: self.muted_state_is_set,
                can_autoplay: self.can_autoplay,
                show_poster: self.show_poster,
                has_resource: self.has_resource,
            },
        );
        Ok(())
    }
}
