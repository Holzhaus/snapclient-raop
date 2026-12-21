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

//! A fake Snapcast server on loopback with one stream and one client.
//!
//! It speaks the binary stream protocol (hello, server settings, time sync, a PCM codec header
//! and wire chunks) and the JSON-RPC control interface, as far as snapclient-raop uses them: the status,
//! volume and name of the client, and notifications about the client and the stream. Its stream
//! plays a 1 kHz tone, digital silence or nothing, as a test chooses, and it records every
//! control request.
//!
//! Its tasks run on the test's runtime and end with it.

use std::f64::consts::TAU;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use snapcast_proto::message::base::BaseMessage;
use snapcast_proto::message::codec_header::CodecHeader;
use snapcast_proto::message::factory::{self, MessagePayload, TypedMessage};
use snapcast_proto::message::server_settings::ServerSettings;
use snapcast_proto::message::time::Time;
use snapcast_proto::message::wire_chunk::WireChunk;
use snapcast_proto::{MessageType, Timeval};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};

/// Sample rate of the stream.
const SAMPLE_RATE: u32 = 48_000;
/// Length of a chunk.
const CHUNK: Duration = Duration::from_millis(20);
/// Frames in a chunk.
const CHUNK_FRAMES: usize = 960;
/// Frequency of the tone, in Hz.
pub const TONE_HZ: f64 = 1000.0;
/// The server's buffer: enough for synchronous playback on an AirPlay receiver.
pub const BUFFER_MS: i32 = 2000;
/// ID of the only stream.
pub const STREAM_ID: &str = "default";

/// What the stream sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audio {
    /// A 1 kHz tone at half scale.
    Tone,
    /// Chunks of digital silence.
    Silence,
    /// No chunks at all.
    Off,
}

/// A running fake Snapcast server.
pub struct FakeSnapserver {
    /// Its host.
    pub host: String,
    /// Its stream port.
    pub port: u16,
    /// Its control port.
    pub control_port: u16,
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    /// The client's volume and mute, for its stream connection.
    settings: watch::Sender<(u16, bool)>,
    /// What the stream sends.
    audio: watch::Sender<Audio>,
    /// Chunks of the stream: their timestamp and PCM data.
    chunks: broadcast::Sender<(Timeval, Vec<u8>)>,
    /// Notifications for the control connections.
    notifications: broadcast::Sender<String>,
}

struct State {
    /// ID of the only client.
    client: String,
    /// Its configured name.
    name: String,
    /// Whether it has said hello on the stream port.
    connected: bool,
    /// Whether the stream is idle.
    idle: bool,
    /// The stream's properties, with its metadata.
    properties: Value,
    /// Every control request: its method and parameters.
    requests: Vec<(String, Value)>,
}

impl FakeSnapserver {
    /// Starts a server on ephemeral loopback ports that knows the client `client` at `volume`
    /// percent, `muted` or not. Its stream plays `audio`.
    pub async fn start(client: &str, volume: u16, muted: bool, audio: Audio) -> Self {
        let stream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                client: client.to_owned(),
                name: String::new(),
                connected: false,
                idle: audio == Audio::Off,
                properties: json!({"playbackStatus": "playing", "metadata": {}}),
                requests: Vec::new(),
            }),
            settings: watch::Sender::new((volume, muted)),
            audio: watch::Sender::new(audio),
            chunks: broadcast::Sender::new(256),
            notifications: broadcast::Sender::new(64),
        });
        tokio::spawn(generate(Arc::clone(&shared)));
        let port = stream_listener.local_addr().unwrap().port();
        tokio::spawn(accept(
            stream_listener,
            Arc::clone(&shared),
            stream_connection,
        ));
        let control_port = control_listener.local_addr().unwrap().port();
        tokio::spawn(accept(
            control_listener,
            Arc::clone(&shared),
            control_connection,
        ));
        Self {
            host: "127.0.0.1".to_owned(),
            port,
            control_port,
            shared,
        }
    }

    /// Changes what the stream sends.
    pub fn set_audio(&self, audio: Audio) {
        self.shared.audio.send_replace(audio);
    }

    /// Reports the stream idle or playing, as a snapserver does when its source stops or starts.
    pub fn set_idle(&self, idle: bool) {
        let stream = {
            let mut state = self.shared.state.lock().unwrap();
            state.idle = idle;
            state.stream()
        };
        self.shared.notify(
            "Stream.OnUpdate",
            json!({"id": STREAM_ID, "stream": stream}),
        );
    }

    /// Sets what the stream plays, as a stream's control script does.
    pub fn set_metadata(&self, title: &str, artist: &str, album: &str) {
        let properties = json!({"playbackStatus": "playing", "metadata": {
            "title": title, "artist": [artist], "album": album}});
        self.shared.state.lock().unwrap().properties = properties.clone();
        self.shared.notify(
            "Stream.OnProperties",
            json!({"id": STREAM_ID, "properties": properties}),
        );
    }

    /// Sets the client's volume, as a Snapcast app does.
    pub fn set_volume(&self, percent: u16, muted: bool) {
        self.shared.set_volume(percent, muted);
    }

    /// The client's volume and mute.
    pub fn volume(&self) -> (u16, bool) {
        *self.shared.settings.borrow()
    }

    /// The client's configured name.
    pub fn name(&self) -> String {
        self.shared.state.lock().unwrap().name.clone()
    }

    /// Every control request so far, other than for the status: method and parameters.
    pub fn changes(&self) -> Vec<(String, Value)> {
        self.shared
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(method, _)| method != "Server.GetStatus")
            .cloned()
            .collect()
    }
}

