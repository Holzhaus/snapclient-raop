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

//! Starts and stops a worker for every receiver that discovery reports.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::control;
use crate::discovery::{Event, Receiver};
use crate::health::{Health, Heartbeat};
use crate::metadata::ByClient;
use crate::schedule::LateAudio;
use crate::snapcast::{self, ClientSettings, ClientSetup};

/// Delays between attempts to ask the Snapcast server which clients it knows.
const MIN_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Finds out which clients the Snapcast server knows.
pub trait ClientLookup {
    /// The configured names of the clients the server knows, by ID; empty if a client has none.
    fn clients(&self) -> impl Future<Output = anyhow::Result<HashMap<String, String>>>;
}

/// Starts the worker of a receiver.
pub trait WorkerFactory {
    /// Starts the worker of `receiver`, whose client needs `setup` on the Snapcast server.
    fn start(&self, receiver: &Receiver, setup: ClientSetup) -> WorkerHandle;
}

/// A running worker.
#[derive(Debug)]
pub struct WorkerHandle {
    cancel: CancellationToken,
    task: JoinHandle<()>,
    receiver: watch::Sender<Receiver>,
}

impl WorkerHandle {
    /// Runs `worker` for `receiver` until the handle is stopped. `worker` gets the receiver's
    /// announcement, which [`Self::update`] changes, and the future that completes on stop.
    pub fn spawn<F, Fut>(receiver: &Receiver, worker: F) -> Self
    where
        F: FnOnce(
            watch::Receiver<Receiver>,
            tokio_util::sync::WaitForCancellationFutureOwned,
        ) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let cancel = CancellationToken::new();
        let (sender, updates) = watch::channel(receiver.clone());
        let task = tokio::spawn(worker(updates, cancel.clone().cancelled_owned()));
        Self {
            cancel,
            task,
            receiver: sender,
        }
    }

    /// The receiver's announcement changed, but not its name.
    pub fn update(&self, receiver: Receiver) {
        self.receiver.send_replace(receiver);
    }

    /// Stops the worker and waits for it.
    pub async fn stop(self) {
        self.cancel.cancel();
        if let Err(err) = self.task.await {
            tracing::error!("Worker failed: {err}");
        }
    }
}

/// Keeps one worker running for every receiver.
pub struct Manager<L, F> {
    lookup: L,
    factory: F,
    running: HashMap<String, (Receiver, WorkerHandle)>,
    /// Receivers waiting for the server to say whether it knows their client, with the name
    /// they had before a rename.
    pending: BTreeMap<String, (Receiver, Option<String>)>,
    retry_at: Option<Instant>,
    retry_delay: Duration,
}

impl<L: ClientLookup, F: WorkerFactory> Manager<L, F> {
    /// A manager without receivers.
    pub fn new(lookup: L, factory: F) -> Self {
        Self {
            lookup,
            factory,
            running: HashMap::new(),
            pending: BTreeMap::new(),
            retry_at: None,
            retry_delay: MIN_RETRY_DELAY,
        }
    }

