// Copyright (c) 2026 Jan Holthuis <jan.holthuis@rub.de>
//
// This program is free software: you can redistribute it and/or modify it under the terms of the
// GNU General Public License as published by the Free Software Foundation, version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along with this program. If
// not, see <https://www.gnu.org/licenses/>.
//
// SPDX-License-Identifier: GPL-3.0

//! Audio held by the time it is to be heard, and read out for each AirPlay packet.

use std::collections::VecDeque;

use crate::audio::{FRAMES_PER_PACKET, Packet, SAMPLE_RATE};

/// Length of one frame in microseconds.
const FRAME_USEC: f64 = 1_000_000.0 / SAMPLE_RATE as f64;

/// An error beyond which the read position jumps instead of being corrected gradually.
const RESYNC_USEC: f64 = 5_000.0;

/// An error below which the read position is left alone, so that the noise of the clock estimate
/// causes no corrections.
const DEADBAND_USEC: f64 = 100.0;

/// Most audio held, in microseconds of play time ahead of the read position.
const MAX_AHEAD_USEC: f64 = 20_000_000.0;

/// Contiguous audio from one play time on.
#[derive(Debug)]
struct Segment {
    /// Play time of the first frame, in microseconds of server time.
    start: f64,
    /// Interleaved stereo samples.
    samples: Vec<i32>,
}

impl Segment {
    fn frames(&self) -> usize {
        self.samples.len() / 2
    }

    #[allow(clippy::cast_precision_loss)]
    fn end(&self) -> f64 {
        self.start + self.frames() as f64 * FRAME_USEC
    }
}

/// What the timeline did, for the log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Jumps of the read position.
    pub resyncs: u64,
    /// Frames repeated or skipped to follow the clock.
    pub corrections: u64,
    /// Frames played as silence because no audio was there.
    pub missing: u64,
}

/// Audio held by play time, read out at the time each packet will be heard.
#[derive(Debug, Default)]
pub struct Timeline {
    segments: VecDeque<Segment>,
    /// Play time of the next frame to read.
    cursor: Option<f64>,
    stats: Stats,
}

impl Timeline {
    /// An empty timeline.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// What the timeline did so far.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Adds interleaved stereo `samples` whose first frame is to be heard at `start` µs.
    #[allow(clippy::cast_precision_loss)]
    pub fn push(&mut self, start: i64, samples: Vec<i32>) {
        let start = start as f64;
        if let Some(cursor) = self.cursor
            && start > cursor + MAX_AHEAD_USEC
        {
            return;
        }
        match self.segments.back_mut() {
            // Continues the last segment within half a frame: one segment keeps reads exact.
            Some(last) if (last.end() - start).abs() < FRAME_USEC / 2.0 => {
                last.samples.extend(samples);
            }
            _ => self.segments.push_back(Segment { start, samples }),
        }
    }

    /// The packet to be heard from `desired` µs on.
    ///
    /// The read position follows `desired`: within a small error it is left alone, up to 5 ms
    /// it moves by one frame per packet, and beyond that it jumps.
    #[allow(clippy::cast_precision_loss)]
    pub fn pull(&mut self, desired: f64) -> Packet {
        let mut cursor = match self.cursor {
            Some(cursor) if (cursor - desired).abs() <= RESYNC_USEC => cursor,
            Some(_) => {
                self.stats.resyncs += 1;
                desired
            }
            None => desired,
        };
        let error = cursor - desired;
        if error > DEADBAND_USEC {
            // Ahead: repeat a frame.
            cursor -= FRAME_USEC;
            self.stats.corrections += 1;
        } else if error < -DEADBAND_USEC {
            // Behind: skip a frame.
            cursor += FRAME_USEC;
            self.stats.corrections += 1;
        }

        let mut packet = Vec::with_capacity(FRAMES_PER_PACKET * 2);
        for n in 0..FRAMES_PER_PACKET {
            let at = cursor + n as f64 * FRAME_USEC;
            match self.frame_at(at) {
                Some(frame) => packet.extend_from_slice(&frame),
                None => {
                    packet.extend_from_slice(&[0, 0]);
                    self.stats.missing += 1;
                }
            }
        }
        let next = cursor + FRAMES_PER_PACKET as f64 * FRAME_USEC;
        self.cursor = Some(next);
        while self
            .segments
            .front()
            .is_some_and(|segment| segment.end() <= next)
        {
            self.segments.pop_front();
        }
        packet
    }

