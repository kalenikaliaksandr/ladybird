/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use libaudio_rust::playback_group_id::PlaybackGroupId;
use std::cell::RefCell;
use std::collections::HashMap;

// Which groups of which tabs capture, for the Browser to show. A group captures from the moment a stream of it may, and
// whether the device delivers anything or not, until its last stream is gone.
#[derive(Default)]
pub(crate) struct CaptureActivity {
    // A group is here, with the number of its streams, exactly while the Browser has been told it captures.
    stream_counts: RefCell<HashMap<(u64, PlaybackGroupId), usize>>,
}

impl CaptureActivity {
    // Returns whether the group captures from here on.
    #[must_use]
    pub(crate) fn stream_started(&self, tab_id: u64, group: PlaybackGroupId) -> bool {
        let mut stream_counts = self.stream_counts.borrow_mut();
        let stream_count = stream_counts.entry((tab_id, group)).or_default();
        *stream_count = stream_count.wrapping_add(1);
        *stream_count == 1
    }

    // Returns whether the group no longer captures.
    #[must_use]
    pub(crate) fn stream_stopped(&self, tab_id: u64, group: PlaybackGroupId) -> bool {
        let mut stream_counts = self.stream_counts.borrow_mut();
        let Some(stream_count) = stream_counts.get_mut(&(tab_id, group)) else {
            return false;
        };
        *stream_count = stream_count.wrapping_sub(1);
        if *stream_count > 0 {
            return false;
        }
        stream_counts.remove(&(tab_id, group));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST_GROUP: PlaybackGroupId = PlaybackGroupId::new(1);
    const SECOND_GROUP: PlaybackGroupId = PlaybackGroupId::new(2);

    #[test]
    fn a_group_captures_from_its_first_stream_until_its_last_is_gone() {
        let activity = CaptureActivity::default();
        for _ in 0..2 {
            assert!(activity.stream_started(1, FIRST_GROUP));
            assert!(!activity.stream_started(1, FIRST_GROUP));
            assert!(!activity.stream_stopped(1, FIRST_GROUP));
            assert!(activity.stream_stopped(1, FIRST_GROUP));
        }
    }

    #[test]
    fn groups_and_tabs_capture_apart() {
        let activity = CaptureActivity::default();
        assert!(activity.stream_started(1, FIRST_GROUP));
        assert!(activity.stream_started(1, SECOND_GROUP));
        assert!(activity.stream_started(2, FIRST_GROUP));
        assert!(activity.stream_stopped(1, FIRST_GROUP));
        assert!(!activity.stream_started(1, SECOND_GROUP));
        assert!(activity.stream_stopped(2, FIRST_GROUP));
    }

    #[test]
    fn a_stop_without_a_start_is_ignored() {
        let activity = CaptureActivity::default();
        assert!(!activity.stream_stopped(1, FIRST_GROUP));
        assert!(activity.stream_started(1, FIRST_GROUP));
        assert!(!activity.stream_stopped(1, SECOND_GROUP));
        assert!(!activity.stream_stopped(2, FIRST_GROUP));
    }
}
