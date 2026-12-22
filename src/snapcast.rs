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

//! The Snapcast client of a receiver.

use std::future::Future;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use snapcast_client::stream::Stream;
use snapcast_client::{AudioFrame, ClientCommand, ClientConfig, ClientEvent, SnapClient};

use crate::airplay::{self, Control, End, ServerClock, SessionHandle, Status, Target};
use crate::artwork::{self, Artwork};
use crate::audio::{self, Converter, TimedPacket};
use crate::control;
use crate::discovery::Receiver;
use crate::health::Heartbeat;
use crate::idle::{self, IdleTimer};
use crate::metadata::{ByClient, Metadata, client_key};
use crate::playback::{Command, Playback};
use crate::schedule::{LateAudio, Schedule};
use crate::volume::airplay_db;

/// How long the client may take to stop before it is aborted.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the client may take to connect to the Snapcast server before it is replaced.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest time `snapcast-client` waits before it reconnects.
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

/// How long an AirPlay session may take to stop: TEARDOWN, or a request still running.
const SESSION_STOP_TIMEOUT: Duration = Duration::from_secs(6);

/// How a receiver's client connects to the Snapcast server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSettings {
    /// Host of the Snapcast server.
    pub host: String,
    /// Stream port of the Snapcast server.
    pub port: u16,
    /// Client ID: the receiver's device ID.
    pub id: String,
    /// Configured name of the client: the receiver's AirPlay name.
    pub name: String,
    /// What Snapcast user interfaces show as the client software.
    pub software: String,
    /// Port of the control interface of the Snapcast server.
    pub control_port: u16,
    /// Whether the Snapcast volume is applied to the receiver (R-23).
    pub sync_volume: bool,
    /// Receiver volume in percent that a Snapcast volume of 100 % is mapped to.
    pub sync_volume_max: u16,
    /// Whether to play in sync with the other Snapcast clients (R-11, R-13).
    pub sync: bool,
    /// What to do with audio that arrives too late (R-12).
    pub late_audio: LateAudio,
    /// How long the stream may be idle or silent before the session ends, or `None` for never
    /// (R-18).
    pub idle_timeout: Option<Duration>,
}

/// What has to be set up for a receiver's client on the Snapcast server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientSetup {
    /// The server does not know the client yet, so it is muted first (R-4).
    pub new: bool,
    /// The client's configured name is to be set to the AirPlay name, which Snapcast user
    /// interfaces show. Otherwise they show the bridge's host name (R-2).
    pub set_name: bool,
}

impl From<&ClientSettings> for ClientConfig {
    fn from(settings: &ClientSettings) -> Self {
        ClientConfig {
            host: settings.host.clone(),
            port: settings.port,
            host_id: settings.id.clone(),
            client_name: settings.software.clone(),
            ..ClientConfig::default()
        }
    }
}

/// Format of the received audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Number of channels.
    pub channels: u16,
}

/// What the bridge knows about a receiver's client on the Snapcast server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientState {
    /// Whether the server did not know the client, so that it has to be muted first.
    new: bool,
    /// Whether the server has reported the client muted since it was found to be new.
    confirmed_muted: bool,
    /// Whether the mute was requested over the current connection.
    mute_requested: bool,
    /// The last volume the server reported: percent and mute.
    volume: Option<(u16, bool)>,
    /// Format of the audio currently received.
    format: Option<Format>,
}

impl ClientState {
    /// The state of a client that the Snapcast server knows already, or not (`new`).
    #[must_use]
    pub fn new(new: bool) -> Self {
        Self {
            new,
            confirmed_muted: false,
            mute_requested: false,
            volume: None,
            format: None,
        }
    }

    /// The server reported the client's volume. Returns whether the client has to be muted now.
    ///
    /// A new client is muted before anything else happens, so that a receiver only plays once
    /// someone unmutes it (R-4). It counts as muted until the server reports it muted: a report
    /// the server sent before it applied the mute must not read as someone unmuting it.
    pub fn volume(&mut self, percent: u16, muted: bool) -> bool {
        self.volume = Some((percent, muted));
        if !self.new || self.confirmed_muted {
            return false;
        }
        if muted {
            self.confirmed_muted = true;
            return false;
        }
        !std::mem::replace(&mut self.mute_requested, true)
    }