    /// The frame to be heard at `at`, if there is one.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn frame_at(&self, at: f64) -> Option<[i32; 2]> {
        let segment = self.segments.iter().find(|segment| {
            segment.start - FRAME_USEC / 2.0 <= at && at < segment.end() - FRAME_USEC / 2.0
        })?;
        // Non-negative by the search above, and below the number of frames.
        let index = ((at - segment.start) / FRAME_USEC).round().max(0.0) as usize;
        let index = index.min(segment.frames() - 1);
        Some([segment.samples[2 * index], segment.samples[2 * index + 1]])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames numbered from `first`, in both channels, so that a read shows where it came from.
    #[allow(clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
    fn numbered(first: usize, frames: usize) -> Vec<i32> {
        (first..first + frames)
            .flat_map(|n| [n as i32, -(n as i32)])
            .collect()
    }

    fn left(packet: &[i32]) -> Vec<i32> {
        packet.iter().step_by(2).copied().collect()
    }

    #[allow(clippy::cast_precision_loss)]
    fn at_frame(n: usize) -> f64 {
        1_000_000.0 + n as f64 * FRAME_USEC
    }

    #[test]
    fn reads_follow_the_play_time() {
        let mut timeline = Timeline::new();
        timeline.push(1_000_000, numbered(0, 1000));
        let packet = timeline.pull(at_frame(10));
        assert_eq!(packet.len(), FRAMES_PER_PACKET * 2);
        assert_eq!(left(&packet)[..3], [10, 11, 12]);
        assert_eq!(&packet[..2], &[10, -10]);
        // The next read continues where this one ended.
        let packet = timeline.pull(at_frame(10 + FRAMES_PER_PACKET));
        assert_eq!(left(&packet)[0], 10 + 352);
        assert_eq!(timeline.stats(), Stats::default());
    }

    #[test]
    fn contiguous_pushes_read_as_one() {
        let mut timeline = Timeline::new();
        timeline.push(1_000_000, numbered(0, 300));
        #[allow(clippy::cast_possible_truncation)]
        timeline.push(at_frame(300).round() as i64, numbered(300, 300));
        let expected: Vec<i32> = (100..452).collect();
        assert_eq!(left(&timeline.pull(at_frame(100))), expected);
    }

    #[test]
    fn missing_audio_is_silence() {
        let mut timeline = Timeline::new();
        timeline.push(1_000_000, numbered(1, 100));
        let packet = left(&timeline.pull(at_frame(50)));
        assert_eq!(packet[..50].to_vec(), (51..=100).collect::<Vec<i32>>());
        assert!(packet[50..].iter().all(|&s| s == 0));
        assert_eq!(timeline.stats().missing, 302);
        assert!(left(&Timeline::new().pull(0.0)).iter().all(|&s| s == 0));
    }

    #[test]
    fn small_errors_are_corrected_one_frame_at_a_time() {
        let mut timeline = Timeline::new();
        timeline.push(1_000_000, numbered(0, 10_000));
        let first = left(&timeline.pull(at_frame(0)))[0];
        assert_eq!(first, 0);
        // The clock says we are 10 frames (227 µs) behind: one frame is skipped per packet.
        let next = left(&timeline.pull(at_frame(352 + 10)));
        assert_eq!(next[0], 353);
        let next = left(&timeline.pull(at_frame(704 + 10)));
        assert_eq!(next[0], 706);
        assert_eq!(timeline.stats().corrections, 2);
        assert_eq!(timeline.stats().resyncs, 0);
    }

    #[test]
    fn large_errors_jump() {
        let mut timeline = Timeline::new();
        timeline.push(1_000_000, numbered(0, 10_000));
        timeline.pull(at_frame(0));
        // 1000 frames (23 ms) off.
        let next = left(&timeline.pull(at_frame(352 + 1000)));
        assert_eq!(next[0], 1352);
        assert_eq!(timeline.stats().resyncs, 1);
    }

    #[test]
    fn played_audio_is_dropped() {
        let mut timeline = Timeline::new();
        timeline.push(1_000_000, numbered(0, 352));
        timeline.push(2_000_000, numbered(0, 352));
        timeline.pull(at_frame(0));
        assert_eq!(timeline.segments.len(), 1);
    }

    #[test]
    fn audio_far_ahead_is_refused() {
        let mut timeline = Timeline::new();
        timeline.pull(1_000_000.0);
        timeline.push(1_000_000 + 60_000_000, numbered(0, 352));
        assert!(timeline.segments.is_empty());
    }
}
