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

//! The AirPlay session against a fake receiver on loopback.

mod common;

use std::time::Duration;

use common::fake_receiver::{Event, FakeReceiver};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cidermill_airplay::dmap::{ArtworkFormat, NowPlaying};
use snapcast_client::connection::now_usec;
use snapclient_raop::airplay::{self, Control, End, ServerClock, Status, Target};
use snapclient_raop::artwork::Artwork;
use snapclient_raop::audio::{FRAMES_PER_PACKET, SAMPLE_RATE};
use snapclient_raop::schedule::LEAD_USEC;

const WAIT: Duration = Duration::from_secs(10);

/// The local steady clock stands in for the Snapcast server's.
fn clock() -> ServerClock {
    Arc::new(now_usec)
}

fn start(receiver: &FakeReceiver) -> airplay::SessionHandle {
    airplay::start(target(receiver), Some(-20.0), clock())
}

/// Length of `frames` frames in microseconds.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
fn usec(frames: usize) -> i64 {
    (frames as f64 * 1_000_000.0 / f64::from(SAMPLE_RATE)).round() as i64
}

fn target(receiver: &FakeReceiver) -> Target {
    Target {
        address: receiver.address,
        port: receiver.port,
    }
}

/// A packet with a recognizable pattern.
fn packet(left: i16, right: i16) -> Vec<i32> {
    [i32::from(left), i32::from(right)].repeat(FRAMES_PER_PACKET)
}

fn has_audio(events: &[Event], left: i16, right: i16) -> bool {
    events.iter().any(|event| {
        matches!(event, Event::Audio(samples) if samples.len() == FRAMES_PER_PACKET * 2
            && samples.chunks(2).all(|frame| frame == [left, right]))
    })
}