    /// Muting the client failed; it is tried again with the next report.
    pub fn mute_failed(&mut self) {
        self.mute_requested = false;
    }

    /// Audio arrived in `format`. Returns whether audio (re)started with it.
    pub fn audio(&mut self, format: Format) -> bool {
        self.format.replace(format) != Some(format)
    }

    /// The connection to the server was lost.
    pub fn disconnected(&mut self) {
        self.mute_requested = false;
        self.volume = None;
        self.format = None;
    }

    /// Whether the client counts as muted. A new client counts as muted until the server
    /// confirms the mute, and every client until the server has reported its volume.
    #[must_use]
    pub fn is_muted(&self) -> bool {
        (self.new && !self.confirmed_muted) || self.volume.is_none_or(|(_, muted)| muted)
    }

    /// The volume in percent, once the server has reported it.
    #[must_use]
    pub fn percent(&self) -> Option<u16> {
        self.volume.map(|(percent, _)| percent)
    }

    /// Format of the audio currently received.
    #[must_use]
    pub fn format(&self) -> Option<Format> {
        self.format
    }
}

/// Notices when the client takes too long to connect.
///
/// `snapcast-client` has no timeout of its own for this. A server that does not answer at all, such
/// as a container that is being replaced, would block it until the kernel gives up, which takes
/// about two minutes.
#[derive(Debug)]
struct ConnectWatchdog {
    /// Failed or lost connections of this client. Its reconnect delay grows with them.
    failures: u32,
    /// When the client has taken too long, unless it is connected.
    deadline: Option<Instant>,
}

impl ConnectWatchdog {
    /// A client was started, and connects right away.
    fn new(now: Instant) -> Self {
        Self {
            failures: 0,
            deadline: Some(now + CONNECT_TIMEOUT),
        }
    }

    /// The client is connected.
    fn connected(&mut self) {
        self.deadline = None;
    }

    /// The connection failed or was lost. The client waits a second longer after each failure
    /// before it connects again.
    fn disconnected(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        let delay = Duration::from_secs(self.failures.into()).min(MAX_RECONNECT_DELAY);
        self.deadline = Some(now + delay + CONNECT_TIMEOUT);
    }
}

/// A running Snapcast client.
struct RunningClient {
    commands: mpsc::Sender<ClientCommand>,
    events: mpsc::Receiver<ClientEvent>,
    frames: mpsc::Receiver<AudioFrame>,
    task: JoinHandle<anyhow::Result<()>>,
    watchdog: ConnectWatchdog,
    /// The client's own playback queue. See [`Self::clear_queue`].
    queue: std::sync::Arc<std::sync::Mutex<Stream>>,
}

impl RunningClient {
    fn start(
        client: (
            SnapClient,
            mpsc::Receiver<ClientEvent>,
            mpsc::Receiver<AudioFrame>,
        ),
    ) -> Self {
        let (mut client, events, frames) = client;
        Self {
            commands: client.command_sender(),
            queue: std::sync::Arc::clone(&client.stream),
            events,
            frames,
            task: tokio::spawn(async move { client.run().await }),
            watchdog: ConnectWatchdog::new(Instant::now()),
        }
    }

