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

use snapcast_client::{ClientCommand, ClientConfig, ClientEvent, SnapClient};

use crate::control;

/// How long the client may take to stop before it is aborted.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// How a receiver's client connects to the Snapcast server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSettings {
    /// Host of the Snapcast server.
    pub host: String,
    /// Stream port of the Snapcast server.
    pub port: u16,
    /// Client ID: the receiver's device ID.
    pub id: String,
    /// Client name: the receiver's AirPlay name.
    pub name: String,
    /// Port of the control interface of the Snapcast server.
    pub control_port: u16,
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
            client_name: settings.name.clone(),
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
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let (mut client, mut events, mut frames) = SnapClient::new(settings.into());
    let commands = client.command_sender();
    let mut client_task = tokio::spawn(async move { client.run().await });
    tokio::pin!(shutdown);

    let mut state = ClientState::new(setup.new);
    if setup.new {
        tracing::info!("New Snapcast client, it will be muted");
    }
    let mut set_name = setup.set_name;
    loop {
        tokio::select! {
            () = &mut shutdown => break,
            Some(frame) = frames.recv() => {
                let format = Format { sample_rate: frame.sample_rate, channels: frame.channels };
                if state.audio(format) {
                    tracing::info!(?format, "Receiving audio from Snapcast");
                }
            }
            Some(event) = events.recv() => match event {
                ClientEvent::Connected { host, port } => {
                    tracing::info!(%host, port, "Connected to Snapcast server");
                }
                ClientEvent::Disconnected { reason } => {
                    tracing::warn!(%reason, "Disconnected from Snapcast server");
                    state.disconnected();
                }
                // Every change comes as server settings, followed by a `VolumeChanged` with the
                // same values, which is ignored.
                ClientEvent::ServerSettings { volume, muted, .. } => {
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
                }
                event => tracing::debug!(?event, "Snapcast event"),
            },
            else => break,
        }
    }

    // The client only handles the stop command while it is connected, not while it waits to
    // reconnect.
    let _ = commands.send(ClientCommand::Stop).await;
    match tokio::time::timeout(STOP_TIMEOUT, &mut client_task).await {
        Ok(result) => result?,
        Err(_) => {
            tracing::debug!("Snapcast client did not stop, aborting it");
            client_task.abort();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMAT: Format = Format {
        sample_rate: 48_000,
        channels: 2,
    };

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
            control_port: 1705,
        };
        let config = ClientConfig::from(&settings);
        assert_eq!(config.host_id, "00:00:5E:00:53:01");
        assert_eq!(config.client_name, "Living Room");
        assert_eq!(config.port, 1704);
    }
}
