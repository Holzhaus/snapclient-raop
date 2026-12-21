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

/// How long audio has to keep arriving too late before [`LateAudio::Skip`] plays it late after
/// all: then the buffer is too small, and skipping would leave the receiver silent.
const SKIP_LIMIT_USEC: i64 = 1_000_000;

/// How much faster than normal [`LateAudio::AdjustTempo`] plays to catch up: one part in this
/// many, 0.2 %.
const CATCH_UP_RATE: f64 = 500.0;

/// Headroom [`LateAudio::AdjustTempo`] leaves on arrival when it catches up.
const CATCH_UP_HEADROOM_USEC: i64 = HEADROOM_USEC / 2;

/// What to do with audio that arrives too late to be heard when it is due (R-12).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum LateAudio {
    /// Play it late, and everything after it as late, for the rest of the session.
    Ignore,
    /// Leave it out, so that a stall in the network is a short dropout and the receiver stays in
    /// time. Audio that keeps arriving too late for a second is played late, as with `ignore`.
    #[default]
    Skip,
    /// Play it late, then catch up by playing 0.2 % faster while audio arrives in time.
    AdjustTempo,
}

/// When a chunk of audio is to be heard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timing {
    /// Server time at which its first frame is to be heard, in µs.
    pub play_time: i64,
    /// How long it plays for each µs of audio: 1, or a little less while catching up.
    pub pace: f64,
}

/// Maps Snapcast timestamps to the server time at which the audio is to be heard.
#[derive(Debug, Clone)]
pub struct Schedule {
    sync: bool,
    late_audio: LateAudio,
    /// The snapserver buffer minus the client's latency setting.
    offset_usec: i64,
    /// Without sync: the offset fixed when the session's audio began.
    free_offset_usec: Option<i64>,
    /// How much later than intended everything plays, because audio arrived too late for it.
    shift_usec: i64,
    /// While audio is being skipped: the timestamp of the first chunk skipped, and how late the
    /// latest one arrived.
    skipping: Option<(i64, i64)>,
    warned: bool,
}

