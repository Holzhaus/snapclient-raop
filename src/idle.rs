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

//! When a receiver's stream has stopped playing for long enough to let the receiver go (R-18,
//! R-19).
//!
//! The stream counts as quiet while the server reports it idle, while its chunks are digital
//! silence, and while no chunks arrive at all. Once it has been quiet for the idle timeout, the
//! timer expires. Quiet passages and fades never count: only samples that are exactly zero do.

use std::time::Duration;

use tokio::time::Instant;

/// Whether a chunk of samples is digital silence: every sample exactly zero.
#[must_use]
pub fn is_silent(samples: &[f32]) -> bool {
    samples.iter().all(|&sample| sample == 0.0)
}

/// The idle timer of a receiver's stream.
#[derive(Debug, Clone)]
pub struct IdleTimer {
    /// How long the stream may be quiet, or `None` to never let the receiver go.
    timeout: Option<Duration>,
    /// Whether the server reports the stream idle.
    stream_idle: bool,
    /// Since when the stream has been idle or silent, if it is.
    quiet_since: Option<Instant>,
    /// The last chunk, or the last time the stream started playing.
    last_sign: Option<Instant>,
    /// Whether the timer has expired since the stream last played.
    expired: bool,
}

impl IdleTimer {
    /// A timer that expires after `timeout` of quiet, or never.
    #[must_use]
    pub fn new(timeout: Option<Duration>) -> Self {
        Self {
            timeout,
            stream_idle: false,
            quiet_since: None,
            last_sign: None,
            expired: false,
        }
    }

    /// A chunk arrived. Returns whether it is audio to play: not silent, and not from a stream
    /// the server reports idle. With no timeout, every chunk is.
    pub fn chunk(&mut self, silent: bool, now: Instant) -> bool {
        self.last_sign = Some(now);
        if self.timeout.is_none() {
            return true;
        }
        if silent || self.stream_idle {
            self.quiet_since.get_or_insert(now);
            return false;
        }
        self.plays(now);
        true
    }

    /// The server reported the stream idle or not. Returns whether that is audio returning: a
    /// stream that goes from idle to playing.
    pub fn stream_idle(&mut self, idle: bool, now: Instant) -> bool {
        let was_idle = std::mem::replace(&mut self.stream_idle, idle);
        if self.timeout.is_none() || idle == was_idle {
            return false;
        }
        if idle {
            self.quiet_since.get_or_insert(now);
            return false;
        }
        self.plays(now);
        true
    }

    /// When the timer expires, unless the stream plays before; `None` if it does not run.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        let timeout = self.timeout?;
        if self.expired {
            return None;
        }
        [self.quiet_since, self.last_sign]
            .into_iter()
            .flatten()
            .min()
            .map(|since| since + timeout)
    }

    /// Time passed. Returns whether the timer expired: once, until the stream plays again.
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            self.expired = true;
            return true;
        }
        false
    }

    fn plays(&mut self, now: Instant) {
        self.last_sign = Some(now);
        self.quiet_since = None;
        self.expired = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(30);

    fn secs(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    #[test]
    fn only_exact_zeros_are_silence() {
        assert!(is_silent(&[0.0, -0.0, 0.0]));
        assert!(is_silent(&[]));
        assert!(!is_silent(&[0.0, 1e-9, 0.0]), "a fade is not silence");
    }

    #[test]
    fn audio_keeps_the_timer_from_expiring() {
        let start = Instant::now();
        let mut timer = IdleTimer::new(Some(TIMEOUT));
        assert_eq!(timer.deadline(), None, "nothing to wait for before audio");
        for second in 0..100 {
            assert!(timer.chunk(false, secs(start, second)));
            assert!(!timer.expire(secs(start, second)));
        }
        assert_eq!(timer.deadline(), Some(secs(start, 99 + 30)));
    }

    #[test]
    fn silence_expires_once_until_audio_returns() {
        let start = Instant::now();
        let mut timer = IdleTimer::new(Some(TIMEOUT));
        assert!(timer.chunk(false, start));
        for second in 1..=40 {
            assert!(
                !timer.chunk(true, secs(start, second)),
                "silence is no audio"
            );
        }
        // Quiet since second 1.
        assert_eq!(timer.deadline(), Some(secs(start, 31)));
        assert!(!timer.expire(secs(start, 30)));
        assert!(timer.expire(secs(start, 31)));
        assert!(!timer.expire(secs(start, 32)), "only once");
        assert_eq!(timer.deadline(), None);
        assert!(!timer.chunk(true, secs(start, 50)));
        assert_eq!(timer.deadline(), None, "still expired");

        assert!(timer.chunk(false, secs(start, 60)), "audio returns");
        assert_eq!(timer.deadline(), Some(secs(start, 90)));
    }

    #[test]
    fn a_short_pause_does_not_expire() {
        let start = Instant::now();
        let mut timer = IdleTimer::new(Some(TIMEOUT));
        timer.chunk(false, start);
        timer.chunk(true, secs(start, 1));
        timer.chunk(true, secs(start, 20));
        timer.chunk(false, secs(start, 25));
        assert!(!timer.expire(secs(start, 40)));
        assert_eq!(timer.deadline(), Some(secs(start, 55)));
    }

    #[test]
    fn missing_chunks_expire() {
        let start = Instant::now();
        let mut timer = IdleTimer::new(Some(TIMEOUT));
        timer.chunk(false, start);
        assert!(!timer.expire(secs(start, 29)));
        assert!(timer.expire(secs(start, 30)));
    }

    #[test]
    fn an_idle_stream_expires_even_with_sound() {
        let start = Instant::now();
        let mut timer = IdleTimer::new(Some(TIMEOUT));
        timer.chunk(false, start);
        assert!(!timer.stream_idle(true, secs(start, 5)));
        assert!(!timer.chunk(false, secs(start, 6)), "the server says idle");
        assert!(!timer.stream_idle(true, secs(start, 10)), "no change");
        assert_eq!(timer.deadline(), Some(secs(start, 35)));
        assert!(timer.expire(secs(start, 35)));

        assert!(
            timer.stream_idle(false, secs(start, 100)),
            "the stream plays again"
        );
        assert_eq!(timer.deadline(), Some(secs(start, 130)));
        assert!(timer.chunk(false, secs(start, 101)));
        assert!(!timer.stream_idle(false, secs(start, 102)), "no change");
    }

    #[test]
    fn a_stream_that_plays_but_stays_silent_still_expires() {
        let start = Instant::now();
        let mut timer = IdleTimer::new(Some(TIMEOUT));
        timer.stream_idle(true, start);
        assert!(timer.stream_idle(false, secs(start, 1)));
        assert!(!timer.chunk(true, secs(start, 2)));
        assert!(timer.expire(secs(start, 32)));
    }

    #[test]
    fn without_a_timeout_everything_is_audio_and_nothing_expires() {
        let start = Instant::now();
        let mut timer = IdleTimer::new(None);
        assert!(timer.chunk(true, start));
        assert!(!timer.stream_idle(true, start));
        assert!(timer.chunk(false, start));
        assert!(!timer.stream_idle(false, start));
        assert_eq!(timer.deadline(), None);
        assert!(!timer.expire(secs(start, 3600)));
    }
}
