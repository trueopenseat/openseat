//! The record-first state machine of §6: what the Hub writes before it
//! acts, what it does when the answer is lost, and what it concludes when
//! it finds pods again (C24, C31, C32, C33, C35, C51, C52, C53).
//!
//! The machine knows a [`Cluster`], the [`RemoteRecords`] and the Hub's
//! credentials, and nothing of which kind it serves: the Kubernetes client
//! (6.1-C) and the host-pod cluster of the tests are two clusters.

use super::authority::{Authorities, HubCredentials};
use super::cluster::{
    Cluster, ClusterError, Expected, ImageSeen, LABEL_BACKEND, LABEL_INSTALLATION, LABEL_INSTANCE,
    LABEL_OWNER, Pod, PodFailure, PodPlan, Sent, Waiting,
};
use super::link::{
    AgentLink, BRIEF, LinkError, LinkParams, Msg, backoff, brief, error_code, error_message,
};
use super::records::{Holders, RemoteRecords};
use crate::backend::{BoxStream, Check, ExitReason, ListedInstance, ProbeResult, Status};
use crate::kubernetes::mapping::failure_reason;
use crate::logs::LogStream;
use base64::Engine as _;
use openseat_agent::proto;
use openseat_types::api::hub_socket::HUB_SOCKET_ENV;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::InstanceId;
use openseat_types::remote::{
    Inserted, RemoteChange, RemoteInstance, RemoteKind, RemoteState, Room,
};
use openseat_types::spec::{InstanceMetadata, InstanceSpec};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{Mutex as AsyncMutex, Notify, OnceCell, watch};
use tokio_util::sync::{CancellationToken, DropGuard};

/// Why a pod did not start or was ended, in the words of §6.
pub mod reason {
    pub const NO_CAPACITY: &str = "backend.no_capacity";
    pub const IMAGE_MISSING: &str = "backend.image_missing";
    pub const FORBIDDEN: &str = "backend.forbidden";
    pub const POD_MUTATED: &str = "backend.pod_mutated";
    pub const IMAGE_WRONG_PLATFORM: &str = "backend.image_wrong_platform";
    pub const IMAGE_CHANGED: &str = "backend.image_changed";
    pub const VOLUME_MISMATCH: &str = "backend.volume_mismatch";
    pub const RUNTIME_UNAVAILABLE: &str = "backend.runtime_unavailable";
    pub const LISTENER_EXPOSED: &str = "backend.listener_exposed";
    pub const POD_EVICTED: &str = "backend.pod_evicted";
    /// Not in the table of §6: the pod is gone and nothing says why.
    pub const POD_GONE: &str = "backend.pod_gone";
    /// Not in the table of §6: the Hub that began the start did not live to
    /// hand over the environment.
    pub const START_INTERRUPTED: &str = "backend.start_interrupted";
    /// Not in the table of §6: the pod was replaced by an authority
    /// rotation's `--replace` (C51).
    pub const AUTHORITY_ROTATED: &str = "backend.authority_rotated";
    /// Not in the table of §6: the agent has seen an epoch above the one
    /// its row's holder has, and the Hub cannot go above it (C32). Whoever
    /// showed it that epoch was not a holder the database knows.
    pub const EPOCH_AHEAD: &str = "backend.epoch_ahead";
    /// Not in the table of §6: the agent's certificate carries its
    /// one-time value and no binding (an agent built before 6.4-C), where
    /// none may (C86): from outside the cluster, or for a pod made since
    /// the binding. The pod is deleted before anything secret is sent.
    pub const AGENT_UNBOUND: &str = "backend.agent_unbound";
    /// A stop that was asked and done.
    pub const STOPPED: &str = "stopped";

    /// Whether back-off counts the reason as a crash of the instance (§6).
    /// A stored reason is a code and nothing else (its detail is beside
    /// it), so it is compared as it is.
    pub fn counts_as_crash(reason: &str) -> bool {
        reason == LISTENER_EXPOSED
    }
}

/// Why an instance is ended: a code of §6, which is compared, and what an
/// operator reads beside it, which never is. The two are kept apart from
/// where the reason is found to the row's two columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Why {
    pub(crate) code: &'static str,
    pub(crate) detail: String,
}

/// A reason with its detail, the detail cut to what a row holds: part of
/// it may be an agent's text.
fn why(code: &'static str, detail: impl AsRef<str>) -> Why {
    Why {
        code,
        detail: brief(detail.as_ref(), BRIEF),
    }
}

/// An agent may be ahead of its holder's epoch by a restored database or a
/// clock that was wrong; not by more than this (C32, milliseconds).
const EPOCH_SLACK_MS: i64 = 24 * 3600 * 1000;

/// What the Hub does with an error code of the agent (§4 "Messages"; this
/// piece owns the list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentFault {
    /// `agent.epoch_lower`: another Hub holds the instance with a higher
    /// epoch. This one stands down and never asks again (C32); callers
    /// get `instance.lost`.
    Superseded,
    /// The agent refuses for now, or refuses something this Hub may get
    /// right later: counted as a refusal, retried with the back-off of
    /// C52, and the instance is unreachable meanwhile.
    Refusal,
    /// The pod cannot do what it was made for: at a start, the pod is
    /// deleted and the row closed with this reason of §6.
    Ends(&'static str),
}

/// The list: each error code of the agent, and what follows from it.
///
/// | Code | When | The Hub |
/// | --- | --- | --- |
/// | `agent.epoch_lower` | `hello` | stands down for good when the row has moved to another holder; while the row is still its own, takes it again above the epoch the agent names, or ends the instance (`backend.epoch_ahead`) |
/// | `agent.wrong_instance` | `hello` | a refusal; the address is another pod's, the cluster is asked again |
/// | `agent.version` | `hello` | a refusal; at a start `backend.runtime_unavailable` (the agent's image is of another release) |
/// | `agent.bad_message` | any | a refusal; for `env` at a start `backend.runtime_unavailable` |
/// | `agent.launcher_missing` | `env` | `backend.runtime_unavailable`: the launcher did not connect in the start timeout |
/// | `agent.not_ready` | `env`, `stop` | a refusal: asked again |
/// | `agent.finish_failed` | `finish` | the finishing's own failure, when it is built (§5) |
///
/// A code that is not in the list is a refusal.
pub fn agent_fault(code: &str) -> AgentFault {
    match code {
        proto::ERR_EPOCH_LOWER => AgentFault::Superseded,
        proto::ERR_LAUNCHER_MISSING | proto::ERR_VERSION => {
            AgentFault::Ends(reason::RUNTIME_UNAVAILABLE)
        }
        _ => AgentFault::Refusal,
    }
}

/// Takes the paths of the volume out of a message (C39): everything from
/// the data directory to the next blank, quote, bracket, comma or colon.
pub fn without_volume_paths(message: &str, data_dir: &std::path::Path) -> String {
    let Some(root) = data_dir.to_str().filter(|r| r.len() > 1) else {
        return message.to_owned();
    };
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(at) = rest.find(root) {
        out.push_str(&rest[..at]);
        out.push_str("(a path of the volume)");
        let after = &rest[at + root.len()..];
        let end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ')' | ']' | ',' | ':')
            })
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// A backend's limits, as [`RemoteConfig::room`] counts them (C37).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoomLimits {
    pub max_instances: u32,
    pub max_memory: Option<u64>,
}

/// What the machine is configured with. The defaults are those of a real
/// cluster; tests shorten the waits.
#[derive(Clone, Debug)]
pub struct RemoteConfig {
    pub backend: String,
    /// The backend's `max_instances` and `max_memory`, counted from the
    /// rows of every Hub process when a row is inserted (stage 6, C37).
    /// `None` counts nothing here (the host-pod kind of the tests).
    pub room: Option<RoomLimits>,
    pub installation: String,
    pub member_id: String,
    pub owner_name: String,
    /// From the create call to a pod that answers (the pull time-out).
    pub startup_timeout: Duration,
    /// How long a call waits for the connection to an agent.
    pub connect_wait: Duration,
    /// A row with no pod, older than this, is closed (§6).
    pub no_pod_grace: Duration,
    /// A pod with no row, older than this, is deleted (§6).
    pub orphan_age: Duration,
    /// Between the two complete lists that name a pod an orphan.
    pub orphan_gap: Duration,
    /// Added to a stop's grace before the pod is deleted (C53).
    pub stop_extra: Duration,
    /// How often a pod is asked about while it is waited for.
    pub poll: Duration,
    /// The wait after the first refusal, doubled after each, up to `max`
    /// (C52).
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// How often each connection is looked at without a reason to.
    pub reconcile_every: Duration,
    /// Whether a listener the agent reports ends the instance (C62). Off
    /// for the host-pod kind, which shares its host's network.
    pub check_listeners: bool,
    /// How long a closed row is kept.
    pub keep_closed: Duration,
    /// The wait for the workload's first word after the environment.
    pub started_wait: Duration,
    /// How long a message to an agent that changes its trust waits.
    pub request_timeout: Duration,
    /// Whether this kind deletes pods with the Hub's labels and no row at
    /// all. With it on, the deletion is still behind the gate of C35
    /// ([`SweepGate`]), which is shut after every start until
    /// [`RemoteConfig::sweep_start`] and the first complete list open it.
    pub sweep_orphans: bool,
    /// What the database and the operator say of the sweep at this start
    /// (C35). The default opens nothing.
    pub sweep_start: SweepStart,
    /// Where the Hub has the volume its pods mount. A reason's detail and
    /// a start's error name no path beneath it (C39): the path is in the
    /// Hub's log. `None` for a kind without a volume.
    pub volume_root: Option<PathBuf>,
    /// The gate of `hub.lock` (C89): `env` and `stop` to an agent begin
    /// only while it is open. The cluster's API asks it itself. `None`:
    /// no gate (a command, and the tests that do not test it).
    pub fence: Option<openseat_types::fence::Fence>,
    /// Whether this Hub stands down on `agent.epoch_lower` for a row it
    /// holds, in place of taking the row again above the agent's epoch
    /// (C96 (2)): a Hub outside the cluster, and any Hub whose `hub.lock`
    /// is exclusive, where a second copy of the database can exist. It
    /// then raises no epoch, ends no instance and deletes no pod on that
    /// path, and creates and deletes on the backend stop
    /// ([`Remote::stood_down`]) until the operator has decided.
    pub stand_down: bool,
    /// Whether this Hub started alone in its copy of the state: no other
    /// member held the lock of its scope (6.4-J, C96 (3)). Only such a
    /// start raises the epoch floor of the fence at the API; a member
    /// that joins others takes an epoch of at least the floor.
    pub alone: bool,
    /// Whether this Hub runs outside the cluster (C82): it then accepts
    /// no agent built before 6.4-C, whose certificate carries its one-time
    /// value and no binding, whatever its pod's age (C86). Set from the
    /// entry's `api_server` (piece 6.4-B).
    pub outside: bool,
    /// The relay a Hub outside the cluster dials the agents through
    /// (`agent_route = "relay"`, C85, C87); `None`: it dials the pods'
    /// addresses itself. Every connection to an agent of this backend goes
    /// through it, the probes' included.
    pub route: Option<super::relay::RelayRoute>,
}

/// What a start knows of the sweep of pods without a row before it has
/// listed any pod (C35). After a restore, a move or a hand-copied database
/// file the rows of running pods are missing, and a hand copy leaves no
/// mark; so nothing here is taken for granted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepStart {
    /// The database's record of its last clean stop matches the one the
    /// Hub that stopped left outside the database: this database is the
    /// one that Hub wrote last.
    pub clean_stop: bool,
    /// The operator said with `openseat-hub backend sweep`, having stopped
    /// or left the pods that were unknown, that this database is the right
    /// one, and the word in the database matches the one the command left
    /// outside it. It stands in for the record of a clean stop and for
    /// nothing else: a pod without a row at the first complete list still
    /// keeps the sweep off.
    pub allowed: bool,
    /// The UIDs of the pods the operator chose to leave: never deleted
    /// for having no row.
    pub left: Vec<String>,
    /// The database is new to this backend: it has never recorded a mark
    /// of a stop or a word of the operator for it, and holds no row of it
    /// (instances, builds, maintenance and runs are all rows), closed ones
    /// included. No Hub before this one ran the backend on it, so there
    /// is no clean stop to record; the gate opens when the first complete
    /// list holds no pod of the installation at all (a check pod aside,
    /// which has no row by design). Any such pod keeps it shut as without
    /// a mark: a restored backup that holds rows is not new, and one that
    /// holds none is still shut by the pods started since it was taken.
    pub fresh: bool,
}

/// A pod with the Hub's labels and no row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownPod {
    pub name: String,
    pub uid: String,
    /// When the cluster made it, in milliseconds.
    pub created_ms: i64,
    /// Its labels, for the operator who must say what it is.
    pub labels: std::collections::BTreeMap<String, String>,
}

/// The gates of the backends of a Hub, by backend, for whoever shows
/// them (`admin status`): each is the kind's own, read as it is now.
#[derive(Clone, Default)]
pub struct SweepGates(Arc<Mutex<std::collections::BTreeMap<String, Gates>>>);

/// What [`SweepGates`] keeps of one backend: its sweep's gate, and why it
/// stood down, once it has.
type Gates = (
    Arc<Mutex<SweepGate>>,
    Arc<Mutex<Option<String>>>,
    Arc<Mutex<Arc<PodsSeen>>>,
    // The machine's shared state, for the epoch (6.4-J); `None` for a
    // backend given a list of pods by the tests alone.
    Option<Arc<Shared>>,
);

/// What the Hub saw of one pod in the last complete list of the cluster's
/// pods: the words of the cluster, for whoever shows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodSeen {
    pub name: String,
    /// The pod's phase, as its status says; `None` where the cluster gave
    /// no object or no phase: nothing is made up.
    pub phase: Option<String>,
    /// The restarts of its containers, added up; `None` where the status
    /// lists no container.
    pub restarts: Option<u32>,
    pub created_ms: i64,
    pub node: Option<String>,
}

/// The pods of the last complete list, by name, and when it was read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodsSeen {
    pub at_ms: Option<i64>,
    pub pods: HashMap<String, PodSeen>,
}

impl PodSeen {
    fn of(pod: &Pod) -> PodSeen {
        let clean = |text: &str, to: usize| -> String {
            text.chars().filter(|c| !c.is_control()).take(to).collect()
        };
        let object = pod.object.as_deref();
        let phase = object
            .and_then(|o| o.pointer("/status/phase"))
            .and_then(Value::as_str)
            .map(|p| clean(p, 32))
            .filter(|p| !p.is_empty());
        let statuses: Vec<&Value> = object
            .map(|o| {
                ["/status/initContainerStatuses", "/status/containerStatuses"]
                    .iter()
                    .filter_map(|list| o.pointer(list).and_then(Value::as_array))
                    .flatten()
                    .collect()
            })
            .unwrap_or_default();
        let restarts = (!statuses.is_empty()).then(|| {
            let sum: u64 = statuses
                .iter()
                .filter_map(|c| c.get("restartCount").and_then(Value::as_u64))
                .sum();
            u32::try_from(sum).unwrap_or(u32::MAX)
        });
        PodSeen {
            name: pod.name.clone(),
            phase,
            restarts,
            created_ms: pod.created_ms,
            node: pod.node.as_deref().map(|n| clean(n, 253)),
        }
    }
}

/// A start of the Hub ([`SweepGates::starting`]): over when dropped.
pub struct HubStart(Vec<Arc<Shared>>);

impl Drop for HubStart {
    fn drop(&mut self) {
        for sh in &self.0 {
            sh.cluster.starting(false);
        }
    }
}

impl std::fmt::Debug for SweepGates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SweepGates").finish_non_exhaustive()
    }
}

impl SweepGates {
    /// Names the gate of `remote` as the backend's.
    pub fn add(&self, backend: &str, remote: &Remote) {
        lock(&self.0).insert(
            backend.to_owned(),
            (
                Arc::clone(&remote.sh.gate),
                Arc::clone(&remote.sh.stood_down),
                Arc::clone(&remote.sh.seen),
                Some(Arc::clone(&remote.sh)),
            ),
        );
    }

    /// The Hub starts, for as long as the answer lives: see
    /// [`Cluster::starting`].
    pub fn starting(&self) -> HubStart {
        let all: Vec<Arc<Shared>> = lock(&self.0)
            .values()
            .filter_map(|(_, _, _, sh)| sh.clone())
            .collect();
        for sh in &all {
            sh.cluster.starting(true);
        }
        HubStart(all)
    }

    /// Computes the epoch of every backend with the fence at the API on,
    /// which raises the floor where this Hub started alone (C96 (3)), and
    /// says each that failed, with why. A Hub does it while it still holds
    /// admission, so that a Hub that starts after it computes its epoch
    /// from the floor this one raised.
    pub async fn settle_epochs(&self) -> Vec<(String, String)> {
        let all: Vec<(String, Arc<Shared>)> = lock(&self.0)
            .iter()
            .filter_map(|(name, (_, _, _, sh))| Some((name.clone(), Arc::clone(sh.as_ref()?))))
            .collect();
        let mut failed = Vec::new();
        for (name, sh) in all {
            if sh.cluster.fence_on()
                && let Err(e) = sh.epoch().await
            {
                failed.push((name, e.to_string()));
            }
        }
        failed
    }

    /// Each backend whose machine stood down, with why (C96 (2)).
    pub fn all_stood_down(&self) -> Vec<(String, String)> {
        lock(&self.0)
            .iter()
            .filter_map(|(name, (_, why, _, _))| Some((name.clone(), lock(why).clone()?)))
            .collect()
    }

    /// Why the backend's machine stood down, once it has (C96 (2)).
    pub fn stood_down(&self, backend: &str) -> Option<String> {
        lock(&self.0)
            .get(backend)
            .and_then(|(_, why, _, _)| lock(why).clone())
    }

    /// The pods of the last complete list of a backend; `None` for a
    /// backend that has none. Nothing is asked of the cluster, and the
    /// list is shared, not copied.
    pub fn pods(&self, backend: &str) -> Option<Arc<PodsSeen>> {
        let seen = lock(&self.0)
            .get(backend)
            .map(|(_, _, seen, _)| Arc::clone(seen))?;
        let list = lock(&seen).clone();
        Some(list)
    }

    /// The pods of these names in the last complete list of any backend,
    /// with when that list was read: a pod's name carries its instance's
    /// id, which no two backends share, so an instance left on the
    /// backend a space moved from is found there. Only the rows asked
    /// for are copied.
    pub fn find_pods(&self, names: &[String]) -> HashMap<String, (i64, PodSeen)> {
        let lists: Vec<Arc<PodsSeen>> = lock(&self.0)
            .values()
            .map(|(_, _, seen, _)| lock(seen).clone())
            .collect();
        let mut found = HashMap::new();
        for list in lists {
            let Some(at) = list.at_ms else { continue };
            for name in names {
                if let Some(pod) = list.pods.get(name) {
                    found.insert(name.clone(), (at, pod.clone()));
                }
            }
        }
        found
    }

    /// Gives a backend the list of pods the Hub last read, as `settle`
    /// does: for the tests of what shows a pod, which have no cluster.
    #[doc(hidden)] // `pub` only for the tests of other crates.
    pub fn record_pods(&self, backend: &str, seen: PodsSeen) {
        let mut all = lock(&self.0);
        let entry = all.entry(backend.to_owned()).or_insert_with(|| {
            (
                Arc::new(Mutex::new(SweepGate::Waiting)),
                Arc::default(),
                Arc::default(),
                None,
            )
        });
        *lock(&entry.2) = Arc::new(seen);
    }

    /// The gate of a backend as it is now; `None` for a backend that has
    /// none.
    pub fn get(&self, backend: &str) -> Option<SweepGate> {
        lock(&self.0)
            .get(backend)
            .map(|(gate, _, _, _)| lock(gate).clone())
    }
}

/// What the operator runs to turn the sweep on again, in the order to run
/// it: the pods first, then what to do with them.
pub fn sweep_commands(backend: &str) -> String {
    format!(
        "stop the Hub, look at the pods with `openseat-hub backend sweep {backend} --list`, \
         then run `openseat-hub backend sweep {backend} --stop-unknown` or \
         `--leave-unknown`, and start the Hub"
    )
}

