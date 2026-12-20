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

//! A fake AirPlay 2 receiver on loopback, built on the receiver half of `cidermill-airplay` and
//! modelled on its `receiver` example. It accepts transient pairing and realtime streams, decodes
//! the audio and records what it was sent.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cidermill_airplay::receiver::{
    MemoryControllerStore, PortAllocator, PortKind, RealtimeReceiver, ReceiverConfig,
    ReceiverConnection, ReceiverEvent, ReceiverIdentity,
};
use cidermill_airplay::{AirPlayError, OsRng, Result};

/// What the receiver was sent, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A volume in dB.
    Volume(f64),
    /// A decoded audio packet: interleaved samples.
    Audio(Vec<i16>),
    /// `TEARDOWN`.
    Teardown,
}

/// A running fake receiver.
pub struct FakeReceiver {
    /// Its address.
    pub address: IpAddr,
    /// Its AirPlay port.
    pub port: u16,
    events: Arc<Mutex<Vec<Event>>>,
    preempted: Arc<AtomicBool>,
}

impl FakeReceiver {
    /// Starts a receiver on an ephemeral loopback port.
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().ip();
        let port = listener.local_addr().unwrap().port();
        let identity = ReceiverIdentity::generate("Fake", &mut OsRng);
        let config = ReceiverConfig::builder(identity, port)
            .allow_transient(true)
            .controllers(Arc::new(MemoryControllerStore::new()))
            .build();
        let events = Arc::new(Mutex::new(Vec::new()));
        let preempted = Arc::new(AtomicBool::new(false));
        let shared = Shared {
            events: Arc::clone(&events),
            preempted: Arc::clone(&preempted),
        };
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (config, shared) = (Arc::clone(&config), shared.clone());
                std::thread::spawn(move || {
                    let _ = connection(stream, config, &shared);
                });
            }
        });
        Self {
            address,
            port,
            events,
            preempted,
        }
    }

    /// Everything recorded so far.
    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    /// Waits until `condition` holds for the recorded events, at most `timeout`.
    pub fn wait_for(&self, timeout: Duration, condition: impl Fn(&[Event]) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition(&self.events.lock().unwrap()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// Closes the audio ports, as a receiver does when another sender takes over.
    pub fn preempt(&self) {
        self.preempted.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct Shared {
    events: Arc<Mutex<Vec<Event>>>,
    preempted: Arc<AtomicBool>,
}

impl Shared {
    fn record(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

fn connection(mut stream: TcpStream, config: Arc<ReceiverConfig>, shared: &Shared) -> Result<()> {
    let local = stream.local_addr()?.ip();
    let mut receiver = ReceiverConnection::new(config, local, Box::new(OsRng));
    receiver.set_peer_ip(stream.peer_addr()?.ip());
    let mut ports = Ports {
        ip: local,
        udp: HashMap::new(),
    };
    let started = Instant::now();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        let reply = receiver.receive(&buffer[..read], &mut ports, started.elapsed())?;
        while let Some(event) = receiver.poll_event() {
            match event {
                ReceiverEvent::Volume(db) => shared.record(Event::Volume(db)),
                ReceiverEvent::Teardown { .. } => shared.record(Event::Teardown),
                ReceiverEvent::AudioStream(setup) => {
                    let data = ports
                        .udp
                        .remove(&setup.data_port)
                        .ok_or_else(|| AirPlayError::InvalidState("no data socket".to_owned()))?;
                    let mut audio = RealtimeReceiver::new(setup.shared_key, setup.format)?;
                    let shared = shared.clone();
                    std::thread::spawn(move || {
                        data.set_read_timeout(Some(Duration::from_millis(10)))
                            .unwrap();
                        let mut datagram = [0u8; 2048];
                        // Dropping the socket makes the sender's next packet fail.
                        while !shared.preempted.load(Ordering::Relaxed) {
                            let Ok(read) = data.recv(&mut datagram) else {
                                continue;
                            };
                            let _ = audio.on_data(&datagram[..read]);
                            while let Ok(Some(packet)) = audio.next_pcm() {
                                shared.record(Event::Audio(packet.samples));
                            }
                        }
                    });
                }
                _ => {}
            }
        }
        stream.write_all(&reply)?;
    }
}

/// Binds what a `SETUP` asks for.
struct Ports {
    ip: IpAddr,
    udp: HashMap<u16, UdpSocket>,
}

impl PortAllocator for Ports {
    fn allocate_port(&mut self, kind: PortKind) -> Result<u16> {
        match kind {
            PortKind::Event => {
                // The sender connects here; nothing is pushed, so just hold it open.
                let listener = TcpListener::bind((self.ip, 0))?;
                let port = listener.local_addr()?.port();
                std::thread::spawn(move || {
                    if let Ok((mut events, _)) = listener.accept() {
                        let _ = events.read_to_end(&mut Vec::new());
                    }
                });
                Ok(port)
            }
            PortKind::AudioData | PortKind::AudioControl => {
                let socket = UdpSocket::bind((self.ip, 0))?;
                let port = socket.local_addr()?.port();
                self.udp.insert(port, socket);
                Ok(port)
            }
            other => Err(AirPlayError::Protocol(format!("{other:?} is not served"))),
        }
    }
}
