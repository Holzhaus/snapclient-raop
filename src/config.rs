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

//! Command-line and environment configuration.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use clap::builder::BoolishValueParser;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use crate::schedule::LateAudio;

/// Default Snapcast stream port.
pub const DEFAULT_SNAPSERVER_PORT: u16 = 1704;

/// Default Snapcast JSON-RPC control port.
pub const DEFAULT_CONTROL_PORT: u16 = 1705;

/// Prefix of all environment variables.
#[cfg(test)]
const ENV_PREFIX: &str = "SNAPCLIENT_RAOP_";

/// What to do instead of playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Check the health of the running snapclient-raop, and exit with 1 if it is not healthy.
    ///
    /// Finds it with the same options, best set as environment variables. Without a health port
    /// there is nothing to check, which counts as healthy.
    Healthcheck,
}

/// Play a Snapcast stream on AirPlay 2 receivers, in sync with the other Snapcast clients.
///
/// Every option can also be set through the environment variable shown in its help text. All of
/// them start with `SNAPCLIENT_RAOP_`.
#[derive(Debug, Clone, Parser)]
#[command(version, about)]
pub struct Config {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Hostname or IP address of the Snapcast server. Discovered with mDNS if not set.
    #[arg(long, env = "SNAPCLIENT_RAOP_SNAPSERVER_HOST")]
    pub snapserver_host: Option<String>,

    /// Stream port of the Snapcast server.
    #[arg(long, env = "SNAPCLIENT_RAOP_SNAPSERVER_PORT", default_value_t = DEFAULT_SNAPSERVER_PORT)]
    pub snapserver_port: u16,

    /// Port of the JSON-RPC control interface of the Snapcast server.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_SNAPSERVER_CONTROL_PORT",
        default_value_t = DEFAULT_CONTROL_PORT
    )]
    pub snapserver_control_port: u16,

    /// Comma-separated AirPlay names of the receivers to use. All receivers if not set.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_INCLUDE",
        value_delimiter = ',',
        value_parser = parse_name,
        value_name = "NAMES"
    )]
    pub include: Vec<String>,

    /// Comma-separated AirPlay names of receivers to skip. Applied after `--include`.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_EXCLUDE",
        value_delimiter = ',',
        value_parser = parse_name,
        value_name = "NAMES"
    )]
    pub exclude: Vec<String>,

    /// Play in sync with the other Snapcast clients.
    ///
    /// This needs a Snapcast server buffer of about 1.5 s or more. With `false`, receivers play as
    /// soon as possible, behind the other clients.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_SYNC",
        default_value_t = true,
        action = clap::ArgAction::Set,
        value_parser = BoolishValueParser::new(),
        value_name = "BOOL"
    )]
    pub sync: bool,

    /// What to do with audio that arrives too late to play when it is due, as after a stall in
    /// the network.
    ///
    /// `skip` leaves it out, so that the receiver stays in sync after a short dropout. `ignore`
    /// plays it late, and the rest of the session as late. `adjust-tempo` plays it late, then
    /// catches up by playing 0.2 % faster while audio arrives in time. Audio that keeps arriving
    /// too late for a second, as with a buffer too small, is also played late with `skip`.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_LATE_AUDIO",
        value_enum,
        default_value_t = LateAudio::Skip,
        value_name = "MODE"
    )]
    pub late_audio: LateAudio,

    /// Seconds of an idle or silent stream after which the session with a receiver ends.
    ///
    /// 0 keeps the session until the client is muted.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_IDLE_TIMEOUT",
        default_value_t = 30,
        value_name = "SECONDS"
    )]
    pub idle_timeout: u64,

    /// Apply the Snapcast volume to the receiver.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_SYNC_VOLUME",
        default_value_t = true,
        action = clap::ArgAction::Set,
        value_parser = BoolishValueParser::new(),
        value_name = "BOOL"
    )]
    pub sync_volume: bool,

    /// Receiver volume in percent that a Snapcast volume of 100% is mapped to.
    ///
    /// Snapcast volumes are scaled to the range from 0 to this value, so that a receiver can never
    /// be turned up further. A new client starts at 100%, so set this to a safe level.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_SYNC_VOLUME_MAX",
        default_value_t = 100,
        value_parser = clap::value_parser!(u16).range(1..=100)
    )]
    pub sync_volume_max: u16,

    /// Port to serve `GET /healthz` on. Off if not set or 0.
    ///
    /// It answers 200, or 503 if the bridge is stuck and needs a restart. A Snapcast server or
    /// receiver that cannot be reached does not count.
    #[arg(long, env = "SNAPCLIENT_RAOP_HEALTH_PORT", value_name = "PORT")]
    pub health_port: Option<u16>,

    /// IP address to serve `GET /healthz` on. `0.0.0.0` means all interfaces.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_HEALTH_BIND",
        default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST),
        value_name = "ADDRESS"
    )]
    pub health_bind: IpAddr,

    /// Log filter, for example `info` or `snapclient_raop=debug,info`.
    #[arg(
        long,
        env = "SNAPCLIENT_RAOP_LOG",
        default_value = "info",
        value_parser = parse_log_filter,
        value_name = "FILTER"
    )]
    pub log: String,
}

