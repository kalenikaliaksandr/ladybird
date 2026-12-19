/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Which frames that Windows.Graphics.Capture delivers a stream makes into frames of its own, and when they count as
//! captured.
//!
//! The system delivers a frame whenever the source changes on screen, up to the refresh rate of the display, and the
//! stream keeps those that are due at its own frame rate. A frame that arrives a little before it is due is kept, so
//! that a rate that divides the refresh rate keeps every frame that it should despite the jitter of delivery.

use ak::time::{Duration, MonotonicTime};
use libmedia_rust::gfx::Size;

#[derive(Default)]
pub struct FramePacer {
    next_frame_due_at: Option<MonotonicTime>,
}

impl FramePacer {
    /// Whether to keep the frame that arrived at the time, for a stream whose frames are the interval apart.
    pub fn keeps_frame_arriving_at(&mut self, arrived_at: MonotonicTime, interval: Duration) -> bool {
        let early_by_at_most = Duration::from_nanoseconds(interval.to_nanoseconds().wrapping_div(4));
        if let Some(due_at) = self.next_frame_due_at
            && arrived_at + early_by_at_most < due_at
        {
            return false;
        }
        let next_due_at = self.next_frame_due_at.unwrap_or(arrived_at) + interval;
        // A stream that fell behind does not make up for the frames it missed.
        self.next_frame_due_at = Some(if next_due_at <= arrived_at {
            arrived_at + interval
        } else {
            next_due_at
        });
        true
    }

    /// The stream starts afresh, such as at another frame rate.
    pub fn restart(&mut self) {
        self.next_frame_due_at = None;
    }
}

/// The least interval that the system is asked to deliver frames of a stream at, which leaves the stream the frames
/// that arrive early.
pub fn minimum_update_interval(interval: Duration) -> Duration {
    Duration::from_nanoseconds(interval.to_nanoseconds().wrapping_div(4).wrapping_mul(3))
}

/// When a frame was captured, on the clock that MonotonicTime reads, from the time of the system that it carries,
/// which counts 100 nanoseconds at a time on the same clock. The system dates some frames by when they are shown,
/// shortly after they arrive, and no frame is taken as captured after it arrived.
pub fn captured_at(system_relative_time_in_100ns: i64, arrived_at: MonotonicTime) -> MonotonicTime {
    let system_time = MonotonicTime::from_nanoseconds(system_relative_time_in_100ns.saturating_mul(100));
    system_time.min(arrived_at)
}

/// The part of a frame's texture that shows the source: all of the source, if the texture is at least as large. The
/// texture of a frame of a source that grew shows only part of it until the frame pool is recreated at the new size,
/// and the stream makes nothing of such a frame.
pub fn shown_source_size(content: Size<u32>, texture: Size<u32>) -> Option<Size<u32>> {
    let is_shown_whole = content.width() >= 1
        && content.height() >= 1
        && content.width() <= texture.width()
        && content.height() <= texture.height();
    is_shown_whole.then_some(content)
}

