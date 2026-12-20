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

//! Now-playing information and stream status from the Snapcast server (R-18, R-21).
//!
//! One control connection follows the status and properties of every stream and which group
//! plays which stream, and publishes what each client's stream is playing and whether it is
//! idle.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use anyhow::Context;
use cidermill_airplay::dmap::NowPlaying;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;

/// Delays before the control connection is tried again.
const MIN_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Time limit for connecting to the control interface.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// What a stream is playing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    /// Track title.
    pub title: Option<String>,
    /// Artists, joined with ", ".
    pub artist: Option<String>,
    /// Album title.
    pub album: Option<String>,
    /// Where the album art is.
    pub art_url: Option<String>,
}

impl Metadata {
    /// The metadata in a stream's `properties`.
    #[must_use]
    pub fn from_properties(properties: &Value) -> Self {
        let metadata = &properties["metadata"];
        let text = |key: &str| {
            metadata[key]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let artist = match &metadata["artist"] {
            Value::Array(artists) => {
                let names: Vec<&str> = artists
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                (!names.is_empty()).then(|| names.join(", "))
            }
            _ => text("artist"),
        };
        Self {
            title: text("title"),
            artist,
            album: text("album"),
            art_url: text("artUrl"),
        }
    }

    /// Whether there is anything to show.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.artist.is_none() && self.album.is_none()
    }

    /// The now-playing information for the receiver.
    #[must_use]
    pub fn now_playing(&self) -> NowPlaying {
        let mut now_playing = NowPlaying::default();
        now_playing.title.clone_from(&self.title);
        now_playing.artist.clone_from(&self.artist);
        now_playing.album.clone_from(&self.album);
        now_playing
    }
}

/// What a stream is playing, and whether it plays at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamState {
    /// What it is playing.
    pub metadata: Metadata,
    /// Whether the server reports it idle.
    pub idle: bool,
}

impl StreamState {
    /// The state in a `stream` object, as in `Server.GetStatus` and `Stream.OnUpdate`.
    #[must_use]
    pub fn from_stream(stream: &Value) -> Self {
        Self {
            metadata: Metadata::from_properties(&stream["properties"]),
            idle: stream["status"] == "idle",
        }
    }
}

/// The state of each client's stream, by client ID in lower case.
pub type ByClient = HashMap<String, StreamState>;

/// The key of a client ID in [`ByClient`].
#[must_use]
pub fn client_key(id: &str) -> String {
    id.to_ascii_lowercase()
}

/// What a notification meant for the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    /// Taken into account.
    Done,
    /// Not enough to follow: the whole status has to be asked for again.
    NeedStatus,
}

/// The server's streams and groups, as far as metadata is concerned.
#[derive(Debug, Clone, Default, PartialEq)]
struct View {
    streams: HashMap<String, StreamState>,
    /// Group ID to its stream and its clients.
    groups: HashMap<String, (String, Vec<String>)>,
}

impl View {
    /// The view of a `server` object, as in `Server.GetStatus` and `Server.OnUpdate`.
    fn from_server(server: &Value) -> Self {
        let streams = server["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|stream| {
                let id = stream["id"].as_str()?.to_owned();
                Some((id, StreamState::from_stream(stream)))
            })
            .collect();
        let groups = server["groups"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|group| {
                let id = group["id"].as_str()?.to_owned();
                let stream = group["stream_id"].as_str()?.to_owned();
                let clients = group["clients"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|client| client["id"].as_str().map(client_key))
                    .collect();
                Some((id, (stream, clients)))
            })
            .collect();
        Self { streams, groups }
    }

    fn by_client(&self) -> ByClient {
        self.groups
            .values()
            .flat_map(|(stream, clients)| {
                let state = self.streams.get(stream).cloned().unwrap_or_default();
                clients
                    .iter()
                    .map(move |client| (client.clone(), state.clone()))
            })
            .collect()
    }

    fn apply(&mut self, method: &str, params: &Value) -> Applied {
        match method {
            "Stream.OnProperties" => {
                // The properties only: the status stays.
                if let Some(id) = params["id"].as_str() {
                    let metadata = Metadata::from_properties(&params["properties"]);
                    self.streams.entry(id.to_owned()).or_default().metadata = metadata;
                }
                Applied::Done
            }
            "Stream.OnUpdate" => {
                if let Some(id) = params["id"].as_str() {
                    let state = StreamState::from_stream(&params["stream"]);
                    self.streams.insert(id.to_owned(), state);
                }
                Applied::Done
            }
            "Group.OnStreamChanged" => {
                let group = params["id"].as_str().and_then(|id| self.groups.get_mut(id));
                match (group, params["stream_id"].as_str()) {
                    (Some((stream, _)), Some(new)) => {
                        new.clone_into(stream);
                        Applied::Done
                    }
                    _ => Applied::NeedStatus,
                }
            }
            "Server.OnUpdate" => {
                *self = Self::from_server(&params["server"]);
                Applied::Done
            }
            "Client.OnVolumeChanged"
            | "Client.OnLatencyChanged"
            | "Client.OnNameChanged"
            | "Group.OnMute"
            | "Group.OnNameChanged" => Applied::Done,
            // Clients that connect, streams that come and go: their groups are not in the
            // notification.
            _ => Applied::NeedStatus,
        }
    }
}

