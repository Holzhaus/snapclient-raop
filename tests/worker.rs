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

//! A receiver's worker end to end: from a Snapcast server to a fake AirPlay receiver.
//!
//! Most tests run against a fake Snapcast server. One needs a real Snapcast server that plays
//! audio, so it is ignored by default. Never point it at a server in use: it registers a client,
//! mutes and unmutes it.
//!
//! ```text
//! SNAPCLIENT_RAOP_TEST_SNAPSERVER=127.0.0.1:1704:1705 cargo test --test worker -- --ignored
//! ```
//!
//! The fake server's audio only reaches the receiver once the worker's clock is synchronized
//! with it, which takes about 5 s, so these tests run in real time.

mod common;

use std::time::Duration;

use common::fake_receiver::{Event, FakeReceiver};
use common::fake_snapserver::{Audio, FakeSnapserver};
use serde_json::json;
use snapclient_raop::discovery::Receiver;
use snapclient_raop::metadata::{self, ByClient};
use snapclient_raop::schedule::LateAudio;
use snapclient_raop::snapcast::{self, ClientSettings, ClientSetup};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(15);

/// The device ID of the fake receiver.
const ID: &str = "00:00:5E:00:53:99";

/// Sets the client's volume over JSON-RPC.
async fn set_volume(host: &str, port: u16, id: &str, percent: u16, muted: bool) {
    let stream = TcpStream::connect((host, port)).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let request = json!({"id": 1, "jsonrpc": "2.0", "method": "Client.SetVolume",
        "params": {"id": id, "volume": {"muted": muted, "percent": percent}}});
    writer
        .write_all(format!("{request}\r\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        if reply["id"] == 1 {
            assert!(reply.get("error").is_none(), "{reply}");
            return;
        }
    }
}

fn loud(events: &[Event]) -> bool {
    events.iter().any(|event| {
        matches!(event, Event::Audio(samples) if samples.iter().any(|s| s.unsigned_abs() > 1000))
    })
}

