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
//! Needs a Snapcast server that plays audio, so it is ignored by default. Never point it at a
//! server in use: it registers a client, mutes and unmutes it.
//!
//! ```text
//! SNAPPLAY_TEST_SNAPSERVER=127.0.0.1:1704:1705 cargo test --test worker -- --ignored
//! ```

mod common;

use std::time::Duration;

use common::fake_receiver::{Event, FakeReceiver};
use serde_json::json;
use snapplay::discovery::Receiver;
use snapplay::metadata::{self, ByClient};
use snapplay::snapcast::{self, ClientSettings, ClientSetup};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(15);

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
    let server = std::env::var("SNAPPLAY_TEST_SNAPSERVER").expect("SNAPPLAY_TEST_SNAPSERVER");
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
