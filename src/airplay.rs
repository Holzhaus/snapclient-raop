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

//! An AirPlay 2 session with one receiver: realtime ALAC audio and volume.
//!
//! The AirPlay library is blocking, so every session runs on a thread of its own and is driven
//! through channels.

use std::net::{IpAddr, UdpSocket};
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use cidermill_airplay::audio::{
    Action, AudioSendConfig, AudioSendState, RealtimeAction, RealtimeSender, StreamFormat,
    StreamType, TimingMode,
};
use cidermill_airplay::dmap::{METADATA_CONTENT_TYPE, NowPlaying};
use cidermill_airplay::pairing::TransientStyle;
use cidermill_airplay::{
    Auth, ControlChannel, NtpTimestamp, OsRng, Protocol, Request, RtpTimestamp,
};
use tokio::sync::mpsc;

use crate::artwork::Artwork;
use crate::audio::{Packet, SAMPLE_RATE};
use crate::schedule::LEAD_USEC;
use crate::timeline::Timeline;

/// How far ahead of playback audio is sent, as declared to the receiver. The receiver adds
/// 0.25 s of its own. Below about 1 s, the Denon played unreliably.
pub const LATENCY: Duration = Duration::from_secs(1);

/// Time limit for connecting and for every request on the control connection.
const TIMEOUT: Duration = Duration::from_secs(5);

/// How often the session logs what its timeline did.
const STATS_INTERVAL: Duration = Duration::from_secs(60);

/// The Snapcast server's clock: its current time in microseconds.
pub type ServerClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// How long the thread sleeps at most while there is nothing to do.
const IDLE_SLEEP: Duration = Duration::from_millis(5);

/// Where a receiver accepts AirPlay connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// Its address.
    pub address: IpAddr,
    /// Its AirPlay port.
    pub port: u16,
}

/// What a running session is told.
#[derive(Debug, Clone, PartialEq)]
pub enum Control {
    /// Audio to be heard from a server time on, in microseconds. Audio that arrives too late
    /// for its time is not played.
    Audio {
        /// When its first frame is to be heard.
        play_time: i64,
        /// How long it plays for each µs of audio: 1, or a little less to catch up.
        pace: f64,
        /// The samples.
        samples: Packet,
    },
    /// A new volume in dB.
    Volume(f64),
    /// What is playing, to show on the receiver.
    Metadata(NowPlaying),
    /// Album art to show on the receiver.
    Artwork(Artwork),
    /// Remove the album art from the receiver.
    ClearArtwork,
    /// End the session.
    Stop,
}

/// What a session reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// The receiver accepted the stream; audio is being sent.
    Playing,
    /// The session ended. Nothing is reported after this.
    Ended(End),
}

/// Why a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// It was told to stop.
    Stopped,
    /// The receiver ended it, most likely because another sender took over.
    Preempted,
    /// It failed.
    Failed(String),
}

/// The bridge's side of a session.
#[derive(Debug)]
pub struct SessionHandle {
    control: std_mpsc::Sender<Control>,
    status: mpsc::UnboundedReceiver<Status>,
}

/// The session's side of a [`SessionHandle`].
#[derive(Debug)]
pub struct SessionSide {
    /// What the session is told.
    pub control: std_mpsc::Receiver<Control>,
    /// What it reports.
    pub status: mpsc::UnboundedSender<Status>,
}

impl SessionHandle {
    /// A connected pair of handle and session side, for a session driven by something else.
    #[must_use]
    pub fn pair() -> (Self, SessionSide) {
        let (control, control_rx) = std_mpsc::channel();
        let (status_tx, status) = mpsc::unbounded_channel();
        (
            Self { control, status },
            SessionSide {
                control: control_rx,
                status: status_tx,
            },
        )
    }

    /// Tells the session `control`. Returns `false` once the session has ended.
    pub fn send(&self, control: Control) -> bool {
        self.control.send(control).is_ok()
    }

    /// The next status. `None` once the session is gone; it reports [`Status::Ended`] first,
    /// unless it panicked.
    pub async fn status(&mut self) -> Option<Status> {
        self.status.recv().await
    }