/// The gate before the one deletion that depends on a list (C35).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SweepGate {
    /// No complete list was read since the start: nothing is known.
    Waiting,
    /// A pod with no row, by two complete lists, is deleted.
    Open,
    /// No pod is deleted for having no row, until the operator's command.
    /// `unknown` are the pods the first complete list held without a row.
    Shut {
        why: String,
        unknown: Vec<UnknownPod>,
    },
}

/// The pods of a complete list that no row names, by pod name: what the
/// gate judges and the operator's command lists. `rows` are the rows of
/// the backend, the closed ones too; a pod the operator left is not
/// unknown.
pub fn unknown_pods(pods: &[Pod], rows: &[RemoteInstance], left: &[String]) -> Vec<UnknownPod> {
    let named: std::collections::HashSet<String> = rows
        .iter()
        .map(|r| super::cluster::pod_name(r.id.as_str()))
        .collect();
    let mut unknown: Vec<UnknownPod> = pods
        .iter()
        .filter(|p| !named.contains(&p.name) && !left.contains(&p.uid))
        // A check pod has no row by design (C46): the kind's own
        // housekeeping deletes one that is past its time.
        .filter(|p| !crate::kubernetes::probes::is_check_pod(p))
        .map(|p| UnknownPod {
            name: p.name.clone(),
            uid: p.uid.clone(),
            created_ms: p.created_ms,
            labels: p.labels.clone(),
        })
        .collect();
    unknown.sort_by(|a, b| a.name.cmp(&b.name));
    unknown
}

impl RemoteConfig {
    pub fn new(backend: &str, installation: &str, member_id: &str, owner_name: &str) -> Self {
        RemoteConfig {
            backend: backend.to_owned(),
            room: None,
            installation: installation.to_owned(),
            member_id: member_id.to_owned(),
            owner_name: owner_name.to_owned(),
            startup_timeout: Duration::from_secs(120),
            connect_wait: Duration::from_secs(10),
            no_pod_grace: Duration::from_secs(60),
            orphan_age: Duration::from_secs(120),
            orphan_gap: Duration::from_secs(10),
            stop_extra: Duration::from_secs(10),
            poll: Duration::from_millis(100),
            backoff_base: Duration::from_secs(5),
            backoff_max: Duration::from_secs(300),
            reconcile_every: Duration::from_secs(30),
            check_listeners: true,
            keep_closed: Duration::from_secs(7 * 24 * 3600),
            started_wait: Duration::from_secs(10),
            request_timeout: Duration::from_secs(10),
            sweep_orphans: false,
            sweep_start: SweepStart::default(),
            volume_root: None,
            fence: None,
            stand_down: false,
            alone: true,
            outside: false,
            route: None,
        }
    }
}

/// What `admin status` and every refused create or delete say once a Hub
/// stood down (C96 (2)).
pub fn stood_down_text(backend: &str, instance: &str) -> String {
    format!(
        "another Hub has spoken to pods of this installation with a higher epoch (the agent of \
         instance {instance} on the backend `{backend}` said so): this Hub stood down. It raises \
         no epoch, ends nothing and makes or deletes no pod on this backend. Two Hubs may hold \
         copies of the database: stop the one that should not run, or fence its host, then \
         restart this one (C96, C97)"
    )
}

/// The cluster as a machine that may stand down uses it: once it stood
/// down, no pod is made and none deleted (C96 (2)). Reads go through.
struct Halting {
    inner: Arc<dyn Cluster>,
    stood_down: Arc<Mutex<Option<String>>>,
    backend: String,
}

impl Halting {
    fn refused(&self) -> Option<ClusterError> {
        lock(&self.stood_down)
            .as_ref()
            .map(|why| ClusterError::Unavailable(why.clone()))
    }

    /// The API's fence refused this Hub for an epoch below the floor
    /// (6.4-J, C96 (3)): it stands down, as on `agent.epoch_lower`, and
    /// the refusal becomes the one every later call gets.
    fn behind(&self, why: &str) -> ClusterError {
        let text = crate::kubernetes::fence::behind_text(&self.backend, why);
        let mut stood = lock(&self.stood_down);
        if stood.is_none() {
            tracing::error!(backend = %self.backend, "{text}");
            *stood = Some(text.clone());
        }
        ClusterError::Unavailable(text)
    }

    fn watch<T>(
        &self,
        result: std::result::Result<T, ClusterError>,
    ) -> std::result::Result<T, ClusterError> {
        match result {
            Err(ClusterError::Fenced(why)) => Err(self.behind(&why)),
            other => other,
        }
    }
}

impl Cluster for Halting {
    fn planned(&self, plan: &PodPlan) -> std::result::Result<Value, ClusterError> {
        self.inner.planned(plan)
    }
    fn create<'a>(
        &'a self,
        plan: &'a PodPlan,
        sent: &'a Value,
    ) -> crate::backend::BoxFuture<'a, std::result::Result<Pod, ClusterError>> {
        match self.refused() {
            Some(e) => Box::pin(async move { Err(e) }),
            None => Box::pin(async move { self.watch(self.inner.create(plan, sent).await) }),
        }
    }
    fn get<'a>(
        &'a self,
        name: &'a str,
    ) -> crate::backend::BoxFuture<'a, std::result::Result<Option<Pod>, ClusterError>> {
        self.inner.get(name)
    }
    fn list<'a>(
        &'a self,
        installation: &'a str,
        backend: &'a str,
    ) -> crate::backend::BoxFuture<'a, std::result::Result<super::cluster::PodList, ClusterError>>
    {
        self.inner.list(installation, backend)
    }
    fn delete<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> crate::backend::BoxFuture<'a, std::result::Result<(), ClusterError>> {
        match self.refused() {
            Some(e) => Box::pin(async move { Err(e) }),
            None => Box::pin(async move { self.watch(self.inner.delete(name, uid).await) }),
        }
    }
    fn starting(&self, starting: bool) {
        self.inner.starting(starting);
    }
    fn epoch_known(&self, epoch: i64) {
        self.inner.epoch_known(epoch);
    }
    fn fence_on(&self) -> bool {
        self.inner.fence_on()
    }
    fn floor(
        &self,
    ) -> crate::backend::BoxFuture<'_, std::result::Result<Option<i64>, ClusterError>> {
        self.inner.floor()
    }
    fn raise_floor(
        &self,
        epoch: i64,
    ) -> crate::backend::BoxFuture<'_, std::result::Result<Option<i64>, ClusterError>> {
        match self.refused() {
            Some(e) => Box::pin(async move { Err(e) }),
            None => Box::pin(async move { self.watch(self.inner.raise_floor(epoch).await) }),
        }
    }
    fn claim<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> crate::backend::BoxFuture<'a, std::result::Result<(), ClusterError>> {
        match self.refused() {
            Some(e) => Box::pin(async move { Err(e) }),
            None => Box::pin(async move { self.watch(self.inner.claim(name, uid).await) }),
        }
    }
    fn differences(&self, sent: &Value, pod: &Pod) -> Vec<String> {
        self.inner.differences(sent, pod)
    }
}

/// A point of §6 at which a test makes the Hub stop, as a crash does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashPoint {
    /// The row is written (step 1).
    AfterInsert,
    /// `asked_at` is set; no pod yet (step 2).
    AfterAsked,
    /// The pod exists; nothing of it is recorded.
    AfterCreate,
    /// The pod's UID and address are recorded.
    AfterPodRecorded,
    /// The agent accepted a connection and its fingerprint is recorded.
    AfterConnect,
    /// The environment was handed over.
    AfterEnv,
    /// The row says `stopping` (step 5).
    AfterStopping,
    /// The agent answered the stop.
    AfterAgentStop,
    /// The exit is stored.
    AfterExitStored,
    /// The pod is deleted; the row is not closed.
    AfterDelete,
}

/// What a caller sees of one instance's connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkStatus {
    pub connected: bool,
    /// Connections made since the instance was taken.
    pub attempts: u32,
    /// Refusals in a row, as the back-off counts them.
    pub refusals: u32,
    /// How the last attempt failed, in words an operator reads.
    pub last_error: Option<String>,
    /// The wait before the next attempt, while there is one.
    pub retry_in: Option<Duration>,
    /// Another Hub holds a higher epoch; this one has stood down (C32).
    pub superseded: bool,
    /// The authority that issued the current connection's certificate.
    pub authority: Option<String>,
    /// Connections open now: the current one and those being retired.
    pub open_connections: usize,
    /// How many connections have been accepted since the instance was
    /// taken: a renewal makes one.
    pub generation: u32,
    /// The last signal the launcher could not send, as the agent passed it
    /// on (C49): the workload may outlive a stop.
    pub signal_refused: Option<String>,
    /// The authorities the agent itself last said it holds (fingerprints,
    /// sorted): in its `report`, or in its answer to a change of them.
    /// `None` for an agent that does not say.
    pub attested: Option<Vec<String>>,
    /// C58: the node names the application's image by a tag, and the pod
    /// still runs the image it was sent with by digest: it is kept, and
    /// this says so. Set at the start or the last comparison of the pod.
    pub image_warning: Option<String>,
}

#[derive(Default)]
struct ConnState {
    attempts: u32,
    generation: u32,
    refusals: u32,
    last_error: Option<String>,
    retry_at: Option<Instant>,
    superseded: bool,
    retiring: Vec<Arc<AgentLink>>,
    signal_refused: Option<String>,
    /// When the connection in use was accepted; `None` once its end was
    /// seen.
    accepted_at: Option<Instant>,
    /// Connections in a row that the agent accepted and that ended again
    /// before they had lasted the first wait of C52.
    short_lived: u32,
    /// Since when the pod's status has named no image for its
    /// application at a reconnection (C58); `None` once it named one.
    image_unnamed_since: Option<Instant>,
    /// What [`LinkStatus::image_warning`] shows.
    image_warning: Option<String>,
}

struct Conn {
    token: CancellationToken,
    link: watch::Sender<Option<Arc<AgentLink>>>,
    state: Mutex<ConnState>,
}

static LAST_EPOCH: AtomicI64 = AtomicI64::new(0);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn unavailable(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeUnavailable, message.into())
}

fn lost(id: &InstanceId) -> Error {
    Error::new(
        ErrorCode::InstanceLost,
        format!("instance {id} is not held"),
    )
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The error a failed start or a lost instance is given: the reason's
/// own code (§6), and the reason first in the message. A stop that was
/// asked for is the instance's own end.
fn reason_error(why: &str, detail: &str) -> Error {
    Error::new(reason_code(why), format!("{why}: {detail}"))
}

/// The error code of a reason of §6. A reason is stored as its text; a
/// text that is none of the reasons is the runtime's.
pub fn reason_code(why: &str) -> ErrorCode {
    match why {
        reason::NO_CAPACITY => ErrorCode::BackendNoCapacity,
        reason::IMAGE_MISSING => ErrorCode::BackendImageMissing,
        reason::FORBIDDEN => ErrorCode::BackendForbidden,
        reason::POD_MUTATED => ErrorCode::BackendPodMutated,
        reason::IMAGE_WRONG_PLATFORM => ErrorCode::BackendImageWrongPlatform,
        reason::IMAGE_CHANGED => ErrorCode::BackendImageChanged,
        reason::VOLUME_MISMATCH => ErrorCode::BackendVolumeMismatch,
        reason::LISTENER_EXPOSED => ErrorCode::BackendListenerExposed,
        reason::POD_EVICTED => ErrorCode::BackendPodEvicted,
        reason::POD_GONE => ErrorCode::BackendPodGone,
        reason::START_INTERRUPTED => ErrorCode::BackendStartInterrupted,
        reason::AUTHORITY_ROTATED => ErrorCode::BackendAuthorityRotated,
        reason::EPOCH_AHEAD => ErrorCode::BackendEpochAhead,
        reason::AGENT_UNBOUND => ErrorCode::BackendAgentUnbound,
        _ => ErrorCode::BackendRuntimeUnavailable,
    }
}

/// The reason of §6 an error's code is of, if it is one: the inverse of
/// [`reason_code`].
pub fn reason_of(code: ErrorCode) -> Option<&'static str> {
    Some(match code {
        ErrorCode::BackendNoCapacity => reason::NO_CAPACITY,
        ErrorCode::BackendImageMissing => reason::IMAGE_MISSING,
        ErrorCode::BackendForbidden => reason::FORBIDDEN,
        ErrorCode::BackendPodMutated => reason::POD_MUTATED,
        ErrorCode::BackendImageWrongPlatform => reason::IMAGE_WRONG_PLATFORM,
        ErrorCode::BackendImageChanged => reason::IMAGE_CHANGED,
        ErrorCode::BackendVolumeMismatch => reason::VOLUME_MISMATCH,
        ErrorCode::BackendRuntimeUnavailable => reason::RUNTIME_UNAVAILABLE,
        ErrorCode::BackendListenerExposed => reason::LISTENER_EXPOSED,
        ErrorCode::BackendPodEvicted => reason::POD_EVICTED,
        ErrorCode::BackendPodGone => reason::POD_GONE,
        ErrorCode::BackendStartInterrupted => reason::START_INTERRUPTED,
        ErrorCode::BackendAuthorityRotated => reason::AUTHORITY_ROTATED,
        ErrorCode::BackendEpochAhead => reason::EPOCH_AHEAD,
        ErrorCode::BackendAgentUnbound => reason::AGENT_UNBOUND,
        _ => return None,
    })
}

struct Shared {
    cfg: RemoteConfig,
    cluster: Arc<dyn Cluster>,
    records: Arc<dyn RemoteRecords>,
    holders: Arc<dyn Holders>,
    creds: HubCredentials,
    epoch: OnceCell<i64>,
    /// Rows this process took again with an epoch above its own, because
    /// their agent had seen a higher one (C32): the epoch it gave each.
    raised: Mutex<HashMap<String, i64>>,
    /// Rows this process wrote with its own epoch: those it inserted and
    /// those it took. A row of this member at this process's epoch that is
    /// not among them was given by a cleaning from a member whose epoch
    /// happened to be the same (piece 6.3-A): it is taken, not held as it
    /// is, since its agent may know that epoch from the former holder.
    written: Mutex<HashSet<String>>,
    /// Told the id of each row this process takes from another holder or
    /// an earlier epoch, once it holds it (see [`Streams::on_taken`]).
    on_taken: Mutex<Vec<TakenHook>>,
    /// What each agent last said it trusts.
    attested: Mutex<HashMap<String, Vec<String>>>,
    /// One change of an agent's authorities at a time.
    trust_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    conns: Mutex<HashMap<String, Arc<Conn>>>,
    root: CancellationToken,
    nudge: Notify,
    orphans: Mutex<HashMap<String, (String, Instant)>>,
    gate: Arc<Mutex<SweepGate>>,
    /// The pods of the last complete list, for what shows a pod.
    seen: Arc<Mutex<Arc<PodsSeen>>>,
    /// Why this machine stood down, once it has (C96 (2)): creates and
    /// deletes on the backend stop ([`Halting`]).
    stood_down: Arc<Mutex<Option<String>>>,
    /// Instances whose start is in this process's hands: only for these
    /// may the environment still be on its way.
    starting: Mutex<std::collections::HashSet<String>>,
    /// The plan of each instance this process knows the plan of: the pod
    /// and the agent's report are compared with it at every connection
    /// (C28).
    #[cfg_attr(not(feature = "host-pod"), allow(dead_code))]
    crash: Mutex<Option<CrashPoint>>,
    /// Whether a test's crash point was reached: a crashed Hub cleans
    /// nothing up after it.
    #[cfg_attr(not(feature = "host-pod"), allow(dead_code))]
    crashed: std::sync::atomic::AtomicBool,
    log_file: Box<dyn Fn(&InstanceId) -> PathBuf + Send + Sync>,
}

/// The types of streams the agent of a pod of `kind` may open by itself
/// (§4 "Messages"): a build's connections to the package proxy, an
/// instance's connections to its Hub socket (C22, piece 6.2-B), and
/// nothing for any other pod: a run's, a maintenance pod's, and a check
/// pod's, whose connection is made with no type at all.
///
/// What the first cluster showed: no type was named for any pod, so the
/// Hub refused every `proxy` stream of a build's agent, and the first
/// build in a real pod downloaded nothing ("tunnel error: unexpected end
/// of file").
pub fn stream_types_of(kind: RemoteKind) -> Vec<String> {
    match kind {
        RemoteKind::Build => vec!["proxy".to_owned()],
        // Every instance has a Hub socket, a run's included (stage 2b §5).
        RemoteKind::Instance | RemoteKind::Run => {
            vec![super::hub_socket::HUB_SOCKET_STREAM.to_owned()]
        }
        RemoteKind::Maintenance => Vec::new(),
    }
}

/// The `env` message for an agent that sent `report`. When the unit has a
/// Hub socket (`wants_hub_socket`) and the agent offers one, the message
/// asks for it; an agent of an earlier release, which does not, is not
/// asked, and the unit is not told of a socket: the second value is then
/// the agent's version, for the warning.
pub fn env_message(
    mut entries: Vec<Value>,
    wants_hub_socket: bool,
    report: &Msg,
) -> (Value, Option<String>) {
    if !wants_hub_socket {
        return (json!({"type": "env", "entries": entries}), None);
    }
    if offers_hub_socket(report) {
        return (
            json!({"type": "env", "entries": entries, "hub_socket": true}),
            None,
        );
    }
    entries.retain(|e| e["name"] != HUB_SOCKET_ENV);
    let version = report
        .get("agent_version")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    (
        json!({"type": "env", "entries": entries}),
        Some(brief(version, 64)),
    )
}

/// Whether the agent of a report offers the application a Hub socket when
/// the environment asks for one (`hub_socket` in its report).
pub fn offers_hub_socket(report: &Msg) -> bool {
    report.get("hub_socket").and_then(Value::as_bool) == Some(true)
}

/// Whether the agent of `row`'s pod may be one built before 6.4-C, whose
/// certificate carries its one-time value and no binding (C86): only for a
/// Hub inside the cluster (`outside` false), and only for a pod whose
/// record says it was made before the binding ([`Sent::binds`] absent).
/// A row whose record cannot be read is held to the binding: it is not
/// accepted either way (C68 (1)).
pub fn accepts_unbound(outside: bool, row: &RemoteInstance) -> bool {
    /// The one field read; the rest of the record is skipped.
    #[derive(serde::Deserialize)]
    struct Binds {
        #[serde(default)]
        binds: bool,
    }
    if outside {
        return false;
    }
    match row.sent_pod.as_deref().map(serde_json::from_str::<Binds>) {
        Some(Ok(record)) => !record.binds,
        Some(Err(_)) | None => false,
    }
}

/// What a connection to the agent of `row`'s pod is made with, shown
/// `identity`: the pod's address, the fingerprint it is pinned to or the
/// one-time value of its first connection, the holder's epoch, and the
/// types of streams its agent may open ([`stream_types_of`]). An agent
/// without a binding is not accepted; [`accepts_unbound`] says where it is.
pub fn link_params(
    row: &RemoteInstance,
    identity: Arc<super::authority::HubIdentity>,
) -> std::result::Result<LinkParams, LinkError> {
    let addr = row
        .address
        .as_deref()
        .and_then(parse_addr)
        .ok_or_else(|| LinkError::Unreachable("the pod has no address yet".into()))?;
    let mut p = LinkParams::new(addr, identity, row.id.as_str(), row.owner_epoch as u64);
    match &row.cert_fingerprint {
        Some(fp) => p.pin = Some(fp.clone()),
        None => p.nonce = Some(row.nonce.clone()),
    }
    p.stream_types = stream_types_of(row.kind);
    Ok(p)
}

/// The streams the agents of a machine's pods open by themselves
/// ([`Remote::streams`]).
#[derive(Clone)]
pub struct Streams {
    sh: Arc<Shared>,
}

impl Streams {
    /// See [`Remote::incoming`].
    pub async fn incoming(&self, id: &InstanceId) -> Result<Option<super::link::IncomingStreams>> {
        let row = self.sh.held(id).await?;
        let link = self.sh.link_for(&row).await?;
        Ok(link.take_incoming())
    }

    /// `hook` is told the id of each row this process takes from another
    /// holder or from an earlier epoch of its member, once it holds it:
    /// whatever takes it (a run's watcher, an adoption's listing). What
    /// serves a unit's Hub socket begins then, so that it is served by
    /// the process that holds the unit, and only once it does.
    pub fn on_taken(&self, hook: TakenHook) {
        lock(&self.sh.on_taken).push(hook);
    }
}