/// Rising zero crossings of the left channel in the first 0.5 s of loud audio, once there is that
/// much.
fn tone_cycles(events: &[Event]) -> Option<usize> {
    let left: Vec<i16> = events
        .iter()
        .filter_map(|event| match event {
            Event::Audio(samples) => Some(samples),
            _ => None,
        })
        .skip_while(|samples| !samples.iter().any(|s| s.unsigned_abs() > 1000))
        .flat_map(|samples| samples.iter().step_by(2).copied())
        .take(22_050)
        .collect();
    (left.len() == 22_050).then(|| left.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Snapcast server that is not in use, see the module documentation"]
async fn audio_plays_on_the_receiver_while_unmuted() {
    let server =
        std::env::var("SNAPCLIENT_RAOP_TEST_SNAPSERVER").expect("SNAPCLIENT_RAOP_TEST_SNAPSERVER");
    let mut parts = server.split(':');
    let host = parts.next().unwrap().to_owned();
    let port: u16 = parts.next().unwrap().parse().unwrap();
    let control_port: u16 = parts.next().unwrap().parse().unwrap();

    let fake = FakeReceiver::start();
    let receiver = Receiver {
        id: "00:00:5E:00:53:99".to_owned(),
        name: "Test Receiver".to_owned(),
        addresses: vec![fake.address],
        port: fake.port,
        model: None,
    };
    let settings = ClientSettings {
        host: host.clone(),
        port,
        id: receiver.id.clone(),
        name: receiver.name.clone(),
        control_port,
        sync_volume: true,
        sync_volume_max: 50,
        sync: true,
        late_audio: LateAudio::Skip,
        idle_timeout: Some(Duration::from_secs(30)),
    };
    let (_updates, updates_rx) = watch::channel(receiver.clone());
    let shutdown = CancellationToken::new();
    let (metadata_tx, metadata_rx) = watch::channel(ByClient::new());
    tokio::spawn(metadata::run(
        host.clone(),
        control_port,
        metadata_tx,
        shutdown.clone().cancelled_owned(),
    ));
    let worker = tokio::spawn({
        let shutdown = shutdown.clone().cancelled_owned();
        async move {
            let setup = ClientSetup {
                new: true,
                set_name: true,
            };
            snapcast::run(&settings, setup, updates_rx, metadata_rx, shutdown).await
        }
    });

    // New, so muted: nothing plays.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !fake.events().iter().any(|e| matches!(e, Event::Audio(_))),
        "a new client plays nothing"
    );

    // Unmuted at 80 %: 80 % of 50 % is 40 %, so −18 dB.
    set_volume(&host, control_port, &receiver.id, 80, false).await;
    assert!(fake.wait_for(WAIT, |events| events.contains(&Event::Volume(-18.0))));
    assert!(fake.wait_for(WAIT, loud), "the tone reaches the receiver");
    // Half a second of it, resampled from 48 kHz, is still 1 kHz: about 500 cycles.
    assert!(fake.wait_for(WAIT, |events| tone_cycles(events).is_some()));
    let cycles = tone_cycles(&fake.events()).unwrap();
    assert!((490..=510).contains(&cycles), "{cycles} cycles in 0.5 s");

    // The stream's control script reports a track.
    assert!(
        fake.wait_for(WAIT, |events| events.iter().any(|e| matches!(
            e,
            Event::Metadata(now_playing) if now_playing.title.is_some()
        ))),
        "now-playing information reaches the receiver"
    );

    set_volume(&host, control_port, &receiver.id, 80, true).await;
    assert!(fake.wait_for(WAIT, |events| events.contains(&Event::Teardown)));

    shutdown.cancel();
    worker.await.unwrap().unwrap();
}

/// How long the worker takes to synchronize its clock with the server, with some margin. Audio
/// that is to play reaches the receiver by then.
const SYNC: Duration = Duration::from_secs(8);

/// How long audio already on its way may still reach the receiver after a session ended.
const SETTLE: Duration = Duration::from_millis(500);

/// How a worker under test is set up.
struct Options {
    /// Whether the server does not know the client yet.
    new: bool,
    /// The client's volume on the server.
    volume: u16,
    /// Whether the client is muted on the server.
    muted: bool,
    /// How long the stream may be idle or silent.
    idle_timeout: Option<Duration>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            new: false,
            volume: 80,
            muted: false,
            idle_timeout: Some(Duration::from_secs(1)),
        }
    }
}

/// A receiver's worker between a fake Snapcast server, which plays a tone, and a fake receiver.
struct Bridge {
    server: FakeSnapserver,
    receiver: FakeReceiver,
    shutdown: CancellationToken,
    worker: tokio::task::JoinHandle<anyhow::Result<()>>,
    _updates: watch::Sender<Receiver>,
}

impl Bridge {
    async fn start(options: Options) -> Self {
        let server = FakeSnapserver::start(ID, options.volume, options.muted, Audio::Tone).await;
        let fake = FakeReceiver::start();
        let receiver = Receiver {
            id: ID.to_owned(),
            name: "Test Receiver".to_owned(),
            addresses: vec![fake.address],
            port: fake.port,
            model: None,
        };
        let settings = ClientSettings {
            host: server.host.clone(),
            port: server.port,
            id: receiver.id.clone(),
            name: receiver.name.clone(),
            control_port: server.control_port,
            sync_volume: true,
            sync_volume_max: 50,
            sync: true,
            late_audio: LateAudio::Skip,
            idle_timeout: options.idle_timeout,
        };
        let (updates, updates_rx) = watch::channel(receiver);
        let shutdown = CancellationToken::new();
        let (metadata_tx, metadata_rx) = watch::channel(ByClient::new());
        tokio::spawn(metadata::run(
            server.host.clone(),
            server.control_port,
            metadata_tx,
            shutdown.clone().cancelled_owned(),
        ));
        let setup = ClientSetup {
            new: options.new,
            set_name: options.new,
        };
        let worker = tokio::spawn({
            let shutdown = shutdown.clone().cancelled_owned();
            async move { snapcast::run(&settings, setup, updates_rx, metadata_rx, shutdown).await }
        });
        Self {
            server,
            receiver: fake,
            shutdown,
            worker,
            _updates: updates,
        }
    }