impl Config {
    /// How long a stream may be idle or silent before the session ends, or `None` for never.
    #[must_use]
    pub fn idle_timeout(&self) -> Option<Duration> {
        (self.idle_timeout > 0).then(|| Duration::from_secs(self.idle_timeout))
    }

    /// Where to serve health requests, if at all.
    #[must_use]
    pub fn health_address(&self) -> Option<SocketAddr> {
        self.health_port
            .filter(|port| *port != 0)
            .map(|port| SocketAddr::new(self.health_bind, port))
    }

    /// Whether the receiver with the AirPlay name `name` is to be used.
    ///
    /// Empty names, as an empty environment variable gives, are ignored.
    #[must_use]
    pub fn is_receiver_used(&self, name: &str) -> bool {
        let mut include = self.include.iter().filter(|n| !n.is_empty()).peekable();
        (include.peek().is_none() || include.any(|n| n == name))
            && !self.exclude.iter().any(|n| n == name)
    }

    /// The log filter.
    #[must_use]
    pub fn log_filter(&self) -> EnvFilter {
        // Validated by `parse_log_filter` when the options are parsed.
        EnvFilter::new(&self.log)
    }
}

/// A receiver name from a comma-separated list, without surrounding whitespace.
fn parse_name(value: &str) -> Result<String, String> {
    Ok(value.trim().to_owned())
}