/// What is told the id of a row this process took: see
/// [`Streams::on_taken`].
pub type TakenHook = Box<dyn Fn(&InstanceId) + Send + Sync>;

/// The remote kind's machine.
pub struct Remote {
    sh: Arc<Shared>,
    _stop: DropGuard,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("backend", &self.sh.cfg.backend)
            .field("member", &self.sh.cfg.member_id)
            .finish_non_exhaustive()
    }
}

impl Remote {
    pub fn new(
        cfg: RemoteConfig,
        cluster: Arc<dyn Cluster>,
        records: Arc<dyn RemoteRecords>,
        holders: Arc<dyn Holders>,
        creds: HubCredentials,
        log_file: impl Fn(&InstanceId) -> PathBuf + Send + Sync + 'static,
    ) -> Remote {
        let root = CancellationToken::new();
        let stood_down = Arc::new(Mutex::new(None));
        let cluster: Arc<dyn Cluster> = Arc::new(Halting {
            inner: cluster,
            stood_down: Arc::clone(&stood_down),
            backend: cfg.backend.clone(),
        });
        Remote {
            sh: Arc::new(Shared {
                cfg,
                cluster,
                records,
                holders,
                creds,
                epoch: OnceCell::new(),
                raised: Mutex::new(HashMap::new()),
                written: Mutex::new(HashSet::new()),
                on_taken: Mutex::new(Vec::new()),
                attested: Mutex::new(HashMap::new()),
                trust_locks: Mutex::new(HashMap::new()),
                conns: Mutex::new(HashMap::new()),
                root: root.clone(),
                nudge: Notify::new(),
                orphans: Mutex::new(HashMap::new()),
                gate: Arc::new(Mutex::new(SweepGate::Waiting)),
                seen: Arc::default(),
                stood_down,
                starting: Mutex::new(std::collections::HashSet::new()),
                crash: Mutex::new(None),
                crashed: std::sync::atomic::AtomicBool::new(false),
                log_file: Box::new(log_file),
            }),
            _stop: root.drop_guard(),
        }
    }

    pub fn config(&self) -> &RemoteConfig {
        &self.sh.cfg
    }

    pub fn authorities(&self) -> &Authorities {
        self.sh.creds.authorities()
    }

    pub fn records(&self) -> &Arc<dyn RemoteRecords> {
        &self.sh.records
    }

    /// With `agent_route = "relay"` (C87): the fingerprints of the
    /// authorities the relay says it holds, asked by a `list` frame. `None` for the direct route. The list
    /// is the relay's own word, which the Hub does not authenticate.
    pub async fn relay_authorities(&self) -> Option<std::result::Result<Vec<String>, String>> {
        let route = self.sh.cfg.route.clone()?;
        Some(super::relay::authorities_of(&self.sh.creds, &route).await)
    }

    /// Who judges the holders, this process's own member among them.
    pub fn holders(&self) -> &Arc<dyn Holders> {
        &self.sh.holders
    }

    pub fn cluster(&self) -> &Arc<dyn Cluster> {
        &self.sh.cluster
    }

    /// The gate of the sweep of pods without a row, as it is now (C35).
    pub fn sweep_gate(&self) -> SweepGate {
        lock(&self.sh.gate).clone()
    }

    /// Stands down at once, as `agent.epoch_lower` makes a Hub that may
    /// have a copy do (C96 (2)): for the tests of what stands down with
    /// it, without an agent that saw a higher epoch.
    #[cfg(feature = "host-pod")]
    pub fn stand_down_now(&self, why: &str) {
        *lock(&self.sh.stood_down) = Some(why.to_owned());
    }

    /// Why this machine stood down on `agent.epoch_lower`, once it has
    /// (C96 (2)): what `admin status` says.
    pub fn stood_down(&self) -> Option<String> {
        lock(&self.sh.stood_down).clone()
    }

    /// Makes the Hub stop at `point` of the next operation that reaches
    /// it, as a crash would: the call returns an error and nothing after
    /// the point is done.
    #[cfg(feature = "host-pod")]
    pub fn crash_at(&self, point: Option<CrashPoint>) {
        *lock(&self.sh.crash) = point;
    }

    /// Whether this process reached a test's crash point: what calls the
    /// machine cleans up nothing after it, as a Hub that died would not.
    #[cfg(feature = "host-pod")]
    pub fn has_crashed(&self) -> bool {
        self.sh.crashed.load(Ordering::SeqCst)
    }

    /// This process's epoch (C32): above every epoch stored and above the
    /// wall clock, so that a database restored from an older copy still
    /// gives an epoch above the agents'.
    pub async fn epoch(&self) -> Result<i64> {
        self.sh.epoch().await
    }

    /// Asks every connection that has nothing to do to look at the
    /// authorities again, now. A connection that waits after a refusal
    /// keeps its wait (C52).
    pub fn nudge(&self) {
        self.sh.nudge.notify_waiters();
    }

    /// The authorities an agent this Hub holds last said it trusts, itself
    /// (fingerprints, sorted). `None` when it has not said: it was not
    /// reached, or it is of a release that does not say.
    pub fn attested(&self, id: &InstanceId) -> Option<Vec<String>> {
        lock(&self.sh.attested).get(id.as_str()).cloned()
    }

    /// What an agent this Hub holds says it trusts now, over a connection
    /// made for the question (fingerprints, sorted): not the answer to a
    /// change, which says what was held when the change was made (C51).
    /// `None` for an agent that does not say; an error when it cannot be
    /// asked.
    pub async fn attest(&self, id: &InstanceId) -> Result<Option<Vec<String>>> {
        self.sh.attest(id).await
    }

    /// What is known of an instance's connection.
    pub fn link_status(&self, id: &InstanceId) -> Option<LinkStatus> {
        let conn = lock(&self.sh.conns).get(id.as_str()).cloned()?;
        let cur = conn.link.borrow().clone();
        let st = lock(&conn.state);
        let alive = cur.as_ref().filter(|l| !l.is_closed());
        Some(LinkStatus {
            connected: alive.is_some(),
            attempts: st.attempts,
            refusals: st.refusals,
            last_error: st.last_error.clone(),
            retry_in: st
                .retry_at
                .map(|t| t.saturating_duration_since(Instant::now())),
            superseded: st.superseded,
            authority: alive.map(|l| l.authority().to_owned()),
            open_connections: usize::from(alive.is_some())
                + st.retiring.iter().filter(|l| !l.is_closed()).count(),
            generation: st.generation,
            signal_refused: st.signal_refused.clone(),
            attested: lock(&self.sh.attested).get(id.as_str()).cloned(),
            image_warning: st.image_warning.clone(),
        })
    }

    /// Exchanges open on connections of `authority` (a fingerprint),
    /// across the instances this Hub holds (C51).
    pub fn open_exchanges_on(&self, authority: &str) -> usize {
        let conns: Vec<_> = lock(&self.sh.conns).values().cloned().collect();
        let mut n = 0;
        for c in conns {
            let cur = c.link.borrow().clone();
            n += cur
                .iter()
                .filter(|l| l.authority() == authority)
                .map(|l| l.open_streams())
                .sum::<usize>();
            n += lock(&c.state)
                .retiring
                .iter()
                .filter(|l| l.authority() == authority)
                .map(|l| l.open_streams())
                .sum::<usize>();
        }
        n
    }

    /// Opens the connection of an instance this Hub holds at once, whether
    /// or not one is open (C32: the higher epoch drops the earlier
    /// holder's).
    pub async fn hold(&self, id: &InstanceId) -> Result<RemoteInstance> {
        self.sh.held(id).await
    }

    /// Writes rows and sends what the authorities need to every agent that
    /// answers: the keys' reconciliation (C27). Returns the instances that
    /// did not answer.
    pub async fn sync_authorities(&self) -> Result<Vec<InstanceId>> {
        self.sh.sync_all().await
    }

    /// A rotation's replacement (C51): deletes the pod of an instance this
    /// Hub holds and closes its row, as a redeployment does. The reason is
    /// recorded first, so that a pod the cluster does not delete now is
    /// deleted when it answers.
    pub async fn replace(&self, id: &InstanceId, why_code: &'static str) -> Result<()> {
        let row = match self.sh.held(id).await {
            Ok(r) => r,
            Err(e) if e.code == ErrorCode::InstanceLost => {
                return match self.sh.records.get(id).await? {
                    Some(r) if r.state != RemoteState::Closed => Err(e),
                    _ => Ok(()),
                };
            }
            Err(e) => return Err(e),
        };
        let reason = why(why_code, "replaced by a rotation of the agents' authority");
        self.sh.record_failing(&row, &reason).await;
        self.sh.end_pod(&row, &reason, None).await
    }
}

fn parse_addr(text: &str) -> Option<SocketAddr> {
    text.parse().ok()
}

impl Shared {
    #[cfg(feature = "host-pod")]
    fn crash_check(&self, point: CrashPoint) -> Result<()> {
        let mut c = lock(&self.crash);
        if *c == Some(point) {
            *c = None;
            self.crashed.store(true, Ordering::SeqCst);
            return Err(unavailable(format!("the Hub stopped at {point:?}")));
        }
        Ok(())
    }

    #[cfg(not(feature = "host-pod"))]
    fn crash_check(&self, _point: CrashPoint) -> Result<()> {
        Ok(())
    }

    // The epoch of the process: the one its rows are written with. A take
    // of a row whose epoch is not below it goes above the row's instead,
    // for that row alone (`raised`; piece 6.3-A, C67 (6)), so a member
    // that started before the row's holder still takes it.
    async fn epoch(&self) -> Result<i64> {
        self.epoch
            .get_or_try_init(|| async {
                let highest = self.records.highest_epoch().await?;
                let mut want = highest.saturating_add(1).max(now_ms());
                // The fence at the API (6.4-J, C96 (3)). A member that
                // joins others takes an epoch of at least the floor: the
                // floor is the epoch of the Hub that began this copy's
                // generation, and clocks of hosts differ. A Hub that
                // started alone keeps its own, and is below the floor
                // only when another Hub started since (or its clock is
                // behind that Hub's): it stands down, below.
                let floor = if self.cluster.fence_on() {
                    self.cluster
                        .floor()
                        .await
                        .map_err(|e| unavailable(e.to_string()))?
                } else {
                    None
                };
                if let Some(floor) = floor
                    && !self.cfg.alone
                {
                    want = want.max(floor);
                }
                let epoch = loop {
                    let last = LAST_EPOCH.load(Ordering::SeqCst);
                    want = want.max(last + 1);
                    if LAST_EPOCH
                        .compare_exchange(last, want, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        break want;
                    }
                };
                self.cluster.epoch_known(epoch);
                if let Some(floor) = floor {
                    if epoch < floor {
                        let why = format!(
                            "the epoch of this Hub, {epoch}, is below the floor {floor}: another \
                             Hub has started with a copy of the state since, or this host's clock \
                             is behind its host's"
                        );
                        let text = crate::kubernetes::fence::behind_text(&self.cfg.backend, &why);
                        tracing::error!(backend = %self.cfg.backend, "{text}");
                        lock(&self.stood_down).get_or_insert(text);
                    } else if self.cfg.alone {
                        self.cluster
                            .raise_floor(epoch)
                            .await
                            .map_err(|e| unavailable(e.to_string()))?;
                    }
                }
                Ok::<i64, Error>(epoch)
            })
            .await
            .copied()
    }