    /// Stops the session and waits until it has ended, at most `timeout`.
    pub async fn stop(mut self, timeout: Duration) -> Option<End> {
        self.send(Control::Stop);
        tokio::time::timeout(timeout, async {
            while let Some(status) = self.status().await {
                if let Status::Ended(end) = status {
                    return Some(end);
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
    }
}

/// Starts a session with the receiver at `target` on a thread of its own. The receiver is set to
/// `volume` dB before it plays, if given. Audio is placed by play times on `clock`.
#[must_use]
pub fn start(target: Target, volume: Option<f64>, clock: ServerClock) -> SessionHandle {
    let (handle, side) = SessionHandle::pair();
    let span = tracing::Span::current();
    let spawned = std::thread::Builder::new()
        .name("airplay".to_owned())
        .spawn(move || {
            let _entered = span.enter();
            let end = run(target, volume, &clock, &side.control, &side.status)
                .unwrap_or_else(|err| End::Failed(err.to_string()));
            let _ = side.status.send(Status::Ended(end));
        });
    if let Err(err) = spawned {
        // The side was moved into the closure that failed to start, so the handle reports the
        // end as a closed channel.
        tracing::error!("Failed to start the AirPlay thread: {err}");
    }
    handle
}

/// Runs the session until it ends.
fn run(
    target: Target,
    mut volume: Option<f64>,
    server_clock: &ServerClock,
    control: &std_mpsc::Receiver<Control>,
    status: &mpsc::UnboundedSender<Status>,
) -> cidermill_airplay::Result<End> {
    let mut channel = ControlChannel::builder(target.address.to_string())
        .port(target.port)
        .timeout(TIMEOUT)
        .connect()?;
    channel.authenticate(Auth::Transient(TransientStyle::Ios26), &mut OsRng)?;
    // Holds the timing server, which answers the receiver's clock requests.
    let _session = channel.start_media_session()?;

    let local = channel.connection().local_ip();
    let data = UdpSocket::bind((local, 0))?;
    let control_socket = UdpSocket::bind((local, 0))?;
    control_socket.set_nonblocking(true)?;
    let config = AudioSendConfig::generate(
        channel.connection(),
        StreamType::Realtime,
        StreamFormat::ALAC_44100_16_STEREO,
        control_socket.local_addr()?.port(),
        TimingMode::Ntp,
        &mut OsRng,
    );
    let mut state = AudioSendState::new(config);
    let latency_frames =
        u32::try_from(LATENCY.as_millis() * u128::from(SAMPLE_RATE) / 1000).unwrap_or(u32::MAX);

    let clock = Instant::now();
    let mut sender: Option<RealtimeSender> = None;
    let mut timeline = Timeline::new();
    // Metadata and artwork wait for the first audio packet: the receiver needs the RTP time
    // they apply from.
    let mut metadata: Option<NowPlaying> = None;
    let mut artwork: Option<Artwork> = None;
    let mut clear_artwork = false;
    let mut audio_sent = false;
    let mut refused_logged = false;
    let mut stopping = false;
    let mut stats_at = Duration::ZERO;
    let mut logged = timeline.stats();
    let mut buffer = [0u8; 2048];
    loop {
        loop {
            match control.try_recv() {
                Ok(Control::Audio {
                    play_time,
                    pace,
                    samples,
                }) => {
                    if !stopping {
                        timeline.push_paced(play_time, pace, samples);
                    }
                }
                Ok(Control::Metadata(now_playing)) => metadata = Some(now_playing),
                Ok(Control::Artwork(image)) => {
                    artwork = Some(image);
                    clear_artwork = false;
                }
                Ok(Control::ClearArtwork) => {
                    artwork = None;
                    clear_artwork = true;
                }
                Ok(Control::Volume(db)) => {
                    volume = Some(db);
                    if sender.is_some() {
                        state.set_volume(db);
                    }
                }
                Ok(Control::Stop) | Err(std_mpsc::TryRecvError::Disconnected) => {
                    if !std::mem::replace(&mut stopping, true) {
                        state.stop();
                    }
                    break;
                }
                Err(std_mpsc::TryRecvError::Empty) => break,
            }
        }

        let now = clock.elapsed();
        match state.poll(now) {
            Action::Send { request, .. } => {
                let response = channel.session_request(request)?;
                state.on_response(&response)?;
            }
            Action::ConnectData { data_port, .. } => {
                data.connect((target.address, data_port))?;
                state.data_connected();
            }
            Action::StartStreaming { .. } => {
                sender = Some(
                    RealtimeSender::from_state(&state, target.address, now)?
                        .with_latency_frames(latency_frames),
                );
                // Before the first audio packet, so that the receiver never plays at the volume
                // it had before.
                if let Some(volume) = volume {
                    state.set_volume(volume);
                }
                let _ = status.send(Status::Playing);
            }
            Action::Finished => return Ok(End::Stopped),
            Action::Failed {
                reason,
                step,
                status: code,
            } => return Ok(End::Failed(format!("{step:?} failed ({code:?}): {reason}"))),
            _ => {
                let Some(sender) = sender.as_mut().filter(|_| !stopping) else {
                    std::thread::sleep(IDLE_SLEEP);
                    continue;
                };
                while let Ok((read, from)) = control_socket.recv_from(&mut buffer) {
                    sender.receive_control(&buffer[..read], from);
                }
                if audio_sent && (metadata.is_some() || artwork.is_some() || clear_artwork) {
                    let uri = &state.config().session_uri;
                    let rtp_time = sender.next_timestamp();
                    let requests = metadata
                        .take()
                        .map(|now_playing| {
                            set_parameter(
                                uri,
                                METADATA_CONTENT_TYPE,
                                now_playing.encode(),
                                rtp_time,
                            )
                        })
                        .into_iter()
                        .chain(artwork.take().map(|image| {
                            set_parameter(uri, image.format.content_type(), image.data, rtp_time)
                        }))
                        .chain(std::mem::take(&mut clear_artwork).then(|| {
                            set_parameter(uri, NO_ARTWORK_CONTENT_TYPE, Vec::new(), rtp_time)
                        }));
                    for request in requests {
                        let content_type = request.headers.get("Content-Type").map(str::to_owned);
                        let response = channel.session_request(request)?;
                        if !(200..300).contains(&response.status) {
                            if !std::mem::replace(&mut refused_logged, true) {
                                tracing::warn!(
                                    status = response.status,
                                    ?content_type,
                                    "The receiver refused now-playing information"
                                );
                            }
                        } else {
                            tracing::debug!(?content_type, "Sent now-playing information");
                        }
                    }
                    continue;
                }
                // A sync packet names the next packet's RTP time as playing at the NTP time
                // given here, so that is the time the packet is due, not the time now.
                let due = sender.next_packet_due();
                let ntp = if due >= now {
                    NtpTimestamp::now().wrapping_add(due - now)
                } else {
                    NtpTimestamp::now().wrapping_sub(now - due)
                };
                match sender.next_action(now, ntp) {
                    RealtimeAction::Send(out) => {
                        let _ = control_socket.send_to(out.data, out.to);
                    }
                    RealtimeAction::Audio => {
                        sender.skip_to_backlog(sender.next_packet_due(), now);
                        // A packet sent when it is due is heard the declared latency plus the
                        // receiver's own delay later: take the audio meant for then.
                        let due = sender.next_packet_due();
                        #[allow(clippy::cast_precision_loss)]
                        let heard = server_clock() as f64
                            + (due.as_secs_f64() - now.as_secs_f64()) * 1e6
                            + LEAD_USEC as f64;
                        let packet = timeline.pull(heard);
                        if now >= stats_at + STATS_INTERVAL {
                            stats_at = now;
                            let stats = timeline.stats();
                            if stats != logged {
                                tracing::debug!(?stats, "Timeline");
                                logged = stats;
                            }
                        }
                        let bytes = sender.packet(&packet)?;
                        match data.send(bytes) {
                            Ok(_) => {}
                            // The receiver closed the stream's ports: another sender took over.
                            Err(err) if err.kind() == std::io::ErrorKind::ConnectionRefused => {
                                return Ok(End::Preempted);
                            }
                            Err(err) => return Err(err.into()),
                        }
                        audio_sent = true;
                    }
                    RealtimeAction::Wait(until) => {
                        std::thread::sleep(until.saturating_sub(now).min(IDLE_SLEEP));
                    }
                }
            }
        }
    }
}

/// The content type that removes the album art from a receiver.
const NO_ARTWORK_CONTENT_TYPE: &str = "image/none";

/// A `SET_PARAMETER` with now-playing information or artwork, taking effect at `rtp_time`.
///
/// The `RTP-Info` header is required: the Denon answers 400 without it. The AirPlay library
/// does not send it yet, so the request is built here.
fn set_parameter(uri: &str, content_type: &str, body: Vec<u8>, rtp_time: RtpTimestamp) -> Request {
    let mut request = Request::new("SET_PARAMETER", uri.to_owned(), Protocol::Rtsp, body);
    request.headers.set("Content-Type", content_type);
    request
        .headers
        .set("RTP-Info", format!("rtptime={}", rtp_time.get()));
    request
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_playing_requests_name_their_rtp_time() {
        let request = set_parameter(
            "rtsp://192.0.2.1/1234",
            METADATA_CONTENT_TYPE,
            vec![1, 2, 3],
            RtpTimestamp::new(4_000_000_000),
        );
        assert_eq!(request.method, "SET_PARAMETER");
        assert_eq!(request.uri, "rtsp://192.0.2.1/1234");
        assert_eq!(
            request.headers.get("Content-Type"),
            Some("application/x-dmap-tagged")
        );
        assert_eq!(request.headers.get("RTP-Info"), Some("rtptime=4000000000"));
        assert_eq!(request.body, [1, 2, 3]);
    }
}
