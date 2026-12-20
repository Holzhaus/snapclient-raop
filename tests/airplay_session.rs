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
use snapplay::airplay::{self, Control, End, Status, Target};
use snapplay::audio::FRAMES_PER_PACKET;

const WAIT: Duration = Duration::from_secs(10);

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
    let mut session = airplay::start(target(&receiver), Some(-20.0));
    wait_playing(&mut session).await;
    // More than the cushion held before playing.
    for _ in 0..60 {
        assert!(session.send(Control::Audio(packet(1000, -1000))));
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

#[tokio::test(flavor = "multi_thread")]
async fn without_audio_silence_is_sent() {
    let receiver = FakeReceiver::start();
    let mut session = airplay::start(target(&receiver), Some(-20.0));
    wait_playing(&mut session).await;
    assert!(receiver.wait_for(WAIT, |events| has_audio(events, 0, 0)));
    assert_eq!(session.stop(WAIT).await, Some(End::Stopped));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_takeover_ends_the_session_as_preempted() {
    let receiver = FakeReceiver::start();
    let mut session = airplay::start(target(&receiver), Some(-20.0));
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
    let session = airplay::start(target(&receiver), Some(-20.0));
    assert_eq!(session.stop(WAIT).await, Some(End::Stopped));
}