    fn labels(&self, id: &InstanceId) -> std::collections::BTreeMap<String, String> {
        [
            (LABEL_INSTALLATION, self.cfg.installation.clone()),
            (LABEL_BACKEND, self.cfg.backend.clone()),
            (LABEL_INSTANCE, id.to_string()),
            (LABEL_OWNER, self.cfg.owner_name.clone()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
    }

    /// The row of an instance this Hub holds. A row of its own member
    /// with an earlier epoch, or of an earlier member of its node that is
    /// gone, is taken (C32, S5 C83, C100); a row of any other member is
    /// not mine, gone or not: a gone member's pods are given to another by
    /// the cleaning, which names the new holder in the row, and kept or
    /// stopped by its placement (piece 6.3-A, C34).
    async fn held(self: &Arc<Self>, id: &InstanceId) -> Result<RemoteInstance> {
        let Some(row) = self.records.get(id).await? else {
            return Err(lost(id));
        };
        if row.backend != self.cfg.backend || row.state == RemoteState::Closed {
            return Err(lost(id));
        }
        let epoch = self.epoch().await?;
        if self.is_mine(&row, epoch) {
            self.ensure_conn(&row);
            return Ok(row);
        }
        if self.may_take(&row).await {
            // Above the row's epoch, whatever this process's is: a process
            // that started before the row's holder has a lower one, and an
            // agent never accepts a lower epoch than it has seen (C32,
            // C67 (6)). Said before it is written, so that no other task
            // of this process sees the row as another holder's in between.
            let take_at = epoch.max(row.owner_epoch.saturating_add(1));
            // Whether this task said it: of two tasks that race to take
            // the row at this process's epoch, the one whose take fails
            // leaves the other's word.
            let said = if take_at != epoch {
                lock(&self.raised).insert(id.to_string(), take_at);
                false
            } else {
                lock(&self.written).insert(id.to_string())
            };
            let taken = self
                .records
                .take(
                    id,
                    (&row.member_id, row.owner_epoch),
                    &self.cfg.member_id,
                    &self.cfg.owner_name,
                    take_at,
                )
                .await;
            if !matches!(taken, Ok(Some(_))) {
                if take_at != epoch {
                    let mut raised = lock(&self.raised);
                    if raised.get(id.as_str()) == Some(&take_at) {
                        raised.remove(id.as_str());
                    }
                } else if said {
                    lock(&self.written).remove(id.as_str());
                }
            }
            return match taken? {
                Some(taken) => {
                    self.ensure_conn(&taken);
                    for hook in lock(&self.on_taken).iter() {
                        hook(id);
                    }
                    self.adopt(&taken);
                    Ok(taken)
                }
                // Not taken: another task of this process may have taken
                // it since it was read. The row as it is now says.
                None => match self.records.get(id).await? {
                    Some(row)
                        if row.backend == self.cfg.backend
                            && row.state != RemoteState::Closed
                            && self.is_mine(&row, epoch) =>
                    {
                        self.ensure_conn(&row);
                        Ok(row)
                    }
                    _ => Err(lost(id)),
                },
            };
        }
        Err(lost(id))
    }

    /// A pod taken with its row is claimed for this Hub's epoch (6.4-J,
    /// C96 (3)): the API then holds this Hub's epoch on it and a new
    /// `resourceVersion`, so that a Hub that read the pod before cannot
    /// delete it, and one behind the floor is refused. Best effort and
    /// off the take's path: a delete claims again.
    fn adopt(self: &Arc<Self>, row: &RemoteInstance) {
        if !self.cluster.fence_on() {
            return;
        }
        let (sh, name, uid) = (
            Arc::clone(self),
            super::cluster::pod_name(row.id.as_str()),
            row.pod_uid.clone(),
        );
        tokio::spawn(async move {
            if let Err(e) = sh.cluster.claim(&name, uid.as_deref()).await {
                tracing::warn!(pod = %name, error = %e, "the pod taken with its row was not claimed");
            }
        });
    }

    /// Whether a row that is not this process's now may be taken by it:
    /// its own member's (of an earlier epoch), or that of an earlier
    /// member of this node (its lasting name) that is gone. Never another
    /// node's: its rows come to this member only through the store.
    async fn may_take(&self, row: &RemoteInstance) -> bool {
        row.member_id == self.cfg.member_id
            || (row.owner_name == self.cfg.owner_name && self.holders.is_gone(&row.member_id).await)
    }

    /// Whether this process holds the row: its member, with its epoch or
    /// with the one it raised the row to itself.
    fn is_mine(&self, row: &RemoteInstance, epoch: i64) -> bool {
        row.member_id == self.cfg.member_id
            && ((row.owner_epoch == epoch && lock(&self.written).contains(row.id.as_str()))
                || lock(&self.raised).get(row.id.as_str()) == Some(&row.owner_epoch))
    }

    /// Whether a unit's row with a Hub socket is this process's: held now,
    /// or a run's that the first use takes (as `held` does): a run goes
    /// on across a restart of the Hub, and its row is taken back only
    /// when it is next looked at.
    async fn is_or_becomes_mine(&self, row: &RemoteInstance, epoch: i64) -> bool {
        match row.kind {
            RemoteKind::Instance => self.is_mine(row, epoch),
            RemoteKind::Run => self.is_mine(row, epoch) || self.may_take(row).await,
            _ => false,
        }
    }

    /// One change to a row this process read as its own.
    async fn change(&self, row: &RemoteInstance, change: RemoteChange) -> Result<bool> {
        self.records
            .change(&row.id, &row.member_id, row.owner_epoch, &change)
            .await
    }

    fn note(&self, conn: &Conn, error: &dyn std::fmt::Display) {
        lock(&conn.state).last_error = Some(brief(&error.to_string(), BRIEF));
    }

    fn conn(&self, id: &InstanceId) -> Option<Arc<Conn>> {
        lock(&self.conns).get(id.as_str()).cloned()
    }

    /// Starts the task that keeps a connection to the instance, once.
    fn ensure_conn(self: &Arc<Self>, row: &RemoteInstance) {
        self.spawn_conn(row, None);
    }

    fn spawn_conn(self: &Arc<Self>, row: &RemoteInstance, first: Option<Arc<AgentLink>>) {
        let mut conns = lock(&self.conns);
        if let Some(c) = conns.get(row.id.as_str())
            && !c.token.is_cancelled()
        {
            return;
        }
        let conn = Arc::new(Conn {
            token: self.root.child_token(),
            state: Mutex::new(ConnState {
                accepted_at: first.as_ref().map(|_| Instant::now()),
                ..ConnState::default()
            }),
            link: watch::channel(first).0,
        });
        conns.insert(row.id.to_string(), conn.clone());
        drop(conns);
        let sh = self.clone();
        let id = row.id.clone();
        tokio::spawn(async move { sh.manage(id, conn).await });
    }

    fn drop_conn(&self, id: &InstanceId) {
        if let Some(c) = lock(&self.conns).remove(id.as_str()) {
            c.token.cancel();
        }
        lock(&self.raised).remove(id.as_str());
        lock(&self.written).remove(id.as_str());
        lock(&self.attested).remove(id.as_str());
        lock(&self.trust_locks).remove(id.as_str());
    }

    /// The connection of an instance, waiting for the manager to make one.
    async fn link_for(self: &Arc<Self>, row: &RemoteInstance) -> Result<Arc<AgentLink>> {
        self.ensure_conn(row);
        let Some(conn) = self.conn(&row.id) else {
            return Err(unavailable("no connection to the agent"));
        };
        let mut rx = conn.link.subscribe();
        let deadline = tokio::time::Instant::now() + self.cfg.connect_wait;
        loop {
            if let Some(l) = rx.borrow().clone().filter(|l| !l.is_closed()) {
                return Ok(l);
            }
            {
                let st = lock(&conn.state);
                if st.superseded {
                    return Err(Error::new(
                        ErrorCode::InstanceLost,
                        "another Hub holds this instance with a higher epoch",
                    ));
                }
            }
            if conn.token.is_cancelled() {
                return Err(unavailable("the connection to the agent was given up"));
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                _ => {
                    let why = lock(&conn.state)
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "no answer".to_owned());
                    return Err(unavailable(format!("the agent is unreachable: {why}")));
                }
            }
        }
    }

    // ----- the connection's task -----------------------------------------

    async fn manage(self: Arc<Self>, id: InstanceId, conn: Arc<Conn>) {
        loop {
            if conn.token.is_cancelled() {
                break;
            }
            let row = match self.records.get(&id).await {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(_) => {
                    self.sleep(&conn, self.cfg.poll * 10).await;
                    continue;
                }
            };
            let epoch = match self.epoch().await {
                Ok(e) => e,
                Err(_) => {
                    self.sleep(&conn, self.cfg.poll * 10).await;
                    continue;
                }
            };
            if row.state == RemoteState::Closed {
                break;
            }
            if !self.is_mine(&row, epoch) {
                // Taken by another holder: stand down.
                lock(&conn.state).superseded = true;
                break;
            }
            if row.state == RemoteState::Stopping && row.reason.is_some() {
                // Being ended for a reason: nothing more is asked of its
                // agent. Finding pods again deletes the pod when the
                // cluster answers.
                break;
            }
            let cur = conn.link.borrow().clone().filter(|l| !l.is_closed());
            if cur.is_none()
                && let Some(wait) = self.wait_after_close(&conn)
            {
                // An agent that accepts a connection and ends it again is
                // not connected to as fast as it does so (C52).
                self.sleep(&conn, wait).await;
                continue;
            }
            let signing = self
                .creds
                .authorities()
                .get()
                .signing()
                .fingerprint()
                .to_owned();
            let failed = match cur {
                Some(link) => {
                    let due = link.renew_at() <= SystemTime::now() || link.authority() != signing;
                    if due {
                        self.renew(&row, &conn, &link).await.err()
                    } else {
                        {
                            // Nothing is wanted that was refused: the wait starts over.
                            let mut st = lock(&conn.state);
                            st.refusals = 0;
                            st.last_error = None;
                            st.retry_at = None;
                        }
                        match self.sync_trust(&link, &row.id).await {
                            Ok(()) => {}
                            Err(TrustError::Mutated(reason)) => {
                                link.close();
                                self.fail(&row, &reason).await;
                                break;
                            }
                            // Asked again at the next look; the row says
                            // meanwhile what the agent confirmed.
                            Err(TrustError::Link(e)) => tracing::debug!(
                                instance = %row.id,
                                error = %e,
                                "the agent's authorities are not the Hub's yet"
                            ),
                        }
                        let until = link
                            .renew_at()
                            .duration_since(SystemTime::now())
                            .unwrap_or(Duration::ZERO)
                            .min(self.cfg.reconcile_every);
                        // The one wait a nudge cuts short: nothing was
                        // refused, so nothing is retried early (C52).
                        tokio::select! {
                            _ = conn.token.cancelled() => break,
                            _ = link.closed() => {
                                conn.link.send_replace(None);
                            }
                            _ = tokio::time::sleep(until) => {}
                            _ = self.nudge.notified() => {}
                        }
                        None
                    }
                }
                None => match self.attempt(&row, &conn).await {
                    Ok(link) => {
                        conn.link.send_replace(Some(link));
                        None
                    }
                    Err(stop) => Some(stop),
                },
            };
            match failed {
                None | Some(Stop::Soon) => {}
                Some(Stop::Fatal) => break,
                Some(Stop::Retry) => {
                    let wait = self.wait_after_failure(&conn);
                    self.sleep(&conn, wait).await;
                }
                Some(Stop::Look) => self.sleep(&conn, self.cfg.poll * 10).await,
            }
        }
        conn.link.send_replace(None);
        {
            let mut st = lock(&conn.state);
            for l in st.retiring.drain(..) {
                l.close();
            }
        }
        // The task is over: whoever asks for this instance's connection
        // next starts a new one, instead of finding this one for ever.
        conn.token.cancel();
    }

    /// A wait that only the end of the connection's task cuts short: the
    /// wait after a refusal is kept whoever nudges (C52).
    async fn sleep(&self, conn: &Conn, d: Duration) {
        tokio::select! {
            _ = conn.token.cancelled() => {}
            _ = tokio::time::sleep(d) => {}
        }
    }

    /// The end of the connection that was in use, seen once. One that
    /// lasted at least the first wait of C52 was a connection, and is made
    /// again at once. One that ended sooner was accepted and closed: the
    /// first such is made again at once too, and each one after it in a
    /// row waits as a refusal does, 5 s doubled up to 5 minutes, so that
    /// an agent that accepts and closes is not asked without pause.
    fn wait_after_close(&self, conn: &Conn) -> Option<Duration> {
        let mut st = lock(&conn.state);
        let accepted = st.accepted_at.take()?;
        if accepted.elapsed() >= self.cfg.backoff_base {
            st.short_lived = 0;
            return None;
        }
        st.short_lived += 1;
        if st.short_lived < 2 {
            return None;
        }
        let wait = backoff(
            self.cfg.backoff_base,
            self.cfg.backoff_max,
            st.short_lived - 1,
        );
        st.last_error =
            Some("the agent closed the connection soon after it had accepted it".to_owned());
        st.retry_at = Some(Instant::now() + wait);
        Some(wait)
    }

    fn wait_after_failure(&self, conn: &Conn) -> Duration {
        let mut st = lock(&conn.state);
        let wait = backoff(
            self.cfg.backoff_base,
            self.cfg.backoff_max,
            st.refusals.max(1),
        );
        st.retry_at = Some(Instant::now() + wait);
        wait
    }

    fn params(&self, row: &RemoteInstance) -> std::result::Result<LinkParams, LinkError> {
        let identity = self
            .creds
            .issue()
            .map_err(|e| LinkError::Protocol(e.to_string()))?;
        let mut p = link_params(row, identity)?;
        p.accept_unbound = accepts_unbound(self.cfg.outside, row);
        p.fence = self.cfg.fence.clone();
        // C87: through the relay where the entry says so.
        p.via = self.cfg.route.clone();
        Ok(p)
    }

    /// One attempt to connect, with what follows an accepted connection.
    async fn attempt(
        self: &Arc<Self>,
        row: &RemoteInstance,
        conn: &Conn,
    ) -> std::result::Result<Arc<AgentLink>, Stop> {
        {
            let mut st = lock(&conn.state);
            st.attempts += 1;
            st.retry_at = None;
        }
        let params = match self.params(row) {
            Ok(p) => p,
            Err(e) => {
                self.note(conn, &e);
                // Nothing was refused: the address is not known yet, and
                // is looked for again shortly.
                return Err(if row.address.is_none() {
                    Stop::Look
                } else {
                    Stop::Retry
                });
            }
        };
        match AgentLink::connect(params).await {
            Ok(link) => {
                let link = Arc::new(link);
                // What it says it trusts is read once, here: a report that
                // names anything but fingerprints is not used.
                if let Err(e) = authorities_in(link.report()) {
                    link.close();
                    return Err(self.refused(conn, &e));
                }
                // C32: an agent that has seen an epoch above the one it was
                // just shown has been shown it by someone else.
                let seen = link.report().get("highest_epoch").and_then(Value::as_u64);
                if seen.is_some_and(|h| h > link.epoch()) {
                    link.close();
                    let said = "the agent has seen a higher epoch than the one it accepted";
                    return self.epoch_lower(row, conn, seen, said).await;
                }
                // An agent that was never handed the environment, found by
                // a Hub that is not starting it: the Hub that was is gone
                // and the environment with it, so the pod can never run
                // its workload (C65 (5): `report.env_handed`).
                let interrupted = link.report().get("env_handed").and_then(Value::as_bool)
                    == Some(false)
                    && !lock(&self.starting).contains(row.id.as_str());
                // What the pod is comes before what became of its start: a
                // pod that is not the one that was sent is named as that,
                // also when its start was interrupted before it was ever
                // compared.
                let compared = match self.check_trust(row, link.report()) {
                    Some(reason) => Err(reason),
                    None => match self.compare_again(row, &link).await {
                        Compared::Same => {
                            let mut st = lock(&conn.state);
                            st.image_unnamed_since = None;
                            st.image_warning = None;
                            Ok(())
                        }
                        // C58: a tag the node came to hold is no other
                        // image for a pod whose spec still names the
                        // image by digest: kept, with a warning.
                        Compared::SameByTag(warning) => {
                            if lock(&conn.state).image_warning.as_deref() != Some(&warning) {
                                tracing::warn!(instance = %row.id, "{warning}");
                            }
                            let mut st = lock(&conn.state);
                            st.image_unnamed_since = None;
                            st.image_warning = Some(warning);
                            Ok(())
                        }
                        Compared::Differs(reason) => Err(reason),
                        // C58: a running pod whose image the node does
                        // not name is waited for as long as a start waits
                        // for it, and then ended with a start's reason: a
                        // pod of which nobody can say what it runs is not
                        // kept, asked at the back-off for ever.
                        Compared::ImageUnnamed => {
                            let since = *lock(&conn.state)
                                .image_unnamed_since
                                .get_or_insert_with(Instant::now);
                            if since.elapsed() < self.cfg.startup_timeout {
                                link.close();
                                let said = "the node does not say which image the application \
                                            runs, so the connection is not used";
                                return Err(self.refused(conn, &said));
                            }
                            Err(why(
                                reason::RUNTIME_UNAVAILABLE,
                                "the node did not say which image the application runs",
                            ))
                        }
                        // The cluster did not say what the pod is now:
                        // the agent's word alone accepts nothing (C28).
                        // Asked again after the wait.
                        Compared::Unknown(e) => {
                            link.close();
                            let said = format!(
                                "the pod could not be read to compare it, so the \
                                 connection is not used: {e}"
                            );
                            return Err(self.refused(conn, &said));
                        }
                        // The agent answers and the cluster has no pod
                        // of its name: the pod is going, or gone.
                        Compared::Gone => {
                            link.close();
                            self.note(conn, &"the cluster has no pod of the instance's name");
                            return Err(self.pod_gone(row).await);
                        }
                    },
                };
                let accepted = if let Err(reason) = compared {
                    Err(AcceptFailure::Reason(reason))
                } else if interrupted {
                    Err(AcceptFailure::Reason(why(
                        reason::START_INTERRUPTED,
                        "the Hub that began the start did not live to hand over the environment",
                    )))
                } else {
                    self.accept(row, &link).await
                };
                match accepted {
                    Ok(()) => {
                        let mut st = lock(&conn.state);
                        st.generation += 1;
                        st.refusals = 0;
                        st.last_error = None;
                        st.accepted_at = Some(Instant::now());
                        Ok(link)
                    }
                    Err(AcceptFailure::Reason(reason)) => {
                        link.close();
                        self.fail(row, &reason).await;
                        Err(Stop::Fatal)
                    }
                    Err(AcceptFailure::Closed) => {
                        link.close();
                        Err(Stop::Fatal)
                    }
                    Err(AcceptFailure::Record(e)) => {
                        link.close();
                        self.note(conn, &e);
                        Err(Stop::Retry)
                    }
                }
            }
            Err(e) => match &e {
                // C86: an agent built before 6.4-C where none may be: the
                // pod is deleted, and nothing was sent to it.
                LinkError::Unbound(_) => {
                    self.fail(row, &why(reason::AGENT_UNBOUND, e.to_string()))
                        .await;
                    Err(Stop::Fatal)
                }
                LinkError::Identity(_) if row.cert_fingerprint.is_some() => {
                    // The pinned fingerprint is not the one shown: the pod
                    // is not the one the Hub began with (C65 (9)).
                    self.fail(row, &why(reason::POD_MUTATED, e.to_string()))
                        .await;
                    Err(Stop::Fatal)
                }
                LinkError::Agent {
                    code,
                    highest_epoch,
                    ..
                } if agent_fault(code) == AgentFault::Superseded => {
                    self.epoch_lower(row, conn, *highest_epoch, &e.to_string())
                        .await
                }
                LinkError::Refused(_)
                | LinkError::Agent { .. }
                | LinkError::Identity(_)
                | LinkError::Protocol(_) => {
                    // An agent that breaks the protocol is not asked more
                    // often than one that refuses.
                    Err(self.refused(conn, &e))
                }
                _ => {
                    self.note(conn, &e);
                    // The pod may be gone.
                    if matches!(
                        self.cluster
                            .get(&super::cluster::pod_name(row.id.as_str()))
                            .await,
                        Ok(None)
                    ) {
                        return Err(self.pod_gone(row).await);
                    }
                    Err(Stop::Retry)
                }
            },
        }
    }

    /// A `get` by the pod's name answered that there is none (C35). A row
    /// that asked for its pod longer ago than the grace is closed; a
    /// younger one is looked at again after the wait, since a pod that was
    /// just asked for may not be answered for yet.
    async fn pod_gone(&self, row: &RemoteInstance) -> Stop {
        let fresh = self.records.get(&row.id).await.ok().flatten();
        // A row that is being stopped is its stop's to close: the pod is
        // gone because the stop deleted it, and the reason is the stop's.
        if let Some(r) = fresh
            && r.state != RemoteState::Closed
            && r.state != RemoteState::Stopping
            && r.asked_at.is_some()
            && now_ms() - r.asked_at.unwrap_or(0) > self.cfg.no_pod_grace.as_millis() as i64
        {
            self.close_row(&r, &why(reason::POD_GONE, ""), None, None)
                .await;
            return Stop::Fatal;
        }
        Stop::Retry
    }

    /// A refusal, counted and given its wait in one step: whoever sees
    /// the refusal sees when it is retried (C52).
    fn refused(&self, conn: &Conn, e: &dyn std::fmt::Display) -> Stop {
        let mut st = lock(&conn.state);
        st.refusals += 1;
        st.last_error = Some(brief(&e.to_string(), BRIEF));
        st.retry_at = Some(
            Instant::now() + backoff(self.cfg.backoff_base, self.cfg.backoff_max, st.refusals),
        );
        Stop::Retry
    }

    /// `agent.epoch_lower` (C32). When the row has moved to another holder
    /// this one stands down for good. While the row is still this
    /// process's own, no holder the database knows showed the agent that
    /// epoch: a database restored from an older copy, or a clock that was
    /// wrong. The row is then taken again above the epoch the agent names,
    /// when it names one that such a cause explains; otherwise the pod is
    /// deleted and the row closed, since nothing can be asked of the agent
    /// ever again and the pod would run unheld.
    ///
    /// A raise is a refusal like any other (C52): the first is followed at
    /// once by a connection with the new epoch, which an agent that had
    /// truly seen a higher one accepts; an agent that refuses that one too
    /// is asked again only after the wait, however often it says so.
    async fn epoch_lower(
        self: &Arc<Self>,
        row: &RemoteInstance,
        conn: &Conn,
        highest: Option<u64>,
        said: &str,
    ) -> std::result::Result<Arc<AgentLink>, Stop> {
        self.note(conn, &said);
        let epoch = match self.epoch().await {
            Ok(e) => e,
            Err(_) => return Err(Stop::Retry),
        };
        let fresh = match self.records.get(&row.id).await {
            Ok(r) => r,
            Err(_) => return Err(Stop::Retry),
        };
        let Some(fresh) =
            fresh.filter(|r| r.state != RemoteState::Closed && self.is_mine(r, epoch))
        else {
            lock(&conn.state).superseded = true;
            return Err(Stop::Fatal);
        };
        if fresh.owner_epoch != row.owner_epoch {
            // Raised since this attempt read the row: with that one, then.
            return Err(Stop::Soon);
        }
        // C96 (2): where two copies of the database can exist, another
        // copy's Hub may be the one that showed the agent its epoch. The
        // two would overtake each other at every pod; this one stands
        // down instead, and the operator decides.
        if self.cfg.stand_down {
            self.halt(&fresh);
            lock(&conn.state).superseded = true;
            return Err(Stop::Fatal);
        }
        let above = highest
            .and_then(|h| i64::try_from(h).ok())
            .filter(|h| *h < now_ms().saturating_add(EPOCH_SLACK_MS))
            .map(|h| h + 1);
        let Some(next) = above else {
            let detail = match highest {
                Some(h) => format!(
                    "the agent has seen epoch {h}, which no holder of its row had and which is beyond any this Hub may take"
                ),
                None => "the agent has seen a higher epoch than its row's holder has, and does not say which"
                    .to_owned(),
            };
            self.fail(&fresh, &why(reason::EPOCH_AHEAD, detail)).await;
            return Err(Stop::Fatal);
        };
        // Said before it is written, so that no other task of this process
        // sees the row as another holder's in between.
        lock(&self.raised).insert(fresh.id.to_string(), next);
        match self
            .records
            .take(
                &fresh.id,
                (&fresh.member_id, fresh.owner_epoch),
                &self.cfg.member_id,
                &self.cfg.owner_name,
                next,
            )
            .await
        {
            Ok(Some(_)) => {
                tracing::warn!(
                    instance = %fresh.id,
                    from = fresh.owner_epoch,
                    to = next,
                    "the agent had seen a higher epoch than its row's holder; the row is taken again above it"
                );
                let first = lock(&conn.state).refusals == 0;
                let wait = self.refused(conn, &said);
                Err(if first { Stop::Soon } else { wait })
            }
            _ => {
                lock(&self.raised).remove(fresh.id.as_str());
                Err(Stop::Retry)
            }
        }
    }

    /// A new connection under a new certificate: new exchanges go to it,
    /// the old one closes when its last ends or it expires (C51).
    async fn renew(
        self: &Arc<Self>,
        row: &RemoteInstance,
        conn: &Arc<Conn>,
        old: &Arc<AgentLink>,
    ) -> std::result::Result<(), Stop> {
        let link = self.attempt(row, conn).await?;
        conn.link.send_replace(Some(link));
        lock(&conn.state).retiring.push(old.clone());
        let old = old.clone();
        let token = conn.token.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            loop {
                // Requests that wait for their answer and streams being
                // opened count too: nothing is cut that was begun.
                if old.is_closed() || old.busy() == 0 {
                    break;
                }
                let left = old
                    .not_after()
                    .duration_since(SystemTime::now())
                    .unwrap_or(Duration::ZERO);
                if left.is_zero() {
                    break;
                }
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = old.closed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(50).min(left)) => {}
                }
            }
            old.close();
            lock(&conn.state).retiring.retain(|l| !Arc::ptr_eq(l, &old));
        });
        Ok(())
    }

    /// What follows an accepted connection: the fingerprint and the
    /// authority are recorded (C52: only now), what the agent says it
    /// trusts is kept, and the authorities it lacks are pushed.
    async fn accept(
        self: &Arc<Self>,
        row: &RemoteInstance,
        link: &Arc<AgentLink>,
    ) -> std::result::Result<(), AcceptFailure> {
        if let Some(reason) = self.check_report(link.report()) {
            return Err(AcceptFailure::Reason(reason));
        }
        // The row as stored: other fields may have moved.
        let stored = self
            .records
            .get(&row.id)
            .await
            .map_err(AcceptFailure::Record)?
            .unwrap_or_else(|| row.clone());
        if stored.state == RemoteState::Closed {
            return Err(AcceptFailure::Closed);
        }
        // The fingerprint recorded at first contact is the only one
        // accepted (§4), whatever this connection was pinned to.
        if stored
            .cert_fingerprint
            .as_deref()
            .is_some_and(|f| f != link.fingerprint())
        {
            return Err(AcceptFailure::Reason(why(
                reason::POD_MUTATED,
                "the agent's certificate is not the one recorded at first contact",
            )));
        }
        let accepted = RemoteChange::Accepted {
            fingerprint: link.fingerprint().to_owned(),
            authority: link.authority().to_owned(),
            address: link.addr().to_string(),
        };
        if !self
            .change(&stored, accepted)
            .await
            .map_err(AcceptFailure::Record)?
        {
            return Err(AcceptFailure::Record(unavailable(
                "the row is no longer ours",
            )));
        }
        if let Some(held) = authorities_in(link.report()).ok().flatten() {
            // Only what the Hub gave is written: its set, and what the row
            // had.
            let known = self.creds.authorities().get().fingerprints();
            let trusted = given(&held, &known, &stored.trusted);
            if !same_set(&trusted, &stored.trusted) {
                let _ = self
                    .change(&stored, RemoteChange::Trusted { trusted })
                    .await;
            }
            lock(&self.attested).insert(row.id.to_string(), held);
        }
        self.crash_check(CrashPoint::AfterConnect)
            .map_err(AcceptFailure::Record)?;
        if let Err(TrustError::Mutated(reason)) = self.sync_trust(link, &row.id).await {
            return Err(AcceptFailure::Reason(reason));
        }
        self.watch_events(&stored, link);
        Ok(())
    }

    /// What the agent says it trusts against what the Hub gave it (C27,
    /// C51): an authority that is neither in the Hub's set nor among those
    /// the row records was added by someone else who holds a key the agent
    /// trusts. An agent that does not say is not judged here.
    fn check_trust(&self, row: &RemoteInstance, report: &Msg) -> Option<Why> {
        let held = authorities_in(report).ok().flatten()?;
        let set = self.creds.authorities().get().fingerprints();
        let foreign = held
            .iter()
            .find(|f| !set.contains(f) && !row.trusted.contains(f))?;
        Some(why(
            reason::POD_MUTATED,
            format!("the agent trusts an authority the Hub did not give it: {foreign}"),
        ))
    }

    /// C28 at a later connection: the pod as the cluster has it now, and
    /// what the agent reports now, against what the row has kept since
    /// before the pod was made ([`Sent`]). It is the same for the Hub
    /// that made the pod and for one that finds it again, and nothing is
    /// planned again for it: the settings may have changed since. A row
    /// that holds no such record cannot be compared, and its pod is not
    /// accepted. Without an answer of the cluster nothing is concluded
    /// of the pod's object, and the connection is not accepted either:
    /// the agent's report alone does not say that no container was added.
    async fn compare_again(&self, row: &RemoteInstance, link: &AgentLink) -> Compared {
        let sent = match Sent::of_row(row.sent_pod.as_deref()) {
            Ok(s) => s,
            Err(e) => {
                return Compared::Differs(why(
                    reason::POD_MUTATED,
                    format!("the pod cannot be compared: {e}"),
                ));
            }
        };
        if let Some(reason) = self.compare_report(link.report(), &sent.expected) {
            return Compared::Differs(reason);
        }
        let name = super::cluster::pod_name(row.id.as_str());
        match self.cluster.get(&name).await {
            Ok(Some(pod)) => {
                match differs_from(self.cluster.as_ref(), &pod, row.pod_uid.as_deref(), &sent) {
                    Some(d) => Compared::Differs(why(reason::POD_MUTATED, d)),
                    // C58: the image the node runs is the one examined. A
                    // status that names no image yet says nothing of it:
                    // the connection is not used, and it is asked again,
                    // as a start waits for it, and no longer than a start
                    // does.
                    // A tag in the status is no other image while the
                    // spec names the image by digest as it was sent,
                    // which `differs_from` has just shown.
                    None => match sent.expected.image_running(&pod) {
                        ImageSeen::Changed(d) => Compared::Differs(why(reason::IMAGE_CHANGED, d)),
                        ImageSeen::ByTag(warning) => Compared::SameByTag(warning),
                        ImageSeen::Unnamed if pod.terminated.is_none() => Compared::ImageUnnamed,
                        ImageSeen::Unnamed | ImageSeen::Same => Compared::Same,
                    },
                }
            }
            Ok(None) => Compared::Gone,
            Err(e) => Compared::Unknown(e.to_string()),
        }
    }

    fn check_report(&self, report: &Msg) -> Option<Why> {
        if self.cfg.check_listeners
            && report
                .get("listeners")
                .and_then(Value::as_array)
                .is_some_and(|l| !l.is_empty())
        {
            let first = report["listeners"][0].to_string();
            return Some(why(reason::LISTENER_EXPOSED, first));
        }
        None
    }

    /// Compares what the agent reports with what was expected of it when
    /// its pod was made (C28, C55), before anything secret is sent.
    fn compare_report(&self, report: &Msg, e: &Expected) -> Option<Why> {
        report_differs(
            report,
            e,
            self.cfg.volume_root.as_deref(),
            &self.cfg.backend,
        )
    }
}

