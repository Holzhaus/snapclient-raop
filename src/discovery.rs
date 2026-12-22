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

//! Discovery of AirPlay receivers with mDNS.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::Context;
use cidermill_airplay::Features;
use cidermill_airplay::receiver::advertisement::{STATUS_PAIRING_REQUIRED, STATUS_PIN_PROTECTED};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::health::Heartbeat;

/// mDNS service type of AirPlay receivers.
pub const SERVICE_TYPE: &str = "_airplay._tcp.local.";

/// How long a receiver whose announcement was withdrawn or expired is kept, in case it returns.
pub const REMOVAL_GRACE: Duration = Duration::from_secs(5 * 60);

/// An AirPlay receiver that snapclient-raop can play on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receiver {
    /// The `deviceid` from the announcement, upper case. Stable across restarts and renames.
    pub id: String,
    /// The AirPlay name.
    pub name: String,
    /// Addresses of the receiver, IPv4 first.
    pub addresses: Vec<IpAddr>,
    /// Port of the AirPlay service.
    pub port: u16,
    /// The `model` from the announcement, if any.
    pub model: Option<String>,
    /// The `manufacturer` from the announcement, if any.
    pub manufacturer: Option<String>,
    /// The firmware version (`fv`) from the announcement, if any.
    pub firmware: Option<String>,
    /// The AirPlay version (`srcvers`) from the announcement, if any.
    pub airplay_version: Option<String>,
}

impl Receiver {
    /// The client software of this receiver, for Snapcast user interfaces: model and firmware,
    /// AirPlay version, and the bridge with its version, like an HTTP user agent.
    ///
    /// It ends in the name of the client library, because the library reports its own version as
    /// the client's, which user interfaces show right after this.
    #[must_use]
    pub fn software(&self) -> String {
        let mut parts = Vec::new();
        match (&self.model, &self.firmware) {
            (Some(model), Some(firmware)) => parts.push(format!("{model}/{firmware}")),
            (Some(model), None) => parts.push(model.clone()),
            (None, _) => {}
        }
        if let Some(version) = &self.airplay_version {
            parts.push(format!("AirPlay/{version}"));
        }
        parts.push(concat!("snapclient-raop/", env!("CARGO_PKG_VERSION")).to_owned());
        parts.push("snapcast-client".to_owned());
        parts.join(" ")
    }
}

/// Why a receiver is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Unsupported {
    /// The announcement has no `deviceid`.
    NoDeviceId,
    /// The announcement has no readable feature flags.
    NoFeatures,
    /// The receiver does not play audio.
    NoAudio,
    /// The receiver requires a PIN.
    PinRequired,
    /// The receiver requires pairing, for example because only members of a home may use it.
    PairingRequired,
    /// The receiver requires a password.
    PasswordRequired,
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoDeviceId => "its announcement has no device ID",
            Self::NoFeatures => "its announcement has no readable feature flags",
            Self::NoAudio => "it does not play audio",
            Self::PinRequired => "it requires a PIN",
            Self::PairingRequired => "it requires pairing (access may be limited to a home)",
            Self::PasswordRequired => "it requires a password",
        })
    }
}

/// Reads a receiver from its announcement. `txt` looks up a TXT record value.
///
/// # Errors
///
/// The receiver cannot be used by snapclient-raop, and why.
pub fn parse<'a>(
    name: &str,
    addresses: impl IntoIterator<Item = IpAddr>,
    port: u16,
    txt: impl Fn(&str) -> Option<&'a str>,
) -> Result<Receiver, Unsupported> {
    let id = txt("deviceid")
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or(Unsupported::NoDeviceId)?
        .to_ascii_uppercase();
    let features = txt("features")
        .and_then(Features::parse_txt)
        .ok_or(Unsupported::NoFeatures)?;
    if !features.contains(Features::AUDIO) {
        return Err(Unsupported::NoAudio);
    }
    let flags = txt("flags").and_then(parse_flags).unwrap_or(0);
    if is_true(txt("pin")) || flags & STATUS_PIN_PROTECTED != 0 {
        return Err(Unsupported::PinRequired);
    }
    if flags & STATUS_PAIRING_REQUIRED != 0 {
        return Err(Unsupported::PairingRequired);
    }
    if is_true(txt("pw")) {
        return Err(Unsupported::PasswordRequired);
    }

    let text = |key| {
        txt(key)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let mut addresses: Vec<IpAddr> = addresses.into_iter().collect();
    addresses.sort_by_key(|address| (address.is_ipv6(), *address));
    addresses.dedup();
    Ok(Receiver {
        id,
        name: name.to_owned(),
        addresses,
        port,
        model: text("model"),
        manufacturer: text("manufacturer"),
        firmware: text("fv"),
        airplay_version: text("srcvers"),
    })
}

/// The status flags, written as hexadecimal with a `0x` prefix.
fn parse_flags(value: &str) -> Option<u32> {
    let value = value.trim();
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))?;
    u32::from_str_radix(digits, 16).ok()
}

