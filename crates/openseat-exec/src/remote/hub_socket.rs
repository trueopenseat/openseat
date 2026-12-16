//! The Hub socket of a unit of a remote kind (stage 6, piece 6.2-B; C8,
//! C22): the application connects to a Unix socket its agent offers in
//! the pod's shared directory; the agent carries each connection as a
//! stream of type `hub_socket` on a connection the Hub opened; the Hub's
//! client takes each such stream to the server's entry for a pinned
//! stream, with the instance **the connection** was authenticated for.
//!
//! *   [`PinnedHubSocket`] is that entry, as the Hub gives it: the server of
//!     the Hub socket (`openseat-hub`), which this crate does not link.
//! *   [`HubSocketEntry`] is where the Hub puts it once it has one: the
//!     backends are made before the Hub's sockets.
//! *   [`HubSocketRelays`] is what a kind keeps: the units that have a
//!     relayed place (`hub_socket_dir`) and, for each one whose pod is up
//!     and its row held, a task that takes the streams its agent opens, on
//!     each connection in turn, to the entry.
//!
//! The instance a stream is served for is the one its connection was made
//! and checked for: the row's id, which the agent's certificate names and
//! whose fingerprint the row pins (§4). A connection is made for one row
//! only. Nothing the stream carries is read here: the agent's header names
//! its type only, and the bytes after it are the application's, for the
//! server.

use super::cluster::PodPlan;
use super::link::Incoming;
use super::machine::{Remote, Streams};
use crate::backend::{BoxFuture, BoxStream};
use openseat_types::api::hub_socket::HUB_SOCKET_ENV;
use openseat_types::error::{ErrorCode, Result};
use openseat_types::id::InstanceId;
use openseat_types::spec::InstanceSpec;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The type of stream that carries the application's connections to its
/// Hub socket (§4 "Streams").
pub const HUB_SOCKET_STREAM: &str = "hub_socket";

/// The name of the Hub socket in the pod's shared directory. The
/// application finds it by `OPENSEAT_HUB_SOCKET`, as on every kind.
pub const HUB_SOCKET_FILE: &str = "hub.sock";

/// How soon a unit's task looks again for a connection to its agent when
/// it has none to take streams from; doubled after each look that found
/// none, up to [`LOOK_AT_MOST`].
const LOOK_AGAIN: Duration = Duration::from_millis(250);
const LOOK_AT_MOST: Duration = Duration::from_secs(5);

/// How many refused streams of one unit are written to the log.
const REFUSALS_LOGGED: u64 = 8;

/// The server's entry for a pinned stream (C22), as the Hub gives it to a
/// remote kind.
pub trait PinnedHubSocket: Send + Sync + 'static {
    /// Serves one connection of the application to the Hub socket, carried
    /// by `stream`, in the context of `pinned`: the instance the carrying
    /// connection was authenticated for. Resolves when the connection
    /// ends, or at once when it is refused.
    fn serve(&self, pinned: InstanceId, stream: BoxStream) -> BoxFuture<'static, ()>;

    /// The unit is lost to this process (its row closed, or held by
    /// another Hub): nothing is served for it here any more, and what the
    /// server keeps for it can go.
    fn lost(&self, _unit: InstanceId) {}
}

/// Where the Hub puts its [`PinnedHubSocket`] once it has one: the
/// backends are made before the Hub's sockets. Until then, and in a
/// program that serves no Hub socket (`openseat-hub check`), every
/// `hub_socket` stream is refused.
#[derive(Clone, Default)]
pub struct HubSocketEntry(Arc<Mutex<Option<Arc<dyn PinnedHubSocket>>>>);

impl std::fmt::Debug for HubSocketEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubSocketEntry")
            .field("set", &self.get().is_some())
            .finish()
    }
}

impl HubSocketEntry {
    pub fn set(&self, entry: Arc<dyn PinnedHubSocket>) {
        *lock(&self.0) = Some(entry);
    }