impl State {
    fn stream(&self) -> Value {
        let status = if self.idle { "idle" } else { "playing" };
        json!({"id": STREAM_ID, "status": status, "properties": self.properties})
    }
}

impl Shared {
    fn notify(&self, method: &str, params: Value) {
        let notification = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let _ = self.notifications.send(notification.to_string());
    }

    fn set_volume(&self, percent: u16, muted: bool) {
        self.settings.send_replace((percent, muted));
        let id = self.state.lock().unwrap().client.clone();
        self.notify(
            "Client.OnVolumeChanged",
            json!({"id": id, "volume": {"muted": muted, "percent": percent}}),
        );
    }

    fn status(&self) -> Value {
        let state = self.state.lock().unwrap();
        let (percent, muted) = *self.settings.borrow();
        // Like a snapserver that has just started, it lists a client once it has connected.
        let clients: Vec<Value> = state
            .connected
            .then(|| {
                json!({"id": state.client, "connected": true, "config": {
                    "name": state.name, "volume": {"muted": muted, "percent": percent}}})
            })
            .into_iter()
            .collect();
        json!({"server": {
            "groups": [{"id": "group", "stream_id": STREAM_ID, "clients": clients}],
            "streams": [state.stream()],
        }})
    }

    /// Answers a control request.
    fn handle(&self, method: &str, params: &Value) -> Result<Value, &'static str> {
        self.state
            .lock()
            .unwrap()
            .requests
            .push((method.to_owned(), params.clone()));
        let client = self.state.lock().unwrap().client.clone();
        match method {
            "Server.GetStatus" => Ok(self.status()),
            "Client.SetVolume" if params["id"] == client => {
                let volume = &params["volume"];
                let (percent, muted) = *self.settings.borrow();
                let percent = volume["percent"]
                    .as_u64()
                    .and_then(|p| u16::try_from(p).ok())
                    .unwrap_or(percent);
                let muted = volume["muted"].as_bool().unwrap_or(muted);
                self.set_volume(percent, muted);
                Ok(json!({"volume": {"muted": muted, "percent": percent}}))
            }
            "Client.SetName" if params["id"] == client => {
                let name = params["name"].as_str().unwrap_or_default().to_owned();
                self.state.lock().unwrap().name.clone_from(&name);
                self.notify("Client.OnNameChanged", json!({"id": client, "name": name}));
                Ok(json!({"name": name}))
            }
            "Client.SetVolume" | "Client.SetName" => Err("Client not found"),
            _ => Err("Method not found"),
        }
    }
}

async fn accept<F, Fut>(listener: TcpListener, shared: Arc<Shared>, handle: F)
where
    F: Fn(TcpStream, Arc<Shared>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    while let Ok((socket, _)) = listener.accept().await {
        tokio::spawn(handle(socket, Arc::clone(&shared)));
    }
}

/// Sends the stream's chunks in real time.
async fn generate(shared: Arc<Shared>) {
    let start = snapcast_proto::time::now_usec();
    let chunk_usec = i64::try_from(CHUNK.as_micros()).unwrap();
    let mut ticks = tokio::time::interval(CHUNK);
    let mut chunk: u64 = 0;
    loop {
        ticks.tick().await;
        // Time goes on while the stream sends nothing.
        let (current, audio) = (chunk, *shared.audio.borrow());
        chunk += 1;
        if audio == Audio::Off {
            continue;
        }
        let first = current * CHUNK_FRAMES as u64;
        let data: Vec<u8> = (first..first + CHUNK_FRAMES as u64)
            .flat_map(|frame| {
                let sample = match audio {
                    Audio::Tone => {
                        let t = frame as f64 / f64::from(SAMPLE_RATE);
                        (f64::from(i16::MAX) / 2.0 * (TAU * TONE_HZ * t).sin()) as i16
                    }
                    Audio::Silence | Audio::Off => 0,
                };
                let bytes = sample.to_le_bytes();
                [bytes, bytes].into_iter().flatten()
            })
            .collect();
        let timestamp = start + i64::try_from(current).unwrap() * chunk_usec;
        let _ = shared.chunks.send((Timeval::from_usec(timestamp), data));
    }
}