/// Whether a boolean TXT value is set.
fn is_true(value: Option<&str>) -> bool {
    value.is_some_and(|value| matches!(value.trim(), "1" | "true" | "TRUE" | "True"))
}

/// A change in the set of usable receivers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A receiver was found.
    Added(Receiver),
    /// The name, addresses or port of a known receiver changed.
    Changed(Receiver),
    /// A receiver is gone.
    Removed(Receiver),
}

/// Turns mDNS announcements into [`Event`]s.
pub struct Tracker<F> {
    is_used: F,
    /// Receivers by ID.
    receivers: BTreeMap<String, Receiver>,
    /// Receiver ID by mDNS full name, for every announcement currently present.
    announcements: HashMap<String, String>,
    /// When a receiver without announcements is removed.
    removals: HashMap<String, Instant>,
    /// Announcements already reported as skipped, so that each is logged once.
    skipped: HashSet<(String, String)>,
}

impl<F: Fn(&str) -> bool> Tracker<F> {
    /// A tracker that only reports receivers whose name `is_used` accepts.
    pub fn new(is_used: F) -> Self {
        Self {
            is_used,
            receivers: BTreeMap::new(),
            announcements: HashMap::new(),
            removals: HashMap::new(),
            skipped: HashSet::new(),
        }
    }

    /// An announcement under `fullname` was resolved to `receiver`.
    pub fn resolved(
        &mut self,
        fullname: &str,
        name: &str,
        receiver: Result<Receiver, Unsupported>,
    ) -> Option<Event> {
        let receiver = match receiver {
            Ok(receiver) if (self.is_used)(&receiver.name) => receiver,
            Ok(receiver) => {
                self.skip(fullname, "excluded", || {
                    tracing::info!(name, "Ignoring receiver: excluded by the configuration");
                });
                // A receiver renamed to an excluded name is gone at once.
                self.announcements.remove(fullname);
                return self.remove(&receiver.id);
            }
            Err(reason) => {
                self.skip(fullname, &reason.to_string(), || {
                    tracing::warn!(name, "Skipping receiver: {reason}");
                });
                return None;
            }
        };

        self.announcements
            .insert(fullname.to_owned(), receiver.id.clone());
        self.removals.remove(&receiver.id);
        match self.receivers.insert(receiver.id.clone(), receiver.clone()) {
            None => Some(Event::Added(receiver)),
            Some(old) if old != receiver => Some(Event::Changed(receiver)),
            Some(_) => None,
        }
    }

    /// The announcement under `fullname` was withdrawn or expired.
    ///
    /// The receiver is removed by [`Self::expire`] if no announcement for it returns within
    /// [`REMOVAL_GRACE`].
    pub fn withdrawn(&mut self, fullname: &str, now: Instant) {
        self.skipped.retain(|(name, _)| name != fullname);
        let Some(id) = self.announcements.remove(fullname) else {
            return;
        };
        if !self.announcements.values().any(|other| *other == id) {
            self.removals.insert(id, now + REMOVAL_GRACE);
        }
    }

    /// Removes receivers whose grace period ended by `now`.
    pub fn expire(&mut self, now: Instant) -> Vec<Event> {
        let due: Vec<String> = self
            .removals
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        due.iter().filter_map(|id| self.remove(id)).collect()
    }

    /// When [`Self::expire`] next has something to do.
    pub fn next_expiry(&self) -> Option<Instant> {
        self.removals.values().min().copied()
    }

    fn remove(&mut self, id: &str) -> Option<Event> {
        self.removals.remove(id);
        self.announcements.retain(|_, other| other != id);
        self.receivers.remove(id).map(Event::Removed)
    }

    fn skip(&mut self, fullname: &str, reason: &str, log: impl FnOnce()) {
        if self
            .skipped
            .insert((fullname.to_owned(), reason.to_owned()))
        {
            log();
        }
    }
}