    /// Waits until `condition` holds for what the receiver was sent, at most `timeout`.
    async fn until(&self, timeout: Duration, condition: impl Fn(&[Event]) -> bool) -> bool {
        eventually(timeout, || condition(&self.receiver.events())).await
    }

    /// How many events the receiver has recorded, once audio on its way has arrived.
    async fn settled(&self) -> usize {
        tokio::time::sleep(SETTLE).await;
        self.receiver.events().len()
    }

    /// Whether the receiver was sent any audio since event `since`.
    fn audio_since(&self, since: usize) -> bool {
        self.receiver.events()[since..]
            .iter()
            .any(|event| matches!(event, Event::Audio(_)))
    }

    /// Stops the worker as on SIGTERM.
    async fn stop(self) -> FakeReceiver {
        self.shutdown.cancel();
        self.worker.await.unwrap().unwrap();
        self.receiver
    }
}

/// Waits until `condition` holds, at most `timeout`.
async fn eventually(timeout: Duration, condition: impl Fn() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if condition() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    condition()
}

/// Whether the receiver was sent loud audio after event `since`.
fn loud_since(since: usize) -> impl Fn(&[Event]) -> bool {
    move |events| events.get(since..).is_some_and(loud)
}

fn torn_down(events: &[Event]) -> bool {
    events.contains(&Event::Teardown)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_client_is_muted_and_named_and_plays_once_unmuted() {
    let bridge = Bridge::start(Options {
        new: true,
        volume: 100,
        idle_timeout: Some(Duration::from_secs(30)),
        ..Options::default()
    })
    .await;

    // R-2, R-4: muted at its volume and named after the receiver.
    assert!(
        eventually(WAIT, || bridge.server.volume() == (100, true)
            && bridge.server.name() == "Test Receiver")
        .await,
        "{:?}",
        bridge.server.changes()
    );
    tokio::time::sleep(SYNC).await;
    assert!(!bridge.audio_since(0), "a new client plays nothing");

    // Unmuted at 80 %: 80 % of 50 % is 40 %, so −18 dB (R-17, R-23).
    bridge.server.set_volume(80, false);
    assert!(
        bridge
            .until(WAIT, |events| events.contains(&Event::Volume(-18.0)))
            .await
    );
    assert!(
        bridge.until(WAIT, loud).await,
        "the tone reaches the receiver"
    );
    // Half a second of it, resampled from 48 kHz, is still 1 kHz: about 500 cycles.
    assert!(
        bridge
            .until(WAIT, |events| tone_cycles(events).is_some())
            .await
    );
    let cycles = tone_cycles(&bridge.receiver.events()).unwrap();
    assert!((490..=510).contains(&cycles), "{cycles} cycles in 0.5 s");

    // R-21: the track reaches the receiver while it plays.
    bridge.server.set_metadata("Song", "Band", "Record");
    assert!(
        bridge
            .until(WAIT, |events| events.iter().any(|event| matches!(
                event,
                Event::Metadata(now_playing) if now_playing.title.as_deref() == Some("Song")
                    && now_playing.artist.as_deref() == Some("Band")
                    && now_playing.album.as_deref() == Some("Record")
            )))
            .await,
        "now-playing information reaches the receiver"
    );

    // R-17: muting ends the session at once.
    bridge.server.set_volume(80, true);
    assert!(bridge.until(Duration::from_secs(3), torn_down).await);
    bridge.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_known_client_plays_at_its_volume_and_stops_with_the_bridge() {
    let bridge = Bridge::start(Options {
        volume: 60,
        ..Options::default()
    })
    .await;

    // 60 % of 50 % is 30 %, so −21 dB.
    assert!(
        bridge
            .until(WAIT, |events| events.contains(&Event::Volume(-21.0)))
            .await
    );
    assert!(
        bridge.until(WAIT, loud).await,
        "the tone reaches the receiver"
    );
    assert!(
        bridge.server.changes().is_empty(),
        "a known client is left as it is: {:?}",
        bridge.server.changes()
    );
    assert!(!torn_down(&bridge.receiver.events()));

    // R-26: stopping the bridge ends the session.
    let receiver = bridge.stop().await;
    assert!(torn_down(&receiver.events()));
}

#[tokio::test(flavor = "multi_thread")]
async fn silence_lets_the_receiver_go_until_audio_returns() {
    let bridge = Bridge::start(Options::default()).await;
    assert!(bridge.until(WAIT, loud).await);

    // R-18: digital silence for the idle timeout ends the session.
    bridge.server.set_audio(Audio::Silence);
    assert!(bridge.until(Duration::from_secs(5), torn_down).await);
    let since = bridge.settled().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!bridge.audio_since(since), "silence starts no session");

    // R-19: audio starts it again.
    bridge.server.set_audio(Audio::Tone);
    assert!(bridge.until(WAIT, loud_since(since)).await);
    bridge.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_stream_lets_the_receiver_go_until_it_plays_again() {
    let bridge = Bridge::start(Options::default()).await;
    assert!(bridge.until(WAIT, loud).await);

    // The source stops: the server reports the stream idle and sends no more chunks.
    bridge.server.set_idle(true);
    bridge.server.set_audio(Audio::Off);
    assert!(bridge.until(Duration::from_secs(5), torn_down).await);
    let since = bridge.settled().await;

    bridge.server.set_idle(false);
    bridge.server.set_audio(Audio::Tone);
    assert!(bridge.until(WAIT, loud_since(since)).await);
    bridge.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_without_chunks_lets_the_receiver_go() {
    let bridge = Bridge::start(Options::default()).await;
    assert!(bridge.until(WAIT, loud).await);

    // No chunks, though the server still reports the stream playing.
    bridge.server.set_audio(Audio::Off);
    assert!(bridge.until(Duration::from_secs(5), torn_down).await);
    let since = bridge.settled().await;

    bridge.server.set_audio(Audio::Tone);
    assert!(bridge.until(WAIT, loud_since(since)).await);
    bridge.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_an_idle_timeout_silence_keeps_the_session() {
    let bridge = Bridge::start(Options {
        idle_timeout: None,
        ..Options::default()
    })
    .await;
    assert!(bridge.until(WAIT, loud).await);

    bridge.server.set_audio(Audio::Silence);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!torn_down(&bridge.receiver.events()));
    let since = bridge.receiver.events().len();
    assert!(
        bridge
            .until(Duration::from_secs(1), |events| events[since..]
                .iter()
                .any(|event| matches!(event, Event::Audio(_))))
            .await,
        "the silence still plays"
    );
    bridge.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_receiver_taken_over_is_taken_back_only_after_an_idle_stream() {
    let bridge = Bridge::start(Options::default()).await;
    assert!(bridge.until(WAIT, loud).await);

    // R-20: another sender takes the receiver over. The tone goes on, but the bridge gives way.
    bridge.receiver.preempt();
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge.receiver.resume();
    let since = bridge.settled().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!bridge.audio_since(since), "the bridge gave way");

    // Audio after an idle period counts as playback started again from Snapcast.
    bridge.server.set_audio(Audio::Silence);
    tokio::time::sleep(Duration::from_secs(2)).await;
    bridge.server.set_audio(Audio::Tone);
    assert!(bridge.until(WAIT, loud_since(since)).await);
    bridge.stop().await;
}
