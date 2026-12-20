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

//! The JSON-RPC control interface of the Snapcast server.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Time limit for connecting to the control interface and for its answer.
const TIMEOUT: Duration = Duration::from_secs(10);

/// All clients the Snapcast server knows, connected or not: their configured names by ID. A
/// client without a configured name has an empty one.
///
/// # Errors
///
/// The server could not be reached or gave no valid answer.
pub async fn clients(host: &str, port: u16) -> anyhow::Result<HashMap<String, String>> {
    let status = request(host, port, "Server.GetStatus", json!({})).await?;
    Ok(parse_clients(&status))
}

/// Sets the configured name of the client `id`, which Snapcast user interfaces show.
///
/// # Errors
///
/// The server could not be reached or refused the name.
pub async fn set_name(host: &str, port: u16, id: &str, name: &str) -> anyhow::Result<()> {
    request(
        host,
        port,
        "Client.SetName",
        json!({"id": id, "name": name}),
    )
    .await
    .map(drop)
}

/// Mutes the client `id`, keeping its volume at `percent`.
///
/// # Errors
///
/// The server could not be reached or refused the change.
pub async fn mute(host: &str, port: u16, id: &str, percent: u16) -> anyhow::Result<()> {
    let volume = json!({"muted": true, "percent": percent});
    request(
        host,
        port,
        "Client.SetVolume",
        json!({"id": id, "volume": volume}),
    )
    .await
    .map(drop)
}

/// Sends one request and returns its result.
async fn request(host: &str, port: u16, method: &str, params: Value) -> anyhow::Result<Value> {
    tokio::time::timeout(TIMEOUT, request_untimed(host, port, method, params))
        .await
        .map_err(|_| anyhow::anyhow!("no answer to {method} within {TIMEOUT:?}"))?
}

/// [`request`] without a time limit. Notifications are skipped.
async fn request_untimed(
    host: &str,
    port: u16,
    method: &str,
    params: Value,
) -> anyhow::Result<Value> {
    let stream = TcpStream::connect((host, port))
        .await
        .with_context(|| format!("Failed to connect to {host}:{port}"))?;
    let (reader, mut writer) = stream.into_split();
    let request = json!({"id": 1, "jsonrpc": "2.0", "method": method, "params": params});
    writer
        .write_all(format!("{request}\r\n").as_bytes())
        .await?;

    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let mut message: Value =
            serde_json::from_str(&line).with_context(|| format!("Invalid message: {line}"))?;
        if message.get("method").is_some() {
            continue;
        }
        if let Some(error) = message.get("error") {
            bail!("{method} failed: {error}");
        }
        return Ok(message["result"].take());
    }
    bail!("Snapcast server closed the control connection")
}

/// The configured names of all clients in a `Server.GetStatus` result, by ID.
fn parse_clients(status: &Value) -> HashMap<String, String> {
    status["server"]["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|group| group["clients"].as_array().into_iter().flatten())
        .filter_map(|client| {
            let id = client["id"].as_str()?.to_owned();
            let name = client["config"]["name"].as_str().unwrap_or_default();
            Some((id, name.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn status() -> Value {
        json!({"server": {"groups": [
            {"id": "g1", "clients": [
                {"id": "00:00:5E:00:53:01", "config": {"name": ""}},
                {"id": "kitchen", "config": {"name": "Kitchen"}}
            ]},
            {"id": "g2", "clients": [{"id": "00:00:5E:00:53:02#2"}]},
            {"id": "g3", "clients": []}
        ]}})
    }

    #[test]
    fn clients_of_all_groups() {
        let clients = parse_clients(&status());
        assert_eq!(clients.len(), 3);
        assert_eq!(clients["00:00:5E:00:53:01"], "");
        assert_eq!(clients["kitchen"], "Kitchen");
        assert_eq!(clients["00:00:5E:00:53:02#2"], "");
        assert!(parse_clients(&json!({})).is_empty());
    }

    /// A fake control interface that sends a notification first, then answers the request. It
    /// returns the request it got.
    async fn fake_server(answer: Value) -> (u16, tokio::task::JoinHandle<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let notification =
                json!({"jsonrpc": "2.0", "method": "Client.OnConnect", "params": {}});
            let mut reply = answer;
            reply["id"] = request["id"].clone();
            reply["jsonrpc"] = json!("2.0");
            writer
                .write_all(format!("{notification}\r\n{reply}\r\n").as_bytes())
                .await
                .unwrap();
            request
        });
        (port, task)
    }

    #[tokio::test]
    async fn clients_are_read_from_the_server() {
        let (port, request) = fake_server(json!({"result": status()})).await;
        let clients = clients("127.0.0.1", port).await.unwrap();
        assert_eq!(clients["kitchen"], "Kitchen");
        assert_eq!(request.await.unwrap()["method"], "Server.GetStatus");
    }

    #[tokio::test]
    async fn names_are_set() {
        let (port, request) = fake_server(json!({"result": {"name": "Living Room"}})).await;
        set_name("127.0.0.1", port, "00:00:5E:00:53:01", "Living Room")
            .await
            .unwrap();
        let request = request.await.unwrap();
        assert_eq!(request["method"], "Client.SetName");
        assert_eq!(
            request["params"],
            json!({"id": "00:00:5E:00:53:01", "name": "Living Room"})
        );
    }

    #[tokio::test]
    async fn clients_are_muted() {
        let (port, request) = fake_server(json!({"result": {}})).await;
        mute("127.0.0.1", port, "00:00:5E:00:53:01", 80)
            .await
            .unwrap();
        let request = request.await.unwrap();
        assert_eq!(request["method"], "Client.SetVolume");
        assert_eq!(
            request["params"],
            json!({"id": "00:00:5E:00:53:01", "volume": {"muted": true, "percent": 80}})
        );
    }

    #[tokio::test]
    async fn errors_are_reported() {
        let (port, _) = fake_server(json!({"error": {"code": -32601, "message": "nope"}})).await;
        let err = clients("127.0.0.1", port).await.unwrap_err();
        assert!(err.to_string().contains("Server.GetStatus failed"), "{err}");
    }
}
