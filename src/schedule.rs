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

//! When Snapcast audio is to be heard (R-11 to R-14).

use std::time::Duration;

use crate::airplay::LATENCY;

/// What the receiver adds to the declared latency (the 0.25 s of sync packets with flag 7).
pub const RECEIVER_DELAY: Duration = Duration::from_millis(250);

/// How far ahead of being heard audio has to be with the session: the declared latency plus the
/// receiver's own delay.
#[allow(clippy::cast_possible_truncation)]
pub const LEAD_USEC: i64 = (LATENCY.as_micros() + RECEIVER_DELAY.as_micros()) as i64;

/// Headroom audio needs on arrival beyond [`LEAD_USEC`], for scheduling and network jitter.
const HEADROOM_USEC: i64 = 200_000;

/// Maps Snapcast timestamps to the server time at which the audio is to be heard.
#[derive(Debug, Clone)]
pub struct Schedule {
    sync: bool,
    /// The snapserver buffer minus the client's latency setting.
    offset_usec: i64,
    /// Without sync: the offset fixed when the session's audio began.
    free_offset_usec: Option<i64>,
    /// How much later than intended everything plays, because audio arrived too late for it.
    shift_usec: i64,
    warned: bool,
}

impl Schedule {
    /// A schedule in sync with the other Snapcast clients (`sync`), or one that only keeps the
    /// audio continuous.
    #[must_use]
    pub fn new(sync: bool) -> Self {
        Self {
            sync,
            offset_usec: 0,
            free_offset_usec: None,
            shift_usec: 0,
            warned: false,
        }
    }

    /// The server's settings: its buffer, and this client's latency setting (R-14).
    pub fn server_settings(&mut self, buffer_ms: i32, latency_ms: i32) {
        self.offset_usec = (i64::from(buffer_ms) - i64::from(latency_ms)) * 1000;
    }

    /// A new session begins: nothing carries over from the last one.
    pub fn restart(&mut self) {
        self.free_offset_usec = None;
        self.shift_usec = 0;
        self.warned = false;
    }

    /// The server time at which audio with Snapcast timestamp `timestamp` is to be heard, given
    /// that it arrived at server time `now`.
    ///
    /// In sync, that is when every other Snapcast client plays it, unless it arrived too late
    /// for that (R-12): then everything is shifted once by as much as needed, so that the sound
    /// stays continuous, and this is logged. Without sync, the audio plays as soon as it can
    /// with some headroom, fixed when the session's audio began (R-13).
    pub fn play_time(&mut self, timestamp: i64, now: i64) -> i64 {
        let offset = if self.sync {
            self.offset_usec
        } else {
            *self
                .free_offset_usec
                .get_or_insert(now - timestamp + LEAD_USEC + HEADROOM_USEC)
        };
        let intended = timestamp + offset;
        let late = now + LEAD_USEC - (intended + self.shift_usec);
        if late > 0 {
            self.shift_usec += late + HEADROOM_USEC;
            if self.sync && !std::mem::replace(&mut self.warned, true) {
                tracing::warn!(
                    "Audio arrives too late to play in sync; it plays {} ms late. The \
                     snapserver buffer must be at least {} ms, plus the client's latency setting",
                    self.shift_usec / 1000,
                    (LEAD_USEC + HEADROOM_USEC) / 1000
                );
            }
        }
        intended + self.shift_usec
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000_000;

    #[test]
    fn in_sync_audio_plays_after_the_buffer_less_the_latency() {
        let mut schedule = Schedule::new(true);
        schedule.server_settings(2000, 30);
        assert_eq!(schedule.play_time(NOW, NOW), NOW + 1_970_000);
        assert_eq!(
            schedule.play_time(NOW + 20_000, NOW + 25_000),
            NOW + 1_990_000
        );
    }

    #[test]
    fn a_buffer_too_small_shifts_everything_once() {
        let mut schedule = Schedule::new(true);
        schedule.server_settings(1000, 0);
        // 1 s of buffer, but 1.25 s are needed: 250 ms late, plus headroom.
        let first = schedule.play_time(NOW, NOW);
        assert_eq!(first, NOW + LEAD_USEC + HEADROOM_USEC);
        // The next chunk follows seamlessly.
        assert_eq!(
            schedule.play_time(NOW + 20_000, NOW + 20_000),
            first + 20_000
        );
        schedule.restart();
        schedule.server_settings(2000, 0);
        assert_eq!(schedule.play_time(NOW, NOW), NOW + 2_000_000);
    }

    #[test]
    fn without_sync_audio_plays_soon_and_continuously() {
        let mut schedule = Schedule::new(false);
        schedule.server_settings(5000, 0);
        let timestamp = NOW - 3_000_000;
        let first = schedule.play_time(timestamp, NOW);
        assert_eq!(first, NOW + LEAD_USEC + HEADROOM_USEC);
        // Arrival jitter does not move it.
        assert_eq!(
            schedule.play_time(timestamp + 20_000, NOW + 30_000),
            first + 20_000
        );
        schedule.restart();
        assert_eq!(
            schedule.play_time(timestamp, NOW + 10_000_000),
            NOW + 10_000_000 + LEAD_USEC + HEADROOM_USEC
        );
    }
}