/// A message of the binary protocol, ready to send.
fn frame(msg_type: MessageType, refers_to: u16, payload: &MessagePayload) -> Vec<u8> {
    let mut base = BaseMessage {
        msg_type,
        id: 0,
        refers_to,
        sent: Timeval::from_usec(snapcast_proto::time::now_usec()),
        received: Timeval::default(),
        size: 0,
    };
    factory::serialize(&mut base, payload).unwrap()
}

async fn read_message(reader: &mut OwnedReadHalf) -> std::io::Result<TypedMessage> {
    let mut header = [0; BaseMessage::HEADER_SIZE];
    reader.read_exact(&mut header).await?;
    let base = BaseMessage::read_from(&mut Cursor::new(&header[..]))
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    let mut payload = vec![0; base.size as usize];
    reader.read_exact(&mut payload).await?;
    factory::deserialize(base, &payload).map_err(|err| std::io::Error::other(err.to_string()))
}

/// The RIFF header of 48 kHz, 16-bit stereo PCM, as snapserver sends it for the `pcm` codec.
fn pcm_header() -> Vec<u8> {
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&36_u32.to_le_bytes());
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&16_u32.to_le_bytes());
    header.extend_from_slice(&1_u16.to_le_bytes());
    header.extend_from_slice(&2_u16.to_le_bytes());
    header.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    header.extend_from_slice(&(SAMPLE_RATE * 4).to_le_bytes());
    header.extend_from_slice(&4_u16.to_le_bytes());
    header.extend_from_slice(&16_u16.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&0_u32.to_le_bytes());
    header
}

fn server_settings((volume, muted): (u16, bool)) -> Vec<u8> {
    let settings = ServerSettings {
        buffer_ms: BUFFER_MS,
        latency: 0,
        volume,
        muted,
    };
    frame(
        MessageType::ServerSettings,
        0,
        &MessagePayload::ServerSettings(settings),
    )
}

/// A client's stream connection.
async fn stream_connection(socket: TcpStream, shared: Arc<Shared>) {
    let (mut reader, mut writer) = socket.into_split();
    let (out, mut outgoing) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Some(frame) = outgoing.recv().await {
            if writer.write_all(&frame).await.is_err() {
                return;
            }
        }
    });

    let Ok(hello) = read_message(&mut reader).await else {
        return;
    };
    let MessagePayload::Hello(hello) = hello.payload else {
        return;
    };
    let id = {
        let mut state = shared.state.lock().unwrap();
        if hello.id != state.client {
            return;
        }
        state.connected = true;
        state.client.clone()
    };
    let mut settings = shared.settings.subscribe();
    let _ = out.send(server_settings(*settings.borrow_and_update()));
    let header = CodecHeader {
        codec: "pcm".to_owned(),
        payload: pcm_header(),
    };
    let _ = out.send(frame(
        MessageType::CodecHeader,
        0,
        &MessagePayload::CodecHeader(header),
    ));
    shared.notify("Client.OnConnect", json!({"id": id}));

    // Volume changes go to the client as new server settings.
    let changes = out.clone();
    tokio::spawn(async move {
        while settings.changed().await.is_ok() {
            let current = *settings.borrow_and_update();
            if changes.send(server_settings(current)).is_err() {
                return;
            }
        }
    });
    let mut chunks = shared.chunks.subscribe();
    let audio = out.clone();
    tokio::spawn(async move {
        loop {
            match chunks.recv().await {
                Ok((timestamp, payload)) => {
                    let chunk = WireChunk { timestamp, payload };
                    let message =
                        frame(MessageType::WireChunk, 0, &MessagePayload::WireChunk(chunk));
                    if audio.send(message).is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });

    // Time requests are answered with the time the request took to arrive.
    while let Ok(message) = read_message(&mut reader).await {
        if let MessagePayload::Time(_) = message.payload {
            let now = snapcast_proto::time::now_usec();
            let latency = Timeval::from_usec(now - message.base.sent.to_usec());
            let reply = frame(
                MessageType::Time,
                message.base.id,
                &MessagePayload::Time(Time { latency }),
            );
            if out.send(reply).is_err() {
                break;
            }
        }
    }
    shared.state.lock().unwrap().connected = false;
    shared.notify("Client.OnDisconnect", json!({"id": id}));
}

/// A JSON-RPC control connection.
async fn control_connection(socket: TcpStream, shared: Arc<Shared>) {
    let (reader, mut writer) = socket.into_split();
    let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(line) = outgoing.recv().await {
            if writer
                .write_all(format!("{line}\r\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let mut notifications = shared.notifications.subscribe();
    let forward = out.clone();
    tokio::spawn(async move {
        while let Ok(notification) = notifications.recv().await {
            if forward.send(notification).is_err() {
                return;
            }
        }
    });

    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = request["method"].as_str().unwrap_or_default();
        let reply = match shared.handle(method, &request["params"]) {
            Ok(result) => json!({"id": request["id"], "jsonrpc": "2.0", "result": result}),
            Err(message) => json!({"id": request["id"], "jsonrpc": "2.0",
                "error": {"code": -32603, "message": message}}),
        };
        if out.send(reply.to_string()).is_err() {
            return;
        }
    }
}