    /// Handles discovery `events` until `shutdown` completes or discovery ends, then stops all
    /// workers.
    pub async fn run(
        mut self,
        mut events: mpsc::Receiver<Event>,
        mut heartbeat: Heartbeat,
        shutdown: impl Future<Output = ()>,
    ) {
        tokio::pin!(shutdown);
        loop {
            let retry_at = self.retry_at;
            tokio::select! {
                () = &mut shutdown => {
                    heartbeat.finish();
                    break;
                }
                () = heartbeat.due() => heartbeat.beat(),
                event = events.recv() => match event {
                    Some(event) => self.handle(event).await,
                    None => break,
                },
                () = async {
                    match retry_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => self.start_pending().await,
            }
        }
        for (_, (_, worker)) in self.running.drain() {
            worker.stop().await;
        }
    }

    /// Handles one discovery event.
    pub async fn handle(&mut self, event: Event) {
        match event {
            Event::Added(receiver) => {
                tracing::info!(
                    name = receiver.name, id = receiver.id, addresses = ?receiver.addresses,
                    manufacturer = receiver.manufacturer, model = receiver.model,
                    firmware = receiver.firmware, airplay = receiver.airplay_version,
                    "Found receiver"
                );
                self.pending.insert(receiver.id.clone(), (receiver, None));
                self.start_pending().await;
            }
            Event::Changed(receiver) => {
                if let Some((pending, _)) = self.pending.get_mut(&receiver.id) {
                    *pending = receiver;
                } else if let Some((current, worker)) = self.running.get_mut(&receiver.id) {
                    if current.name == receiver.name {
                        // The next session goes to the new address; a running one stays.
                        worker.update(receiver.clone());
                        *current = receiver;
                    } else {
                        // The name is only set when the client connects.
                        let previous = current.name.clone();
                        if let Some((_, worker)) = self.running.remove(&receiver.id) {
                            worker.stop().await;
                        }
                        self.pending
                            .insert(receiver.id.clone(), (receiver, Some(previous)));
                        self.start_pending().await;
                    }
                }
            }
            Event::Removed(receiver) => {
                tracing::info!(name = receiver.name, id = receiver.id, "Receiver gone");
                self.pending.remove(&receiver.id);
                if let Some((_, worker)) = self.running.remove(&receiver.id) {
                    worker.stop().await;
                }
            }
        }
    }

    /// The receivers with a running worker, by ID.
    pub fn receivers(&self) -> impl Iterator<Item = &Receiver> {
        self.running.values().map(|(receiver, _)| receiver)
    }

    async fn start_pending(&mut self) {
        self.retry_at = None;
        if self.pending.is_empty() {
            return;
        }
        let known = match self.lookup.clients().await {
            Ok(known) => known,
            Err(err) => {
                // Guessing would mute clients the user has set up, or play on new ones.
                tracing::warn!(
                    "Failed to ask the Snapcast server for its clients, retrying in {:?}: {err:#}",
                    self.retry_delay
                );
                self.retry_at = Some(Instant::now() + self.retry_delay);
                self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY_DELAY);
                return;
            }
        };
        self.retry_delay = MIN_RETRY_DELAY;
        for (id, (receiver, previous)) in std::mem::take(&mut self.pending) {
            let configured = known
                .iter()
                .find(|(known, _)| known.eq_ignore_ascii_case(&id))
                .map(|(_, name)| name.as_str());
            let setup = ClientSetup {
                new: configured.is_none(),
                // A name the user gave is kept; one that is still the old AirPlay name follows.
                set_name: match configured {
                    None | Some("") => true,
                    Some(name) => name != receiver.name && previous.as_deref() == Some(name),
                },
            };
            let worker = self.factory.start(&receiver, setup);
            self.running.insert(id, (receiver, worker));
        }
    }
}

/// Looks clients up over the control interface of the Snapcast server.
#[derive(Debug, Clone)]
pub struct ControlLookup {
    /// Host of the Snapcast server.
    pub host: String,
    /// Port of its control interface.
    pub port: u16,
}

impl ClientLookup for ControlLookup {
    async fn clients(&self) -> anyhow::Result<HashMap<String, String>> {
        control::clients(&self.host, self.port).await
    }
}

/// Starts a worker that runs the receiver's Snapcast client.
#[derive(Debug, Clone)]
pub struct SnapcastWorkers {
    /// Host of the Snapcast server.
    pub host: String,
    /// Stream port of the Snapcast server.
    pub port: u16,
    /// Port of its control interface.
    pub control_port: u16,
    /// Whether the Snapcast volume is applied to receivers.
    pub sync_volume: bool,
    /// Receiver volume in percent that a Snapcast volume of 100 % is mapped to.
    pub sync_volume_max: u16,
    /// Whether receivers play in sync with the other Snapcast clients.
    pub sync: bool,
    /// What to do with audio that arrives too late.
    pub late_audio: LateAudio,
    /// How long a stream may be idle or silent before a session ends, or `None` for never.
    pub idle_timeout: Option<Duration>,
    /// What every client's stream is playing.
    pub metadata: watch::Receiver<ByClient>,
    /// Where the workers report that they are alive.
    pub health: Health,
}