/// Compares what an agent reports with what was expected of it when its
/// pod was made (C28, C49 (5), C55): the reason of §6 and its detail, or
/// `None` when the report is as expected. `volume_root` is taken out of
/// the detail (C39); `backend` is for the Hub's log.
pub(crate) fn report_differs(
    report: &Msg,
    e: &Expected,
    volume_root: Option<&std::path::Path>,
    backend: &str,
) -> Option<Why> {
    let num = |k: &str| report.get(k).and_then(Value::as_u64);
    let text = |k: &str| report.get(k).and_then(Value::as_str);
    let flag = |k: &str| report.get(k).and_then(Value::as_bool);
    let wrong = |what: &str| {
        Some(why(
            reason::POD_MUTATED,
            format!("the agent reports {what}"),
        ))
    };
    if let Some(u) = e.uid
        && num("uid") != Some(u64::from(u))
    {
        return wrong("another user id");
    }
    if let Some(g) = e.gid
        && num("gid") != Some(u64::from(g))
    {
        return wrong("another group id");
    }
    if let Some(a) = &e.architecture
        && text("architecture") != Some(a.as_str())
    {
        return Some(why(
            reason::IMAGE_WRONG_PLATFORM,
            "the agent runs on another architecture",
        ));
    }
    if let Some(r) = e.readonly_root
        && flag("readonly_root") != Some(r)
    {
        return wrong("another root file system mode");
    }
    if let Some(n) = e.no_new_privs
        && flag("no_new_privs") != Some(n)
    {
        return wrong("another no-new-privileges setting");
    }
    if let Some(c) = &e.cap_eff
        && text("cap_eff") != Some(c.as_str())
    {
        return wrong("other capabilities");
    }
    if let Err(other) = e.apparmor_is(text("apparmor"), text("apparmor_mode")) {
        return wrong(&other);
    }
    if let Some(want) = &e.mounts {
        let got = report.get("mounts").and_then(Value::as_array);
        for m in want {
            let found = got.and_then(|g| {
                g.iter()
                    .find(|x| x.get("path").and_then(Value::as_str) == Some(m.path.as_str()))
            });
            let ok = found.is_some_and(|x| {
                x.get("owner_uid").and_then(Value::as_u64) == Some(u64::from(m.owner_uid))
                    && x.get("owner_gid").and_then(Value::as_u64) == Some(u64::from(m.owner_gid))
                    && x.get("mode").and_then(Value::as_str)
                        == Some(format!("{:04o}", m.mode).as_str())
            });
            if !ok {
                // The path and the ids are for the operator, in the
                // Hub's log; the reason's detail reaches the row and
                // the start's error, and names neither (C39).
                tracing::warn!(
                    backend = %backend,
                    directory = %m.path,
                    made_as = %format_args!("{}:{} {:04o}", m.owner_uid, m.owner_gid, m.mode),
                    reported = %found.map_or_else(|| "nothing".to_owned(), ToString::to_string),
                    "the agent reports a mounted directory that is not as the Hub made it"
                );
                let detail = format!("the directory {} is not as the Hub made it", m.path);
                return Some(why(
                    reason::VOLUME_MISMATCH,
                    match volume_root {
                        Some(root) => without_volume_paths(&detail, root),
                        None => detail,
                    },
                ));
            }
        }
    }
    None
}