    pub fn get(&self) -> Option<Arc<dyn PinnedHubSocket>> {
        lock(&self.0).clone()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A task that ends when it is dropped, and with it every connection it
/// serves.
struct Task(tokio::task::JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The units of a remote kind's backend that have a relayed Hub socket,
/// each with the task that serves its streams once it is begun.
pub struct HubSocketRelays {
    inner: Arc<Relays>,
}

struct Relays {
    streams: Streams,
    entry: Mutex<HubSocketEntry>,
    units: Mutex<BTreeMap<InstanceId, Option<Task>>>,
}

impl Relays {
    fn begin(&self, id: &InstanceId) {
        let mut units = lock(&self.units);
        let Some(unit) = units.get_mut(id) else {
            return;
        };
        if unit.as_ref().is_some_and(|t| !t.0.is_finished()) {
            return;
        }
        *unit = Some(Task(tokio::spawn(serve_unit(
            self.streams.clone(),
            lock(&self.entry).clone(),
            id.clone(),
        ))));
    }
}

impl std::fmt::Debug for HubSocketRelays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubSocketRelays")
            .field("units", &lock(&self.inner.units).len())
            .finish_non_exhaustive()
    }
}

impl HubSocketRelays {
    /// The relays of the machine whose `streams` these are. A unit's row
    /// that the machine takes from another holder, or from an earlier
    /// epoch, is begun once it is taken ([`Streams::on_taken`]).
    pub fn new(streams: Streams) -> Self {
        let inner = Arc::new(Relays {
            streams: streams.clone(),
            entry: Mutex::new(HubSocketEntry::default()),
            units: Mutex::default(),
        });
        // Weak: the machine keeps the hook, and the relays the machine.
        let weak = Arc::downgrade(&inner);
        streams.on_taken(Box::new(move |id| {
            if let Some(relays) = weak.upgrade() {
                relays.begin(id);
            }
        }));
        Self { inner }
    }

    /// Where the streams go: the Hub's entry, given now or later.
    pub fn serve_with(&mut self, entry: HubSocketEntry) {
        *lock(&self.inner.entry) = entry;
    }

    /// The entry the streams go to.
    pub fn entry(&self) -> HubSocketEntry {
        lock(&self.inner.entry).clone()
    }

    /// Gives the unit `id` its relayed Hub socket: its pod is planned with
    /// one ([`HubSocketRelays::give`]). Nothing is served for it until it
    /// is begun: a start's row is not looked at, and no connection to its
    /// agent made, while the start makes its own.
    pub fn open(&self, id: &InstanceId) {
        lock(&self.inner.units).entry(id.clone()).or_insert(None);
    }

    /// From now on the `hub_socket` streams the unit's agent opens are
    /// served for it: called once its start returned, at an adoption when
    /// its row is held already, and when the machine takes its row. A
    /// unit that was not opened, or is served already, is left as it is.
    pub fn begin(&self, id: &InstanceId) {
        self.inner.begin(id);
    }

    /// Whether serving the unit's streams was begun, whether or not it has
    /// ended since.
    pub fn begun(&self, id: &InstanceId) -> bool {
        lock(&self.inner.units).get(id).is_some_and(Option::is_some)
    }

    /// Whether the unit's streams are being served.
    pub fn serving(&self, id: &InstanceId) -> bool {
        lock(&self.inner.units)
            .get(id)
            .is_some_and(|t| t.as_ref().is_some_and(|t| !t.0.is_finished()))
    }

    /// Takes the unit's Hub socket away: its task ends, and with it every
    /// connection it serves.
    pub fn close(&self, id: &InstanceId) {
        lock(&self.inner.units).remove(id);
    }

    pub fn contains(&self, id: &InstanceId) -> bool {
        lock(&self.inner.units).contains_key(id)
    }

    /// The units with a relayed Hub socket.
    pub fn ids(&self) -> Vec<InstanceId> {
        lock(&self.inner.units).keys().cloned().collect()
    }