    /// Empties the client's own playback queue.
    ///
    /// `snapcast-client` adds all audio to it for a player that reads it, besides sending it to
    /// `frames`. Nothing reads it here, so it would grow for as long as audio arrives.
    fn clear_queue(&self) {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

/// Runs the receiver's Snapcast client until `shutdown` completes.
///
/// The client reconnects on its own, so this only returns on shutdown or a fatal error.
///
/// # Errors
///
/// The client failed in a way it cannot recover from.
pub async fn run(
    settings: &ClientSettings,
    setup: ClientSetup,
    receiver: watch::Receiver<Receiver>,
    mut metadata: watch::Receiver<ByClient>,
    heartbeat: &mut Heartbeat,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let client = SnapClient::new(settings.into());
    let time_provider = std::sync::Arc::clone(&client.0.time_provider);
    let time = std::sync::Arc::clone(&time_provider);
    let clock: ServerClock = std::sync::Arc::new(move || {
        snapcast_client::connection::now_usec()
            + time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .diff_to_server_usec()
    });
    let mut client = RunningClient::start(client);
    tokio::pin!(shutdown);

    let mut state = ClientState::new(setup.new);
    if setup.new {
        tracing::info!("New Snapcast client, it will be muted");
    }
    let mut set_name = setup.set_name;
    let mut output = Output {
        receiver,
        session: None,
        playback: Playback::new(),
        volume: None,
        schedule: Schedule::new(settings.sync, settings.late_audio),
        clock,
        metadata: Metadata::default(),
        artwork: None,
    };
    let mut idle = IdleTimer::new(settings.idle_timeout);
    let key = client_key(&settings.id);
    let mut artwork_fetch: Option<tokio::task::JoinHandle<(String, anyhow::Result<Artwork>)>> =
        None;
    metadata.mark_changed();
    let mut converter: Option<Converter> = None;
    // Timestamps mean nothing until the clock difference to the server is known.
    let mut time_synced = false;
    loop {
        let retry_at = output.playback.retry_at();
        let idle_at = idle.deadline();
        let connect_deadline = client.watchdog.deadline;
        tokio::select! {
            () = &mut shutdown => break,
            // Without its client, which only ends on its own if it crashed, the worker is no use.
            () = heartbeat.due() => if !client.task.is_finished() {
                heartbeat.beat();
            },
            status = output.next_status() => output.status(status),
            Ok(()) = metadata.changed() => {
                let state = metadata.borrow_and_update().get(&key).cloned().unwrap_or_default();
                if idle.stream_idle(state.idle, Instant::now()) {
                    tracing::debug!("Stream playing");
                    let command = output.playback.audio();
                    output.apply(command).await;
                } else if state.idle {
                    tracing::debug!("Stream idle");
                }
                let current = state.metadata;
                if current.art_url != output.metadata.art_url {
                    if let Some(fetch) = artwork_fetch.take() {
                        fetch.abort();
                    }
                    // The old art does not belong to the new URL, whether or not its image can
                    // be fetched.
                    output.clear_artwork();
                    artwork_fetch = current.art_url.clone().map(|url| {
                        tokio::spawn(async move {
                            let result = artwork::fetch(&url).await;
                            (url, result)
                        })
                    });
                }
                output.set_metadata(current);
            }
            joined = async {
                match &mut artwork_fetch {
                    Some(fetch) => fetch.await,
                    None => std::future::pending().await,
                }
            } => {
                artwork_fetch = None;
                match joined {
                    Ok((_, Ok(image))) => output.set_artwork(image),
                    Ok((url, Err(err))) => tracing::debug!(%url, "No album art: {err:#}"),
                    Err(err) => tracing::warn!("Fetching album art failed: {err}"),
                }
            }
            () = sleep_until(retry_at) => {
                let command = output.playback.tick(Instant::now());
                output.apply(command).await;
            }
            () = sleep_until(idle_at) => {
                if idle.expire(Instant::now()) {
                    let command = output.playback.idle();
                    if command.is_some() {
                        tracing::info!(
                            "No audio for {:?}, letting the receiver go",
                            settings.idle_timeout.unwrap_or_default()
                        );
                    }
                    output.apply(command).await;
                }
            }
            // Events still waiting may say that the client has connected, so they go first.
            () = sleep_until(connect_deadline), if client.events.is_empty() => {
                tracing::warn!(
                    "No connection to the Snapcast server within {CONNECT_TIMEOUT:?}, trying again"
                );
                client.task.abort();
                let mut next = SnapClient::new(settings.into());
                // The server clock of the output reads this one.
                next.0.time_provider = std::sync::Arc::clone(&time_provider);
                client = RunningClient::start(next);
            }
            Some(frame) = client.frames.recv() => {
                client.clear_queue();
                let format = Format { sample_rate: frame.sample_rate, channels: frame.channels };
                if state.audio(format) {
                    tracing::info!(?format, "Receiving audio from Snapcast");
                    converter = match Converter::new(format.sample_rate, format.channels) {
                        Ok(converter) => Some(converter),
                        Err(err) => {
                            tracing::error!("Cannot play this audio: {err}");
                            None
                        }
                    };
                }
                let playable = idle.chunk(idle::is_silent(&frame.samples), Instant::now());
                let Some(converter) = converter.as_mut().filter(|_| time_synced) else {
                    continue;
                };
                output.audio(converter.push_timed(&frame.samples, frame.timestamp_usec));
                if playable {
                    let command = output.playback.audio();
                    output.apply(command).await;
                }
            }
            Some(event) = client.events.recv() => match event {
                ClientEvent::Connected { host, port } => {
                    tracing::info!(%host, port, "Connected to Snapcast server");
                    client.watchdog.connected();
                }
                ClientEvent::Disconnected { reason } => {
                    tracing::warn!(%reason, "Disconnected from Snapcast server");
                    client.watchdog.disconnected(Instant::now());
                    state.disconnected();
                    converter = None;
                    time_synced = false;
                    output.playback.no_audio();
                }
                // Every change comes as server settings, followed by a `VolumeChanged` with the
                // same values, which is ignored.
                ClientEvent::TimeSyncComplete { diff_ms } => {
                    tracing::debug!(diff_ms, "Clock synchronized with the Snapcast server");
                    time_synced = true;
                }
                ClientEvent::ServerSettings { buffer_ms, latency, volume, muted } => {
                    output.schedule.server_settings(buffer_ms, latency);
                    let first = state.percent().is_none();
                    let was_muted = state.is_muted();
                    // The server knows the client once it has sent the settings. The mute goes
                    // first, so that no later report predates it.
                    if state.volume(volume, muted) {
                        match control::mute(&settings.host, settings.control_port, &settings.id, volume)
                            .await
                        {
                            Ok(()) => tracing::info!("Muted the new Snapcast client"),
                            Err(err) => {
                                tracing::warn!("Failed to mute the new Snapcast client: {err:#}");
                                state.mute_failed();
                            }
                        }
                    }
                    if set_name {
                        match control::set_name(
                            &settings.host, settings.control_port, &settings.id, &settings.name,
                        )
                        .await
                        {
                            Ok(()) => {
                                tracing::info!("Named the Snapcast client");
                                set_name = false;
                            }
                            Err(err) => tracing::warn!(
                                "Failed to name the Snapcast client, retrying with the next \
                                 settings: {err:#}"
                            ),
                        }
                    }
                    let muted = state.is_muted();
                    match (first, was_muted, muted) {
                        (true, _, _) => tracing::info!(volume, muted, "Client volume"),
                        (false, false, true) => tracing::info!(volume, "Client muted"),
                        (false, true, false) => tracing::info!(volume, "Client unmuted"),
                        _ => tracing::debug!(volume, muted, "Client volume"),
                    }
                    output.set_volume(
                        settings
                            .sync_volume
                            .then(|| airplay_db(volume, settings.sync_volume_max)),
                    );
                    let command = output.playback.set_muted(muted);
                    output.apply(command).await;
                }
                event => tracing::debug!(?event, "Snapcast event"),
            },
            else => break,
        }
    }

    output.stop().await;
    // The client only handles the stop command while it is connected, not while it waits to
    // reconnect.
    let _ = client.commands.send(ClientCommand::Stop).await;
    match tokio::time::timeout(STOP_TIMEOUT, &mut client.task).await {
        Ok(result) => result?,
        Err(_) => {
            tracing::debug!("Snapcast client did not stop, aborting it");
            client.task.abort();
            Ok(())
        }
    }
}

/// Sleeps until `at`, or forever without it.
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The receiver's side of a worker: its AirPlay session and when to have one.
struct Output {
    /// The receiver's announcement, kept current by discovery.
    receiver: watch::Receiver<Receiver>,
    session: Option<SessionHandle>,
    playback: Playback,
    /// The volume in dB to apply, if any.
    volume: Option<f64>,
    /// When the audio is to be heard.
    schedule: Schedule,
    /// The Snapcast server's clock.
    clock: ServerClock,
    /// What the client's stream is playing.
    metadata: Metadata,
    /// Its album art, once fetched.
    artwork: Option<Artwork>,
}

impl Output {
    async fn apply(&mut self, command: Option<Command>) {
        match command {
            Some(Command::Start) => {
                let target = {
                    let receiver = self.receiver.borrow();
                    receiver.addresses.first().map(|&address| Target {
                        address,
                        port: receiver.port,
                    })
                };
                if let Some(target) = target {
                    tracing::info!(address = %target.address, "Starting AirPlay session");
                    self.schedule.restart();
                    let session =
                        airplay::start(target, self.volume, std::sync::Arc::clone(&self.clock));
                    // Held by the session until its audio plays.
                    if !self.metadata.is_empty() {
                        session.send(Control::Metadata(self.metadata.now_playing()));
                    }
                    if let Some(image) = &self.artwork {
                        session.send(Control::Artwork(image.clone()));
                    }
                    self.session = Some(session);
                } else {
                    self.ended(&End::Failed("the receiver has no address".to_owned()));
                }
            }
            Some(Command::Stop) => self.stop().await,
            None => {}
        }
    }

    async fn stop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        tracing::info!("Stopping AirPlay session");
        match session.stop(SESSION_STOP_TIMEOUT).await {
            Some(End::Stopped) | None => {}
            Some(end) => tracing::debug!(?end, "AirPlay session ended while stopping"),
        }
    }

    fn set_metadata(&mut self, metadata: Metadata) {
        let changed = self.metadata.now_playing() != metadata.now_playing();
        let shown = !self.metadata.is_empty();
        self.metadata = metadata;
        if !changed {
            return;
        }
        if self.metadata.is_empty() {
            tracing::debug!("Nothing is playing");
            // A receiver keeps showing the last track until it is told otherwise.
            if !shown {
                return;
            }
        } else {
            tracing::debug!(title = ?self.metadata.title, artist = ?self.metadata.artist, "Now playing");
        }
        if let Some(session) = &self.session {
            session.send(Control::Metadata(self.metadata.now_playing()));
        }
    }

    fn clear_artwork(&mut self) {
        if self.artwork.take().is_some()
            && let Some(session) = &self.session
        {
            session.send(Control::ClearArtwork);
        }
    }

    fn set_artwork(&mut self, image: Artwork) {
        if let Some(session) = &self.session {
            session.send(Control::Artwork(image.clone()));
        }
        self.artwork = Some(image);
    }

    fn set_volume(&mut self, volume: Option<f64>) {
        if self.volume == volume {
            return;
        }
        self.volume = volume;
        if let (Some(session), Some(db)) = (&self.session, volume) {
            session.send(Control::Volume(db));
        }
    }

    fn audio(&mut self, packets: Vec<TimedPacket>) {
        let Some(session) = &self.session else {
            return;
        };
        let now = (self.clock)();
        for packet in packets {
            #[allow(clippy::cast_precision_loss)]
            let duration_usec =
                (packet.samples.len() / 2) as f64 * 1e6 / f64::from(audio::SAMPLE_RATE);
            let timing = self.schedule.timing(packet.timestamp, duration_usec, now);
            session.send(Control::Audio {
                play_time: timing.play_time,
                pace: timing.pace,
                samples: packet.samples,
            });
        }
    }

    /// The next status of the session; never without one.
    async fn next_status(&mut self) -> Status {
        match &mut self.session {
            Some(session) => session.status().await.unwrap_or_else(|| {
                Status::Ended(End::Failed("the AirPlay thread is gone".to_owned()))
            }),
            None => std::future::pending().await,
        }
    }

    fn status(&mut self, status: Status) {
        match status {
            Status::Playing => {
                tracing::info!("Playing on the receiver");
                self.playback.playing();
            }
            Status::Ended(end) => {
                self.session = None;
                self.ended(&end);
            }
        }
    }

    fn ended(&mut self, end: &End) {
        match end {
            End::Stopped => tracing::info!("AirPlay session ended"),
            End::Preempted => tracing::info!(
                "Another sender took over the receiver; playing again once unmuted in Snapcast, \
                 or when audio returns after the stream was idle"
            ),
            End::Failed(reason) => tracing::warn!("AirPlay session failed: {reason}"),
        }
        if let Some(delay) = self.playback.ended(end, Instant::now()) {
            tracing::info!("Retrying in {delay:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapcast_client::stream::PcmChunk;
    use snapcast_proto::{SampleFormat, Timeval};

    const FORMAT: Format = Format {
        sample_rate: 48_000,
        channels: 2,
    };

    #[test]
    fn connecting_is_limited_after_the_reconnect_delay() {
        let now = Instant::now();
        let mut watchdog = ConnectWatchdog::new(now);
        assert_eq!(watchdog.deadline, Some(now + CONNECT_TIMEOUT));
        watchdog.connected();
        assert_eq!(watchdog.deadline, None, "no limit while connected");
        for delay in (1..=30).chain([30, 30]) {
            watchdog.disconnected(now);
            assert_eq!(
                watchdog.deadline,
                Some(now + Duration::from_secs(delay) + CONNECT_TIMEOUT)
            );
        }
    }

    #[tokio::test]
    async fn the_clients_own_queue_is_emptied() {
        let client = SnapClient::new(ClientConfig::default());
        let queue = std::sync::Arc::clone(&client.0.stream);
        let running = RunningClient::start(client);
        running.task.abort();
        queue.lock().unwrap().add_chunk(PcmChunk::new(
            Timeval::default(),
            vec![0; 4],
            SampleFormat::default(),
        ));
        running.clear_queue();
        assert_eq!(queue.lock().unwrap().chunk_count(), 0);
    }

    #[test]
    fn known_clients_are_left_alone() {
        let mut state = ClientState::new(false);
        assert!(
            state.is_muted(),
            "muted until the server reports the volume"
        );
        assert!(!state.volume(80, false));
        assert!(!state.is_muted());
        assert_eq!(state.percent(), Some(80));
        assert!(!state.volume(80, true));
        assert!(state.is_muted());
    }

    #[test]
    fn new_clients_are_muted_once_and_keep_their_volume() {
        let mut state = ClientState::new(true);
        assert!(state.volume(100, false));
        assert!(state.is_muted());
        // A report from before the mute is not someone unmuting the client.
        assert!(!state.volume(100, false));
        assert!(state.is_muted());
        assert!(!state.volume(100, true));
        assert!(state.is_muted());
        // Once confirmed, the user can unmute it.
        assert!(!state.volume(60, false));
        assert!(!state.is_muted());
    }

    #[test]
    fn failed_mutes_are_tried_again() {
        let mut state = ClientState::new(true);
        assert!(state.volume(100, false));
        state.mute_failed();
        assert!(state.volume(100, false));
        state.disconnected();
        assert!(state.volume(100, false), "again after a reconnect");
        assert!(state.is_muted());
    }

    #[test]
    fn new_clients_that_are_muted_already_are_not_muted_again() {
        let mut state = ClientState::new(true);
        assert!(!state.volume(30, true));
        assert!(!state.volume(30, false));
        assert!(!state.is_muted());
    }

    #[test]
    fn audio_start_is_detected_once_per_format() {
        let mut state = ClientState::new(false);
        assert!(state.audio(FORMAT));
        assert!(!state.audio(FORMAT));
        let other = Format {
            sample_rate: 44_100,
            ..FORMAT
        };
        assert!(state.audio(other));
        assert_eq!(state.format(), Some(other));
        state.disconnected();
        assert!(state.audio(other));
    }

    #[test]
    fn client_config_identifies_the_receiver() {
        let settings = ClientSettings {
            host: "snapserver".into(),
            port: 1704,
            id: "00:00:5E:00:53:01".into(),
            name: "Living Room".into(),
            software: "Receiver/1.0 snapclient-raop/0.1.0".into(),
            control_port: 1705,
            sync_volume: true,
            sync_volume_max: 100,
            sync: true,
            late_audio: LateAudio::Skip,
            idle_timeout: None,
        };
        let config = ClientConfig::from(&settings);
        assert_eq!(config.host_id, "00:00:5E:00:53:01");
        assert_eq!(config.client_name, "Receiver/1.0 snapclient-raop/0.1.0");
        assert_eq!(config.port, 1704);
    }
}