impl Shared {
    /// What the agent says by itself on a connection (§4 "Messages"):
    /// `ended` is a hint to look at the pod now (C31), `listener` ends the
    /// instance (C62), `signal_refused` is kept for the operator (C49).
    fn watch_events(self: &Arc<Self>, row: &RemoteInstance, link: &Arc<AgentLink>) {
        let mut rx = link.events();
        let sh = self.clone();
        let id = row.id.clone();
        let link = link.clone();
        tokio::spawn(async move {
            loop {
                let m = tokio::select! {
                    _ = link.closed() => break,
                    m = rx.recv() => match m {
                        Ok(m) => m,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    },
                };
                match m.get("type").and_then(Value::as_str) {
                    Some("listener") if sh.cfg.check_listeners => {
                        if let Ok(Some(row)) = sh.records.get(&id).await
                            && row.state != RemoteState::Closed
                        {
                            let exposed =
                                why(reason::LISTENER_EXPOSED, Value::Object(m).to_string());
                            sh.fail(&row, &exposed).await;
                            break;
                        }
                    }
                    Some("ended") => sh.note_end(&id).await,
                    Some("signal_refused") => {
                        // The agent's text: cut before it is logged or kept.
                        let text = brief(&Value::Object(m).to_string(), BRIEF);
                        tracing::warn!(
                            instance = %id,
                            refused = %text,
                            "the launcher could not send a signal to its workload"
                        );
                        if let Some(c) = sh.conn(&id) {
                            lock(&c.state).signal_refused = Some(text);
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    /// The agent's `ended` is a claim (C31): the pod's status is read, and
    /// what the cluster says of the application's end is stored in the row
    /// before anything deletes the pod.
    async fn note_end(&self, id: &InstanceId) {
        let name = super::cluster::pod_name(id.as_str());
        for _ in 0..50 {
            let Ok(Some(pod)) = self.cluster.get(&name).await else {
                return;
            };
            if let Some(t) = pod.terminated {
                if let Ok(Some(row)) = self.records.get(id).await
                    && row.member_id == self.cfg.member_id
                {
                    // The first exit stored stays; a closed row is final.
                    let exit = RemoteChange::Exit {
                        code: t.code,
                        reason: brief(&t.reason, BRIEF),
                    };
                    let _ = self.change(&row, exit).await;
                }
                return;
            }
            // The cluster sees the container's end a moment after the
            // agent says it.
            tokio::time::sleep(self.cfg.poll).await;
        }
    }

    /// Brings the agent's trusted authorities to the Hub's set (C27): drops
    /// the ones the set no longer has, adds the ones it lacks. An answer
    /// that is an error is an error here, a drop that was refused among
    /// them: the row then still says what the agent trusts, and whoever
    /// asked knows the agent did not follow (C51). What the agent says it
    /// holds afterwards is compared with what it was given.
    async fn sync_trust(
        &self,
        link: &Arc<AgentLink>,
        id: &InstanceId,
    ) -> std::result::Result<(), TrustError> {
        let gate = lock(&self.trust_locks)
            .entry(id.to_string())
            .or_default()
            .clone();
        let _one = gate.lock().await;
        let set = self.creds.authorities().get();
        let row = match self.records.get(id).await {
            Ok(Some(r)) if r.state != RemoteState::Closed => r,
            _ => return Ok(()),
        };
        let mut trusted = row.trusted.clone();
        let mut said = None;
        let done = self.trust_steps(link, &set, &mut trusted, &mut said).await;
        // What the agent holds now, as it says itself: an authority that
        // is not the Hub's, nor this connection's (which only a later
        // connection can drop), was given to it by someone else.
        let mut foreign = None;
        if let Some(held) = said {
            let known = set.fingerprints();
            foreign = held
                .iter()
                .find(|f| !known.contains(f) && f.as_str() != link.authority())
                .cloned();
            // The row never holds a fingerprint the Hub did not give: if
            // the pod cannot be ended now, the next connection must find
            // the foreign one foreign still.
            trusted = given(&held, &known, &row.trusted);
            lock(&self.attested).insert(id.to_string(), held);
        }
        // Whatever was confirmed is written, also when a later step failed.
        if !same_set(&trusted, &row.trusted) {
            let _ = self.change(&row, RemoteChange::Trusted { trusted }).await;
        }
        if let Some(f) = foreign {
            return Err(TrustError::Mutated(why(
                reason::POD_MUTATED,
                format!("the agent trusts an authority the Hub did not give it: {f}"),
            )));
        }
        done.map_err(TrustError::Link)
    }

    async fn trust_steps(
        &self,
        link: &Arc<AgentLink>,
        set: &super::authority::AuthoritySet,
        trusted: &mut Vec<String>,
        said: &mut Option<Vec<String>>,
    ) -> std::result::Result<(), LinkError> {
        let t = self.cfg.request_timeout;
        let answered = |a: &Msg| match error_code(a) {
            None => Ok(()),
            Some(code) => Err(LinkError::Agent {
                code: brief(code, 64),
                message: brief(error_message(a), BRIEF),
                highest_epoch: None,
            }),
        };
        // Authorities that are in the row and not in the set, first: the
        // agent holds few. A connection under the one to drop cannot drop
        // it: it is renewed first.
        let known = set.fingerprints();
        let drop_these: Vec<String> = trusted
            .iter()
            .filter(|f| !known.contains(f) && f.as_str() != link.authority())
            .cloned()
            .collect();
        for fp in drop_these {
            let a = link
                .request(json!({"type": "trust_drop", "fingerprint": fp}), t)
                .await?;
            answered(&a)?;
            let held = authorities_in(&a)?;
            trusted.retain(|f| *f != fp);
            *said = held.or(said.take());
        }
        for key in set.entries() {
            if trusted.iter().any(|f| f == key.fingerprint()) {
                continue;
            }
            let a = link
                .request(json!({"type": "trust_add", "certificate": key.pem()}), t)
                .await?;
            answered(&a)?;
            let held = authorities_in(&a)?;
            trusted.push(key.fingerprint().to_owned());
            *said = held.or(said.take());
        }
        Ok(())
    }

    /// Asks the agent what it trusts over a connection of its own, which
    /// is closed again: the connection in use is left as it is.
    async fn attest(self: &Arc<Self>, id: &InstanceId) -> Result<Option<Vec<String>>> {
        let row = self.held(id).await?;
        let params = self.params(&row).map_err(|e| unavailable(e.to_string()))?;
        let link = AgentLink::connect(params)
            .await
            .map_err(|e| unavailable(format!("the agent is unreachable: {e}")))?;
        let held = authorities_in(link.report());
        link.close();
        let held = held.map_err(|e| unavailable(e.to_string()))?;
        let mut attested = lock(&self.attested);
        match &held {
            Some(h) => attested.insert(id.to_string(), h.clone()),
            None => attested.remove(id.as_str()),
        };
        Ok(held)
    }

    async fn sync_all(self: &Arc<Self>) -> Result<Vec<InstanceId>> {
        let rows = self.mine(true).await?;
        let mut unanswered = Vec::new();
        for row in rows {
            match self.link_for(&row).await {
                Ok(link) => match self.sync_trust(&link, &row.id).await {
                    Ok(()) => {}
                    Err(TrustError::Mutated(reason)) => {
                        link.close();
                        self.fail(&row, &reason).await;
                        unanswered.push(row.id.clone());
                    }
                    Err(TrustError::Link(_)) => unanswered.push(row.id.clone()),
                },
                Err(_) => unanswered.push(row.id.clone()),
            }
        }
        Ok(unanswered)
    }

    /// The open rows of this backend that this Hub holds.
    async fn mine(&self, open_only: bool) -> Result<Vec<RemoteInstance>> {
        Ok(self
            .records
            .list(Some(&self.cfg.backend), open_only)
            .await?
            .into_iter()
            .filter(|r| r.member_id == self.cfg.member_id)
            .collect())
    }

    // ----- ending ---------------------------------------------------------

    /// Whether the row has moved to another holder since `row` was read:
    /// it is open, and neither as it was read nor this process's own.
    /// What cannot be read is not concluded from.
    async fn taken(&self, row: &RemoteInstance) -> bool {
        let Ok(Some(now)) = self.records.get(&row.id).await else {
            return false;
        };
        if now.state == RemoteState::Closed
            || (now.member_id == row.member_id && now.owner_epoch == row.owner_epoch)
        {
            return false;
        }
        match self.epoch().await {
            Ok(epoch) => !self.is_mine(&now, epoch),
            Err(_) => false,
        }
    }

    /// Closes a row with its reason. The exit is stored when known. A row
    /// that was being ended for a reason keeps that one. `false` when the
    /// row is another holder's now, and so not closed.
    async fn close_row(
        &self,
        row: &RemoteInstance,
        reason: &Why,
        code: Option<i64>,
        exit_reason: Option<String>,
    ) -> bool {
        let closed = RemoteChange::Closed {
            reason: reason.code.to_owned(),
            detail: (!reason.detail.is_empty()).then(|| reason.detail.clone()),
            at: now_ms(),
            exit_code: code,
            exit_reason: exit_reason.map(|r| brief(&r, BRIEF)),
        };
        let mut ours = true;
        for _ in 0..3 {
            match self.change(row, closed.clone()).await {
                Ok(true) => break,
                // Closed already, or no longer ours.
                Ok(false) => {
                    ours = !self.taken(row).await;
                    break;
                }
                Err(_) => {}
            }
        }
        self.drop_conn(&row.id);
        ours
    }

    /// Writes that the instance is being ended for `reason`, before the
    /// pod is touched: whatever then fails, finding pods again finishes it
    /// (§6, record first). `false` when nothing was written.
    async fn record_failing(&self, row: &RemoteInstance, reason: &Why) -> bool {
        let stopping = RemoteChange::Stopping {
            reason: Some(reason.code.to_owned()),
            detail: (!reason.detail.is_empty()).then(|| reason.detail.clone()),
        };
        self.change(row, stopping).await.unwrap_or(false)
    }

    /// Ends an instance because of a reason: the row says so first, then
    /// the pod is deleted, with its UID as the condition, and the row is
    /// closed. A pod the cluster does not delete now is deleted by the
    /// next look at the pods, which finds the row `stopping`. A row that
    /// another holder took meanwhile is that holder's, and its pod too:
    /// nothing is deleted.
    async fn fail(&self, row: &RemoteInstance, reason: &Why) {
        if !self.record_failing(row, reason).await && self.taken(row).await {
            self.stand_down(row, reason);
            return;
        }
        if let Err(e) = self.end_pod(row, reason, None).await {
            tracing::warn!(
                instance = %row.id,
                reason = reason.code,
                error = %e,
                "the pod could not be deleted; it is deleted when the cluster answers"
            );
        }
    }

    /// The row is another holder's: this process keeps no connection for
    /// it and deletes nothing of it.
    fn stand_down(&self, row: &RemoteInstance, reason: &Why) {
        tracing::info!(
            instance = %row.id,
            reason = reason.code,
            "another holder took the instance; its pod is left to that holder"
        );
        if let Some(conn) = self.conn(&row.id) {
            lock(&conn.state).superseded = true;
        }
        self.drop_conn(&row.id);
    }

    async fn end_pod(
        &self,
        row: &RemoteInstance,
        reason: &Why,
        exit: Option<(Option<i64>, Option<String>)>,
    ) -> Result<()> {
        // Asked last before the pod is touched: a pod is deleted by the
        // holder of its row and by no one else.
        if self.taken(row).await {
            self.stand_down(row, reason);
            return Err(lost(&row.id));
        }
        let name = super::cluster::pod_name(row.id.as_str());
        let pod = match self.cluster.get(&name).await {
            Ok(p) => p,
            Err(e) => return Err(unavailable(e.to_string())),
        };
        let mut code = None;
        let mut exit_reason = None;
        if let Some(p) = &pod {
            if let Some(t) = &p.terminated {
                code = Some(t.code);
                exit_reason = Some(t.reason.clone());
            }
            let uid = row.pod_uid.clone().or_else(|| Some(p.uid.clone()));
            match self.cluster.delete(&name, uid.as_deref()).await {
                Ok(()) | Err(ClusterError::Changed) => {}
                Err(e) => return Err(unavailable(e.to_string())),
            }
        }
        if let Some((c, r)) = exit {
            code = code.or(c);
            exit_reason = exit_reason.or(r);
        }
        self.crash_check(CrashPoint::AfterDelete)?;
        if !self.close_row(row, reason, code, exit_reason).await {
            return Err(lost(&row.id));
        }
        // A start that ran beside this may have made the pod after it was
        // looked for above. The row is closed now, which is final, so that
        // start records nothing more; a pod of the instance's name that is
        // there now is the one it made, or one that took the name.
        if let Ok(Some(p)) = self.cluster.get(&name).await {
            let _ = self.cluster.delete(&name, Some(&p.uid)).await;
        }
        Ok(())
    }
}

/// The most authorities an agent is heard to name: the Hub gives it two,
/// three for a moment.
const MAX_AUTHORITIES: usize = 16;

/// Whether `text` is a certificate's fingerprint as the Hub and the agent
/// write it: SHA-256 in 64 lower-case hexadecimal digits.
fn is_fingerprint(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The authorities an agent says it holds, in its `report` or in its answer
/// to a change of them: fingerprints, sorted. `None` when it does not say.
/// Anything but a short list of fingerprints is a fault of the agent's
/// (§4): none of it is compared, kept or written.
fn authorities_in(m: &Msg) -> std::result::Result<Option<Vec<String>>, LinkError> {
    let Some(said) = m.get("authorities") else {
        return Ok(None);
    };
    let bad = |what: &str| LinkError::Protocol(format!("the agent's `authorities` {what}"));
    let list = said.as_array().ok_or_else(|| bad("is not a list"))?;
    if list.len() > MAX_AUTHORITIES {
        return Err(bad("names too many"));
    }
    let mut held = Vec::with_capacity(list.len());
    for f in list {
        match f.as_str() {
            Some(f) if is_fingerprint(f) => held.push(f.to_owned()),
            _ => return Err(bad("names what is not a fingerprint")),
        }
    }
    held.sort();
    held.dedup();
    Ok(Some(held))
}

/// Of what an agent says it holds, what the Hub gave it: the fingerprints
/// of the Hub's set and those its row had. Only these are written.
fn given(held: &[String], set: &[String], row: &[String]) -> Vec<String> {
    held.iter()
        .filter(|f| set.contains(f) || row.contains(f))
        .cloned()
        .collect()
}

fn same_set(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().all(|f| b.contains(f))
}

/// What comparing a pod again at a later connection found (C28).
enum Compared {
    /// The pod and its agent's report are as they were sent.
    Same,
    /// They are not: the instance is ended for this reason.
    Differs(Why),
    /// The cluster did not answer for the pod: nothing is known of it.
    Unknown(String),
    /// The cluster answered that there is no pod of that name.
    Gone,
    /// The pod's status names no image for its application (C58).
    ImageUnnamed,
    /// As `Same`, and the node names the image by a tag (C58): the
    /// warning to show.
    SameByTag(String),
}

enum TrustError {
    /// The agent did not answer, or answered with an error.
    Link(LinkError),
    /// The agent holds an authority the Hub did not give it.
    Mutated(Why),
}

enum Stop {
    /// Try again after the back-off.
    Retry,
    /// Try again shortly: nothing was refused, something is not known yet.
    Look,
    /// Try again at once: what stood in the way was changed.
    Soon,
    /// Nothing more is done for this instance.
    Fatal,
}

enum AcceptFailure {
    /// The instance is to be ended for this reason.
    Reason(Why),
    /// The row is closed: there is nothing to accept for.
    Closed,
    /// The record could not be written; the connection is not used.
    Record(Error),
}

/// Marks an instance as being started by this process, for as long as the
/// start runs.
struct Starting {
    sh: Arc<Shared>,
    id: String,
}

impl Starting {
    fn new(sh: &Arc<Shared>, id: &InstanceId) -> Starting {
        lock(&sh.starting).insert(id.to_string());
        Starting {
            sh: sh.clone(),
            id: id.to_string(),
        }
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        lock(&self.sh.starting).remove(&self.id);
    }
}

/// The reason of §6 for an `exec_failed` of the launcher, by its errno
/// (C58, C65): an exec format error is the wrong platform's image, and
/// `ESTART` and `ESTARTTIMEOUT` are the launcher's own start faults, not
/// the image's. Any other errno is the command's: the instance exited at
/// its start, as on every kind.
pub fn exec_failure(errno: &str) -> Option<&'static str> {
    match errno {
        "ENOEXEC" => Some(reason::IMAGE_WRONG_PLATFORM),
        "ESTART" | "ESTARTTIMEOUT" => Some(reason::RUNTIME_UNAVAILABLE),
        _ => None,
    }
}

/// A pod's one-time value (C86): 128 random bits from the kernel, as 32
/// hexadecimal digits. `Err` when the kernel gives none: no pod is made
/// then, never one with a value of zeros or of a part of the bits.
pub(crate) fn one_time_value() -> std::io::Result<String> {
    one_time_value_from(|buf| {
        rustix::rand::getrandom(buf, rustix::rand::GetRandomFlags::empty())
            .map_err(std::io::Error::from)
    })
}

/// [`one_time_value`] from `fill`, which fills a part of the buffer it is
/// given and says how much. A read that is cut short is read on; an
/// interruption is asked again; any other fault, or a read that gives
/// nothing, is `Err`.
pub(crate) fn one_time_value_from(
    mut fill: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
) -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        let rest = bytes.get_mut(filled..).unwrap_or(&mut []);
        match fill(rest) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "the kernel gave no random bytes",
                ));
            }
            Ok(n) => filled += n.min(rest.len()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn exit_status(t: &super::cluster::Terminated, stopping: bool) -> Status {
    let code = i32::try_from(t.code).ok();
    let reason = if t.reason.eq_ignore_ascii_case("OOMKilled") {
        ExitReason::OomKilled
    } else if t.code > 128 && t.code < 160 {
        ExitReason::Signalled((t.code - 128) as i32)
    } else if stopping {
        ExitReason::Stopped
    } else {
        ExitReason::Exited
    };
    Status::Exited { code, reason }
}

impl Remote {
    /// Step 1 to 3 of §6 for a new instance, up to the workload's first
    /// word. On any failure the pod is deleted and the row closed with the
    /// reason, and the call returns it.
    pub async fn start(&self, spec: &InstanceSpec, plan: PodPlan) -> Result<()> {
        self.start_as(RemoteKind::Instance, spec, plan).await
    }

    /// [`Remote::start`] for a pod of any kind: a build's pod and a
    /// maintenance pod are recorded, made, compared and connected to as
    /// an instance's is, and their rows say what they are for. Only an
    /// instance's row is listed as an instance ([`Remote::list`]).
    pub async fn start_as(
        &self,
        kind: RemoteKind,
        spec: &InstanceSpec,
        plan: PodPlan,
    ) -> Result<()> {
        self.start_with_run(kind, None, spec, plan).await
    }

    /// [`Remote::start_as`] with the run the pod is an attempt of, kept
    /// in its row (piece 6.2-A): `run_was_started` and the run's status
    /// are answered from that row.
    pub async fn start_with_run(
        &self,
        kind: RemoteKind,
        run_id: Option<openseat_types::id::RunId>,
        spec: &InstanceSpec,
        plan: PodPlan,
    ) -> Result<()> {
        let sh = &self.sh;
        let mut recorded = false;
        let result = self
            .start_steps(kind, run_id, spec, plan, &mut recorded)
            .await;
        if !recorded {
            return result;
        }
        // A stop that ran beside this start may have closed the row before
        // the pod was made, and so have found no pod to delete. A closed
        // row is final and has no pod: one that is there is this start's.
        let id = &spec.instance_id;
        if let Ok(Some(row)) = sh.records.get(id).await
            && row.state == RemoteState::Closed
        {
            let name = super::cluster::pod_name(id.as_str());
            if let Ok(Some(p)) = sh.cluster.get(&name).await
                && let Err(e) = sh.cluster.delete(&name, Some(&p.uid)).await
            {
                tracing::warn!(
                    instance = %id,
                    error = %e,
                    "a pod made beside a stop could not be deleted"
                );
            }
            sh.drop_conn(id);
            if result.is_ok() {
                return Err(stopped_meanwhile(id));
            }
        }
        result
    }

    async fn start_steps(
        &self,
        kind: RemoteKind,
        run_id: Option<openseat_types::id::RunId>,
        spec: &InstanceSpec,
        mut plan: PodPlan,
        recorded: &mut bool,
    ) -> Result<()> {
        let sh = &self.sh;
        // C96 (2): a machine that stood down starts nothing, and writes
        // no row for it.
        if let Some(why) = lock(&sh.stood_down).clone() {
            return Err(unavailable(why));
        }
        if spec.command.is_empty() {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "the command is empty",
            ));
        }
        let mut entries = Vec::with_capacity(spec.env.len());
        let mut total = 0usize;
        // The Hub socket is the agent's to offer: asked for with the
        // environment, and only of an agent that says it offers one.
        let wants_hub_socket = plan.hub_socket.is_some();
        for (k, v) in &spec.env {
            total += v.len();
            entries.push(json!({
                "name": k,
                "value": base64::engine::general_purpose::STANDARD.encode(v.as_bytes()),
            }));
        }
        if total as u64 > openseat_shim::envfile::MAX_SIZE {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "the environment is larger than the limit of 1 MiB",
            ));
        }
        let epoch = sh.epoch().await?;
        let id = spec.instance_id.clone();
        let name = super::cluster::pod_name(id.as_str());
        let nonce = one_time_value().map_err(|e| {
            reason_error(
                reason::RUNTIME_UNAVAILABLE,
                &format!("no one-time value could be made for the pod's agent: {e}"),
            )
        })?;
        plan.name.clone_from(&name);
        plan.instance_id = id.to_string();
        plan.labels = sh.labels(&id);
        plan.nonce.clone_from(&nonce);
        plan.installation.clone_from(&sh.cfg.installation);
        plan.authorities = sh.creds.authorities().get().pems();

        // The pod as it will be sent, and what its agent must report: kept
        // in the row from its first writing (record first, C24), so that
        // whatever happens after the create call, this Hub and any other
        // compare the pod with what was sent and not with a pod planned
        // again (C28).
        // Its agent binds its one-time value to its key (C86): an agent
        // built before 6.4-C is refused for it, inside the cluster too.
        let planned = sh.cluster.planned(&plan).map(|pod| Sent {
            pod,
            expected: plan.expected.clone(),
            binds: true,
        });
        // What the row keeps of it. A record that cannot be written, or
        // is larger than a row holds, ends the start here: nothing is
        // recorded and nothing is asked of the cluster, since a pod whose
        // row cannot say what was sent could never be compared.
        let sent_text = match &planned {
            Ok(sent) => Some(
                sent.to_text()
                    .map_err(|e| reason_error(reason::FORBIDDEN, &e))?,
            ),
            Err(_) => None,
        };

        // The row as this start knows it: what it writes, it writes by one
        // change at a time, each with its condition, so that a stop that
        // runs beside it is never written over.
        let mut row = RemoteInstance {
            id: id.clone(),
            backend: sh.cfg.backend.clone(),
            member_id: sh.cfg.member_id.clone(),
            owner_name: sh.cfg.owner_name.clone(),
            owner_epoch: epoch,
            kind,
            space_id: spec.space_id,
            version_id: spec.version_id,
            spec_hash: spec.metadata.spec_hash.clone(),
            run_id,
            bound_user_id: spec.metadata.user_id,
            uid: i64::from(plan.uid),
            nonce,
            state: RemoteState::Creating,
            started_at: spec.metadata.started_at,
            asked_at: None,
            pod_uid: None,
            address: None,
            cert_fingerprint: None,
            // C58: the id its image was examined with, where it was.
            image_id: plan.expected.image_id.clone(),
            // The agent starts with the authorities of the plan, so it
            // trusts them already.
            trusted: plan
                .authorities
                .iter()
                .filter_map(|p| sh.creds.authorities().get().fingerprint_of_pem(p))
                .collect(),
            authority: None,
            exit_code: None,
            exit_reason: None,
            ended_at: None,
            finish: None,
            reason: None,
            reason_detail: None,
            sent_pod: sent_text,
        };
        // Said before it is written, as a take is (see `written`).
        lock(&sh.written).insert(id.to_string());
        let inserted = match sh.cfg.room {
            Some(limits) => {
                // What the pod takes: its containers' limits, the agent's
                // included (C25, C50).
                let room = Room {
                    max_instances: limits.max_instances,
                    max_memory: limits.max_memory,
                    memory: plan.content.as_ref().map_or(0, |c| {
                        c.memory_bytes
                            .saturating_add(crate::kubernetes::pod::AGENT_MEMORY_BYTES)
                    }),
                };
                sh.records.insert_counted(&row, &room).await
            }
            None => match sh.records.insert(&row).await {
                Ok(true) => Ok(Inserted::Stored),
                Ok(false) => Ok(Inserted::Exists),
                Err(e) => Err(e),
            },
        };
        // Not written after all: the id is no longer said to be (C34).
        let inserted = match inserted {
            Ok(inserted) => inserted,
            Err(e) => {
                lock(&sh.written).remove(id.as_str());
                return Err(e);
            }
        };
        match inserted {
            Inserted::Stored => {}
            Inserted::Exists => {
                lock(&sh.written).remove(id.as_str());
                return Err(Error::new(
                    ErrorCode::InstanceExitedAtStart,
                    format!("instance {id} exists: an id is used once"),
                ));
            }
            Inserted::Full => {
                lock(&sh.written).remove(id.as_str());
                return Err(Error::new(
                    ErrorCode::NodeAtCapacity,
                    format!(
                        "the backend `{}` has no room: its open pods, counted for every Hub \
                         process, reach its `max_instances` or `max_memory`",
                        sh.cfg.backend
                    ),
                ));
            }
        }
        *recorded = true;
        let _starting = Starting::new(sh, &id);
        sh.crash_check(CrashPoint::AfterInsert)?;
        // A plan that cannot become a pod: nothing is asked of the
        // cluster, and the row says why.
        let sent = match planned {
            Ok(sent) => sent,
            Err(ClusterError::Refused(m)) => {
                return Err(sh.abort(&row, reason::FORBIDDEN, &m).await);
            }
            Err(e) => {
                return Err(sh
                    .abort(&row, reason::RUNTIME_UNAVAILABLE, &e.to_string())
                    .await);
            }
        };
        let asked = now_ms();
        if !sh.change(&row, RemoteChange::Asked { at: asked }).await? {
            return Err(stopped_meanwhile(&id));
        }
        row.asked_at = Some(asked);
        sh.crash_check(CrashPoint::AfterAsked)?;

        // Step 2: the pod; an answer that is lost is looked for by name.
        let created = match sh.cluster.create(&plan, &sent.pod).await {
            Ok(p) => Ok(p),
            Err(ClusterError::Refused(m)) => {
                return Err(sh.abort(&row, reason::FORBIDDEN, &m).await);
            }
            Err(ClusterError::Quota(m)) => {
                return Err(sh.abort(&row, reason::NO_CAPACITY, &m).await);
            }
            Err(e @ (ClusterError::Exists | ClusterError::Unavailable(_))) => {
                match sh.cluster.get(&name).await {
                    Ok(Some(p))
                        if p.labels.get(LABEL_INSTANCE).map(String::as_str)
                            == Some(id.as_str()) =>
                    {
                        Ok(p)
                    }
                    Ok(Some(_)) => {
                        return Err(sh
                            .abort(&row, reason::POD_MUTATED, "a pod of that name is not ours")
                            .await);
                    }
                    _ => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        let pod = match created {
            Ok(p) => p,
            // Nothing is known: the row stays `creating`, and finding pods
            // again decides.
            Err(e) => return Err(unavailable(e.to_string())),
        };
        sh.crash_check(CrashPoint::AfterCreate)?;
        // C28: the pod as admitted against the plan, before anything secret.
        let differs = sh.cluster.differences(&sent.pod, &pod);
        if !differs.is_empty() {
            let why = format!(
                "the admitted pod differs from the one that was sent: {}",
                differs.join("; ")
            );
            return Err(sh.abort(&row, reason::POD_MUTATED, &why).await);
        }
        let made = RemoteChange::Pod {
            uid: Some(pod.uid.clone()),
            address: pod.address.map(|a| a.to_string()),
        };
        if !sh.change(&row, made).await? {
            return Err(stopped_meanwhile(&id));
        }
        row.pod_uid = Some(pod.uid.clone());
        row.address = pod.address.map(|a| a.to_string());
        sh.crash_check(CrashPoint::AfterPodRecorded)?;

        // Step 3: wait for an address and a running agent.
        let deadline = tokio::time::Instant::now() + sh.cfg.startup_timeout;
        let uid = pod.uid.clone();
        let mut last = pod;
        loop {
            if last.address.is_some() && last.agent_running {
                break;
            }
            if let Some(f) = &last.failure {
                return Err(match start_failure(f) {
                    Some(code) => sh.abort(&row, code, f.detail()).await,
                    // The instance's own end, as on other backends: it
                    // exited at its start, and that counts as its crash.
                    None => {
                        let detail = brief(f.detail(), BRIEF);
                        sh.fail(&row, &why(reason::STOPPED, &detail)).await;
                        Error::new(ErrorCode::InstanceExitedAtStart, detail)
                    }
                });
            }
            if let Some(t) = &last.terminated {
                let why = format!("the pod ended with {} before it answered", t.code);
                return Err(sh.abort(&row, reason::RUNTIME_UNAVAILABLE, &why).await);
            }
            if tokio::time::Instant::now() >= deadline {
                let (why, detail) = match &last.waiting {
                    Some(Waiting::Unschedulable(m)) => (reason::NO_CAPACITY, m.clone()),
                    Some(Waiting::ImagePull(m)) => (reason::IMAGE_MISSING, m.clone()),
                    Some(Waiting::Runtime(m)) => (reason::RUNTIME_UNAVAILABLE, m.clone()),
                    Some(Waiting::Volume(m)) => (reason::VOLUME_MISMATCH, m.clone()),
                    None => (
                        reason::RUNTIME_UNAVAILABLE,
                        "the pod did not start in time".to_owned(),
                    ),
                };
                return Err(sh.abort(&row, why, &detail).await);
            }
            tokio::time::sleep(sh.cfg.poll).await;
            match sh.cluster.get(&name).await {
                Ok(Some(p)) => last = p,
                Ok(None) => {
                    return Err(sh
                        .abort(&row, reason::POD_GONE, "the pod disappeared")
                        .await);
                }
                Err(_) => {}
            }
        }
        // C28 again: the pod that was waited for is the one that was
        // admitted, and is still as planned.
        if let Some(differs) = differs_from(sh.cluster.as_ref(), &last, Some(&uid), &sent) {
            return Err(sh.abort(&row, reason::POD_MUTATED, &differs).await);
        }
        if let Some(a) = last.address {
            let address = Some(a.to_string());
            let moved = RemoteChange::Pod {
                uid: None,
                address: address.clone(),
            };
            if !sh.change(&row, moved).await? {
                return Err(stopped_meanwhile(&id));
            }
            row.address = address;
        }

        // The first connection: the one-time value in the certificate.
        let link = loop {
            let mut p = sh.params(&row).map_err(|e| unavailable(e.to_string()))?;
            p.hello_timeout = p.hello_timeout.min(sh.cfg.startup_timeout);
            match AgentLink::connect(p).await {
                Ok(l) => break Arc::new(l),
                Err(LinkError::Identity(m)) => {
                    return Err(sh
                        .abort(&row, reason::POD_MUTATED, &format!("the agent: {m}"))
                        .await);
                }
                Err(e @ LinkError::Unbound(_)) => {
                    return Err(sh.abort(&row, reason::AGENT_UNBOUND, &e.to_string()).await);
                }
                Err(LinkError::Agent { code, message, .. }) => {
                    let detail = format!("the agent answered {code}: {message}");
                    return Err(match agent_fault(&code) {
                        AgentFault::Superseded => sh.fenced_at_start(&row, &detail).await,
                        AgentFault::Ends(why) => sh.abort(&row, why, &detail).await,
                        AgentFault::Refusal => {
                            sh.abort(&row, reason::RUNTIME_UNAVAILABLE, &detail).await
                        }
                    });
                }
                Err(e) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(sh
                            .abort(&row, reason::RUNTIME_UNAVAILABLE, &e.to_string())
                            .await);
                    }
                    // A stop that ran meanwhile has deleted the pod: there
                    // is nothing to wait for.
                    if !matches!(
                        sh.records.get(&id).await?,
                        Some(r) if r.state == RemoteState::Creating
                    ) {
                        return Err(stopped_meanwhile(&id));
                    }
                    tokio::time::sleep(sh.cfg.poll * 3).await;
                }
            }
        };
        match sh.accept(&row, &link).await {
            Ok(()) => {}
            Err(AcceptFailure::Reason(reason)) => {
                link.close();
                return Err(sh.abort(&row, reason.code, &reason.detail).await);
            }
            Err(AcceptFailure::Closed) => {
                link.close();
                return Err(stopped_meanwhile(&id));
            }
            Err(AcceptFailure::Record(e)) => {
                link.close();
                return Err(e);
            }
        }
        let report = sh
            .compare_report(link.report(), &sent.expected)
            .or_else(|| sh.check_trust(&row, link.report()));
        if let Some(reason) = report {
            link.close();
            return Err(sh.abort(&row, reason.code, &reason.detail).await);
        }
        let mut events = link.events();
        // The row as stored. A stop that came meanwhile has it: nothing
        // secret is sent to a pod that is being stopped, and the stop
        // deletes it.
        let fresh = match sh.records.get(&id).await? {
            Some(r) if r.state == RemoteState::Starting => r,
            _ => {
                link.close();
                return Err(stopped_meanwhile(&id));
            }
        };
        sh.spawn_conn(&fresh, Some(link.clone()));
        if let Some(c) = sh.conn(&id) {
            lock(&c.state).generation = 1;
        }

        // C28, immediately before the environment: the pod as the cluster
        // has it now. Since it was admitted it was waited for and
        // connected to, and a container may have been added meanwhile.
        // Nothing secret is sent to a pod that cannot be read.
        loop {
            let found = match sh.cluster.get(&name).await {
                // C58: an application whose image the node has not named
                // yet is waited for, as a pod that cannot be read is.
                Ok(Some(p))
                    if sent.expected.image_at_start(&p) == ImageSeen::Unnamed
                        && p.terminated.is_none()
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(sh.cfg.poll).await;
                    continue;
                }
                Ok(Some(p)) => differs_from(sh.cluster.as_ref(), &p, Some(&uid), &sent)
                    .map(|d| (reason::POD_MUTATED, d))
                    .or_else(|| match sent.expected.image_at_start(&p) {
                        ImageSeen::Same => None,
                        // The examined image by a digest it was examined
                        // by, which the node names by a tag: started, with
                        // the warning shown.
                        ImageSeen::ByTag(warning) => {
                            tracing::warn!(instance = %id, "{warning}");
                            if let Some(c) = sh.conn(&id) {
                                lock(&c.state).image_warning = Some(warning);
                            }
                            None
                        }
                        ImageSeen::Changed(d) => Some((reason::IMAGE_CHANGED, d)),
                        ImageSeen::Unnamed => Some((
                            reason::RUNTIME_UNAVAILABLE,
                            "the node did not say which image the application runs".to_owned(),
                        )),
                    }),
                Ok(None) => Some((reason::POD_GONE, "the pod disappeared".to_owned())),
                Err(_) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(sh.cfg.poll).await;
                    continue;
                }
                Err(_) => Some((
                    reason::RUNTIME_UNAVAILABLE,
                    "the pod could not be read again before the environment was sent".to_owned(),
                )),
            };
            if let Some((code, detail)) = found {
                link.close();
                return Err(sh.abort(&fresh, code, &detail).await);
            }
            break;
        }
        let (env, without) = env_message(entries, wants_hub_socket, link.report());
        if let Some(version) = without {
            tracing::warn!(
                instance = %id,
                agent_version = %version,
                "the agent does not offer a Hub socket, so the unit runs without one: its \
                 image is of an earlier release than the Hub"
            );
        }
        // C89: the environment is handed over only while `hub.lock` is
        // confirmed; it is sent at once on the open connection.
        if let Some(Err(shut)) = sh.cfg.fence.as_ref().map(|f| f.check()) {
            link.close();
            return Err(sh
                .abort(&fresh, reason::RUNTIME_UNAVAILABLE, &shut.to_string())
                .await);
        }
        let answer = link.request(env, Duration::from_secs(30)).await;
        match answer {
            Ok(m) if error_code(&m).is_none() => {}
            Ok(m) => {
                let code = brief(error_code(&m).unwrap_or(""), 64);
                let detail = format!("the agent answered {code}: {}", error_message(&m));
                return Err(match agent_fault(&code) {
                    AgentFault::Superseded => sh.fenced_at_start(&fresh, &detail).await,
                    AgentFault::Ends(why) => sh.abort(&fresh, why, &detail).await,
                    AgentFault::Refusal => {
                        sh.abort(&fresh, reason::RUNTIME_UNAVAILABLE, &detail).await
                    }
                });
            }
            Err(e) => {
                return Err(sh
                    .abort(&fresh, reason::RUNTIME_UNAVAILABLE, &e.to_string())
                    .await);
            }
        }
        sh.crash_check(CrashPoint::AfterEnv)?;

        // The workload's first word: `started`, or why it did not.
        let until = tokio::time::Instant::now() + sh.cfg.started_wait;
        loop {
            match tokio::time::timeout_at(until, events.recv()).await {
                Ok(Ok(m)) => match m.get("type").and_then(Value::as_str) {
                    Some("started") | Some("ended") => break,
                    Some("exec_failed") => {
                        let errno = m.get("errno").and_then(Value::as_str).unwrap_or("");
                        let detail =
                            brief(&format!("exec failed: {}", Value::Object(m.clone())), BRIEF);
                        return Err(match exec_failure(errno) {
                            Some(why) => sh.abort(&fresh, why, &detail).await,
                            None => {
                                sh.fail(&fresh, &why(reason::STOPPED, &detail)).await;
                                Error::new(ErrorCode::InstanceExitedAtStart, detail)
                            }
                        });
                    }
                    _ => {}
                },
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                _ => break,
            }
        }
        Ok(())
    }