async fn wait_playing(session: &mut airplay::SessionHandle) {
    let status = tokio::time::timeout(WAIT, session.status()).await.unwrap();
    assert_eq!(status, Some(Status::Playing));
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_and_volume_reach_the_receiver() {
    let receiver = FakeReceiver::start();
    let mut session = start(&receiver);
    wait_playing(&mut session).await;
    // Half a second of audio, to be heard from 0.2 s after the earliest possible time on.
    let first = now_usec() + LEAD_USEC + 200_000;
    for n in 0..60 {
        let play_time = first + usec(n * FRAMES_PER_PACKET);
        let samples = packet(1000, -1000);
        assert!(session.send(Control::Audio {
            play_time,
            pace: 1.0,
            samples,
        }));
    }
    assert!(
        receiver.wait_for(WAIT, |events| has_audio(events, 1000, -1000)),
        "audio arrived"
    );

    // The volume came before the first audio packet.
    let events = receiver.events();
    let volume = events.iter().position(|e| *e == Event::Volume(-20.0));
    let audio = events.iter().position(|e| matches!(e, Event::Audio(_)));
    assert!(
        volume.is_some() && volume < audio,
        "{volume:?} before {audio:?}"
    );

    assert!(session.send(Control::Volume(-10.0)));
    assert!(receiver.wait_for(WAIT, |events| events.contains(&Event::Volume(-10.0))));

    assert_eq!(session.stop(WAIT).await, Some(End::Stopped));
    assert!(receiver.events().contains(&Event::Teardown));
}

fn now_playing(title: &str) -> NowPlaying {
    let mut now_playing = NowPlaying::default();
    now_playing.title = Some(title.to_owned());
    now_playing.artist = Some("Björk, Mötley Crüe".to_owned());
    now_playing.album = Some("Ça va".to_owned());
    now_playing
}

#[tokio::test(flavor = "multi_thread")]
async fn now_playing_information_reaches_the_receiver() {
    let receiver = FakeReceiver::start();
    let mut session = start(&receiver);
    // Sent before the session plays: held until its first audio packet.
    assert!(session.send(Control::Metadata(now_playing("Größe über Öl"))));
    let png = b"\x89PNG\r\n\x1a\nimage".to_vec();
    assert!(session.send(Control::Artwork(Artwork {
        format: ArtworkFormat::Png,
        data: png.clone(),
    })));
    wait_playing(&mut session).await;
    let first = now_playing("Größe über Öl");
    assert!(receiver.wait_for(WAIT, |events| {
        events.contains(&Event::Metadata(first.clone()))
    }));
    assert!(receiver.wait_for(WAIT, |events| {
        events.contains(&Event::Artwork("image/png".to_owned(), png.clone()))
    }));

    // A new track while playing.
    let next = now_playing("Third Track");
    assert!(session.send(Control::Metadata(next.clone())));
    assert!(receiver.wait_for(WAIT, |events| {
        events.contains(&Event::Metadata(next.clone()))
    }));

    // The stream's metadata is cleared.
    assert!(session.send(Control::Metadata(NowPlaying::default())));
    assert!(session.send(Control::ClearArtwork));
    assert!(receiver.wait_for(WAIT, |events| {
        events.contains(&Event::Metadata(NowPlaying::default()))
    }));
    assert!(receiver.wait_for(WAIT, |events| {
        events.contains(&Event::Artwork("image/none".to_owned(), Vec::new()))
    }));

    // The audio keeps flowing.
    assert!(receiver.wait_for(WAIT, |events| has_audio(events, 0, 0)));
    assert_eq!(session.stop(WAIT).await, Some(End::Stopped));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_audio_silence_is_sent() {
    let receiver = FakeReceiver::start();
    let mut session = start(&receiver);
    wait_playing(&mut session).await;
    assert!(receiver.wait_for(WAIT, |events| has_audio(events, 0, 0)));
    assert_eq!(session.stop(WAIT).await, Some(End::Stopped));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_takeover_ends_the_session_as_preempted() {
    let receiver = FakeReceiver::start();
    let mut session = start(&receiver);
    wait_playing(&mut session).await;
    receiver.preempt();
    let status = tokio::time::timeout(WAIT, session.status()).await.unwrap();
    assert_eq!(status, Some(Status::Ended(End::Preempted)));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_receiver_fails() {
    // A port that was just free: nothing listens there.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut session = airplay::start(
        Target {
            address: "127.0.0.1".parse().unwrap(),
            port,
        },
        Some(-20.0),
        clock(),
    );
    let status = tokio::time::timeout(WAIT, session.status()).await.unwrap();
    assert!(
        matches!(status, Some(Status::Ended(End::Failed(_)))),
        "{status:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_can_be_stopped_before_it_plays() {
    let receiver = FakeReceiver::start();
    let session = start(&receiver);
    assert_eq!(session.stop(WAIT).await, Some(End::Stopped));
}

/// The fake receiver's wall clock minus the steady clock, in microseconds.
#[allow(clippy::cast_possible_truncation)]
fn wall_minus_steady() -> f64 {
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as f64;
    wall - now_usec() as f64
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_is_heard_at_its_play_time() {
    let receiver = FakeReceiver::start();
    let mut session = start(&receiver);
    wait_playing(&mut session).await;

    // Two seconds of silence with one marked frame at 1.5 s, sent in packets as they come.
    let first = now_usec() + LEAD_USEC + 300_000;
    let marked = SAMPLE_RATE as usize * 3 / 2;
    for n in 0..(2 * SAMPLE_RATE as usize / FRAMES_PER_PACKET) {
        let mut samples = vec![0; FRAMES_PER_PACKET * 2];
        let start = n * FRAMES_PER_PACKET;
        if (start..start + FRAMES_PER_PACKET).contains(&marked) {
            samples[2 * (marked - start)] = 12_345;
        }
        let play_time = first + usec(start);
        assert!(session.send(Control::Audio {
            play_time,
            pace: 1.0,
            samples,
        }));
    }
    #[allow(clippy::cast_precision_loss)]
    let intended = (first + usec(marked)) as f64 + wall_minus_steady();

    let heard = |events: &[Event]| {
        events.windows(2).find_map(|pair| match pair {
            [Event::Audio(samples), Event::Heard(at)] => {
                let index = samples.iter().step_by(2).position(|&s| s == 12_345)?;
                #[allow(clippy::cast_precision_loss)]
                Some(at * 1e6 + index as f64 * 1e6 / f64::from(SAMPLE_RATE))
            }
            _ => None,
        })
    };
    assert!(
        receiver.wait_for(WAIT, |events| heard(events).is_some()),
        "marker arrived"
    );
    let error_ms = (heard(&receiver.events()).unwrap() - intended) / 1000.0;
    assert!(
        error_ms.abs() < 0.5,
        "heard {error_ms:+.3} ms off its play time"
    );
    assert_eq!(session.stop(WAIT).await, Some(End::Stopped));
}