/// Follows the server's metadata until `shutdown` completes, and publishes it on `published`.
pub async fn run(
    host: String,
    port: u16,
    published: watch::Sender<ByClient>,
    shutdown: impl Future<Output = ()>,
) {
    tokio::pin!(shutdown);
    let mut delay = MIN_RETRY_DELAY;
    loop {
        let mut connected = false;
        let result = tokio::select! {
            () = &mut shutdown => return,
            result = follow(&host, port, &published, &mut connected) => result,
        };
        if connected {
            delay = MIN_RETRY_DELAY;
        }
        if let Err(err) = result {
            tracing::warn!(
                "Lost the metadata of the Snapcast server, retrying in {delay:?}: {err:#}"
            );
        }
        tokio::select! {
            () = &mut shutdown => return,
            () = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(MAX_RETRY_DELAY);
    }
}

/// One control connection, until it fails.
async fn follow(
    host: &str,
    port: u16,
    published: &watch::Sender<ByClient>,
    connected: &mut bool,
) -> anyhow::Result<()> {
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| anyhow::anyhow!("no connection within {CONNECT_TIMEOUT:?}"))?
        .with_context(|| format!("Failed to connect to {host}:{port}"))?;
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut next_id: u64 = 1;
    let mut asked = next_id;
    send_status_request(&mut writer, asked).await?;
    let mut view: Option<View> = None;

    while let Some(line) = lines.next_line().await? {
        let message: Value =
            serde_json::from_str(&line).with_context(|| format!("Invalid message: {line}"))?;
        let changed = if let Some(method) = message["method"].as_str() {
            match view
                .as_mut()
                .map(|view| view.apply(method, &message["params"]))
            {
                Some(Applied::Done) => true,
                Some(Applied::NeedStatus) => {
                    next_id += 1;
                    asked = next_id;
                    send_status_request(&mut writer, asked).await?;
                    false
                }
                // No status yet: its answer is on the way.
                None => false,
            }
        } else if message["id"].as_u64() == Some(asked) {
            if let Some(error) = message.get("error") {
                anyhow::bail!("Server.GetStatus failed: {error}");
            }
            if !*connected {
                tracing::debug!("Following the metadata of the Snapcast server");
                *connected = true;
            }
            view = Some(View::from_server(&message["result"]["server"]));
            true
        } else {
            false
        };
        if let (true, Some(view)) = (changed, &view) {
            let by_client = view.by_client();
            published.send_if_modified(|current| {
                let modified = *current != by_client;
                if modified {
                    *current = by_client;
                }
                modified
            });
        }
    }
    anyhow::bail!("Snapcast server closed the control connection")
}