/// The size of the frames that the frame pool is to be recreated with, if a frame of content of the size arrived from
/// a pool of the size.
pub fn frame_pool_size_after_frame(content: Size<u32>, pool: Size<u32>) -> Option<Size<u32>> {
    (content != pool && content.width() >= 1 && content.height() >= 1).then_some(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(milliseconds: f64) -> MonotonicTime {
        MonotonicTime::from_nanoseconds((milliseconds * 1_000_000.0) as i64)
    }

    fn kept_frames(pacer: &mut FramePacer, arrivals: &[f64], interval_in_milliseconds: f64) -> Vec<f64> {
        let interval = Duration::from_seconds_f64(interval_in_milliseconds / 1000.0);
        arrivals
            .iter()
            .copied()
            .filter(|&arrival| pacer.keeps_frame_arriving_at(at(arrival), interval))
            .collect()
    }

    fn arrivals_at(refresh_interval: f64, count: usize) -> Vec<f64> {
        (0..count).map(|index| index as f64 * refresh_interval).collect()
    }

    #[test]
    fn a_rate_that_divides_the_refresh_rate_keeps_every_frame_due() {
        let arrivals = arrivals_at(1000.0 / 60.0, 12);
        assert_eq!(
            kept_frames(&mut FramePacer::default(), &arrivals, 1000.0 / 30.0).len(),
            6
        );
        assert_eq!(
            kept_frames(&mut FramePacer::default(), &arrivals, 1000.0 / 60.0).len(),
            12
        );
        assert_eq!(
            kept_frames(&mut FramePacer::default(), &arrivals, 1000.0 / 15.0).len(),
            3
        );
    }

    #[test]
    fn jitter_in_delivery_keeps_the_rate() {
        // Frames at 60 Hz, each up to 2 ms early or late, for a stream at 30 frames a second.
        let arrivals: Vec<f64> = (0..60)
            .map(|index| index as f64 * 1000.0 / 60.0 + if index % 3 == 0 { -2.0 } else { 2.0 })
            .collect();
        let kept = kept_frames(&mut FramePacer::default(), &arrivals, 1000.0 / 30.0);
        assert_eq!(kept.len(), 30);
    }

    #[test]
    fn a_rate_that_does_not_divide_the_refresh_rate_averages_out() {
        let arrivals = arrivals_at(1000.0 / 60.0, 600);
        let kept = kept_frames(&mut FramePacer::default(), &arrivals, 1000.0 / 24.0);
        assert!((239..=241).contains(&kept.len()), "kept {}", kept.len());
    }

    #[test]
    fn a_stream_that_falls_behind_does_not_make_up_for_missed_frames() {
        let mut pacer = FramePacer::default();
        // Nothing changes on screen for a second, after which frames arrive at 60 Hz again.
        let arrivals = [0.0, 1000.0, 1016.7, 1033.3, 1050.0, 1066.7];
        assert_eq!(
            kept_frames(&mut pacer, &arrivals, 1000.0 / 30.0),
            vec![0.0, 1000.0, 1033.3, 1066.7]
        );
    }

    #[test]
    fn a_restarted_stream_keeps_its_next_frame() {
        let mut pacer = FramePacer::default();
        assert_eq!(kept_frames(&mut pacer, &[0.0, 16.7], 100.0), vec![0.0]);
        pacer.restart();
        assert_eq!(kept_frames(&mut pacer, &[33.3], 100.0), vec![33.3]);
    }

    #[test]
    fn the_system_is_asked_for_frames_somewhat_more_often_than_the_rate() {
        assert_eq!(
            minimum_update_interval(Duration::from_milliseconds(40)),
            Duration::from_milliseconds(30)
        );
    }

    #[test]
    fn a_frame_counts_as_captured_no_later_than_it_arrived() {
        let arrived_at = at(1000.0);
        // Dated by when it is shown, 8 ms after it arrived.
        assert_eq!(captured_at(10_080_000, arrived_at), arrived_at);
        // Dated by when it was composed, 3 ms before it arrived.
        assert_eq!(captured_at(9_970_000, arrived_at), at(997.0));
    }

    #[test]
    fn a_frame_is_used_only_if_its_texture_shows_the_whole_source() {
        let size = |width, height| Size::new(width, height);
        assert_eq!(shown_source_size(size(800, 600), size(800, 600)), Some(size(800, 600)));
        // A source that shrank shows in the corner of the larger texture.
        assert_eq!(shown_source_size(size(640, 480), size(800, 600)), Some(size(640, 480)));
        // A source that grew, until the pool is recreated.
        assert_eq!(shown_source_size(size(1024, 600), size(800, 600)), None);
        assert_eq!(shown_source_size(size(800, 601), size(800, 600)), None);
        assert_eq!(shown_source_size(size(0, 600), size(800, 600)), None);
    }

    #[test]
    fn the_frame_pool_follows_the_size_of_the_source() {
        let size = |width, height| Size::new(width, height);
        assert_eq!(frame_pool_size_after_frame(size(800, 600), size(800, 600)), None);
        assert_eq!(
            frame_pool_size_after_frame(size(640, 480), size(800, 600)),
            Some(size(640, 480))
        );
        assert_eq!(
            frame_pool_size_after_frame(size(1024, 768), size(800, 600)),
            Some(size(1024, 768))
        );
        assert_eq!(frame_pool_size_after_frame(size(0, 0), size(800, 600)), None);
    }
}