/// Browses for receivers until `shutdown` completes, and sends every change to `events`.
///
/// # Errors
///
/// The mDNS daemon could not be started.
pub async fn run(
    is_used: impl Fn(&str) -> bool,
    events: mpsc::Sender<Event>,
    mut heartbeat: Heartbeat,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let daemon = ServiceDaemon::new().context("Failed to start mDNS")?;
    let browser = daemon
        .browse(SERVICE_TYPE)
        .context("Failed to browse for AirPlay receivers")?;
    tracing::info!("Looking for AirPlay receivers");

    let mut tracker = Tracker::new(is_used);
    tokio::pin!(shutdown);
    loop {
        let expiry = tracker.next_expiry();
        let changes = tokio::select! {
            () = &mut shutdown => {
                heartbeat.finish();
                break;
            }
            () = heartbeat.due() => {
                heartbeat.beat();
                continue;
            }
            () = async {
                match expiry {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => tracker.expire(Instant::now()),
            event = browser.recv_async() => match event {
                Ok(ServiceEvent::ServiceResolved(service)) => {
                    let name = mdns_sd::instance_name_unescaped(&service.fullname);
                    let receiver = parse(
                        &name,
                        service.addresses.iter().map(mdns_sd::ScopedIp::to_ip_addr),
                        service.port,
                        |key| service.txt_properties.get(key).map(|p| p.val_str()),
                    );
                    tracker.resolved(&service.fullname, &name, receiver).into_iter().collect()
                }
                Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                    tracker.withdrawn(&fullname, Instant::now());
                    Vec::new()
                }
                Ok(event) => {
                    tracing::trace!(?event, "mDNS event");
                    Vec::new()
                }
                Err(err) => {
                    tracing::error!("mDNS browser stopped: {err}");
                    break;
                }
            },
        };
        for change in changes {
            if events.send(change).await.is_err() {
                break;
            }
        }
    }

    if let Err(err) = daemon.shutdown() {
        tracing::debug!("Failed to stop mDNS: {err}");
    }
    Ok(())
}

/// mDNS service type of the Snapcast server's stream port.
pub const SNAPSERVER_SERVICE_TYPE: &str = "_snapcast._tcp.local.";

/// How long to collect Snapcast server announcements before choosing one.
const SNAPSERVER_COLLECT: Duration = Duration::from_secs(3);

/// How often to repeat the hint to set the server while none is found.
const SNAPSERVER_HINT_INTERVAL: Duration = Duration::from_secs(30);

/// A Snapcast server found with mDNS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapserver {
    /// Instance name of the announcement.
    pub name: String,
    /// Address of the server.
    pub address: IpAddr,
    /// Stream port.
    pub port: u16,
}

