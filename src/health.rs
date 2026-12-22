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

//! Health of the bridge, and the HTTP endpoint that reports it.
//!
//! Every main loop has a [`Heartbeat`]. The bridge is healthy while all of them beat. A Snapcast
//! server or receiver that cannot be reached does not stop them, as a restart would not help.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, Interval, MissedTickBehavior};

/// How often a loop beats.
const BEAT_INTERVAL: Duration = Duration::from_secs(5);

/// How long a loop may go without a beat. Longer than its slowest step takes: requests to the
/// Snapcast server and ending a session, each with a time limit of its own.
const STUCK_AFTER: Duration = Duration::from_secs(60);

/// Time limit for a request to the endpoint.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest request read.
const MAX_REQUEST: u64 = 8 * 1024;

/// The heartbeats of all main loops.
#[derive(Debug, Clone, Default)]
pub struct Health(Arc<Mutex<State>>);

#[derive(Debug, Default)]
struct State {
    next_id: u64,
    /// Name and last beat of every loop, by ID.
    loops: BTreeMap<u64, (String, Instant)>,
}

impl Health {
    /// Adds a loop called `name`, which has to beat from now on.
    #[must_use]
    pub fn register(&self, name: impl Into<String>) -> Heartbeat {
        let mut interval = tokio::time::interval(BEAT_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut state = self.state();
        let id = state.next_id;
        state.next_id += 1;
        state.loops.insert(id, (name.into(), Instant::now()));
        Heartbeat {
            health: self.clone(),
            id,
            interval,
        }
    }

    /// The names of the loops that have not beaten for too long.
    #[must_use]
    pub fn stuck(&self) -> Vec<String> {
        self.state()
            .loops
            .values()
            .filter(|(_, last)| last.elapsed() > STUCK_AFTER)
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The heartbeat of one loop.
///
/// Dropping it does not end it: a loop that ends without [`Self::finish`], for example because it
/// panicked, counts as stuck.
#[derive(Debug)]
pub struct Heartbeat {
    health: Health,
    id: u64,
    interval: Interval,
}

impl Heartbeat {
    /// Completes when the next beat is due. Cancel safe.
    pub async fn due(&mut self) {
        self.interval.tick().await;
    }

    /// The loop is alive.
    pub fn beat(&self) {
        if let Some((_, last)) = self.health.state().loops.get_mut(&self.id) {
            *last = Instant::now();
        }
    }

    /// The loop ended as it should.
    pub fn finish(self) {
        self.health.state().loops.remove(&self.id);
    }
}

/// Asks the bridge that serves health requests on `address` whether it is healthy.
///
/// # Errors
///
/// The bridge is not healthy, or gave no valid answer in time.
pub async fn check(address: SocketAddr) -> anyhow::Result<()> {
    let response = tokio::time::timeout(REQUEST_TIMEOUT, request(reachable(address)))
        .await
        .map_err(|_| anyhow::anyhow!("no answer within {REQUEST_TIMEOUT:?}"))??;
    if response.starts_with("HTTP/1.1 200 ") {
        return Ok(());
    }
    match response.split_once("\r\n\r\n") {
        Some((_, body)) => bail!("{}", body.trim()),
        None => bail!("invalid answer"),
    }
}

/// The address to reach a server at that listens on `address`: loopback if that is all interfaces.
fn reachable(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(match address {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    address
}

async fn request(address: SocketAddr) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(address)
        .await
        .with_context(|| format!("Failed to connect to {address}"))?;
    stream
        .write_all(format!("GET /healthz HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
        .await?;
    let mut response = String::new();
    stream
        .take(MAX_REQUEST)
        .read_to_string(&mut response)
        .await?;
    Ok(response)
}

/// Answers `GET /healthz` on `listener` until `shutdown` completes: 200 while healthy, else 503
/// with the names of the stuck loops.
pub async fn serve(listener: TcpListener, health: Health, shutdown: impl Future<Output = ()>) {
    tokio::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            () = &mut shutdown => return,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, _)) => {
                let health = health.clone();
                tokio::spawn(async move {
                    match tokio::time::timeout(REQUEST_TIMEOUT, answer(stream, &health)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => tracing::debug!("Health request failed: {err}"),
                        Err(_) => tracing::debug!("Health request timed out"),
                    }
                });
            }
            Err(err) => {
                tracing::warn!("Failed to accept a health request: {err}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn answer(mut stream: TcpStream, health: &Health) -> std::io::Result<()> {
    let (reader, mut writer) = stream.split();
    let mut reader = reader.take(MAX_REQUEST);
    let mut request = Vec::new();
    // Read to the end of the headers: closing with unread data would reset the connection.
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        if reader.read_buf(&mut request).await? == 0 {
            break;
        }
    }
    let (status, body) = respond(&request, health);
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    writer.write_all(response.as_bytes()).await?;
    writer.shutdown().await
}

/// Status and body of the answer to `request`.
fn respond(request: &[u8], health: &Health) -> (&'static str, String) {
    let request = String::from_utf8_lossy(request);
    let mut parts = request.lines().next().unwrap_or_default().split(' ');
    let (method, target) = (parts.next(), parts.next().unwrap_or_default());
    if method != Some("GET") {
        return ("405 Method Not Allowed", "only GET\n".to_owned());
    }
    if target.split('?').next() != Some("/healthz") {
        return ("404 Not Found", "not found\n".to_owned());
    }
    let stuck = health.stuck();
    if stuck.is_empty() {
        ("200 OK", "ok\n".to_owned())
    } else {
        tracing::warn!(?stuck, "Unhealthy");
        (
            "503 Service Unavailable",
            format!("stuck: {}\n", stuck.join(", ")),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_loop_that_stops_beating_is_stuck() {
        let health = Health::default();
        assert!(health.stuck().is_empty(), "healthy without loops");
        let mut alive = health.register("alive");
        let _stuck = health.register("stuck");
        for _ in 0..=STUCK_AFTER.as_secs() / BEAT_INTERVAL.as_secs() {
            assert!(health.stuck().is_empty());
            alive.due().await;
            alive.beat();
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(health.stuck(), ["stuck"]);
    }

    #[tokio::test(start_paused = true)]
    async fn only_loops_that_finish_are_forgotten() {
        let health = Health::default();
        health.register("finished").finish();
        drop(health.register("died"));
        tokio::time::advance(STUCK_AFTER + Duration::from_secs(1)).await;
        assert_eq!(health.stuck(), ["died"]);
    }

    #[tokio::test(start_paused = true)]
    async fn requests_are_answered() {
        let health = Health::default();
        let status = |request: &str| respond(request.as_bytes(), &health).0;
        assert_eq!(status("GET /healthz HTTP/1.1\r\n\r\n"), "200 OK");
        assert_eq!(status("GET /healthz?x HTTP/1.1\r\n\r\n"), "200 OK");
        assert_eq!(status("GET / HTTP/1.1\r\n\r\n"), "404 Not Found");
        assert_eq!(
            status("POST /healthz HTTP/1.1\r\n\r\n"),
            "405 Method Not Allowed"
        );
        assert_eq!(status(""), "405 Method Not Allowed");

        let _stuck = health.register("receiver Kitchen");
        tokio::time::advance(STUCK_AFTER + Duration::from_secs(1)).await;
        assert_eq!(
            respond(b"GET /healthz HTTP/1.1\r\n\r\n", &health),
            (
                "503 Service Unavailable",
                "stuck: receiver Kitchen\n".to_owned()
            )
        );
    }

    #[tokio::test]
    async fn the_endpoint_serves_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, Health::default(), async {
            let _ = stopped.await;
        }));
        // A client that sends nothing does not hold up the others.
        let _silent = TcpStream::connect(address).await.unwrap();
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.ends_with("\r\n\r\nok\n"), "{response}");
        check(address).await.unwrap();
        stop.send(()).unwrap();
        server.await.unwrap();
        assert!(check(address).await.is_err(), "nobody answers");
    }

    #[tokio::test]
    async fn a_check_fails_with_the_reason() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let health = Health::default();
        let _stuck = health.register("discovery");
        let long_ago = Instant::now()
            .checked_sub(STUCK_AFTER + Duration::from_secs(1))
            .unwrap();
        for (_, last) in health.state().loops.values_mut() {
            *last = long_ago;
        }
        tokio::spawn(serve(listener, health, std::future::pending()));
        let error = check(address).await.unwrap_err();
        assert_eq!(error.to_string(), "stuck: discovery");
    }

    #[test]
    fn a_server_on_all_interfaces_is_reached_on_loopback() {
        for (listening, reached) in [
            ("0.0.0.0:1", "127.0.0.1:1"),
            ("[::]:1", "[::1]:1"),
            ("192.0.2.1:1", "192.0.2.1:1"),
        ] {
            assert_eq!(
                reachable(listening.parse().unwrap()),
                reached.parse().unwrap()
            );
        }
    }
}