impl Schedule {
    /// A schedule in sync with the other Snapcast clients (`sync`), or one that only keeps the
    /// audio continuous, handling audio that arrives too late as `late_audio` says.
    #[must_use]
    pub fn new(sync: bool, late_audio: LateAudio) -> Self {
        Self {
            sync,
            late_audio,
            offset_usec: 0,
            free_offset_usec: None,
            shift_usec: 0,
            skipping: None,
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
        self.skipping = None;
        self.warned = false;
    }

    /// When the chunk with Snapcast timestamp `timestamp` and `duration_usec` µs of audio is to
    /// be heard, given that it arrived at server time `now`.
    ///
    /// In sync, that is when every other Snapcast client plays it. Without sync, the audio plays
    /// as soon as it can with some headroom, fixed when the session's audio began (R-13).
    ///
    /// Audio that arrived too late for that is handled as the schedule's [`LateAudio`] says
    /// (R-12). Its time is still returned when it is to be skipped: the timeline then plays the
    /// part of it that is still in time, and silence for the rest. While catching up, the chunk
    /// plays a little faster, so that the next one starts where it ends.
    pub fn timing(&mut self, timestamp: i64, duration_usec: f64, now: i64) -> Timing {
        let offset = if self.sync {
            self.offset_usec
        } else {
            *self
                .free_offset_usec
                .get_or_insert(now - timestamp + LEAD_USEC + HEADROOM_USEC)
        };
        let intended = timestamp + offset;
        let slack = intended + self.shift_usec - (now + LEAD_USEC);
        let play_time = intended + self.shift_usec;
        let mut pace = 1.0;

        if slack < 0 {
            let late = -slack;
            match self.late_audio {
                LateAudio::Ignore | LateAudio::AdjustTempo => self.delay(late),
                LateAudio::Skip => {
                    let (since, _) = *self.skipping.get_or_insert((timestamp, late));
                    if timestamp - since >= SKIP_LIMIT_USEC {
                        self.skipping = None;
                        self.delay(late);
                    } else {
                        self.skipping = Some((since, late));
                    }
                }
            }
            return Timing {
                play_time: intended + self.shift_usec,
                pace,
            };
        }
        if let Some((_, late)) = self.skipping.take() {
            tracing::info!(
                "Skipped audio that arrived up to {} ms too late, to stay in time",
                late / 1000
            );
        }
        if self.late_audio == LateAudio::AdjustTempo && self.shift_usec > 0 {
            // What this chunk plays shorter, and everything after it earlier.
            #[allow(clippy::cast_possible_truncation)]
            let step = ((duration_usec / CATCH_UP_RATE) as i64)
                .min(slack - CATCH_UP_HEADROOM_USEC)
                .min(self.shift_usec);
            if step > 0 {
                self.shift_usec -= step;
                #[allow(clippy::cast_precision_loss)]
                {
                    pace = 1.0 - step as f64 / duration_usec;
                }
                if self.shift_usec == 0 {
                    tracing::info!("Caught up after audio that arrived too late");
                }
            }
        }
        Timing { play_time, pace }
    }

    /// Plays everything from now on later, as audio arrived `late` µs too late.
    fn delay(&mut self, late: i64) {
        self.shift_usec += late + HEADROOM_USEC;
        let shift_ms = self.shift_usec / 1000;
        if !self.sync {
            tracing::debug!(
                shift_ms,
                "Audio arrived too late; it plays later from now on"
            );
        } else if !std::mem::replace(&mut self.warned, true) {
            let then = if self.late_audio == LateAudio::AdjustTempo {
                ", catching up while audio arrives in time"
            } else {
                ""
            };
            tracing::warn!(
                "Audio arrives too late to play in sync; it plays {shift_ms} ms late{then}. The \
                 snapserver buffer must be at least {} ms, plus the client's latency setting",
                (LEAD_USEC + HEADROOM_USEC) / 1000
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000_000;

    /// One Snapcast chunk.
    const CHUNK: i64 = 20_000;

    /// When a chunk with `timestamp` that arrived at `now` is to be heard.
    fn at(schedule: &mut Schedule, timestamp: i64, now: i64) -> i64 {
        #[allow(clippy::cast_precision_loss)]
        schedule.timing(timestamp, CHUNK as f64, now).play_time
    }

    #[test]
    fn in_sync_audio_plays_after_the_buffer_less_the_latency() {
        let mut schedule = Schedule::new(true, LateAudio::Skip);
        schedule.server_settings(2000, 30);
        assert_eq!(at(&mut schedule, NOW, NOW), NOW + 1_970_000);
        assert_eq!(
            at(&mut schedule, NOW + CHUNK, NOW + 25_000),
            NOW + 1_990_000
        );
    }

    #[test]
    fn a_buffer_too_small_shifts_everything_once() {
        let mut schedule = Schedule::new(true, LateAudio::Ignore);
        schedule.server_settings(1000, 0);
        // 1 s of buffer, but 1.25 s are needed: 250 ms late, plus headroom.
        let first = at(&mut schedule, NOW, NOW);
        assert_eq!(first, NOW + LEAD_USEC + HEADROOM_USEC);
        // The next chunk follows seamlessly.
        assert_eq!(at(&mut schedule, NOW + CHUNK, NOW + CHUNK), first + CHUNK);
        schedule.restart();
        schedule.server_settings(2000, 0);
        assert_eq!(at(&mut schedule, NOW, NOW), NOW + 2_000_000);
    }

    #[test]
    fn without_sync_audio_plays_soon_and_continuously() {
        let mut schedule = Schedule::new(false, LateAudio::Skip);
        schedule.server_settings(5000, 0);
        let timestamp = NOW - 3_000_000;
        let first = at(&mut schedule, timestamp, NOW);
        assert_eq!(first, NOW + LEAD_USEC + HEADROOM_USEC);
        // Arrival jitter does not move it.
        assert_eq!(
            at(&mut schedule, timestamp + CHUNK, NOW + 30_000),
            first + CHUNK
        );
        schedule.restart();
        assert_eq!(
            at(&mut schedule, timestamp, NOW + 10_000_000),
            NOW + 10_000_000 + LEAD_USEC + HEADROOM_USEC
        );
    }

    /// Plays chunks for `usec` of audio from `timestamp` on, each arriving `age` µs after its
    /// timestamp, and returns how much later than in sync the last one plays.
    fn play(schedule: &mut Schedule, timestamp: i64, usec: i64, age: i64) -> i64 {
        let mut shift = 0;
        for n in 0..usec / CHUNK {
            let chunk = timestamp + n * CHUNK;
            shift = at(schedule, chunk, chunk + age) - (chunk + 1_500_000);
        }
        shift
    }

    /// A schedule with a buffer of 1.5 s, which leaves 250 ms for audio to arrive.
    fn with_buffer(late_audio: LateAudio) -> Schedule {
        let mut schedule = Schedule::new(true, late_audio);
        schedule.server_settings(1500, 0);
        schedule
    }

    #[test]
    fn ignored_late_audio_plays_late_for_the_rest_of_the_session() {
        let mut schedule = with_buffer(LateAudio::Ignore);
        assert_eq!(play(&mut schedule, NOW, 1_000_000, 50_000), 0);
        // A stall: audio arrives 375 ms after its timestamp, 125 ms too late.
        assert_eq!(
            play(&mut schedule, NOW + 1_000_000, CHUNK, 375_000),
            325_000
        );
        assert_eq!(
            play(&mut schedule, NOW + 1_020_000, 60_000_000, 50_000),
            325_000
        );
    }

    #[test]
    fn skipped_late_audio_leaves_the_rest_in_sync() {
        let mut schedule = with_buffer(LateAudio::Skip);
        assert_eq!(play(&mut schedule, NOW, 1_000_000, 50_000), 0);
        // A stall of 200 ms: the chunks arriving too late keep their time, and are left out.
        assert_eq!(play(&mut schedule, NOW + 1_000_000, 200_000, 375_000), 0);
        assert_eq!(play(&mut schedule, NOW + 1_200_000, 1_000_000, 50_000), 0);
        // Another one later is just as short.
        assert_eq!(play(&mut schedule, NOW + 2_200_000, 900_000, 375_000), 0);
        assert_eq!(play(&mut schedule, NOW + 3_100_000, 1_000_000, 50_000), 0);
    }

    #[test]
    fn skipping_gives_way_to_a_buffer_too_small() {
        let mut schedule = with_buffer(LateAudio::Skip);
        // Every chunk is 150 ms too late: after a second, it plays late instead of not at all.
        assert_eq!(play(&mut schedule, NOW, SKIP_LIMIT_USEC, 400_000), 0);
        let late = play(&mut schedule, NOW + SKIP_LIMIT_USEC, CHUNK, 400_000);
        assert_eq!(late, 150_000 + HEADROOM_USEC);
        assert_eq!(
            play(&mut schedule, NOW + 1_020_000, 10_000_000, 400_000),
            late
        );
    }

    #[test]
    fn adjusted_tempo_catches_up_after_late_audio() {
        let mut schedule = with_buffer(LateAudio::AdjustTempo);
        assert_eq!(play(&mut schedule, NOW, 1_000_000, 50_000), 0);
        assert_eq!(
            play(&mut schedule, NOW + 1_000_000, CHUNK, 375_000),
            325_000
        );
        // 0.2 % faster: 40 µs earlier with every chunk of 20 ms after the first.
        assert_eq!(
            play(&mut schedule, NOW + 1_020_000, 1_000_000, 50_000),
            325_000 - 49 * 40
        );
        // Caught up after 325 ms / 0.2 % = 162.5 s, and in sync from then on.
        assert_eq!(play(&mut schedule, NOW + 2_020_000, 170_000_000, 50_000), 0);
        assert_eq!(play(&mut schedule, NOW + 172_020_000, 1_000_000, 50_000), 0);
    }

    #[test]
    fn a_chunk_that_catches_up_ends_where_the_next_begins() {
        let mut schedule = with_buffer(LateAudio::AdjustTempo);
        at(&mut schedule, NOW, NOW + 375_000);
        let duration = 7_981.859;
        let first = schedule.timing(NOW + CHUNK, duration, NOW + CHUNK + 50_000);
        assert!(first.pace < 1.0 && first.pace > 0.997, "{first:?}");
        #[allow(clippy::cast_possible_truncation)]
        let next = schedule.timing(
            NOW + CHUNK + duration.round() as i64,
            duration,
            NOW + CHUNK + 58_000,
        );
        #[allow(clippy::cast_precision_loss)]
        let end = first.play_time as f64 + duration * first.pace;
        #[allow(clippy::cast_precision_loss)]
        let gap = (next.play_time as f64 - end).abs();
        assert!(gap < 1.0, "{first:?} {next:?}");
        // In time, nothing to catch up: normal pace.
        let mut schedule = with_buffer(LateAudio::AdjustTempo);
        assert!((schedule.timing(NOW, duration, NOW).pace - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn adjusted_tempo_keeps_headroom_with_a_buffer_too_small() {
        let mut schedule = with_buffer(LateAudio::AdjustTempo);
        // Every chunk arrives 400 ms after its timestamp, 150 ms too late. It catches up only as
        // far as leaves 100 ms of headroom, and then stays.
        play(&mut schedule, NOW, 200_000_000, 400_000);
        assert_eq!(
            play(&mut schedule, NOW + 200_000_000, 1_000_000, 400_000),
            150_000 + CATCH_UP_HEADROOM_USEC
        );
    }
}