    /// Step 5: stop, with the agent's help and the pod's deletion at the
    /// end. An instance that is not held, or is closed, is stopped already.
    pub async fn stop(&self, id: &InstanceId, grace: Duration) -> Result<()> {
        let sh = &self.sh;
        let row = match sh.held(id).await {
            Ok(r) => r,
            Err(e) if e.code == ErrorCode::InstanceLost => return Ok(()),
            Err(e) => return Err(e),
        };
        sh.stop_row(row, Some(grace)).await
    }

    pub async fn status(&self, id: &InstanceId) -> Result<Status> {
        let row = self.sh.held(id).await?;
        self.sh.status_of(&row, None).await
    }

    pub async fn list(&self) -> Result<Vec<ListedInstance>> {
        let sh = &self.sh;
        let rows = sh.records.list(Some(&sh.cfg.backend), true).await?;
        let pods = match sh.cluster.list(&sh.cfg.installation, &sh.cfg.backend).await {
            Ok(l) if l.complete => Some(
                l.pods
                    .into_iter()
                    .map(|p| (p.name.clone(), p))
                    .collect::<HashMap<_, _>>(),
            ),
            _ => None,
        };
        let mut out = Vec::new();
        // A build's pod and a maintenance pod are no instances.
        for row in rows.into_iter().filter(|r| r.kind == RemoteKind::Instance) {
            // A row that is not this Hub's to hold is not listed. A row
            // that cannot be read is another matter: leaving it out would
            // say its instance is not there, so the list fails instead.
            let row = match sh.held(&row.id).await {
                Ok(row) => row,
                Err(e) if e.code == ErrorCode::InstanceLost => continue,
                Err(e) => return Err(e),
            };
            let status = sh.status_of(&row, pods.as_ref()).await?;
            out.push(ListedInstance {
                instance: crate::backend::InstanceRef::new(row.id.clone()),
                metadata: Some(InstanceMetadata {
                    instance_id: row.id.clone(),
                    space_id: row.space_id,
                    version_id: row.version_id,
                    spec_hash: row.spec_hash.clone(),
                    started_at: row.started_at,
                    user_id: row.bound_user_id,
                }),
                status,
            });
        }
        Ok(out)
    }

    /// The units of this backend with a Hub socket that are this
    /// process's, for a relayed Hub socket after a restart of the Hub:
    /// open rows of instances and runs that it holds (its member and its
    /// epoch), and of runs that it takes at their first use (its member
    /// with an earlier epoch, or an earlier member of its node that is
    /// gone; see `held`). An instance's row is taken again by
    /// [`Remote::list`], which the Hub's adoption calls first; a run's is taken only by what takes the run
    /// up, after the Hub's start adopted the units, and its socket is
    /// served from then on ([`Streams::on_taken`]). Which runs are adopted
    /// is the Hub's: those its start takes up. Not a build's or a
    /// maintenance pod's.
    pub async fn held_instances(&self) -> Result<Vec<InstanceId>> {
        let sh = &self.sh;
        let epoch = sh.epoch().await?;
        let mut out = Vec::new();
        for row in sh.records.list(Some(&sh.cfg.backend), true).await? {
            if row.state != RemoteState::Closed && sh.is_or_becomes_mine(&row, epoch).await {
                out.push(row.id);
            }
        }
        Ok(out)
    }

    /// Whether this process holds the open row of the instance or run
    /// `id` now (its member and its epoch), read once: nothing is taken
    /// and no connection is made. A run's row that it would take is not
    /// held: it is taken by what takes the run up, and
    /// [`Streams::on_taken`] is told then.
    pub async fn holds(&self, id: &InstanceId) -> Result<bool> {
        let sh = &self.sh;
        let Some(row) = sh.records.get(id).await? else {
            return Ok(false);
        };
        if row.backend != sh.cfg.backend
            || row.state == RemoteState::Closed
            || !matches!(row.kind, RemoteKind::Instance | RemoteKind::Run)
        {
            return Ok(false);
        }
        let epoch = sh.epoch().await?;
        Ok(sh.is_mine(&row, epoch))
    }

    pub async fn probe(&self, id: &InstanceId, check: &Check) -> ProbeResult {
        let sh = &self.sh;
        let row = match sh.held(id).await {
            Ok(r) => r,
            Err(e) => return ProbeResult::Failed(e.to_string()),
        };
        let link = match sh.link_for(&row).await {
            Ok(l) => l,
            Err(e) => return ProbeResult::Failed(e.to_string()),
        };
        let stream = match sh.relay(&row, link).await {
            Ok(s) => s,
            Err(e) => return ProbeResult::Failed(e.to_string()),
        };
        let result = crate::probe::probe_connection(stream, check).await;
        if result.passed() && row.state == RemoteState::Starting {
            // `starting` becomes `ready`, and no other state does.
            let _ = sh.change(&row, RemoteChange::Ready).await;
        }
        result
    }

    pub async fn connect(&self, id: &InstanceId) -> Result<BoxStream> {
        let sh = &self.sh;
        let row = sh.held(id).await?;
        let link = sh.link_for(&row).await?;
        sh.relay(&row, link)
            .await
            .map_err(|e| unavailable(format!("a stream to the agent: {e}")))
    }

    pub async fn logs(&self, id: &InstanceId, from: u64, follow: bool) -> Result<LogStream> {
        let sh = &self.sh;
        match sh.records.get(id).await? {
            Some(r) if r.backend == sh.cfg.backend => {
                Ok(crate::logs::read((sh.log_file)(id), from, follow))
            }
            _ => Err(lost(id)),
        }
    }

    /// Where the log of an instance of this backend is, for a kind that
    /// reads it its own way. An instance of no row here is lost.
    pub async fn log_place(&self, id: &InstanceId) -> Result<PathBuf> {
        let sh = &self.sh;
        match sh.records.get(id).await? {
            Some(r) if r.backend == sh.cfg.backend => Ok((sh.log_file)(id)),
            _ => Err(lost(id)),
        }
    }

    /// One request to the agent of a pod this Hub holds, on its current
    /// connection, answered within `within` (the finishing of §5).
    pub async fn request(&self, id: &InstanceId, msg: Value, within: Duration) -> Result<Msg> {
        let sh = &self.sh;
        let row = sh.held(id).await?;
        let link = sh.link_for(&row).await?;
        link.request(msg, within)
            .await
            .map_err(|e| unavailable(format!("the agent did not answer: {e}")))
    }

    /// Writes the result of a finishing into the pod's row (§5, C30):
    /// before the pod or any directory is deleted. `false` when the row
    /// holds a result already, or is closed.
    pub async fn record_finish(&self, id: &InstanceId, result: &str) -> Result<bool> {
        let sh = &self.sh;
        let row = sh.held(id).await?;
        sh.change(
            &row,
            RemoteChange::Finished {
                result: result.to_owned(),
            },
        )
        .await
    }

    /// Writes that the pod is being ended for `code`, before it is
    /// stopped (record first, §6): the row is closed with that reason
    /// whatever stops the pod afterwards, and the agent is not asked to
    /// stop its workload. `false` when nothing was written (the row is
    /// closed, being stopped already, or another holder's).
    pub async fn record_ending(
        &self,
        id: &InstanceId,
        code: &'static str,
        detail: &str,
    ) -> Result<bool> {
        let sh = &self.sh;
        let row = sh.held(id).await?;
        Ok(sh.record_failing(&row, &why(code, detail)).await)
    }

    /// Stores the application's end as the cluster reports it (C31): the
    /// first one stored stays. `false` when nothing was written.
    pub async fn record_exit(&self, id: &InstanceId, code: i64, exit_reason: &str) -> Result<bool> {
        let sh = &self.sh;
        let row = sh.held(id).await?;
        sh.change(
            &row,
            RemoteChange::Exit {
                code,
                reason: brief(exit_reason, BRIEF),
            },
        )
        .await
    }

    /// Whether the pod of `id` is shown gone by a fresh `get` (C18): the
    /// cluster has no pod of its name, or the pod of that name is not the
    /// one its row knows (another pod that took the name is not the old
    /// one). A row that knows no pod's UID proves nothing of a pod that
    /// is there. That a delete call returned says nothing: a pod in its
    /// grace, or on a node that does not answer, is still there and may
    /// still write.
    pub async fn shown_gone(&self, id: &InstanceId) -> Result<bool> {
        let sh = &self.sh;
        let name = super::cluster::pod_name(id.as_str());
        let pod = sh
            .cluster
            .get(&name)
            .await
            .map_err(|e| unavailable(e.to_string()))?;
        let Some(pod) = pod else {
            return Ok(true);
        };
        Ok(match sh.records.get(id).await? {
            Some(row) if row.backend == sh.cfg.backend => {
                row.pod_uid.as_deref().is_some_and(|uid| uid != pod.uid)
            }
            _ => false,
        })
    }

    /// The streams the agent of a pod opens by itself (a build's
    /// connections to the package proxy), from its current connection:
    /// given once for each connection, `None` after.
    pub async fn incoming(&self, id: &InstanceId) -> Result<Option<super::link::IncomingStreams>> {
        self.streams().incoming(id).await
    }

    /// [`Remote::incoming`] for a task of its own, which cannot borrow
    /// the machine.
    pub fn streams(&self) -> Streams {
        Streams {
            sh: self.sh.clone(),
        }
    }

    /// Finding pods again (§6, C33, C35). Called at start and every
    /// minute; also by tests, which shorten the waits.
    pub async fn settle(&self) -> Result<()> {
        self.sh.settle().await
    }
}

impl Shared {
    /// Ends an instance whose start failed, and gives the error the start
    /// returns: the reason's code decides the error's.
    async fn abort(&self, row: &RemoteInstance, code: &'static str, detail: &str) -> Error {
        // The detail reaches the row and whoever asked for the start: it
        // names no path of the Hub's volume (C39).
        let detail = match &self.cfg.volume_root {
            Some(root) => without_volume_paths(detail, root),
            None => detail.to_owned(),
        };
        let reason = why(code, &detail);
        self.fail(row, &reason).await;
        reason_error(reason.code, &reason.detail)
    }

    /// Stands down for good (C96 (2)): from now on no pod is made or
    /// deleted on this backend, and `admin status` says why. The first
    /// row that made it stand down is the one it names.
    fn halt(&self, row: &RemoteInstance) {
        let mut stood = lock(&self.stood_down);
        if stood.is_none() {
            let text = stood_down_text(&self.cfg.backend, row.id.as_str());
            tracing::error!(instance = %row.id, backend = %self.cfg.backend, "{text}");
            *stood = Some(text);
        }
    }

    /// `agent.epoch_lower` at a start (C32). A pod this start has just
    /// made has seen no holder but this one: while the row is still this
    /// process's, whoever showed its agent a higher epoch was no holder,
    /// and the pod is deleted and the row closed rather than left to run
    /// unheld. A row that has moved is its new holder's.
    async fn fenced_at_start(&self, row: &RemoteInstance, detail: &str) -> Error {
        let mine = match (self.records.get(&row.id).await, self.epoch().await) {
            (Ok(Some(r)), Ok(epoch)) => r.state != RemoteState::Closed && self.is_mine(&r, epoch),
            _ => false,
        };
        if mine && self.cfg.stand_down {
            // C96 (2): nothing is ended or deleted; see `epoch_lower`.
            self.halt(row);
            Error::new(
                ErrorCode::InstanceLost,
                brief(&stood_down_text(&self.cfg.backend, row.id.as_str()), BRIEF),
            )
        } else if mine {
            self.abort(row, reason::EPOCH_AHEAD, detail).await
        } else {
            Error::new(ErrorCode::InstanceLost, brief(detail, BRIEF))
        }
    }

    /// A `relay` stream on the instance's connection. A connection that
    /// was replaced or closed between the moment it was given and the
    /// stream's opening is not the caller's failure: once more, on the
    /// connection that is current now.
    async fn relay(
        self: &Arc<Self>,
        row: &RemoteInstance,
        link: Arc<AgentLink>,
    ) -> std::io::Result<BoxStream> {
        match link.open_relay().await {
            Ok(s) => Ok(s),
            Err(first) => {
                let Ok(current) = self.link_for(row).await else {
                    return Err(first);
                };
                current.open_relay().await
            }
        }
    }

    async fn status_of(
        &self,
        row: &RemoteInstance,
        pods: Option<&HashMap<String, Pod>>,
    ) -> Result<Status> {
        let name = super::cluster::pod_name(row.id.as_str());
        let pod = match pods {
            Some(map) => map.get(&name).cloned(),
            None => self
                .cluster
                .get(&name)
                .await
                .map_err(|e| unavailable(e.to_string()))?,
        };
        let stopping = row.state == RemoteState::Stopping;
        // A row is written before its pod is asked for (§6 step 1): one
        // that is `creating` and knows no pod yet has none to be lost,
        // for as long as finding pods again would not close it either.
        let since = row.asked_at.unwrap_or(row.started_at);
        let not_made_yet = row.state == RemoteState::Creating
            && row.pod_uid.is_none()
            && now_ms() - since <= self.cfg.no_pod_grace.as_millis() as i64;
        Ok(match pod {
            None if not_made_yet => Status::Starting,
            None => Status::Exited {
                code: None,
                reason: ExitReason::Lost,
            },
            Some(p) => match &p.terminated {
                Some(t) => exit_status(t, stopping),
                None if row.state == RemoteState::Ready => Status::Running,
                None => Status::Starting,
            },
        })
    }

