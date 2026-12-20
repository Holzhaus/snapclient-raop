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

//! When a receiver's worker plays: the worker state machine of the specification.

use std::time::Duration;

use tokio::time::Instant;

use crate::airplay::End;

/// Delays before a failed session is tried again (R-24).
const MIN_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Where the worker is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// No session.
    Idle,
    /// A session is being set up.
    Starting,
    /// A session plays.
    Playing,
    /// The last session failed; the next try is due at the given time.
    Retrying(Instant),
    /// Another sender took the receiver over. No new session until playback is started again
    /// from Snapcast: an unmute, or audio after the stream was idle (R-20).
    Preempted,
}

/// What the worker has to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Start a session.
    Start,
    /// Stop the session.
    Stop,
}

/// The worker state machine.
#[derive(Debug, Clone)]
pub struct Playback {
    phase: Phase,
    muted: bool,
    audio: bool,
    /// Whether the stream was idle for the idle timeout and has not played since.
    quiet: bool,
    retry_delay: Duration,
}

impl Default for Playback {
    fn default() -> Self {
        Self::new()
    }
}

impl Playback {
    /// Idle and muted, without audio.
    #[must_use]
    pub fn new() -> Self {
        Self {
            phase: Phase::Idle,
            muted: true,
            audio: false,
            quiet: false,
            retry_delay: MIN_RETRY_DELAY,
        }
    }

    /// Where the worker is.
    #[must_use]
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// When the next try of a failed session is due.
    #[must_use]
    pub fn retry_at(&self) -> Option<Instant> {
        match self.phase {
            Phase::Retrying(at) => Some(at),
            _ => None,
        }
    }

    /// The client was muted or unmuted (R-17).
    pub fn set_muted(&mut self, muted: bool) -> Option<Command> {
        let was_muted = std::mem::replace(&mut self.muted, muted);
        if muted {
            return self.end_session();
        }
        if was_muted && self.phase == Phase::Preempted {
            // Unmuting starts playback from Snapcast again.
            self.phase = Phase::Idle;
        }
        self.start_if_ready()
    }

    /// Audio is flowing (R-19).
    pub fn audio(&mut self) -> Option<Command> {
        self.audio = true;
        if std::mem::take(&mut self.quiet) && self.phase == Phase::Preempted {
            // Audio after the stream was idle starts playback from Snapcast again.
            self.phase = Phase::Idle;
        }
        self.start_if_ready()
    }

    /// The stream has been idle or silent for the idle timeout: the session ends, and the next
    /// one starts when audio returns (R-18). A receiver that another sender took over stays
    /// with it until then.
    pub fn idle(&mut self) -> Option<Command> {
        self.audio = false;
        self.quiet = true;
        if self.phase == Phase::Preempted {
            return None;
        }
        self.end_session()
    }

    /// The audio stopped, for example because the connection to the server was lost.
    pub fn no_audio(&mut self) {
        self.audio = false;
    }

    /// The session plays.
    pub fn playing(&mut self) {
        if self.phase == Phase::Starting {
            self.phase = Phase::Playing;
            self.retry_delay = MIN_RETRY_DELAY;
        }
    }

    /// The session ended on its own or after a stop. Returns the delay before the next try if it
    /// failed.
    pub fn ended(&mut self, end: &End, now: Instant) -> Option<Duration> {
        if !matches!(self.phase, Phase::Starting | Phase::Playing) {
            return None;
        }
        match end {
            End::Stopped => {
                self.phase = Phase::Idle;
                None
            }
            End::Preempted => {
                self.phase = Phase::Preempted;
                None
            }
            End::Failed(_) => {
                let delay = self.retry_delay;
                self.phase = Phase::Retrying(now + delay);
                self.retry_delay = (delay * 2).min(MAX_RETRY_DELAY);
                Some(delay)
            }
        }
    }

    /// Time passed; starts a session if a retry is due.
    pub fn tick(&mut self, now: Instant) -> Option<Command> {
        match self.phase {
            Phase::Retrying(at) if now >= at => {
                self.phase = Phase::Idle;
                self.start_if_ready()
            }
            _ => None,
        }
    }

    fn start_if_ready(&mut self) -> Option<Command> {
        if self.phase == Phase::Idle && !self.muted && self.audio {
            self.phase = Phase::Starting;
            return Some(Command::Start);
        }
        None
    }