/// A valid `tracing` filter directive.
fn parse_log_filter(value: &str) -> Result<String, String> {
    EnvFilter::try_new(value)
        .map(|_| value.to_owned())
        .map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Config, clap::Error> {
        Config::try_parse_from(std::iter::once("snapclient-raop").chain(args.iter().copied()))
    }

    #[test]
    fn verify_cli() {
        use clap::CommandFactory;
        Config::command().debug_assert();
    }

    /// Kubernetes sets `<SERVICE>_PORT`, `<SERVICE>_PORT_*` and `<SERVICE>_SERVICE_*` for every
    /// service in the namespace, and a service named `snapclient-raop` must not configure the bridge.
    #[test]
    fn environment_variables_are_prefixed() {
        use clap::CommandFactory;
        let command = Config::command();
        let variables: Vec<_> = command
            .get_arguments()
            .filter_map(|arg| arg.get_env()?.to_str())
            .collect();
        assert!(!variables.is_empty());
        for variable in variables {
            let option = variable
                .strip_prefix(ENV_PREFIX)
                .unwrap_or_else(|| panic!("{variable} lacks the prefix {ENV_PREFIX}"));
            assert!(
                option != "PORT" && !option.starts_with("PORT_") && !option.starts_with("SERVICE_"),
                "{variable} clashes with a Kubernetes service variable"
            );
        }
    }

    #[test]
    fn runs_without_any_option() {
        let config = parse(&[]).expect("no option is required");
        assert!(config.snapserver_host.is_none());
        assert_eq!(config.snapserver_port, DEFAULT_SNAPSERVER_PORT);
        assert_eq!(config.snapserver_control_port, DEFAULT_CONTROL_PORT);
        assert!(config.include.is_empty());
        assert!(config.exclude.is_empty());
        assert!(config.sync);
        assert_eq!(config.late_audio, LateAudio::Skip);
        assert_eq!(config.idle_timeout(), Some(Duration::from_secs(30)));
        assert!(config.sync_volume);
        assert_eq!(config.sync_volume_max, 100);
        assert_eq!(config.health_address(), None);
        assert_eq!(config.log, "info");
    }

    #[test]
    fn booleans_can_be_turned_off() {
        let config = parse(&["--sync", "false", "--sync-volume", "0"]).unwrap();
        assert!(!config.sync);
        assert!(!config.sync_volume);
        assert!(parse(&["--sync", "maybe"]).is_err());
    }

    #[test]
    fn late_audio_takes_a_mode() {
        assert_eq!(
            parse(&["--late-audio", "ignore"]).unwrap().late_audio,
            LateAudio::Ignore
        );
        assert_eq!(
            parse(&["--late-audio", "skip"]).unwrap().late_audio,
            LateAudio::Skip
        );
        assert_eq!(
            parse(&["--late-audio", "adjust-tempo"]).unwrap().late_audio,
            LateAudio::AdjustTempo
        );
        assert!(parse(&["--late-audio", "drop"]).is_err());
    }

    #[test]
    fn idle_timeout_of_zero_means_never() {
        assert_eq!(
            parse(&["--idle-timeout", "0"]).unwrap().idle_timeout(),
            None
        );
        assert_eq!(
            parse(&["--idle-timeout", "90"]).unwrap().idle_timeout(),
            Some(Duration::from_secs(90))
        );
        assert!(parse(&["--idle-timeout", "-1"]).is_err());
    }

    #[test]
    fn sync_volume_max_is_a_percentage() {
        assert_eq!(
            parse(&["--sync-volume-max", "40"]).unwrap().sync_volume_max,
            40
        );
        assert!(parse(&["--sync-volume-max", "0"]).is_err());
        assert!(parse(&["--sync-volume-max", "101"]).is_err());
    }

    #[test]
    fn receivers_are_included_and_excluded_by_name() {
        let config = parse(&["--include", "Living Room, Kitchen ,Office"]).unwrap();
        assert_eq!(config.include, ["Living Room", "Kitchen", "Office"]);
        assert!(config.is_receiver_used("Kitchen"));
        assert!(!config.is_receiver_used("Bedroom"));

        let config = parse(&["--include", "Kitchen,Office", "--exclude", "Office"]).unwrap();
        assert!(config.is_receiver_used("Kitchen"));
        assert!(!config.is_receiver_used("Office"));

        let config = parse(&["--exclude", "Office"]).unwrap();
        assert!(config.is_receiver_used("Bedroom"));
        assert!(!config.is_receiver_used("Office"));

        // An empty variable, as docker compose sets it for `SNAPCLIENT_RAOP_INCLUDE=`, includes all.
        let config = parse(&["--include", "", "--exclude", ""]).unwrap();
        assert!(config.is_receiver_used("Bedroom"));
        let config = parse(&["--include", "Kitchen,,Office"]).unwrap();
        assert!(config.is_receiver_used("Office"));
        assert!(!config.is_receiver_used(""));
    }

    #[test]
    fn health_requests_are_served_on_loopback_unless_told_otherwise() {
        let address = |args: &[&str]| parse(args).unwrap().health_address();
        assert_eq!(address(&["--health-bind", "0.0.0.0"]), None, "no port");
        assert_eq!(
            address(&["--health-port", "18081"]),
            Some(SocketAddr::from(([127, 0, 0, 1], 18081)))
        );
        assert_eq!(
            address(&["--health-port", "18081", "--health-bind", "0.0.0.0"]),
            Some(SocketAddr::from(([0, 0, 0, 0], 18081)))
        );
        assert_eq!(
            address(&["--health-port", "18081", "--health-bind", "::"]),
            Some("[::]:18081".parse().unwrap())
        );
        assert_eq!(address(&["--health-port", "0"]), None, "off");
        assert!(parse(&["--health-bind", "localhost"]).is_err());
    }

    #[test]
    fn healthcheck_is_a_subcommand() {
        assert_eq!(parse(&[]).unwrap().command, None);
        assert_eq!(
            parse(&["healthcheck"]).unwrap().command,
            Some(Command::Healthcheck)
        );
    }

    #[test]
    fn log_filter_is_validated() {
        assert!(parse(&["--log", "snapclient_raop=debug,info"]).is_ok());
        assert!(parse(&["--log", "snapclient_raop=loud"]).is_err());
    }
}