async fn send_status_request(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    id: u64,
) -> anyhow::Result<()> {
    let request = json!({"id": id, "jsonrpc": "2.0", "method": "Server.GetStatus"});
    writer
        .write_all(format!("{request}\r\n").as_bytes())
        .await
        .context("Failed to ask for the server status")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn properties(title: &str) -> Value {
        json!({"playbackStatus": "playing", "metadata": {
            "title": title, "artist": ["Ärzte", " ", "Band"], "album": "Größe",
            "artUrl": "http://192.0.2.1:1780/__image_cache?name=abc.png"
        }})
    }

    fn server() -> Value {
        json!({
            "streams": [
                {"id": "Radio", "status": "playing", "properties": properties("Song")},
                {"id": "Other", "status": "idle", "properties": {"metadata": {}}}
            ],
            "groups": [
                {"id": "g1", "stream_id": "Radio", "clients": [{"id": "00:00:5E:00:53:01"}]},
                {"id": "g2", "stream_id": "Other", "clients": [{"id": "kitchen"}]}
            ]
        })
    }

    #[test]
    fn properties_are_read() {
        let metadata = Metadata::from_properties(&properties("Song"));
        assert_eq!(metadata.title.as_deref(), Some("Song"));
        assert_eq!(metadata.artist.as_deref(), Some("Ärzte, Band"));
        assert_eq!(metadata.album.as_deref(), Some("Größe"));
        assert!(metadata.art_url.is_some());
        let single =
            Metadata::from_properties(&json!({"metadata": {"artist": "Solo", "title": " "}}));
        assert_eq!(single.artist.as_deref(), Some("Solo"));
        assert_eq!(single.title, None);
        assert!(Metadata::from_properties(&json!({})).is_empty());

        let now_playing = metadata.now_playing();
        assert_eq!(now_playing.title.as_deref(), Some("Song"));
        assert_eq!(now_playing.album.as_deref(), Some("Größe"));
    }

    #[test]
    fn every_client_gets_the_metadata_of_its_group_stream() {
        let view = View::from_server(&server());
        let by_client = view.by_client();
        let radio = &by_client[&client_key("00:00:5E:00:53:01")];
        assert_eq!(radio.metadata.title.as_deref(), Some("Song"));
        assert!(!radio.idle);
        assert!(by_client["kitchen"].metadata.is_empty());
        assert!(by_client["kitchen"].idle);
    }

    #[test]
    fn notifications_update_the_view() {
        let mut view = View::from_server(&server());
        let applied = view.apply(
            "Stream.OnProperties",
            &json!({"id": "Radio", "properties": properties("Next")}),
        );
        assert_eq!(applied, Applied::Done);
        assert_eq!(
            view.by_client()["00:00:5e:00:53:01"]
                .metadata
                .title
                .as_deref(),
            Some("Next")
        );

        // The radio goes idle, then gets new properties: it stays idle.
        let applied = view.apply(
            "Stream.OnUpdate",
            &json!({"id": "Radio", "stream": {"id": "Radio", "status": "idle",
                "properties": properties("Next")}}),
        );
        assert_eq!(applied, Applied::Done);
        assert!(view.by_client()["00:00:5e:00:53:01"].idle);
        view.apply(
            "Stream.OnProperties",
            &json!({"id": "Radio", "properties": properties("Last")}),
        );
        let radio = &view.by_client()["00:00:5e:00:53:01"];
        assert!(radio.idle);
        assert_eq!(radio.metadata.title.as_deref(), Some("Last"));
        view.apply(
            "Stream.OnUpdate",
            &json!({"id": "Radio", "stream": {"id": "Radio", "status": "playing",
                "properties": properties("Next")}}),
        );
        assert!(!view.by_client()["00:00:5e:00:53:01"].idle);

        // The kitchen switches to the radio.
        let applied = view.apply(
            "Group.OnStreamChanged",
            &json!({"id": "g2", "stream_id": "Radio"}),
        );
        assert_eq!(applied, Applied::Done);
        let kitchen = &view.by_client()["kitchen"];
        assert_eq!(kitchen.metadata.title.as_deref(), Some("Next"));
        assert!(!kitchen.idle, "the idle state follows the new stream");

        assert_eq!(
            view.apply("Client.OnVolumeChanged", &json!({})),
            Applied::Done
        );
        assert_eq!(
            view.apply("Client.OnConnect", &json!({})),
            Applied::NeedStatus
        );
        assert_eq!(
            view.apply(
                "Group.OnStreamChanged",
                &json!({"id": "unknown", "stream_id": "Radio"})
            ),
            Applied::NeedStatus
        );
    }

    #[tokio::test]
    async fn changes_are_published() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["method"], "Server.GetStatus");
            let reply =
                json!({"id": request["id"], "jsonrpc": "2.0", "result": {"server": server()}});
            let change = json!({"jsonrpc": "2.0", "method": "Stream.OnProperties",
                "params": {"id": "Radio", "properties": properties("Next")}});
            let new_client = json!({"jsonrpc": "2.0", "method": "Client.OnConnect", "params": {}});
            writer
                .write_all(format!("{reply}\r\n{change}\r\n{new_client}\r\n").as_bytes())
                .await
                .unwrap();
            // A client that connects makes the bridge ask for the whole status again.
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["method"], "Server.GetStatus");
            // Hold the connection open.
            let _ = lines.next_line().await;
        });

        let (published, mut updates) = watch::channel(ByClient::new());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(run(
            "127.0.0.1".to_owned(),
            port,
            published,
            shutdown.clone().cancelled_owned(),
        ));
        let title = |updates: &watch::Receiver<ByClient>| {
            updates
                .borrow()
                .get("00:00:5e:00:53:01")
                .and_then(|state| state.metadata.title.clone())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while title(&updates).as_deref() != Some("Next") {
                updates.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        shutdown.cancel();
        task.await.unwrap();
    }
}