    fn end_session(&mut self) -> Option<Command> {
        match self.phase {
            Phase::Starting | Phase::Playing => {
                self.phase = Phase::Idle;
                Some(Command::Stop)
            }
            Phase::Retrying(_) | Phase::Preempted => {
                self.phase = Phase::Idle;
                None
            }
            Phase::Idle => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed() -> End {
        End::Failed("unreachable".to_owned())
    }

    #[test]
    fn plays_once_unmuted_with_audio() {
        let mut playback = Playback::new();
        assert_eq!(playback.audio(), None, "muted");
        assert_eq!(playback.set_muted(false), Some(Command::Start));
        assert_eq!(playback.phase(), Phase::Starting);
        assert_eq!(playback.audio(), None, "already starting");
        playback.playing();
        assert_eq!(playback.phase(), Phase::Playing);

        let mut playback = Playback::new();
        assert_eq!(playback.set_muted(false), None, "no audio yet");
        assert_eq!(playback.audio(), Some(Command::Start));
    }

    #[test]
    fn muting_stops_the_session() {
        let mut playback = Playback::new();
        playback.audio();
        playback.set_muted(false);
        playback.playing();
        assert_eq!(playback.set_muted(true), Some(Command::Stop));
        assert_eq!(playback.phase(), Phase::Idle);
        // The stopped session reports its end afterwards; that changes nothing.
        assert_eq!(playback.ended(&End::Stopped, Instant::now()), None);
        assert_eq!(playback.phase(), Phase::Idle);
        assert_eq!(playback.set_muted(true), None);
        assert_eq!(playback.set_muted(false), Some(Command::Start));
    }

    #[test]
    fn failures_are_retried_with_backoff() {
        let start = Instant::now();
        let mut playback = Playback::new();
        playback.audio();
        playback.set_muted(false);
        assert_eq!(
            playback.ended(&failed(), start),
            Some(Duration::from_secs(1))
        );
        assert_eq!(playback.retry_at(), Some(start + Duration::from_secs(1)));
        assert_eq!(playback.tick(start), None);
        assert_eq!(
            playback.tick(start + Duration::from_secs(1)),
            Some(Command::Start)
        );
        let again = start + Duration::from_secs(1);
        assert_eq!(
            playback.ended(&failed(), again),
            Some(Duration::from_secs(2))
        );
        for _ in 0..10 {
            playback.tick(Instant::now() + Duration::from_secs(3600));
            playback.ended(&failed(), again);
        }
        assert_eq!(playback.retry_at(), Some(again + MAX_RETRY_DELAY));

        // A session that plays resets the delay.
        playback.tick(Instant::now() + Duration::from_secs(3600));
        playback.playing();
        assert_eq!(playback.ended(&failed(), again), Some(MIN_RETRY_DELAY));
    }

    #[test]
    fn muting_cancels_a_retry() {
        let mut playback = Playback::new();
        playback.audio();
        playback.set_muted(false);
        playback.ended(&failed(), Instant::now());
        assert_eq!(playback.set_muted(true), None);
        assert_eq!(playback.phase(), Phase::Idle);
        assert_eq!(playback.tick(Instant::now() + MAX_RETRY_DELAY), None);
    }

    #[test]
    fn a_takeover_waits_for_an_unmute() {
        let mut playback = Playback::new();
        playback.audio();
        playback.set_muted(false);
        playback.playing();
        assert_eq!(playback.ended(&End::Preempted, Instant::now()), None);
        assert_eq!(playback.phase(), Phase::Preempted);
        assert_eq!(
            playback.audio(),
            None,
            "audio alone does not take the receiver back"
        );
        assert_eq!(playback.set_muted(false), None, "no change of mute");
        assert_eq!(playback.set_muted(true), None);
        assert_eq!(playback.set_muted(false), Some(Command::Start));
    }

    #[test]
    fn an_idle_stream_ends_the_session_until_audio_returns() {
        let mut playback = Playback::new();
        playback.audio();
        playback.set_muted(false);
        playback.playing();
        assert_eq!(playback.idle(), Some(Command::Stop));
        assert_eq!(playback.phase(), Phase::Idle);
        assert_eq!(playback.idle(), None);
        assert_eq!(playback.set_muted(true), None);
        assert_eq!(playback.set_muted(false), None, "no audio to play");
        assert_eq!(playback.audio(), Some(Command::Start));
    }

    #[test]
    fn an_idle_stream_cancels_a_retry() {
        let mut playback = Playback::new();
        playback.audio();
        playback.set_muted(false);
        playback.ended(&failed(), Instant::now());
        assert_eq!(playback.idle(), None);
        assert_eq!(playback.phase(), Phase::Idle);
        assert_eq!(playback.tick(Instant::now() + MAX_RETRY_DELAY), None);
    }

    #[test]
    fn audio_after_an_idle_stream_takes_the_receiver_back() {
        let mut playback = Playback::new();
        playback.audio();
        playback.set_muted(false);
        playback.playing();
        playback.ended(&End::Preempted, Instant::now());
        assert_eq!(playback.idle(), None);
        assert_eq!(playback.phase(), Phase::Preempted);
        assert_eq!(playback.audio(), Some(Command::Start));
        playback.playing();
        playback.ended(&End::Preempted, Instant::now());
        assert_eq!(playback.audio(), None, "not idle since the takeover");
    }

    #[test]
    fn without_audio_nothing_starts() {
        let mut playback = Playback::new();
        playback.audio();
        playback.no_audio();
        assert_eq!(playback.set_muted(false), None);
    }
}