impl WorkerFactory for SnapcastWorkers {
    fn start(&self, receiver: &Receiver, setup: ClientSetup) -> WorkerHandle {
        let settings = ClientSettings {
            host: self.host.clone(),
            port: self.port,
            id: receiver.id.clone(),
            name: receiver.name.clone(),
            software: receiver.software(),
            control_port: self.control_port,
            sync_volume: self.sync_volume,
            sync_volume_max: self.sync_volume_max,
            sync: self.sync,
            late_audio: self.late_audio,
            idle_timeout: self.idle_timeout,
        };
        let span = tracing::info_span!("receiver", name = receiver.name);
        let metadata = self.metadata.clone();
        let mut heartbeat = self.health.register(format!("receiver {}", receiver.name));
        WorkerHandle::spawn(receiver, move |receiver, shutdown| {
            async move {
                match snapcast::run(
                    &settings,
                    setup,
                    receiver,
                    metadata,
                    &mut heartbeat,
                    shutdown,
                )
                .await
                {
                    Ok(()) => heartbeat.finish(),
                    // Nothing starts the worker again, so its heartbeat stays and goes stale.
                    Err(err) => tracing::error!("Snapcast client failed: {err:#}"),
                }
            }
            .instrument(span)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Answers with the `(ID, configured name)` pairs it holds, or fails while it holds none.
    #[derive(Clone, Default)]
    struct FakeLookup(Arc<Mutex<Option<HashMap<String, String>>>>);

    impl FakeLookup {
        fn knows(clients: &[(&str, &str)]) -> Self {
            let lookup = Self::default();
            lookup.set(Some(clients));
            lookup
        }

        fn set(&self, clients: Option<&[(&str, &str)]>) {
            *self.0.lock().unwrap() = clients.map(|clients| {
                clients
                    .iter()
                    .map(|(id, name)| ((*id).to_owned(), (*name).to_owned()))
                    .collect()
            });
        }
    }

    impl ClientLookup for FakeLookup {
        async fn clients(&self) -> anyhow::Result<HashMap<String, String>> {
            self.0
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| anyhow::anyhow!("unreachable"))
        }
    }

    /// Records starts and stops as `start <name> new=<new> name=<set_name>` and `stop <name>`.
    #[derive(Clone, Default)]
    struct FakeWorkers(Arc<Mutex<Vec<String>>>);

    impl FakeWorkers {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    impl WorkerFactory for FakeWorkers {
        fn start(&self, receiver: &Receiver, setup: ClientSetup) -> WorkerHandle {
            self.0.lock().unwrap().push(format!(
                "start {} new={} name={}",
                receiver.name, setup.new, setup.set_name
            ));
            let log = self.0.clone();
            let name = receiver.name.clone();
            WorkerHandle::spawn(receiver, move |_, shutdown| async move {
                shutdown.await;
                log.lock().unwrap().push(format!("stop {name}"));
            })
        }
    }

    fn receiver(id: &str, name: &str) -> Receiver {
        Receiver {
            id: id.to_owned(),
            name: name.to_owned(),
            addresses: vec!["192.0.2.10".parse().unwrap()],
            port: 7000,
            model: None,
            manufacturer: None,
            firmware: None,
            airplay_version: None,
        }
    }

    #[tokio::test]
    async fn workers_start_with_whether_the_client_is_new() {
        let workers = FakeWorkers::default();
        let mut manager = Manager::new(
            FakeLookup::knows(&[("00:00:5e:00:53:01", "Known")]),
            workers.clone(),
        );
        manager
            .handle(Event::Added(receiver("00:00:5E:00:53:01", "Known")))
            .await;
        manager
            .handle(Event::Added(receiver("00:00:5E:00:53:02", "New")))
            .await;
        assert_eq!(
            workers.take(),
            [
                "start Known new=false name=false",
                "start New new=true name=true"
            ]
        );
        assert_eq!(manager.receivers().count(), 2);
    }

    #[tokio::test]
    async fn workers_stop_when_receivers_are_removed() {
        let workers = FakeWorkers::default();
        let mut manager = Manager::new(FakeLookup::knows(&[]), workers.clone());
        manager.handle(Event::Added(receiver("ID1", "Room"))).await;
        manager
            .handle(Event::Removed(receiver("ID1", "Room")))
            .await;
        assert_eq!(
            workers.take(),
            ["start Room new=true name=true", "stop Room"]
        );
        assert_eq!(manager.receivers().count(), 0);
    }

    #[tokio::test]
    async fn renamed_receivers_get_a_new_worker_and_moved_ones_do_not() {
        let workers = FakeWorkers::default();
        let lookup = FakeLookup::knows(&[("ID1", "Room")]);
        let mut manager = Manager::new(lookup.clone(), workers.clone());
        manager.handle(Event::Added(receiver("ID1", "Room"))).await;
        let moved = Receiver {
            addresses: vec!["192.0.2.20".parse().unwrap()],
            ..receiver("ID1", "Room")
        };
        manager.handle(Event::Changed(moved.clone())).await;
        assert_eq!(workers.take(), ["start Room new=false name=false"]);
        assert_eq!(manager.receivers().next(), Some(&moved));

        // The configured name is still the old AirPlay name, so it follows the rename.
        manager
            .handle(Event::Changed(receiver("ID1", "Kitchen")))
            .await;
        assert_eq!(
            workers.take(),
            ["stop Room", "start Kitchen new=false name=true"]
        );
    }

    #[tokio::test]
    async fn names_given_by_the_user_are_kept() {
        let workers = FakeWorkers::default();
        let lookup = FakeLookup::knows(&[("ID1", "Hi-Fi"), ("ID2", "")]);
        let mut manager = Manager::new(lookup, workers.clone());
        manager.handle(Event::Added(receiver("ID1", "Room"))).await;
        manager.handle(Event::Added(receiver("ID2", "Other"))).await;
        // Renamed in AirPlay, but the user's name in Snapcast stays.
        manager
            .handle(Event::Changed(receiver("ID1", "Kitchen")))
            .await;
        assert_eq!(
            workers.take(),
            [
                "start Room new=false name=false",
                "start Other new=false name=true",
                "stop Room",
                "start Kitchen new=false name=false",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn workers_wait_until_the_server_says_which_clients_it_knows() {
        let workers = FakeWorkers::default();
        let lookup = FakeLookup::default();
        let manager = Manager::new(lookup.clone(), workers.clone());
        let (events, rx) = mpsc::channel(4);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(manager.run(
            rx,
            Health::default().register("manager"),
            shutdown.clone().cancelled_owned(),
        ));

        events
            .send(Event::Added(receiver("ID1", "Room")))
            .await
            .unwrap();
        tokio::time::sleep(MIN_RETRY_DELAY / 2).await;
        assert!(workers.take().is_empty(), "no worker without an answer");

        lookup.set(Some(&[("ID1", "Room")]));
        // The first retry comes after MIN_RETRY_DELAY, the next after twice that.
        tokio::time::sleep(MIN_RETRY_DELAY).await;
        assert_eq!(workers.take(), ["start Room new=false name=false"]);

        shutdown.cancel();
        task.await.unwrap();
        assert_eq!(workers.take(), ["stop Room"]);
    }

    #[tokio::test]
    async fn receivers_removed_while_waiting_are_never_started() {
        let workers = FakeWorkers::default();
        let lookup = FakeLookup::default();
        let mut manager = Manager::new(lookup.clone(), workers.clone());
        manager.handle(Event::Added(receiver("ID1", "Room"))).await;
        manager
            .handle(Event::Removed(receiver("ID1", "Room")))
            .await;
        lookup.set(Some(&[]));
        manager.start_pending().await;
        assert!(workers.take().is_empty());
    }
}
