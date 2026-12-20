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

use clap::Parser;
use snapplay::config::Config;
use snapplay::discovery::{self, Event};
use tokio::sync::mpsc;

/// Number of discovery events buffered.
const EVENT_BUFFER: usize = 16;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::parse();
    tracing_subscriber::fmt()
        .with_env_filter(config.log_filter())
        .init();

    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Starting snapplay");
    tracing::debug!(?config, "Configuration");

    let (events_tx, mut events_rx) = mpsc::channel(EVENT_BUFFER);
    let discovery = discovery::run(
        {
            let config = config.clone();
            move |name: &str| config.is_receiver_used(name)
        },
        events_tx,
        async {
            wait_for_signal().await;
            tracing::info!("Shutting down");
        },
    );
    let receivers = async {
        while let Some(event) = events_rx.recv().await {
            match event {
                Event::Added(r) => tracing::info!(
                    name = r.name, id = r.id, addresses = ?r.addresses, port = r.port,
                    model = r.model, "Found receiver"
                ),
                Event::Changed(r) => tracing::info!(
                    name = r.name, id = r.id, addresses = ?r.addresses, port = r.port,
                    "Receiver changed"
                ),
                Event::Removed(r) => tracing::info!(name = r.name, id = r.id, "Receiver gone"),
            }
        }
    };
    let (result, ()) = tokio::join!(discovery, receivers);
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