/// Waits until a Snapcast server announces itself.
///
/// Announcements are collected for a few seconds. If there are several servers, the one with the
/// first name is chosen, so that the choice is stable, and all are logged.
///
/// # Errors
///
/// The mDNS daemon could not be started.
pub async fn find_snapserver() -> anyhow::Result<Snapserver> {
    let daemon = ServiceDaemon::new().context("Failed to start mDNS")?;
    let browser = daemon
        .browse(SNAPSERVER_SERVICE_TYPE)
        .context("Failed to browse for Snapcast servers")?;
    tracing::info!("Looking for a Snapcast server");

    let mut found: BTreeMap<String, Snapserver> = BTreeMap::new();
    let mut deadline: Option<Instant> = None;
    let mut hint = tokio::time::interval_at(
        Instant::now() + SNAPSERVER_HINT_INTERVAL,
        SNAPSERVER_HINT_INTERVAL,
    );
    let chosen = loop {
        tokio::select! {
            () = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => break Ok(found.values().next().cloned()),
            _ = hint.tick() => tracing::warn!(
                "No Snapcast server found yet; set SNAPCLIENT_RAOP_SNAPSERVER_HOST if it does not \
                 announce itself with mDNS"
            ),
            event = browser.recv_async() => match event {
                Ok(ServiceEvent::ServiceResolved(service)) => {
                    let Some(address) = service
                        .addresses
                        .iter()
                        .map(mdns_sd::ScopedIp::to_ip_addr)
                        .min_by_key(|address| (address.is_ipv6(), *address))
                    else {
                        continue;
                    };
                    let name = mdns_sd::instance_name_unescaped(&service.fullname);
                    found.insert(name.clone(), Snapserver { name, address, port: service.port });
                    deadline.get_or_insert_with(|| Instant::now() + SNAPSERVER_COLLECT);
                }
                Ok(_) => {}
                Err(err) => break Err(anyhow::anyhow!("mDNS browser stopped: {err}")),
            },
        }
    };
    if let Err(err) = daemon.shutdown() {
        tracing::debug!("Failed to stop mDNS: {err}");
    }
    let chosen = chosen?;
    if found.len() > 1 {
        let names: Vec<&str> = found.keys().map(String::as_str).collect();
        tracing::warn!(
            ?names,
            "Several Snapcast servers found; set SNAPCLIENT_RAOP_SNAPSERVER_HOST to choose one"
        );
    }
    chosen.ok_or_else(|| anyhow::anyhow!("no Snapcast server found"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feature word as announced by an AirPlay 2 AV receiver.
    const AV_RECEIVER_FEATURES: &str = "0x445F8A00,0x801C340";

    fn txt<'a>(records: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<&'a str> {
        |key| records.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }

    fn receiver(id: &str, name: &str) -> Receiver {
        Receiver {
            id: id.to_owned(),
            name: name.to_owned(),
            addresses: vec!["192.0.2.10".parse().unwrap()],
            port: 7000,
            model: None,
            manufacturer: None,
            firmware: None,
            airplay_version: None,
        }
    }

    #[test]
    fn open_receiver_is_parsed() {
        let addresses: Vec<IpAddr> = ["2001:db8::10", "192.0.2.10", "192.0.2.10"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        let parsed = parse(
            "Living Room",
            addresses,
            7000,
            txt(&[
                ("deviceid", "00:00:5e:00:53:01"),
                ("features", AV_RECEIVER_FEATURES),
                ("flags", "0x4"),
                ("acl", "0"),
                ("model", "AV Receiver"),
            ]),
        )
        .unwrap();
        assert_eq!(parsed.id, "00:00:5E:00:53:01");
        assert_eq!(parsed.name, "Living Room");
        assert_eq!(
            parsed.addresses,
            [
                "192.0.2.10".parse::<IpAddr>().unwrap(),
                "2001:db8::10".parse().unwrap()
            ]
        );
        assert_eq!(parsed.port, 7000);
        assert_eq!(parsed.model.as_deref(), Some("AV Receiver"));
    }

    #[test]
    fn receivers_needing_more_than_transient_pairing_are_unsupported() {
        let parse_with = |extra: &[(&'static str, &'static str)]| {
            let mut records = vec![
                ("deviceid", "00:00:5E:00:53:01"),
                ("features", AV_RECEIVER_FEATURES),
            ];
            records.extend_from_slice(extra);
            parse("Room", [], 7000, txt(&records)).map(|_| ())
        };
        assert_eq!(parse_with(&[]), Ok(()));
        assert_eq!(
            parse_with(&[("flags", "0x20C")]),
            Err(Unsupported::PinRequired)
        );
        assert_eq!(
            parse_with(&[("pin", "true")]),
            Err(Unsupported::PinRequired)
        );
        assert_eq!(
            parse_with(&[("flags", "0x204")]),
            Err(Unsupported::PairingRequired)
        );
        assert_eq!(
            parse_with(&[("pw", "true")]),
            Err(Unsupported::PasswordRequired)
        );
        assert_eq!(parse_with(&[("pw", "false")]), Ok(()));
        // Unreadable flags are no reason to skip a receiver.
        assert_eq!(parse_with(&[("flags", "garbage")]), Ok(()));
    }

    #[test]
    fn announcements_without_identity_or_audio_are_unsupported() {
        assert_eq!(
            parse("Room", [], 7000, txt(&[("features", AV_RECEIVER_FEATURES)])),
            Err(Unsupported::NoDeviceId)
        );
        assert_eq!(
            parse("Room", [], 7000, txt(&[("deviceid", "00:00:5E:00:53:01")])),
            Err(Unsupported::NoFeatures)
        );
        assert_eq!(
            parse(
                "Room",
                [],
                7000,
                txt(&[("deviceid", "00:00:5E:00:53:01"), ("features", "0x80")])
            ),
            Err(Unsupported::NoAudio)
        );
    }

    #[test]
    fn the_software_names_what_the_receiver_announces() {
        const BRIDGE: &str = concat!(
            "snapclient-raop/",
            env!("CARGO_PKG_VERSION"),
            " snapcast-client"
        );
        let software = |records: &[(&str, &str)]| {
            let mut all = vec![
                ("deviceid", "00:00:5E:00:53:01"),
                ("features", AV_RECEIVER_FEATURES),
            ];
            all.extend(records);
            parse("Room", [], 7000, txt(&all)).unwrap().software()
        };
        assert_eq!(
            software(&[
                ("model", "Denon AVR-X2800H"),
                ("fv", "p20.3.139.175"),
                ("srcvers", "366.0")
            ]),
            format!("Denon AVR-X2800H/p20.3.139.175 AirPlay/366.0 {BRIDGE}")
        );
        assert_eq!(
            software(&[("model", "Speaker"), ("fv", " ")]),
            format!("Speaker {BRIDGE}")
        );
        assert_eq!(software(&[("fv", "1.0")]), BRIDGE);
        assert_eq!(software(&[]), BRIDGE);
    }

    #[test]
    fn receivers_are_added_changed_and_kept_on_repeated_announcements() {
        let mut tracker = Tracker::new(|_: &str| true);
        let room = receiver("ID1", "Room");
        assert_eq!(
            tracker.resolved("Room._airplay._tcp.local.", "Room", Ok(room.clone())),
            Some(Event::Added(room.clone()))
        );
        assert_eq!(
            tracker.resolved("Room._airplay._tcp.local.", "Room", Ok(room.clone())),
            None
        );
        let moved = Receiver {
            addresses: vec!["192.0.2.20".parse().unwrap()],
            ..room
        };
        assert_eq!(
            tracker.resolved("Room._airplay._tcp.local.", "Room", Ok(moved.clone())),
            Some(Event::Changed(moved))
        );
    }

    #[test]
    fn withdrawn_receivers_are_removed_after_the_grace_period() {
        let mut tracker = Tracker::new(|_: &str| true);
        let room = receiver("ID1", "Room");
        let fullname = "Room._airplay._tcp.local.";
        tracker.resolved(fullname, "Room", Ok(room.clone()));

        let now = Instant::now();
        tracker.withdrawn(fullname, now);
        assert_eq!(tracker.next_expiry(), Some(now + REMOVAL_GRACE));
        assert!(tracker.expire(now + REMOVAL_GRACE / 2).is_empty());
        assert_eq!(tracker.expire(now + REMOVAL_GRACE), [Event::Removed(room)]);
        assert_eq!(tracker.next_expiry(), None);
    }

    #[test]
    fn returning_receivers_are_kept() {
        let mut tracker = Tracker::new(|_: &str| true);
        let room = receiver("ID1", "Room");
        let fullname = "Room._airplay._tcp.local.";
        tracker.resolved(fullname, "Room", Ok(room.clone()));
        let now = Instant::now();
        tracker.withdrawn(fullname, now);
        assert_eq!(tracker.resolved(fullname, "Room", Ok(room)), None);
        assert!(tracker.expire(now + REMOVAL_GRACE).is_empty());
        assert_eq!(tracker.next_expiry(), None);
    }

    #[test]
    fn renamed_receivers_keep_their_identity() {
        let mut tracker = Tracker::new(|_: &str| true);
        let old = receiver("ID1", "Room");
        let new = receiver("ID1", "Kitchen");
        tracker.resolved("Room._airplay._tcp.local.", "Room", Ok(old));
        assert_eq!(
            tracker.resolved("Kitchen._airplay._tcp.local.", "Kitchen", Ok(new.clone())),
            Some(Event::Changed(new))
        );
        // The old name's announcement goes away, but the receiver is still announced.
        let now = Instant::now();
        tracker.withdrawn("Room._airplay._tcp.local.", now);
        assert_eq!(tracker.next_expiry(), None);
        assert!(tracker.expire(now + REMOVAL_GRACE).is_empty());
    }

    #[test]
    fn excluded_receivers_are_not_reported() {
        let mut tracker = Tracker::new(|name: &str| name == "Room");
        assert_eq!(
            tracker.resolved(
                "Other._airplay._tcp.local.",
                "Other",
                Ok(receiver("ID2", "Other"))
            ),
            None
        );
        let room = receiver("ID1", "Room");
        tracker.resolved("Room._airplay._tcp.local.", "Room", Ok(room.clone()));
        // Renamed to a name that is not used: gone at once.
        assert_eq!(
            tracker.resolved(
                "Elsewhere._airplay._tcp.local.",
                "Elsewhere",
                Ok(receiver("ID1", "Elsewhere"))
            ),
            Some(Event::Removed(room))
        );
    }

    #[test]
    fn unsupported_receivers_are_not_reported() {
        let mut tracker = Tracker::new(|_: &str| true);
        assert_eq!(
            tracker.resolved(
                "Tv._airplay._tcp.local.",
                "Tv",
                Err(Unsupported::PinRequired)
            ),
            None
        );
        assert_eq!(tracker.next_expiry(), None);
    }
}