    async fn stop_row(
        self: &Arc<Self>,
        row: RemoteInstance,
        grace: Option<Duration>,
    ) -> Result<()> {
        if row.state != RemoteState::Stopping {
            let stopping = RemoteChange::Stopping {
                reason: None,
                detail: None,
            };
            if !self.change(&row, stopping).await? {
                // Not written: closed meanwhile (stopped already), being
                // stopped by another task (which this one joins), or no
                // longer ours.
                match self.records.get(&row.id).await? {
                    None => return Ok(()),
                    Some(r) if r.state == RemoteState::Closed => return Ok(()),
                    Some(r)
                        if r.state == RemoteState::Stopping
                            && r.member_id == row.member_id
                            && r.owner_epoch == row.owner_epoch => {}
                    Some(_) => return Err(unavailable("the row is no longer ours")),
                }
            }
        }
        self.crash_check(CrashPoint::AfterStopping)?;
        let name = super::cluster::pod_name(row.id.as_str());
        let mut acked = false;
        // The agent is asked only when it was ever accepted (before that
        // it has no workload to stop) and when the instance is not being
        // ended for a reason (its pod is then not asked anything).
        let ask = row.cert_fingerprint.is_some() && row.reason.is_none();
        if let Some(grace) = grace.filter(|_| ask) {
            // C89: a stop is asked only while `hub.lock` is confirmed;
            // without it nothing of the stop is done, and it is asked
            // again.
            if let Some(Err(shut)) = self.cfg.fence.as_ref().map(|f| f.check()) {
                return Err(unavailable(shut.to_string()));
            }
            let link = self.current_link(&row).await;
            if let Some(link) = link {
                let wait = grace + self.cfg.stop_extra;
                let msg = json!({"type": "stop", "grace_ms": grace.as_millis() as u64});
                // The link asks the gate again right before the bytes are
                // written, after the wait for the connection above.
                match link.request(msg, wait).await {
                    Ok(m) if m.get("type").and_then(Value::as_str) == Some("stop_result") => {
                        acked = true;
                    }
                    Err(e @ LinkError::Shut(_)) => return Err(unavailable(e.to_string())),
                    _ => {}
                }
            }
        }
        self.crash_check(CrashPoint::AfterAgentStop)?;
        // The exit from the cluster's status (C31); the launcher's end is
        // seen a moment after its answer.
        let mut terminated = None;
        let until = Instant::now()
            + if acked {
                Duration::from_secs(5)
            } else {
                Duration::ZERO
            };
        loop {
            match self.cluster.get(&name).await {
                Ok(Some(p)) => {
                    if let Some(t) = p.terminated {
                        terminated = Some(t);
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => return Err(unavailable(e.to_string())),
            }
            if Instant::now() >= until {
                break;
            }
            tokio::time::sleep(self.cfg.poll).await;
        }
        if let Some(t) = &terminated {
            let exit = RemoteChange::Exit {
                code: t.code,
                reason: brief(&t.reason, BRIEF),
            };
            let _ = self.change(&row, exit).await;
        }
        self.crash_check(CrashPoint::AfterExitStored)?;
        // A reason the row was given when it began to be ended stays.
        self.end_pod(&row, &why(reason::STOPPED, ""), None).await
    }

    /// The instance's open connection, if one is made within a short wait.
    async fn current_link(self: &Arc<Self>, row: &RemoteInstance) -> Option<Arc<AgentLink>> {
        self.ensure_conn(row);
        let conn = self.conn(&row.id)?;
        let mut rx = conn.link.subscribe();
        let wait = (self.cfg.connect_wait).min(Duration::from_secs(3));
        let _ = tokio::time::timeout(wait, async {
            loop {
                if rx.borrow().as_ref().is_some_and(|l| !l.is_closed()) {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        let current = conn.link.borrow().clone();
        current.filter(|l| !l.is_closed())
    }

    async fn settle(self: &Arc<Self>) -> Result<()> {
        let list = match self
            .cluster
            .list(&self.cfg.installation, &self.cfg.backend)
            .await
        {
            Ok(l) if l.complete => l,
            // Unknown: nothing is closed, replaced or deleted.
            _ => return Ok(()),
        };
        let pods: HashMap<String, Pod> =
            list.pods.into_iter().map(|p| (p.name.clone(), p)).collect();
        // A list that was not complete returned above and leaves the
        // snapshot of the last complete one, with its own time.
        *lock(&self.seen) = Arc::new(PodsSeen {
            at_ms: Some(now_ms()),
            pods: pods
                .iter()
                .map(|(name, pod)| (name.clone(), PodSeen::of(pod)))
                .collect(),
        });
        let all = self.records.list(Some(&self.cfg.backend), false).await?;
        for row in all.iter().filter(|r| r.state != RemoteState::Closed) {
            let Ok(row) = self.held(&row.id).await else {
                continue;
            };
            let name = super::cluster::pod_name(row.id.as_str());
            match pods.get(&name) {
                Some(pod) => {
                    if row.pod_uid.as_deref().is_some_and(|u| u != pod.uid) {
                        let _ = self.cluster.delete(&name, Some(&pod.uid)).await;
                        self.close_row(&row, &why(reason::POD_GONE, ""), None, None)
                            .await;
                        continue;
                    }
                    // A row without `pod_uid` is of a start that stopped
                    // between the create call and its record (§6 step 2):
                    // the row never knew which pod it got, so there is no
                    // UID to hold the pod to, and the pod of the row's
                    // name is taken as its own on its labels alone. What
                    // tells it from a pod that took the name is the
                    // comparison with what the row says was sent, at the
                    // connection that follows (C28): by its spec only.
                    let mut r = row.clone();
                    if r.pod_uid.is_none() || (r.address.is_none() && pod.address.is_some()) {
                        let found = RemoteChange::Pod {
                            uid: Some(pod.uid.clone()),
                            address: r
                                .address
                                .is_none()
                                .then(|| pod.address.map(|a| a.to_string()))
                                .flatten(),
                        };
                        if matches!(self.change(&r, found).await, Ok(true)) {
                            r.pod_uid.get_or_insert_with(|| pod.uid.clone());
                            if r.address.is_none() {
                                r.address = pod.address.map(|a| a.to_string());
                            }
                        }
                    }
                    if r.state == RemoteState::Stopping {
                        // A stop, or an end for a reason, that was begun
                        // and not finished: the pod is deleted and the row
                        // closed with the reason it has.
                        let _ = self.stop_row(r, None).await;
                    }
                }
                None => {
                    // By `get` too, not only by the list (§6).
                    match self.cluster.get(&name).await {
                        Ok(None) => {}
                        _ => continue,
                    }
                    let since = row.asked_at.unwrap_or(row.started_at);
                    let old = now_ms() - since > self.cfg.no_pod_grace.as_millis() as i64;
                    let stopping = row.state == RemoteState::Stopping;
                    if old || stopping {
                        let code = if stopping {
                            reason::STOPPED
                        } else {
                            reason::POD_GONE
                        };
                        self.close_row(&row, &why(code, ""), None, None).await;
                    }
                }
            }
        }
        self.sweep(&all, &pods).await;
        let _ = self
            .records
            .delete_ended(now_ms() - self.cfg.keep_closed.as_millis() as i64)
            .await;
        Ok(())
    }

    /// The gate, judged once at the first complete list after the start
    /// (C35). It opens when the database is known to be the right one, by
    /// its record of the clean stop of the Hub that ran before or by the
    /// operator's word in its place, and every pod of the list has a row
    /// or was left by the operator. The operator's word does not stand in
    /// for the second condition: a database restored from a backup taken
    /// after the operator's command lacks the rows of the pods started
    /// since. Otherwise the gate is shut for as long as this process
    /// lives, and says which pods it found without a row.
    fn judge_gate(&self, all: &[RemoteInstance], pods: &HashMap<String, Pod>) -> bool {
        let mut gate = lock(&self.gate);
        if *gate != SweepGate::Waiting {
            return *gate == SweepGate::Open;
        }
        let start = &self.cfg.sweep_start;
        // A pod the cluster is already deleting is not judged: the
        // operator's command stops pods and returns while they still end,
        // and a Hub started right after it would shut the gate over them.
        // Such a pod is going whatever the gate says.
        let listed: Vec<Pod> = pods.values().filter(|p| !p.deleting).cloned().collect();
        let mut unknown = unknown_pods(&listed, all, &start.left);
        // A new database held no row at the start, so a row now is one
        // this process made, and every other pod of the installation was
        // there before it: such a pod counts, also one the cluster is
        // deleting.
        let all_pods: Vec<Pod> = pods.values().cloned().collect();
        let before = unknown_pods(&all_pods, all, &[]);
        let new_and_empty = start.fresh && before.is_empty();
        let why = if !start.clean_stop && !start.allowed && start.fresh && !new_and_empty {
            unknown = before;
            Some(
                "the database is new to this backend and the first complete list after the \
                 start held pods with this Hub's labels: a database put in place of another \
                 lacks the rows of pods that run"
                    .to_owned(),
            )
        } else if !start.clean_stop && !start.allowed && !new_and_empty {
            Some(
                "the database does not record the clean stop of the Hub that ran before this \
                 one: it may be a restored or copied database, which lacks the rows of pods \
                 that run"
                    .to_owned(),
            )
        } else if !unknown.is_empty() {
            Some(
                "the first complete list after the start held pods with this Hub's labels \
                 and no row"
                    .to_owned(),
            )
        } else {
            None
        };
        *gate = match why {
            None => SweepGate::Open,
            Some(why) => {
                let names: Vec<&str> = unknown.iter().map(|p| p.name.as_str()).collect();
                tracing::warn!(
                    backend = %self.cfg.backend,
                    unknown = %names.join(", "),
                    "pods without a row are not deleted: {why}. To turn the sweep on, {}",
                    sweep_commands(&self.cfg.backend)
                );
                SweepGate::Shut { why, unknown }
            }
        };
        *gate == SweepGate::Open
    }

    /// Pods with the Hub's labels and no row, by two complete lists some
    /// time apart (C35): the one deletion that depends on a list. It is
    /// behind [`RemoteConfig::sweep_orphans`] and the gate
    /// ([`Shared::judge_gate`]); a pod the operator chose to leave is
    /// never deleted here.
    async fn sweep(&self, all: &[RemoteInstance], pods: &HashMap<String, Pod>) {
        if !self.cfg.sweep_orphans || !self.judge_gate(all, pods) {
            return;
        }
        let mut seen: HashMap<String, (String, Instant)> = HashMap::new();
        let known: std::collections::HashSet<String> = all
            .iter()
            .filter(|r| r.state != RemoteState::Closed)
            .map(|r| super::cluster::pod_name(r.id.as_str()))
            .collect();
        for pod in pods.values() {
            if known.contains(&pod.name) || self.cfg.sweep_start.left.contains(&pod.uid) {
                continue;
            }
            // A check pod has no row by design (C46): the kind's own
            // housekeeping deletes one that is past its time.
            if crate::kubernetes::probes::is_check_pod(pod) {
                continue;
            }
            // A row of another state of ours is not an orphan's.
            let old = now_ms() - pod.created_ms > self.cfg.orphan_age.as_millis() as i64;
            if !old {
                continue;
            }
            let first = lock(&self.orphans)
                .get(&pod.name)
                .filter(|(uid, _)| *uid == pod.uid)
                .map(|(_, t)| *t);
            match first {
                Some(t) if t.elapsed() >= self.cfg.orphan_gap => {
                    tracing::warn!(
                        backend = %self.cfg.backend,
                        pod = %pod.name,
                        uid = %pod.uid,
                        "a pod with this Hub's labels and no row is deleted"
                    );
                    let _ = self.cluster.delete(&pod.name, Some(&pod.uid)).await;
                }
                Some(t) => {
                    seen.insert(pod.name.clone(), (pod.uid.clone(), t));
                }
                None => {
                    seen.insert(pod.name.clone(), (pod.uid.clone(), Instant::now()));
                }
            }
        }
        *lock(&self.orphans) = seen;
    }
}

/// The reason of §6 a start fails with when the cluster ended the pod as
/// a whole before its agent answered; `None` for a pod that exceeded its
/// own memory or storage, which is the instance's own end and no fault
/// of a node. What the cluster's table has no reason for is not charged
/// to the instance.
fn start_failure(failure: &PodFailure) -> Option<&'static str> {
    match (failure_reason(failure), failure) {
        (Some(code), _) => Some(code),
        (None, PodFailure::OverOwnLimit(_)) => None,
        (None, _) => Some(reason::RUNTIME_UNAVAILABLE),
    }
}

fn stopped_meanwhile(id: &InstanceId) -> Error {
    Error::new(
        ErrorCode::InstanceLost,
        format!("instance {id} was stopped while it started"),
    )
}

/// How a pod differs from the one that was sent and admitted (C28), if it
/// does: another pod of its name, or a field that is not as it was sent.
fn differs_from(
    cluster: &dyn Cluster,
    pod: &Pod,
    uid: Option<&str>,
    sent: &Sent,
) -> Option<String> {
    if uid.is_some_and(|u| u != pod.uid) {
        return Some("the pod was replaced by another of its name".to_owned());
    }
    let differs = cluster.differences(&sent.pod, pod);
    (!differs.is_empty()).then(|| {
        format!(
            "the pod differs from the one that was sent: {}",
            differs.join("; ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the Hub keeps of a pod it listed: the phase and the restarts
    /// of the cluster's own object, added over its containers, and the
    /// node; control characters and length are cut off words of the
    /// cluster.
    #[test]
    fn a_listed_pod_is_kept_as_its_phase_its_restarts_and_its_node() {
        let object = json!({
            "metadata": {"name": "openseat-pod-k3v7abcd2345", "uid": "u-1",
                "creationTimestamp": "2026-12-05T10:00:00Z", "labels": {}},
            "spec": {"nodeName": "worker\u{7}-1", "containers": [{"name": "app"}]},
            "status": {"phase": "Running",
                "initContainerStatuses": [{"name": "i", "restartCount": 1}],
                "containerStatuses": [{"name": "app", "restartCount": 2},
                                      {"name": "agent", "restartCount": 3}]}
        });
        let pod = crate::kubernetes::mapping::pod_of(&object, 7000).unwrap();
        let seen = PodSeen::of(&pod);
        assert_eq!(seen.name, "openseat-pod-k3v7abcd2345");
        assert_eq!(
            (seen.phase.as_deref(), seen.restarts),
            (Some("Running"), Some(6))
        );
        assert_eq!(seen.node.as_deref(), Some("worker-1"));
        assert!(seen.created_ms > 0);
        let bare = json!({"metadata": {"name": "p", "uid": "u"}, "spec": {}, "status": {}});
        let pending = PodSeen::of(&crate::kubernetes::mapping::pod_of(&bare, 7000).unwrap());
        assert_eq!(
            (pending.phase, pending.restarts, pending.node),
            (None, None, None)
        );
    }

    /// [6.2-B, L3] The Hub asks for the Hub socket only of an agent whose
    /// report offers one; an agent of an earlier release is not asked, the
    /// unit is not told of a socket, and its version is given for the
    /// warning. A unit without a Hub socket asks for none.
    #[test]
    fn the_hub_socket_is_asked_for_only_of_an_agent_that_offers_one() {
        let entries = || {
            vec![
                json!({"name": HUB_SOCKET_ENV, "value": "L3J1bi9odWIuc29jaw=="}),
                json!({"name": "OTHER", "value": "eA=="}),
            ]
        };
        let report = |v: Value| v.as_object().unwrap().clone();
        let offers =
            report(json!({"type": "report", "agent_version": "9.9.9", "hub_socket": true}));
        let earlier = report(json!({"type": "report", "agent_version": "0.1.0"}));

        let (env, without) = env_message(entries(), true, &offers);
        assert_eq!(env["hub_socket"], true);
        assert_eq!(env["entries"].as_array().unwrap().len(), 2);
        assert_eq!(without, None);

        let (env, without) = env_message(entries(), true, &earlier);
        assert!(env.get("hub_socket").is_none(), "{env}");
        let names: Vec<&str> = env["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["OTHER"]);
        assert_eq!(without.as_deref(), Some("0.1.0"));

        let (env, without) = env_message(
            vec![json!({"name": "OTHER", "value": "eA=="})],
            false,
            &offers,
        );
        assert!(env.get("hub_socket").is_none(), "{env}");
        assert_eq!(without, None);
    }

    #[test]
    fn every_error_code_of_the_agent_has_its_consequence() {
        assert_eq!(agent_fault(proto::ERR_EPOCH_LOWER), AgentFault::Superseded);
        assert_eq!(
            agent_fault(proto::ERR_LAUNCHER_MISSING),
            AgentFault::Ends(reason::RUNTIME_UNAVAILABLE)
        );
        assert_eq!(
            agent_fault(proto::ERR_VERSION),
            AgentFault::Ends(reason::RUNTIME_UNAVAILABLE)
        );
        for code in [
            proto::ERR_WRONG_INSTANCE,
            proto::ERR_BAD_MESSAGE,
            proto::ERR_NOT_READY,
            proto::ERR_FINISH_FAILED,
            "agent.something_new",
        ] {
            assert_eq!(agent_fault(code), AgentFault::Refusal, "{code}");
        }
    }

    #[test]
    fn an_exec_format_error_is_the_wrong_platform_and_a_start_fault_is_the_runtimes() {
        assert_eq!(exec_failure("ENOEXEC"), Some(reason::IMAGE_WRONG_PLATFORM));
        assert_eq!(exec_failure("ESTART"), Some(reason::RUNTIME_UNAVAILABLE));
        assert_eq!(
            exec_failure("ESTARTTIMEOUT"),
            Some(reason::RUNTIME_UNAVAILABLE)
        );
        assert_eq!(exec_failure("ENOENT"), None);
        assert_eq!(exec_failure("EACCES"), None);
    }

    /// The code is compared as it is; what was seen is beside it and is
    /// no part of it, however it reads.
    #[test]
    fn a_reason_is_its_code_and_the_detail_is_beside_it() {
        let listener = why(reason::LISTENER_EXPOSED, "backend.stopped: port 9");
        assert_eq!(listener.code, "backend.listener_exposed");
        assert!(reason::counts_as_crash(listener.code));
        let image = why(reason::IMAGE_MISSING, "backend.listener_exposed");
        assert!(!reason::counts_as_crash(image.code));
        assert_eq!(
            reason_error(image.code, &image.detail).code,
            ErrorCode::BackendImageMissing
        );
        // An agent's text is cut and loses its control characters.
        let long = why(reason::RUNTIME_UNAVAILABLE, "x\n".repeat(4000));
        assert!(long.detail.len() <= BRIEF);
        assert!(!long.detail.contains('\n'));
    }

    /// §6's table: each reason has an error code of its own, whose text
    /// is the reason.
    #[test]
    fn every_reason_of_section_6_has_its_own_error_code() {
        for why in [
            reason::NO_CAPACITY,
            reason::IMAGE_MISSING,
            reason::FORBIDDEN,
            reason::POD_MUTATED,
            reason::IMAGE_WRONG_PLATFORM,
            reason::IMAGE_CHANGED,
            reason::VOLUME_MISMATCH,
            reason::RUNTIME_UNAVAILABLE,
            reason::LISTENER_EXPOSED,
            reason::POD_EVICTED,
            reason::POD_GONE,
            reason::START_INTERRUPTED,
            reason::AUTHORITY_ROTATED,
            reason::EPOCH_AHEAD,
        ] {
            assert_eq!(reason_code(why).as_str(), why);
        }
        assert_eq!(
            reason_code(reason::STOPPED),
            ErrorCode::BackendRuntimeUnavailable
        );
    }

    #[test]
    fn only_a_short_list_of_fingerprints_is_heard_as_the_agents_authorities() {
        let msg = |v: Value| match json!({ "authorities": v }) {
            Value::Object(m) => m,
            _ => unreachable!(),
        };
        let (a, b) = ("a".repeat(64), "0123456789abcdef".repeat(4));
        assert_eq!(authorities_in(&Msg::new()).unwrap(), None);
        assert_eq!(
            authorities_in(&msg(json!([b, a, b]))).unwrap(),
            Some(vec![b.clone(), a.clone()])
        );
        assert_eq!(authorities_in(&msg(json!([]))).unwrap(), Some(Vec::new()));
        for bad in [
            json!("x"),
            json!(null),
            json!([7]),
            json!([""]),
            json!([&a[..63]]),
            json!([format!("{a}0")]),
            json!([a.to_uppercase()]),
            json!([format!("{},{}", &a[..31], &a[..32])]),
            json!([format!("{}\n", &a[..63])]),
            json!([format!("{}g", &a[..63])]),
            json!(vec![a.clone(); MAX_AUTHORITIES + 1]),
        ] {
            assert!(
                matches!(
                    authorities_in(&msg(bad.clone())),
                    Err(LinkError::Protocol(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn only_what_the_hub_gave_is_written_of_what_an_agent_holds() {
        let f = |c: &str| c.repeat(64);
        let held = [f("a"), f("b"), f("c")];
        assert_eq!(
            given(&held, &[f("a")], &[f("b"), f("d")]),
            vec![f("a"), f("b")]
        );
    }

    #[test]
    fn only_an_exposed_listener_counts_as_a_crash() {
        assert!(reason::counts_as_crash(reason::LISTENER_EXPOSED));
        for r in [
            reason::NO_CAPACITY,
            reason::IMAGE_MISSING,
            reason::FORBIDDEN,
            reason::POD_MUTATED,
            reason::IMAGE_WRONG_PLATFORM,
            reason::VOLUME_MISMATCH,
            reason::RUNTIME_UNAVAILABLE,
            reason::POD_EVICTED,
            reason::START_INTERRUPTED,
        ] {
            assert!(!reason::counts_as_crash(r), "{r}");
        }
    }

    /// From the review of 6.4-C: a pod's one-time value is never one of
    /// zeros or of a part of the bits. A fault of the kernel's source, or
    /// a read that gives nothing, is refused; reads cut short are read on
    /// to the end, and an interruption is asked again.
    #[test]
    fn a_one_time_value_is_refused_when_the_kernel_gives_too_few_random_bytes() {
        use std::io::{Error, ErrorKind};
        let refused = one_time_value_from(|_| Err(Error::other("no entropy"))).unwrap_err();
        assert!(refused.to_string().contains("no entropy"), "{refused}");
        let mut calls = 0;
        let refused = one_time_value_from(|buf| {
            calls += 1;
            if calls == 1 {
                buf.get_mut(..5).unwrap().fill(0xab);
                Ok(5)
            } else {
                Ok(0)
            }
        })
        .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::UnexpectedEof);

        let mut next = 0u8;
        let mut interrupted = false;
        let value = one_time_value_from(|buf| {
            if !interrupted {
                interrupted = true;
                return Err(Error::from(ErrorKind::Interrupted));
            }
            let n = buf.len().min(3);
            for b in buf.iter_mut().take(n) {
                next += 1;
                *b = next;
            }
            Ok(n)
        })
        .unwrap();
        assert_eq!(value, "0102030405060708090a0b0c0d0e0f10");
        let made = one_time_value().unwrap();
        assert_eq!(made.len(), 32);
        assert_ne!(made, "0".repeat(32));
    }
}