    /// What a unit that was given a relayed Hub socket starts with: its
    /// agent offers the socket in the pod's shared directory, and the
    /// application finds it by `OPENSEAT_HUB_SOCKET`, as on every kind, so
    /// that it needs no change. A unit that was given none, and every pod
    /// that is not an instance's, has neither.
    pub fn give(&self, spec: &mut InstanceSpec, plan: &mut PodPlan) {
        if !self.contains(&spec.instance_id) {
            return;
        }
        let path = plan.run_dir.join(HUB_SOCKET_FILE);
        spec.env.insert(
            HUB_SOCKET_ENV.to_owned(),
            path.to_string_lossy().into_owned(),
        );
        plan.hub_socket = Some(path);
    }
}

/// The units of a backend that have a relayed Hub socket: those given one
/// by this process, and the instances it holds. After a restart of the
/// Hub nothing was given yet: the instances [`Remote::list`] took again
/// are named here, so that the Hub serves their sockets again as it adopts
/// them, as it binds a local socket again in the directory it finds.
pub async fn relayed_units(relays: &HubSocketRelays, remote: &Remote) -> Result<Vec<InstanceId>> {
    let mut ids = relays.ids();
    for id in remote.held_instances().await? {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Serves the `hub_socket` streams of one unit's agent: on each of its
/// connections in turn, the streams the agent opened on it. Ends when the
/// unit is lost (its row closed, or held by another Hub); a connection
/// that cannot be had is looked for again less and less often.
async fn serve_unit(streams: Streams, entry: HubSocketEntry, id: InstanceId) {
    let mut serving = tokio::task::JoinSet::new();
    let mut refused = 0u64;
    let mut wait = LOOK_AGAIN;
    loop {
        // The connection's streams, once for each connection.
        let mut incoming = match streams.incoming(&id).await {
            Ok(Some(incoming)) => incoming,
            Err(e) if e.code == ErrorCode::InstanceLost => {
                tracing::debug!(instance = %id, "the unit's Hub socket is no longer served: {}", e.message);
                if let Some(server) = entry.get() {
                    server.lost(id);
                }
                return;
            }
            // Taken by another task of this unit that is ending, or no
            // connection now.
            Ok(None) | Err(_) => {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(LOOK_AT_MOST);
                continue;
            }
        };
        wait = LOOK_AGAIN;
        loop {
            let one = tokio::select! {
                one = incoming.recv() => one,
                // Connections that ended are let go as they end.
                Some(_) = serving.join_next(), if !serving.is_empty() => continue,
            };
            let Some(one) = one else { break };
            match take(&entry, &id, one) {
                Ok(work) => {
                    serving.spawn(work);
                }
                Err(why) => {
                    refused += 1;
                    if refused <= REFUSALS_LOGGED {
                        tracing::warn!(instance = %id, "a stream of the agent was refused: {why}");
                    }
                }
            }
        }
    }
}

/// What serving one stream of the unit `id` is, or why it is refused.
fn take(
    entry: &HubSocketEntry,
    id: &InstanceId,
    one: Incoming,
) -> std::result::Result<BoxFuture<'static, ()>, String> {
    if one.kind != HUB_SOCKET_STREAM {
        return Err(format!(
            "a stream of the type `{}` is not the Hub socket's",
            super::link::brief(&one.kind, 32)
        ));
    }
    let Some(server) = entry.get() else {
        return Err("this process serves no Hub socket".to_owned());
    };
    Ok(server.serve(id.clone(), one.stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(AtomicUsize, Mutex<Vec<InstanceId>>);

    impl PinnedHubSocket for Counting {
        fn serve(&self, pinned: InstanceId, _stream: BoxStream) -> BoxFuture<'static, ()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            lock(&self.1).push(pinned);
            Box::pin(async {})
        }
    }

    fn incoming(kind: &str) -> Incoming {
        Incoming {
            kind: kind.to_owned(),
            stream: crate::backend::boxed(tokio::io::duplex(16).0),
        }
    }

    /// [C22] Only a `hub_socket` stream is served, and for the unit whose
    /// connection carried it; with no entry nothing is.
    #[tokio::test]
    async fn only_a_hub_socket_stream_is_served_and_for_the_unit_asked() {
        let (entry, id) = (HubSocketEntry::default(), InstanceId::new());
        assert!(take(&entry, &id, incoming(HUB_SOCKET_STREAM)).is_err());
        let counting = Arc::new(Counting(AtomicUsize::new(0), Mutex::default()));
        entry.set(counting.clone());
        assert!(take(&entry, &id, incoming("proxy")).is_err());
        take(&entry, &id, incoming(HUB_SOCKET_STREAM))
            .unwrap()
            .await;
        assert_eq!(counting.0.load(Ordering::SeqCst), 1);
        assert_eq!(*lock(&counting.1), vec![id]);
    }
}
