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

//! Play a Snapcast stream on AirPlay 2 receivers.

use anyhow::Context;
use clap::Parser;
use snapclient_raop::config::{Command, Config};
use snapclient_raop::discovery;
use snapclient_raop::health::{self, Health};
use snapclient_raop::manager::{ControlLookup, Manager, SnapcastWorkers};
use snapclient_raop::metadata::{self, ByClient};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Number of discovery events buffered.
const EVENT_BUFFER: usize = 16;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::parse();
    if let Some(Command::Healthcheck) = config.command {
        return match config.health_address() {
            Some(address) => health::check(address).await,
            None => Ok(()),
        };
    }
    tracing_subscriber::fmt()
        .with_env_filter(config.log_filter())
        .init();

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        "Starting snapclient-raop"
    );
    tracing::debug!(?config, "Configuration");

    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            wait_for_signal().await;
            tracing::info!("Shutting down");
            shutdown.cancel();
        }
    });

    let health = Health::default();
    if let Some(address) = config.health_address() {
        let listener = TcpListener::bind(address)
            .await
            .with_context(|| format!("Failed to listen on {address} for health requests"))?;
        tokio::spawn(health::serve(
            listener,
            health.clone(),
            shutdown.clone().cancelled_owned(),
        ));
    }

    let (host, port) = match &config.snapserver_host {
        Some(host) => (host.clone(), config.snapserver_port),
        None => {
            let server = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                server = discovery::find_snapserver() => server?,
            };
            tracing::info!(
                name = server.name, address = %server.address, port = server.port,
                "Found Snapcast server"
            );
            (server.address.to_string(), server.port)
        }
    };

    let (metadata_tx, metadata_rx) = watch::channel(ByClient::new());
    let metadata = metadata::run(
        host.clone(),
        config.snapserver_control_port,
        metadata_tx,
        shutdown.clone().cancelled_owned(),
    );

    let (events_tx, events_rx) = mpsc::channel(EVENT_BUFFER);
    let discovery = discovery::run(
        {
            let config = config.clone();
            move |name: &str| config.is_receiver_used(name)
        },
        events_tx,
        health.register("discovery"),
        shutdown.clone().cancelled_owned(),
    );
    let manager = Manager::new(
        ControlLookup {
            host: host.clone(),
            port: config.snapserver_control_port,
        },
        SnapcastWorkers {
            host,
            port,
            control_port: config.snapserver_control_port,
            sync_volume: config.sync_volume,
            sync_volume_max: config.sync_volume_max,
            sync: config.sync,
            late_audio: config.late_audio,
            idle_timeout: config.idle_timeout(),
            metadata: metadata_rx,
            health: health.clone(),
        },
    );
    let (result, (), ()) = tokio::join!(
        discovery,
        manager.run(
            events_rx,
            health.register("manager"),
            shutdown.clone().cancelled_owned()
        ),
        metadata
    );
    result
}

/// Wait for SIGINT or, on Unix, SIGTERM.
async fn wait_for_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!("Failed to wait for Ctrl-C: {err}");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::error!("Failed to wait for SIGTERM: {err}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
