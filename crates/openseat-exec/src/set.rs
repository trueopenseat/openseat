//! The Hub's backends by name, and the routing of every operation to one
//! of them.
//!
//! Which backend an operation is for is read, at each call, from what the
//! store records ([`Records`]): a space's backend, a version's, a run's
//! (its version's) and an environment's, and each backend's state. No map
//! of spaces is kept here.
//!
//! The only memory of this node is which backend runs an instance here,
//! since an instance id is a fact of the node, not of the store. It is
//! decided once, by the instance's version when it is started, or by the
//! backend that lists it after a restart, and never changed. A Hub socket
//! directory is routed by the version too, since it must be where the
//! unit runs, and is remembered apart: it never decides where an instance
//! runs. An instance is forgotten once it was stopped or its run removed;
//! the last few thousand forgotten are still found, so that a second stop
//! reaches the same backend.
//!
//! Environments are routed here as well: planning, resolving and
//! discarding by the space's backend, checking and removing by the
//! environment's record. Nobody needs a kind's `Environments` but through
//! this set.
//!
//! Nothing falls through: a name that is not configured answers `Missing`,
//! something recorded on no backend answers `Unassigned`, an instance this
//! node does not know answers `instance.lost`, and no operation ever tries
//! another backend instead. Operations that start or prepare something
//! refuse a `stopped` backend; those that stop, list, read or remove work
//! on every backend.

use crate::backend::{
    BoxFuture, BoxStream, Capabilities, Capacity, Check, DynBackend, EnvironmentRef,
    EnvironmentSpec, Environments, FoundImage, HubSocketPlace, ImageUse, InstanceRef,
    ListedInstance, LogSink, MadeVolume, ProbeResult, Protection, ReplaceCheck, RunRef, Status,
    VolumeSupport, VolumeUse, Work, unknown_instance,
};
use crate::env::{ResolveRequest, Resolved};
use crate::error::Error as BackendError;
use crate::logs::LogStream;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{BuildId, InstanceId, RunId, SpaceId, VersionId, VolumeId};
use openseat_types::plan::{EnvironmentPlan, PlanStep};
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// How many forgotten instances are still found.
const FORGOTTEN: usize = 4096;

/// A backend's state as the store records it: the API's own type.
pub use openseat_types::api::backends::BackendState;
/// A container-side id as the records hold it.
pub use openseat_types::podman::StoredUid;

/// What the store records about backends. Implemented over the store by
/// the deployer; [`MemoryRecords`] keeps it in memory for tests.
pub trait Records: Send + Sync + 'static {
    /// The backend recorded for a space, if any.
    fn space(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<String>>>;
    /// Records `name` for a space that has no backend yet, and answers
    /// what is recorded then, which may be another name. Must be atomic:
    /// written only where nothing is recorded, then read, in one step, so
    /// that two choices at once cannot both win.
    fn record_space<'a>(&'a self, space: SpaceId, name: &'a str) -> BoxFuture<'a, Result<String>>;
    /// The backend recorded for a version, if any.
    fn version(&self, version: VersionId) -> BoxFuture<'_, Result<Option<String>>>;
    /// The backend of a run: its version's.
    fn run(&self, run: RunId) -> BoxFuture<'_, Result<Option<String>>>;
    /// The backend recorded for an environment, by its key.
    fn environment<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>>;
    /// A backend's state. `None`: not recorded, which is taken as open.
    fn state<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<BackendState>>>;

    /// Whether a generation is still that of a space's cache of Rust builds.
    /// Without it no backend keeps a `target` directory.
    fn still_current(&self) -> Option<crate::env::StillCurrent> {
        None
    }

    /// The space's container-side id (stage 4.3, C76, C125(1)), if it has
    /// one: while the space exists, and after its deletion while the id is
    /// being released. A request-not-found error when the space does not
    /// exist and holds no id being released. Unsupported unless the
    /// records keep ids.
    fn container_uid(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<u32>>> {
        let _ = space;
        Box::pin(async {
            Err(crate::error::unsupported_here(
                "these records keep no container-side ids",
            ))
        })
    }

    /// The space's container-side id: its own if it has one, else the
    /// lowest from `first` to `last` that is neither in use nor being
    /// released, recorded for it in one step, so that two spaces at once
    /// get two ids. `None` when every id of the range is held. Errors as
    /// the store's: request-not-found for a space that does not exist,
    /// request-invalid when `first` is greater than `last`, and a refusal
    /// naming the space when its own id lies outside the range (C125(2)).
    /// Unsupported unless the records keep ids.
    fn allocate_container_uid(
        &self,
        space: SpaceId,
        first: u32,
        last: u32,
    ) -> BoxFuture<'_, Result<Option<u32>>> {
        let _ = (space, first, last);
        Box::pin(async {
            Err(crate::error::unsupported_here(
                "these records keep no container-side ids",
            ))
        })
    }

    /// Every id held, in use or being released, by id: for the kind's
    /// check at start (C125(2)). Unsupported unless the records keep ids.
    fn container_uids(&self) -> BoxFuture<'_, Result<Vec<StoredUid>>> {
        Box::pin(async {
            Err(crate::error::unsupported_here(
                "these records keep no container-side ids",
            ))
        })
    }

    /// Every image id a stored version or environment needs (piece 4.3-I,
    /// §5): the kinds with images keep a tag
    /// `localhost/openseat/keep/<installation>:<id>` on each (C144), so that `podman image prune` leaves it, and remove the
    /// tags of the ids no longer needed.
    ///
    /// The default is `Unsupported`, not an empty list: records that do
    /// not know which ids are needed must never make a kind remove every
    /// keep tag. A kind leaves its tags as they are on that answer.
    fn images_needed(&self) -> BoxFuture<'_, Result<Vec<String>>> {
        Box::pin(async {
            Err(crate::error::unsupported_here(
                "these records do not say which images are needed",
            ))
        })
    }

    /// The group stored with a volume, which `podman` needs at each start
    /// (GX-27); `None` for a volume without one. Unsupported unless the
    /// records keep volumes.
    fn volume_group(&self, id: VolumeId) -> BoxFuture<'_, Result<Option<u32>>> {
        let _ = id;
        Box::pin(async {
            Err(crate::error::unsupported_here(
                "these records keep no volumes",
            ))
        })
    }

    /// Whether a move of the space is under way, as the store records it
    /// (a phase of a move not settled, C147(4)): `None` for records that
    /// cannot say.
    fn move_under_way(&self, _space: SpaceId) -> BoxFuture<'_, Result<Option<bool>>> {
        Box::pin(async { Ok(None) })
    }

    /// What the backend `backend` found of image ids in its runtime's
    /// storage (§5, piece 4.3-I): `absent` are ids versions need that the
    /// runtime does not hold, `present` ids it holds. An id in neither
    /// keeps what was said of it. Kept in memory, for the state
    /// `platform_changed` with the detail `image_missing`; records that
    /// keep nothing ignore it.
    fn note_images(&self, backend: &str, absent: &[String], present: &[String]) {
        let _ = (backend, absent, present);
    }

    /// The image ids the backend `backend` last said absent.
    fn images_absent(&self, backend: &str) -> Vec<String> {
        let _ = backend;
        Vec::new()
    }
}

/// What backends said of image ids, in memory (piece 4.3-I): for
/// [`Records::note_images`] and [`Records::images_absent`].
#[derive(Debug, Default)]
pub struct AbsentImages {
    absent: Mutex<HashMap<String, std::collections::BTreeSet<String>>>,
}

impl AbsentImages {
    pub fn note(&self, backend: &str, absent: &[String], present: &[String]) {
        let mut all = self.absent.lock().unwrap_or_else(|e| e.into_inner());
        let ids = all.entry(backend.to_owned()).or_default();
        for id in present {
            ids.remove(id);
        }
        ids.extend(absent.iter().cloned());
    }

    pub fn of(&self, backend: &str) -> Vec<String> {
        let all = self.absent.lock().unwrap_or_else(|e| e.into_inner());
        all.get(backend)
            .map(|ids| ids.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// A backend of a kind: the interface and the environments it plans.
pub trait KindBackend: DynBackend + Environments {}

impl<T: DynBackend + Environments + ?Sized> KindBackend for T {}

/// One configured backend.
#[derive(Clone)]
pub struct Named {
    pub name: String,
    /// The protections it must have.
    pub required: Vec<Protection>,
    pub backend: Arc<dyn KindBackend>,
}

impl fmt::Debug for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Named")
            .field("name", &self.name)
            .field("required", &self.required)
            .finish_non_exhaustive()
    }
}

/// What a backend's instances are counted against.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Budget {
    /// The host's limits, shared by every backend that declares them.
    Host,
    /// The limits of the named backend's own entry.
    Own(String),
}

/// What this node knows of instances.
#[derive(Default)]
struct Node {
    /// The backend each instance runs on, decided once.
    instances: HashMap<InstanceId, String>,
    /// The backend that holds each Hub socket directory.
    dirs: HashMap<InstanceId, String>,
    /// Instances stopped or removed, newest last.
    forgotten: VecDeque<(InstanceId, String)>,
    /// Instances whose start the set refused before any backend was asked,
    /// newest last. A stop of one stops nothing, and succeeds.
    refused: VecDeque<InstanceId>,
}

impl Node {
    /// The backend that runs the instance, also one recently forgotten.
    fn runs(&self, instance: &InstanceId) -> Option<&String> {
        self.instances.get(instance).or_else(|| {
            self.forgotten
                .iter()
                .rev()
                .find(|(id, _)| id == instance)
                .map(|(_, name)| name)
        })
    }

    /// Records where the instance runs, unless that is decided already.
    fn decide(&mut self, instance: &InstanceId, name: &str) {
        if self.runs(instance).is_none() {
            self.instances.insert(instance.clone(), name.to_owned());
        }
    }

    /// Notes a start refused before any backend was asked, unless the
    /// instance runs somewhere already.
    fn refuse(&mut self, instance: &InstanceId) {
        if self.runs(instance).is_none() {
            self.refused.push_back(instance.clone());
            while self.refused.len() > FORGOTTEN {
                self.refused.pop_front();
            }
        }
    }

    /// Whether the instance's start was refused and it never ran here.
    fn was_refused(&self, instance: &InstanceId) -> bool {
        self.runs(instance).is_none() && self.refused.contains(instance)
    }

    fn forget(&mut self, instance: &InstanceId) {
        if let Some(name) = self.instances.remove(instance) {
            self.forgotten.push_back((instance.clone(), name));
            while self.forgotten.len() > FORGOTTEN {
                self.forgotten.pop_front();
            }
        }
    }
}

/// The Hub's backends.
pub struct Backends {
    named: Vec<Named>,
    default: String,
    records: Arc<dyn Records>,
    node: Mutex<Node>,
    /// One per backend: held for reading by an operation that starts
    /// something, from its check of the state to its end, and for writing
    /// while the state is written (`change_state`). A build holds it only
    /// for its check and its registration in `stops`, never while it
    /// builds.
    gates: HashMap<String, tokio::sync::RwLock<()>>,
    /// One per backend: how many times it was stopped on this node. A
    /// build under way watches it, and ends as refused when it changes.
    stops: HashMap<String, tokio::sync::watch::Sender<u64>>,
    /// One per environment key that has been built again in its place on
    /// this node: held for writing while it is, and for reading by every
    /// start of an instance or a run from that environment; and held with
    /// no time limit while it could not be put right (C129(1)).
    environments: Mutex<HashMap<String, Arc<KeyGate>>>,
    /// The pauses before a held key is tried again: the first, and the
    /// bound of their doubling.
    held_pauses: (Duration, Duration),
    /// What is asked before a step on a backend begins (stage 5, C58(2)):
    /// while it answers no, the Hub may not work, and no step begins.
    work_gate: std::sync::OnceLock<WorkGate>,
    /// What is asked before the finish or the removal of a run begins:
    /// the work gate, or, when this is set, this one, which a node that
    /// drains still passes, so that it can end what it has (piece 5.2e1).
    wind_down_gate: std::sync::OnceLock<WorkGate>,
    /// Whether the member drains: a step that is not begun then is
    /// refused with `node.draining`, not as a database that is lost.
    drain_gate: std::sync::OnceLock<WorkGate>,
}

/// What a client is told when a step is refused because the node drains.
pub const DRAINING_MESSAGE: &str =
    "this node is draining and takes no new work; ask again, another node takes it";

/// What [`Backends::gate_work`] asks: whether the Hub may work now.
pub type WorkGate = Arc<dyn Fn() -> bool + Send + Sync>;

/// One environment key on this node.
struct KeyGate {
    lock: Arc<tokio::sync::RwLock<()>>,
    held: Arc<crate::backend::HeldKey>,
}

impl fmt::Debug for Backends {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Backends")
            .field("named", &self.named)
            .field("default", &self.default)
            .finish_non_exhaustive()
    }
}

impl Backends {
    /// `default` is the backend a new space chooses when it names none; it
    /// is read only for that choice. Refuses two backends of one name and
    /// a default that is not one of them.
    pub fn new(
        named: Vec<Named>,
        default: &str,
        records: Arc<dyn Records>,
    ) -> std::result::Result<Self, String> {
        for (i, n) in named.iter().enumerate() {
            if named[..i].iter().any(|m| m.name == n.name) {
                return Err(format!("two backends are named `{}`", n.name));
            }
        }
        if !named.iter().any(|n| n.name == default) {
            return Err(format!("the default backend `{default}` is not configured"));
        }
        let gates = named
            .iter()
            .map(|n| (n.name.clone(), tokio::sync::RwLock::new(())))
            .collect();
        let stops = named
            .iter()
            .map(|n| (n.name.clone(), tokio::sync::watch::channel(0).0))
            .collect();
        Ok(Self {
            named,
            default: default.to_owned(),
            records,
            node: Mutex::new(Node::default()),
            gates,
            stops,
            environments: Mutex::new(HashMap::new()),
            held_pauses: (
                crate::backend::HELD_FIRST_PAUSE,
                crate::backend::HELD_PAUSE_BOUND,
            ),
            work_gate: std::sync::OnceLock::new(),
            wind_down_gate: std::sync::OnceLock::new(),
            drain_gate: std::sync::OnceLock::new(),
        })
    }

    /// Sets what is asked before every step that changes something on a
    /// backend, or builds, begins (stage 5, C58(2)): the start of an
    /// instance or a run, a build or a resolution, the preparation of a
    /// space's data, each operation of a move, the finish of a run (the
    /// take of its output, the removal of its trees), a removal (of a
    /// space's data, a run, an environment, a socket directory or a
    /// resolution), a heal and each backend's housekeeping (the `podman`
    /// kind's sweep of its builds' directories is part of it). While it answers no, none
    /// begins: the step is answered `storage.database_unavailable`, and
    /// its caller stops where it is, leaving what the next holder of the
    /// database's lease recovers. A step already under way ends; what its
    /// caller would write of it is refused by the store's fence, which
    /// closes at the same moment (C56). Stops, reads and probes are not
    /// asked: they begin nothing. Set once.
    pub fn gate_work(&self, gate: WorkGate) {
        let _ = self.work_gate.set(gate);
    }

    /// Sets what tells that the member drains, so that a refused step says
    /// so (`node.draining`). Set once.
    pub fn gate_draining(&self, gate: WorkGate) {
        let _ = self.drain_gate.set(gate);
    }

    /// Sets what the finish and the removal of a run ask instead of the
    /// work gate. Set once.
    pub fn gate_wind_down(&self, gate: WorkGate) {
        let _ = self.wind_down_gate.set(gate);
    }

    /// As [`Backends::may_begin`] for a step that ends what runs: it asks
    /// the wind-down gate when there is one.
    fn may_wind_down(&self, step: &str, name: &str) -> Result<()> {
        match self.wind_down_gate.get() {
            Some(gate) if gate() => Ok(()),
            Some(_) => {
                tracing::warn!(
                    backend = %name,
                    "{step} was not begun: this Hub may not work now; the step is left where it is"
                );
                Err(Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    openseat_types::error::DATABASE_UNAVAILABLE_MESSAGE,
                ))
            }
            None => self.may_begin(step, name),
        }
    }

    /// Whether a step may begin now; the refusal otherwise, with the
    /// detail in the log.
    fn may_begin(&self, step: &str, name: &str) -> Result<()> {
        if self.work_gate.get().is_none_or(|gate| gate()) {
            return Ok(());
        }
        if self.drain_gate.get().is_some_and(|gate| gate()) {
            tracing::info!(
                backend = %name,
                "{step} was not begun: this node is draining and takes no new work"
            );
            return Err(Error::new(ErrorCode::NodeDraining, DRAINING_MESSAGE));
        }
        tracing::warn!(
            backend = %name,
            "{step} was not begun: this Hub may not work now (its database's lease is not \
             renewed, or another Hub holds it); the step is left where it is"
        );
        Err(Error::new(
            ErrorCode::StorageDatabaseUnavailable,
            openseat_types::error::DATABASE_UNAVAILABLE_MESSAGE,
        ))
    }

    /// The same set, whose held keys are tried again after `first`, then
    /// after pauses that double up to `bound`: for tests.
    #[must_use]
    pub fn with_held_pauses(mut self, first: Duration, bound: Duration) -> Self {
        self.held_pauses = (first, bound);
        self
    }

    fn gate_of(&self, key: &str) -> Arc<KeyGate> {
        let mut gates = self.environments.lock().unwrap_or_else(|e| e.into_inner());
        let (first, bound) = self.held_pauses;
        Arc::clone(gates.entry(key.to_owned()).or_insert_with(|| {
            Arc::new(KeyGate {
                lock: Arc::default(),
                held: Arc::new(crate::backend::HeldKey::with_pauses(first, bound)),
            })
        }))
    }

    /// Keeps every start of an instance or a run from the environment
    /// `key` on this node waiting until the guard is dropped: the
    /// environment is built again in its place, on the backend `name`.
    /// Starts under way end first, so that a check made once this returns
    /// sees them. When the earlier environment cannot be put back, the
    /// builder keeps the hold for the key ([`HeldKey`]). A key held so is
    /// refused here, after one more try to put it right when its pause
    /// has passed.
    ///
    /// [`HeldKey`]: crate::backend::HeldKey
    pub async fn hold_environment(
        &self,
        name: &str,
        key: &str,
    ) -> Result<crate::backend::EnvironmentHold> {
        let gate = self.gate_of(key);
        loop {
            self.check_held(Some(name), key).await?;
            // A key held meanwhile is refused, not waited for.
            match tokio::time::timeout(
                Duration::from_millis(500),
                Arc::clone(&gate.lock).write_owned(),
            )
            .await
            {
                Ok(guard) => {
                    return Ok(crate::backend::EnvironmentHold::kept_by(
                        guard,
                        Arc::clone(&gate.held),
                        Some(name.to_owned()),
                    ));
                }
                Err(_) => continue,
            }
        }
    }

    /// Waits while the environment at `env_path` is held
    /// ([`Backends::hold_environment`]), then keeps it from being held
    /// until the start has ended. A key held because it could not be put
    /// right refuses the start (C129(1)), after one more try when its
    /// pause has passed.
    async fn using_environment(
        &self,
        name: &str,
        env_path: Option<&Path>,
    ) -> Result<Option<tokio::sync::OwnedRwLockReadGuard<()>>> {
        let Some(key) = env_path
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
        else {
            return Ok(None);
        };
        let gate = self.gate_of(key);
        loop {
            self.check_held(Some(name), key).await?;
            match tokio::time::timeout(
                Duration::from_millis(500),
                Arc::clone(&gate.lock).read_owned(),
            )
            .await
            {
                Ok(guard) => return Ok(Some(guard)),
                Err(_) => continue,
            }
        }
    }

    /// `Ok` when the key is not held. A held key whose pause has passed is
    /// tried again on the backend that puts it right (or `name`); the hold
    /// goes when that succeeds. Otherwise the refusal, with why.
    async fn check_held(&self, name: Option<&str>, key: &str) -> Result<()> {
        let gate = self.gate_of(key);
        let Some(failure) = gate.held.failure() else {
            return Ok(());
        };
        if gate.held.due() {
            let backend = failure.backend.as_deref().or(name);
            if let Some(backend) = backend.and_then(|b| self.get(b)) {
                // A heal is a step on the backend (C59(3)).
                self.may_begin("a heal", &backend.name)?;
                match backend.backend.heal(key).await {
                    Ok(()) => {
                        self.put_right(key, &backend.name);
                        return Ok(());
                    }
                    Err(e) => self.failed_again(&gate, key, &backend.name, e),
                }
            }
        }
        let failure = gate.held.failure().unwrap_or(failure);
        Err(crate::backend::held_refusal(key, &failure))
    }

    fn put_right(&self, key: &str, backend: &str) {
        let gate = self.gate_of(key);
        if gate.held.failure().is_some() {
            gate.held.release();
            tracing::warn!(
                environment = %key,
                backend = %backend,
                "the environment was put right; it is no longer held"
            );
        }
    }

    fn failed_again(&self, gate: &KeyGate, key: &str, backend: &str, e: Error) {
        tracing::error!(
            environment = %key,
            backend = %backend,
            code = %e.code,
            "the environment could not be put right, again: {}; it stays held, and is tried \
             again later",
            e.message
        );
        gate.held.failed(None, Some(backend.to_owned()), e);
    }

    /// Holds a key that could not be put right (C129(1), (3)): at start,
    /// or when a deployment met a note it does not understand. The failure
    /// is logged for the operator.
    fn hold_failed(&self, key: &str, backend: &str, e: Error) {
        let gate = self.gate_of(key);
        tracing::error!(
            environment = %key,
            backend = %backend,
            code = %e.code,
            "the environment could not be put right: {}; nothing starts from it until it is, \
             and the Hub tries again at each use of it and in its housekeeping",
            e.message
        );
        let guard = Arc::clone(&gate.lock).try_write_owned().ok();
        gate.held.failed(guard, Some(backend.to_owned()), e);
    }

    /// The keys held because they could not be put right, each with why
    /// and since when: for `admin status`.
    pub fn held_environments(&self) -> Vec<(String, crate::backend::HeldFailure)> {
        let gates = self.environments.lock().unwrap_or_else(|e| e.into_inner());
        let mut held: Vec<_> = gates
            .iter()
            .filter_map(|(key, gate)| Some((key.clone(), gate.held.failure()?)))
            .collect();
        held.sort_by(|a, b| a.0.cmp(&b.0));
        held
    }

    /// Tries again every held key whose pause has passed: from the
    /// housekeeping, without an end (C129(1)). The keys put right.
    pub async fn heal_held(&self) -> Vec<String> {
        let mut healed = Vec::new();
        for (key, failure) in self.held_environments() {
            let gate = self.gate_of(&key);
            if !gate.held.due() {
                continue;
            }
            let Some(name) = failure.backend.as_deref() else {
                continue;
            };
            let Some(named) = self.get(name) else {
                continue;
            };
            if self.may_begin("a heal", name).is_err() {
                break;
            }
            match named.backend.heal(&key).await {
                Ok(()) => {
                    self.put_right(&key, name);
                    healed.push(key);
                }
                Err(e) => self.failed_again(&gate, &key, name, e),
            }
        }
        healed
    }

    pub fn get(&self, name: &str) -> Option<&Named> {
        self.named.iter().find(|n| n.name == name)
    }

    /// Whether the backend `name` stops a run at a deadline that the Hub
    /// moves (C91). A backend this Hub does not have has none.
    pub fn moves_deadline(&self, name: &str) -> bool {
        self.get(name)
            .is_some_and(|n| n.backend.capabilities().moving_deadline)
    }

    /// Whether an instance started now on the backend `name` can be given
    /// a moving deadline (C75): the backend moves deadlines and the
    /// workloads it makes now can hold one (piece 6.3-B).
    pub fn arms_new_instances(&self, name: &str) -> bool {
        self.get(name).is_some_and(|n| {
            n.backend.capabilities().moving_deadline && n.backend.arms_new_instances()
        })
    }

    /// Moves one run's deadline on the backend `name` (C91). A backend
    /// this Hub does not have is skipped.
    pub async fn move_run_deadline(
        &self,
        name: &str,
        run: &RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<crate::backend::DeadlineSet> {
        let Some(named) = self.get(name) else {
            return Ok(crate::backend::DeadlineSet::NotGoing);
        };
        named.backend.move_run_deadline(run, deadline, grace).await
    }

    /// Moves one instance's deadline on the backend `name` (C75, piece
    /// 5.2d3). A backend this Hub does not have is skipped.
    pub async fn move_instance_deadline(
        &self,
        name: &str,
        instance: &InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<crate::backend::DeadlineSet> {
        let Some(named) = self.get(name) else {
            return Ok(crate::backend::DeadlineSet::NotGoing);
        };
        named
            .backend
            .move_instance_deadline(instance, deadline, grace)
            .await
    }

    /// Tells the backend `name` the first deadline of an instance before
    /// its start (C75, piece 5.2d3).
    pub fn deadline_before_start(
        &self,
        name: &str,
        instance: &openseat_types::id::InstanceId,
        deadline: Duration,
        grace: Duration,
    ) {
        if let Some(named) = self.get(name) {
            named
                .backend
                .deadline_before_start(instance, deadline, grace);
        }
    }

    pub fn default_name(&self) -> &str {
        &self.default
    }

    pub fn names(&self) -> Vec<&str> {
        self.named.iter().map(|n| n.name.as_str()).collect()
    }

    fn named(&self, name: &str) -> Result<&Named> {
        self.get(name)
            .ok_or_else(|| BackendError::Missing(name.to_owned()).into())
    }

    fn node(&self) -> MutexGuard<'_, Node> {
        self.node.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The backend that runs the instance on this node.
    fn of_instance(&self, instance: &InstanceId) -> Result<&Named> {
        let name = self
            .node()
            .runs(instance)
            .cloned()
            .ok_or_else(|| unknown_instance(&InstanceRef::new(instance.clone())))?;
        self.named(&name)
    }

    /// The backend that holds the instance's Hub socket directory: the one
    /// it was made or listed on, else the one the instance runs on.
    fn of_dir(&self, instance: &InstanceId) -> Result<&Named> {
        let name = {
            let node = self.node();
            node.dirs
                .get(instance)
                .or_else(|| node.runs(instance))
                .cloned()
        };
        let name = name.ok_or_else(|| unknown_instance(&InstanceRef::new(instance.clone())))?;
        self.named(&name)
    }

    /// Held by an operation that starts something on the backend, from
    /// its check of the state to its end.
    async fn starting(&self, named: &Named) -> Option<tokio::sync::RwLockReadGuard<'_, ()>> {
        // Every configured backend has its gate.
        match self.gates.get(&named.name) {
            Some(gate) => Some(gate.read().await),
            None => None,
        }
    }

    /// Writes a backend's state through `write` while nothing starts on
    /// it: starts under way end first, and none begins until the state is
    /// written. A stop writes `stopped` this way before it lists the
    /// backend and stops what it finds, so that no start that passed the
    /// check before is left running behind it on this node. A name that is
    /// not configured is written at once.
    ///
    /// Builds do not hold the gate while they build, so a change never
    /// waits for one. Once the state written is `stopped`, the builds under
    /// way on the backend are cancelled ([`Backends::cancel_builds`]): a
    /// backend believed compromised builds nothing more. A build on a
    /// backend that was only closed goes on (C59).
    ///
    /// Several nodes (stage 5) still need the second read of the state
    /// that `start` and `start_run` make after the start, and that a build
    /// makes after it ends.
    pub async fn change_state<T>(
        &self,
        name: &str,
        write: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let written = {
            let _held = match self.gates.get(name) {
                Some(gate) => Some(gate.write().await),
                None => None,
            };
            write.await
        };
        if written.is_ok()
            && matches!(
                self.records.state(name).await,
                Ok(Some(BackendState::Stopped | BackendState::Unknown))
            )
        {
            self.cancel_builds(name);
        }
        written
    }

    /// Ends every build under way on the backend on this node, as refused:
    /// each discards what it made and records nothing. Called by
    /// [`Backends::change_state`] once `stopped` is written.
    pub fn cancel_builds(&self, name: &str) {
        if let Some(stops) = self.stops.get(name) {
            stops.send_modify(|count| *count += 1);
        }
    }

    /// Runs a build (`work`) on `named`. The gate is held only to check the
    /// state, run `check`, and register the build; the build itself runs
    /// without it. A stop of the backend on this node meanwhile cancels it.
    /// The state is read again after it ends, before anything is recorded
    /// as ready, for a stop written while it ran (also by another node).
    async fn build<T>(
        &self,
        named: &Named,
        check: impl FnOnce() -> Result<()>,
        work: impl Future<Output = Result<T>>,
    ) -> Build<T> {
        let mut stopped = {
            let _starting = self.starting(named).await;
            if let Err(e) = self.check_starting(named).await.and_then(|()| check()) {
                return Build::Refused(e);
            }
            match self.stops.get(&named.name) {
                Some(stops) => stops.subscribe(),
                // Every configured backend has its counter.
                None => tokio::sync::watch::channel(0).1,
            }
        };
        let built = tokio::select! {
            built = work => built,
            _ = stopped.changed() => {
                return Build::Cancelled(BackendError::Stopped(named.name.clone()).into());
            }
        };
        let built = match built {
            Ok(built) => built,
            Err(e) => return Build::Refused(e),
        };
        if stopped.has_changed().unwrap_or(false) {
            return Build::StoppedAfter(built, BackendError::Stopped(named.name.clone()).into());
        }
        match self.check_starting(named).await {
            Ok(()) => Build::Done(built),
            // The store says the backend was stopped meanwhile, or its
            // entry is missing: what was built is not recorded as ready.
            Err(e) if BackendError::of(&e).is_some() => Build::StoppedAfter(built, e),
            // The state could not be read. That says nothing of the
            // backend, and what was built stands (C137(8)).
            Err(e) => {
                tracing::warn!(
                    backend = %named.name,
                    "the backend's state could not be read after a build ended; what was built \
                     stands: {}",
                    e.message
                );
                Build::Done(built)
            }
        }
    }

    /// A backend's state: as recorded, open when nothing is recorded, and
    /// `missing` for a name that is not configured.
    pub async fn state_of(&self, name: &str) -> Result<BackendState> {
        if self.get(name).is_none() {
            return Ok(BackendState::Missing);
        }
        Ok(self
            .records
            .state(name)
            .await?
            .unwrap_or(BackendState::Open))
    }

    /// Refuses a backend that is stopped, or recorded as missing, for an
    /// operation that starts or prepares something.
    async fn check_starting(&self, named: &Named) -> Result<()> {
        match self.records.state(&named.name).await? {
            // A state this release does not know is never recorded; if one
            // were, nothing would start on a backend whose state is not
            // clear.
            Some(BackendState::Stopped | BackendState::Unknown) => {
                Err(BackendError::Stopped(named.name.clone()).into())
            }
            Some(BackendState::Missing) => Err(BackendError::Missing(named.name.clone()).into()),
            Some(BackendState::Open | BackendState::Closed) | None => Ok(()),
        }
    }

    /// The backend recorded for a space. A name that is not configured is
    /// `Missing`; a space with none is `Unassigned`.
    pub async fn of_space(&self, space: SpaceId) -> Result<&Named> {
        match self.records.space(space).await? {
            Some(name) => self.named(&name),
            None => Err(BackendError::Unassigned(format!("the space `{space}`")).into()),
        }
    }

    async fn of_version(&self, version: VersionId) -> Result<&Named> {
        match self.records.version(version).await? {
            Some(name) => self.named(&name),
            None => Err(BackendError::Unassigned(format!("the version `{version}`")).into()),
        }
    }

    /// A run's backend: its version's. A run whose version is not stored
    /// yet, the render of a deployment under way, is on the backend this
    /// node started it on.
    ///
    /// Where this node started the run comes first: it is the version's
    /// backend for a stored version, and for the render of a move's
    /// deployment it is the target, while the store still names the
    /// space's source (C57). After a restart the store decides.
    async fn of_run(&self, run: &RunRef) -> Result<&Named> {
        let started = self.node().runs(&run.instance_id).cloned();
        if let Some(name) = started {
            return self.named(&name);
        }
        match self.records.run(run.run_id).await? {
            Some(name) => self.named(&name),
            None => Err(BackendError::Unassigned(format!("the run `{}`", run.run_id)).into()),
        }
    }

    /// Records `name` as the space's backend, if it has none, before
    /// anything is prepared for the space there. Refuses a name that is
    /// not configured, a stopped backend, a `closed` one for a space that
    /// is not on it yet (C59), and a space recorded on another. The state
    /// is read under the backend's gate, so that a close written meanwhile
    /// either comes first and refuses, or comes after the record.
    pub async fn choose_for(&self, space: SpaceId, name: &str) -> Result<&Named> {
        let named = self.named(name)?;
        let _starting = self.starting(named).await;
        self.check_starting(named).await?;
        if self.records.space(space).await?.is_none()
            && self.records.state(name).await? == Some(BackendState::Closed)
        {
            return Err(Error::new(
                ErrorCode::BackendClosed,
                format!(
                    "the backend `{name}` is closed: it takes no new spaces. Ask an \
                     administrator to open it"
                ),
            )
            .with_detail(serde_json::json!({ "backend": name })));
        }
        let recorded = self.records.record_space(space, name).await?;
        if recorded != name {
            return Err(BackendError::Mismatch {
                recorded,
                chosen: name.to_owned(),
            }
            .into());
        }
        Ok(named)
    }

    /// The declarations of the space's backend.
    pub async fn capabilities_of(&self, space: SpaceId) -> Result<Capabilities> {
        Ok(self.of_space(space).await?.backend.capabilities())
    }

    /// Fails with `isolation.protection_missing`, naming the backend, when
    /// a protection the space's backend requires is not present. A
    /// `Pending` one is not.
    pub async fn require_for(&self, space: SpaceId) -> Result<()> {
        require(self.of_space(space).await?, Work::Instances)
    }

    /// As [`Backends::require_for`], on the backend `name`: a move's
    /// target, which the space's record does not name yet (C57).
    pub fn require_on(&self, name: &str) -> Result<()> {
        require(self.named(name)?, Work::Instances)
    }

    /// As [`Backends::require_on`], for the work `work` (C139(2)): a run
    /// is asked of the runs' column before anything of it is made.
    pub fn require_on_for(&self, name: &str, work: Work) -> Result<()> {
        require(self.named(name)?, work)
    }

    /// Whether the backend `name` moves spaces: it implements the three
    /// operations of a move (C57). Asked of a space that exists nowhere,
    /// so that nothing is read or changed; a kind that does not move
    /// answers `Unsupported` without looking. Any other answer, an error
    /// included, comes from a kind that implements the operation: whether
    /// it works is seen when the move asks it.
    pub async fn moves(&self, name: &str) -> Result<bool> {
        match self
            .named(name)?
            .backend
            .space_data_empty(SpaceId::new())
            .await
        {
            Err(e) if BackendError::of(&e) == Some(BackendError::Unsupported) => Ok(false),
            Ok(_) | Err(_) => Ok(true),
        }
    }

    /// What a backend's instances are counted against. A name that is not
    /// configured counts against the host: nothing starts there anyway.
    pub fn budget_of(&self, name: &str) -> Budget {
        match self.get(name).map(|n| n.backend.capabilities().capacity) {
            Some(Capacity::Own) => Budget::Own(name.to_owned()),
            Some(Capacity::Host) | None => Budget::Host,
        }
    }

    /// The memory each instance, build and run of the backend takes beside
    /// its spec's limit, counted with it wherever memory is reserved
    /// ([`Capabilities::instance_memory`]). Nothing for a name that is not
    /// configured.
    pub fn instance_memory(&self, name: &str) -> u64 {
        self.get(name)
            .map_or(0, |n| n.backend.capabilities().instance_memory)
    }

    /// Starts an instance on its version's backend. Refused on a stopped
    /// backend, and when a required protection is established missing or
    /// partial; a pending one does not refuse it.
    ///
    /// The state is read again once the instance exists. A backend stopped
    /// meanwhile has the instance stopped at once, and the start answers
    /// `Stopped`. On this node a state is written only while nothing starts
    /// ([`Backends::change_state`]); the second read is for a state written
    /// on another node.
    pub async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        match self.of_version(spec.version_id).await {
            Ok(named) => self.start_with(named, spec).await,
            Err(e) => Err(self.refused(&spec.instance_id, e)),
        }
    }

    /// Starts an instance on the backend `name`, which the caller read
    /// from the store: the version's, or for a version that is being
    /// deployed and is not stored yet, its space's. A version the store
    /// records on another backend is refused with `Mismatch`, so the name
    /// given can never send an instance elsewhere.
    pub async fn start_on(&self, name: &str, spec: InstanceSpec) -> Result<InstanceRef> {
        match self.named_for_version(name, spec.version_id).await {
            Ok(named) => self.start_with(named, spec).await,
            Err(e) => Err(self.refused(&spec.instance_id, e)),
        }
    }

    /// Notes that the start of `instance` was refused before any backend
    /// was asked, and passes the refusal on. A stop of the instance then
    /// stops nothing and succeeds, so that a caller that asks for one is
    /// not answered `instance.lost` for ever.
    fn refused(&self, instance: &InstanceId, error: Error) -> Error {
        self.node().refuse(instance);
        error
    }

    async fn start_with(&self, named: &Named, spec: InstanceSpec) -> Result<InstanceRef> {
        // Before the backend's gate, which a change of its state waits for.
        let id = spec.instance_id.clone();
        if let Err(e) = self.may_begin("the start of an instance", &named.name) {
            return Err(self.refused(&id, e));
        }
        let _environment = match self
            .using_environment(&named.name, Some(&spec.env_path))
            .await
        {
            Ok(environment) => environment,
            Err(e) => return Err(self.refused(&id, e)),
        };
        let _starting = self.starting(named).await;
        if let Err(e) = self.check_starting(named).await {
            return Err(self.refused(&id, e));
        }
        if let Some(refused) = named
            .backend
            .capabilities()
            .refuses_instance(&named.required)
        {
            return Err(self.refused(&id, protection_missing(named, &refused)));
        }
        if let Err(e) = environment_there(named, &spec.env_path).await {
            return Err(self.refused(&id, e));
        }
        self.node().decide(&id, &named.name);
        let image = spec.image.clone();
        let started = match named.backend.start(spec).await {
            Ok(started) => {
                // Found again: a mark of the id absent goes at once
                // (C141(3)).
                if let Some(image) = &image {
                    self.records
                        .note_images(&named.name, &[], std::slice::from_ref(image));
                }
                started
            }
            Err(e) => {
                self.node().forget(&id);
                // An image its runtime does not hold (§5, piece 4.3-I): its
                // spaces show `platform_changed` with `image_missing`.
                if e.code == ErrorCode::BackendImageMissing
                    && let Some(image) = image
                {
                    self.records.note_images(&named.name, &[image], &[]);
                }
                return Err(e);
            }
        };
        match self.check_starting(named).await {
            Ok(()) => {}
            // The state could not be read. The backend answered that the
            // instance started, and a store that cannot be read is no
            // reason to stop it or forget it (C137(8)): it goes on.
            Err(e) if BackendError::of(&e).is_none() => {
                tracing::warn!(
                    instance = %id,
                    backend = %named.name,
                    "the backend's state could not be read after the instance started; it goes \
                     on: {}",
                    e.message
                );
            }
            Err(e) => {
                return match named.backend.stop(&started, Duration::ZERO).await {
                    // Stopped and forgotten: nothing is left of it.
                    Ok(()) => {
                        self.node().forget(&id);
                        Err(e)
                    }
                    // It may still run: the answer is not a refusal made before
                    // the start, so the caller stops it again, here, until it
                    // is gone.
                    Err(stop) => Err(started_then_refused(&e, &stop)),
                };
            }
        }
        Ok(started)
    }

    /// The backend `name`, for a version that is recorded on it or on
    /// none yet.
    async fn named_for_version(&self, name: &str, version: VersionId) -> Result<&Named> {
        let named = self.named(name)?;
        match self.records.version(version).await? {
            Some(recorded) if recorded != name => Err(BackendError::Mismatch {
                recorded,
                chosen: name.to_owned(),
            }
            .into()),
            _ => Ok(named),
        }
    }

    /// Starts a run on its version's backend. Refused on a stopped backend
    /// and while a required protection is not present. A backend the store
    /// says was stopped meanwhile has the run stopped, not removed, and the
    /// answer is `Stopped` marked as a run that started
    /// ([`crate::error::started_and_stopped`]): its caller stores the end,
    /// then removes it. A state that cannot be read once the run started
    /// stops nothing: the run is answered as started (C136(1)).
    pub async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        let named = self.of_version(spec.version_id).await?;
        self.start_run_with(named, spec).await
    }

    /// Starts a run on the backend `name`, as [`Backends::start_on`]
    /// starts an instance: for the render of a version that is not stored
    /// yet, the name is its space's. The run is then found on this node by
    /// its unit until its version is stored.
    pub async fn start_run_on(&self, name: &str, spec: RunSpec) -> Result<RunRef> {
        let named = self.named_for_version(name, spec.version_id).await?;
        self.start_run_with(named, spec).await
    }

    async fn start_run_with(&self, named: &Named, spec: RunSpec) -> Result<RunRef> {
        self.may_begin("the start of a run", &named.name)?;
        let _environment = self
            .using_environment(&named.name, spec.env_path.as_deref())
            .await?;
        let _starting = self.starting(named).await;
        self.check_starting(named).await?;
        require(named, Work::Runs)?;
        if let Some(path) = &spec.env_path {
            environment_there(named, path).await?;
        }
        let id = spec.instance_id.clone();
        let run_id = spec.run_id;
        self.node().decide(&id, &named.name);
        let started = match named.backend.start_run(spec).await {
            Ok(started) => started,
            // The run started and its kind stopped it (C146(4)): what it
            // made is kept until the caller removes it, and this node
            // still knows where it is.
            Err(e) if crate::error::started_and_refused(&e) => return Err(e),
            Err(e) => {
                // A start that failed with its record kept by the kind
                // (C154(1)) is not forgotten either: the caller's stop
                // and removal must reach the backend that holds the
                // record, which for the render of a move's deployment
                // the store does not name yet (C156(2)).
                let kept = RunRef {
                    run_id,
                    instance_id: id.clone(),
                };
                if named.backend.run_was_started(&kept).await != Some(true) {
                    self.node().forget(&id);
                }
                return Err(e);
            }
        };
        match self.check_starting(named).await {
            Ok(()) => Ok(started),
            // The store says the backend was stopped meanwhile (or its
            // entry is missing): the run is stopped, as the stop of a
            // backend stops its runs (C59). Nothing is removed: the caller
            // stores the run's end first, and only then removes it
            // (C136(1), C128(5)). This node still knows where it is.
            Err(e) if BackendError::of(&e).is_some() => {
                match named.backend.stop_run(&started, Duration::ZERO).await {
                    Ok(()) => {
                        let mut stopped = e;
                        stopped.message =
                            format!("{} The run had started, and was stopped.", stopped.message);
                        Err(crate::error::mark_started_stopped(stopped, &named.name))
                    }
                    // It may still run: the caller stops it again as a run
                    // whose start is not known to have failed.
                    Err(stop) => Err(started_then_refused(&e, &stop)),
                }
            }
            // The state could not be read. The backend answered that the
            // run started, and a store that cannot be read, as while the
            // Hub stops, is no reason to end it: it goes on, and the Hub
            // decides again when it can read (C136(1)).
            Err(e) => {
                tracing::warn!(
                    run = %started.run_id,
                    backend = %named.name,
                    "the backend's state could not be read after the run started; the run goes \
                     on: {}",
                    e.message
                );
                Ok(started)
            }
        }
    }

    /// Builds an environment on the backend of the space it is for.
    /// Refused on a stopped backend and while a required protection is not
    /// present. A stop of the backend does not wait for the build: it
    /// cancels it, and a build that ended meanwhile has what it built
    /// removed and answers `Stopped`, so nothing it made is recorded as
    /// ready. An environment that existed before (`reused`) is not removed.
    pub async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        let named = self.of_space(spec.space_id).await?;
        self.prepare_with(named, spec, log).await
    }

    async fn prepare_with(
        &self,
        named: &Named,
        spec: EnvironmentSpec,
        log: LogSink,
    ) -> Result<EnvironmentRef> {
        self.may_begin("a build", &named.name)?;
        // A key held because it could not be put right is refused, after
        // one more try when its pause has passed (C129(1)).
        self.check_held(Some(&named.name), &spec.key).await?;
        let key = spec.key.clone();
        match self
            .build(
                named,
                || require(named, Work::Builds),
                named.backend.prepare(spec, log),
            )
            .await
        {
            Build::Done(environment) => Ok(environment),
            Build::Refused(e) | Build::Cancelled(e) => {
                // A note no build owns stays until an operator clears it:
                // the key is held and named in `admin status` (C129(3)).
                if e.code == ErrorCode::RestoreBuildNoteUnknown {
                    self.hold_failed(&key, &named.name, e.clone());
                }
                Err(e)
            }
            Build::StoppedAfter(environment, mut e) => {
                if !environment.reused
                    && let Err(removed) = self
                        .remove_environment_on(Some(&named.name), &environment.key, None)
                        .await
                {
                    e.message = format!(
                        "{}; what the build made could not be removed: {}",
                        e.message, removed.message
                    );
                }
                Err(e)
            }
        }
    }

    pub async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        let named = self.of_space(space).await?;
        self.prepare_space_with(named, space).await
    }

    /// As [`Backends::prepare`], on the backend `name`: the environment of
    /// a move's deployment is built on its target, which the space's
    /// record does not name until the move's activation (C57). It is a
    /// build like any other: a stop of the target cancels it (C114).
    pub async fn prepare_on(
        &self,
        name: &str,
        spec: EnvironmentSpec,
        log: LogSink,
    ) -> Result<EnvironmentRef> {
        let named = self.named(name)?;
        self.prepare_with(named, spec, log).await
    }

    /// As [`Backends::prepare_space`], on the backend `name`: a move's
    /// target (C57).
    pub async fn prepare_space_on(&self, name: &str, space: SpaceId) -> Result<PathBuf> {
        let named = self.named(name)?;
        self.prepare_space_with(named, space).await
    }

    /// As [`Backends::prepare_space_on`], asked for by a move (C160(1)):
    /// an error is what the backend lets a move's refusal say
    /// ([`Backend::move_refusal`](crate::Backend::move_refusal)), since
    /// it becomes a line of the deployment's log.
    pub async fn prepare_space_for_move(&self, name: &str, space: SpaceId) -> Result<PathBuf> {
        let named = self.named(name)?;
        self.prepare_space_with(named, space).await.map_err(|e| {
            named
                .backend
                .move_refusal("the preparation of the space's data", space, e)
        })
    }

    /// As [`Backends::remove_space_on`], asked for by a move (C160(1)):
    /// an error is what the backend lets a move's refusal say.
    pub async fn remove_space_for_move(&self, name: &str, space: SpaceId) -> Result<()> {
        let named = self.named(name)?;
        self.remove_space_on(Some(name), space).await.map_err(|e| {
            named
                .backend
                .move_refusal("the removal of the space's data", space, e)
        })
    }

    async fn prepare_space_with(&self, named: &Named, space: SpaceId) -> Result<PathBuf> {
        self.may_begin("the preparation of a space's data", &named.name)?;
        let _starting = self.starting(named).await;
        self.check_starting(named).await?;
        named.backend.prepare_space(space).await
    }

    /// What the backend `name` can do for volumes, asked of it now. It is
    /// a question only, and answered by a stopped backend too.
    pub async fn volume_support(&self, name: &str) -> Result<VolumeSupport> {
        Ok(self.named(name)?.backend.volume_support().await)
    }

    /// Makes a volume on the backend `name` ([`Backend::create_volume`](
    /// crate::Backend::create_volume)). A volume is on the backend that it
    /// was made on, which the caller has recorded. Refused on a stopped
    /// backend.
    ///
    /// The gate is held only to check the state: a helper can take minutes,
    /// and no stop waits for it, nor the starts behind that stop. A volume
    /// that was asked for before a stop is still made. It is empty and
    /// nothing runs with it, and the caller is told what was made.
    pub async fn create_volume(
        &self,
        name: &str,
        id: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> Result<MadeVolume> {
        let named = self.named(name)?;
        self.may_begin("the creation of a volume", &named.name)?;
        {
            let _starting = self.starting(named).await;
            self.check_starting(named).await?;
        }
        named.backend.create_volume(id, quota, hard, group).await
    }

    /// Sets a volume's quota on the backend `name`.
    pub async fn resize_volume(
        &self,
        name: &str,
        id: VolumeId,
        quota: u64,
        hard: bool,
    ) -> Result<()> {
        let named = self.named(name)?;
        self.may_begin("the change of a volume's quota", &named.name)?;
        named.backend.resize_volume(id, quota, hard).await
    }

    /// Measures a volume of the backend `name`.
    pub async fn measure_volume(&self, name: &str, id: VolumeId) -> Result<VolumeUse> {
        let named = self.named(name)?;
        self.may_begin("the measure of a volume", &named.name)?;
        named.backend.measure_volume(id).await
    }

    /// Removes a volume of the backend `name`, and says whether there was
    /// one. Works on a stopped backend, as the removal of a space does.
    pub async fn remove_volume(&self, name: &str, id: VolumeId) -> Result<bool> {
        let named = self.named(name)?;
        self.may_begin("the removal of a volume", &named.name)?;
        named.backend.remove_volume(id).await
    }

    /// Whether the space's data directory on its recorded backend is empty.
    pub async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        let named = self.of_space(space).await?;
        self.may_begin("a move's look at a space's data", &named.name)?;
        named.backend.space_data_empty(space).await
    }

    /// Whether the space's data directory on the backend `name` is empty:
    /// a move asks its source, which the record names, and gives the
    /// target's data back by name (C57). Works on a stopped backend.
    pub async fn space_data_empty_on(&self, name: &str, space: SpaceId) -> Result<bool> {
        let named = self.named(name)?;
        self.may_begin("a move's look at a space's data", &named.name)?;
        named.backend.space_data_empty(space).await
    }

    /// What the space's data holds on the backend `name`, in bytes, when
    /// that kind can count it while the space runs (4.3-K, K-15); `None`
    /// when it cannot. Works on a stopped backend: it changes nothing. A
    /// step of a move, it begins only while the Hub may work (C58(2)).
    pub async fn space_data_size_on(&self, name: &str, space: SpaceId) -> Result<Option<u64>> {
        let named = self.named(name)?;
        self.may_begin("a move's count of a space's data", &named.name)?;
        named.backend.space_data_size(space).await
    }

    /// Whether the backend `name` has the room a move of `bytes` of data
    /// needs for its copies: `storage.no_space` when not (4.3-K, K-15).
    /// Changes nothing; a step of a move, it begins only while the Hub may
    /// work (C58(2)).
    pub async fn room_for_move_on(&self, name: &str, bytes: u64) -> Result<()> {
        let named = self.named(name)?;
        self.may_begin("a move's look at a backend's free space", &named.name)?;
        named.backend.room_for_move(bytes).await
    }

    /// Has the backend `name` hand the space's data to the Hub's user. The
    /// move names the backend, its source or, to give data back, its
    /// target: the space's record names only one of them at any moment.
    /// Works on a stopped backend. The move's frame (4.1-E) and the kinds
    /// that move (4.3) may still reshape this.
    pub async fn hand_over_space(&self, name: &str, space: SpaceId) -> Result<()> {
        let named = self.named(name)?;
        self.may_begin("the hand-over of a space's data", &named.name)?;
        named.backend.hand_over_space(space).await
    }

    /// Has the backend `name` take the space's handed-over data: a move's
    /// target, or its source when data is given back. Refused on a stopped
    /// backend, which is believed compromised: the data then stays with the
    /// Hub's user until the backend is opened again.
    ///
    /// The gate is held only to check the state: a take copies a whole
    /// tree, and no state change waits for it (C114). The state is read
    /// again after the take; a backend stopped meanwhile hands the data
    /// back to the Hub's user, and the take answers `Stopped`: as before
    /// the take, nothing is changed. When the data cannot be handed back,
    /// the answer is the hand-over's error, which does not say that
    /// nothing was changed (C119).
    pub async fn take_space(&self, name: &str, space: SpaceId) -> Result<PathBuf> {
        let named = self.named(name)?;
        self.may_begin("the take of a space's data", &named.name)?;
        {
            let _starting = self.starting(named).await;
            self.check_starting(named).await?;
        }
        let taken = named.backend.take_space(space).await?;
        if let Err(stopped) = self.check_starting(named).await
            && BackendError::of(&stopped).is_some()
        {
            return Err(match named.backend.hand_over_space(space).await {
                Ok(()) => stopped,
                Err(e) => Error::new(
                    ErrorCode::InstanceLost,
                    format!(
                        "{}; the data it took could not be handed back: {}",
                        stopped.message, e.message
                    ),
                ),
            });
        }
        Ok(taken)
    }

    /// Makes the directory of a unit's Hub socket on the backend the unit
    /// will run on: its version's, as `start` and `start_run` choose. It
    /// makes something for a unit about to start, so it is refused as a
    /// start is on a stopped backend.
    ///
    /// The Hub does not call it: its units get their directory inside the
    /// start, from the wrapper of each backend (`openseat-hub`'s
    /// `SocketBackend`), under the start's own check. It is kept so that
    /// every operation of the interface has its route here, and a later
    /// caller finds the check in place.
    pub async fn hub_socket_dir(
        &self,
        version: VersionId,
        space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        let named = self.of_version(version).await?;
        self.may_begin("the making of a socket directory", &named.name)?;
        let _starting = self.starting(named).await;
        self.check_starting(named).await?;
        self.node()
            .dirs
            .entry(instance.clone())
            .or_insert_with(|| named.name.clone());
        named.backend.hub_socket_dir(space, instance).await
    }

    /// Removes a space's data directory on its backend. A space with no
    /// backend recorded has none anywhere: nothing is removed. One on a
    /// backend that is not configured is refused with `Missing`, and can be
    /// asked again once the entry is back.
    pub async fn remove_space(&self, space: SpaceId) -> Result<()> {
        let name = self.recorded_space(space).await?;
        self.remove_space_on(name.as_deref(), space).await
    }

    /// The name of the space's backend, read before its records are
    /// deleted: `None` when none is recorded. A name that is not
    /// configured is refused with `Missing`, so that a deletion refuses
    /// before it deletes what it could not remove.
    pub async fn recorded_space(&self, space: SpaceId) -> Result<Option<String>> {
        match self.records.space(space).await? {
            None => Ok(None),
            Some(name) => Ok(Some(self.named(&name)?.name.clone())),
        }
    }

    /// Refuses with `Missing` when a backend that something is recorded on
    /// is not configured. `None`, recorded on none, passes.
    pub fn configured(&self, name: Option<&str>) -> Result<()> {
        match name {
            None => Ok(()),
            Some(name) => self.named(name).map(|_| ()),
        }
    }

    /// Removes a space's data directory on the backend `name`, read with
    /// [`Backends::recorded_space`] before the records went. `None` removes
    /// nothing.
    pub async fn remove_space_on(&self, name: Option<&str>, space: SpaceId) -> Result<()> {
        match name {
            None => Ok(()),
            Some(name) => {
                let named = self.named(name)?;
                self.may_begin("the removal of a space's data", &named.name)?;
                named.backend.remove_space(space).await
            }
        }
    }

    /// Stops the instance on the backend it runs on. It is then forgotten,
    /// but a second stop still reaches the same backend.
    ///
    /// An instance whose start the set refused before any backend was
    /// asked ran nowhere: its stop succeeds and stops nothing.
    pub async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        let named = match self.of_instance(&instance.instance_id) {
            Ok(named) => named,
            Err(_) if self.node().was_refused(&instance.instance_id) => return Ok(()),
            Err(e) => return Err(e),
        };
        named.backend.stop(instance, grace).await?;
        self.node().forget(&instance.instance_id);
        Ok(())
    }

    pub async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        self.of_instance(&instance.instance_id)?
            .backend
            .status(instance)
            .await
    }

    pub async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        match self.of_instance(&instance.instance_id) {
            Ok(named) => named.backend.probe(instance, check).await,
            Err(e) => ProbeResult::Failed(e.message),
        }
    }

    pub async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
        self.of_instance(&instance.instance_id)?
            .backend
            .connect(instance)
            .await
    }

    pub async fn logs(
        &self,
        instance: &InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> Result<LogStream> {
        let named = match self.of_instance(&instance.instance_id) {
            Ok(named) => named,
            // An instance this node does not know (it ended before a
            // restart, or was forgotten long ago) left its log on a
            // backend. With one backend there is no other to read it
            // from, as before the set; with several, nothing says which,
            // and none is guessed.
            Err(e) => match self.named.as_slice() {
                [only] => only,
                _ => return Err(e),
            },
        };
        named.backend.logs(instance, from_offset, follow).await
    }

    /// Removes a Hub socket directory on the backend that holds it.
    pub async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        let named = self.of_dir(instance)?;
        self.may_begin("the removal of a socket directory", &named.name)?;
        named.backend.remove_hub_socket_dir(instance).await?;
        self.node().dirs.remove(instance);
        Ok(())
    }

    pub async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        self.of_run(run).await?.backend.run_status(run).await
    }

    pub async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        self.of_run(run).await?.backend.stop_run(run, grace).await
    }

    /// Whether the run's backend was asked to start it (see
    /// [`crate::backend::Backend::run_was_started`]). Refused as the other
    /// operations of a run are when no backend is known for it.
    pub async fn run_was_started(&self, run: &RunRef) -> Result<Option<bool>> {
        Ok(self.of_run(run).await?.backend.run_was_started(run).await)
    }

    /// Whether the record of the run's start on its backend lasts
    /// ([`crate::backend::Backend::start_record_lasts`]). Refused as the
    /// other operations on a run are.
    pub async fn start_record_lasts(&self, run: &RunRef) -> Result<bool> {
        Ok(self.of_run(run).await?.backend.start_record_lasts())
    }

    /// Finishes a run that ended: its output taken over or removed, and
    /// its trees removed. It changes what the backend holds, so it is a
    /// step the work gate is asked about: a Hub that may not work takes no
    /// output and removes nothing, and the run's tree stays for the next
    /// holder of the database's lease, which finishes it (C58(2), C139(1)).
    pub async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        let named = self.of_run(run).await?;
        self.may_wind_down("the finish of a run", &named.name)?;
        named.backend.finish_run(run, keep_output).await
    }

    /// Removes what the run left, and forgets its unit on this node.
    pub async fn remove_run(&self, run: &RunRef) -> Result<()> {
        let named = self.of_run(run).await?;
        self.may_wind_down("the removal of a run", &named.name)?;
        named.backend.remove_run(run).await?;
        let mut node = self.node();
        node.forget(&run.instance_id);
        node.dirs.remove(&run.instance_id);
        Ok(())
    }

    /// Removes what is left of a run, for the sweep of the runs directory.
    /// A run that is recorded nowhere and that this node did not start
    /// (its record is gone, or was never written) is on no backend that
    /// could be named: each backend is asked to remove what it holds of
    /// it, and each holds nothing of a run that is not its own. Nothing is
    /// started or served this way.
    pub async fn remove_left_run(&self, run: &RunRef) -> Result<()> {
        match self.remove_run(run).await {
            Err(e) if matches!(BackendError::of(&e), Some(BackendError::Unassigned(_))) => {
                // Every backend is asked, also after one failed: the first
                // failure is answered once all were asked.
                let mut first = None;
                for named in &self.named {
                    self.may_wind_down("the removal of a run", &named.name)?;
                    if let Err(e) = named.backend.remove_run(run).await {
                        first.get_or_insert(e);
                    }
                }
                first.map_or(Ok(()), Err)
            }
            other => other,
        }
    }

    /// Every backend's instances, each backend with its own answer. This
    /// node then knows where each listed instance runs, unless it knew
    /// already.
    ///
    /// A backend that failed to list says nothing about its instances: a
    /// caller holds that backend's spaces as they are, starts no
    /// replacement and treats nothing as gone, until it lists again.
    pub async fn list(&self) -> Vec<(String, Result<Vec<ListedInstance>>)> {
        let mut all = Vec::new();
        for named in &self.named {
            all.push((named.name.clone(), self.list_named(named).await));
        }
        all
    }

    /// One backend's instances, as [`Backends::list`] gives them: to adopt
    /// those of a backend that failed to list before.
    pub async fn list_backend(&self, name: &str) -> Result<Vec<ListedInstance>> {
        self.list_named(self.named(name)?).await
    }

    async fn list_named(&self, named: &Named) -> Result<Vec<ListedInstance>> {
        let listed = named
            .backend
            .list()
            .await
            .map_err(|e| of_backend(named, e))?;
        let mut node = self.node();
        for instance in &listed {
            node.decide(&instance.instance.instance_id, &named.name);
        }
        Ok(listed)
    }

    /// Every backend's Hub socket directories, each backend with its own
    /// answer. Each listed directory is then removed on its own backend.
    /// A backend that failed to list keeps its directories: nothing is
    /// removed there until it lists again.
    pub async fn hub_socket_dirs(&self) -> Vec<(String, Result<Vec<InstanceId>>)> {
        let mut all = Vec::new();
        for named in &self.named {
            let dirs = named
                .backend
                .hub_socket_dirs()
                .await
                .map_err(|e| of_backend(named, e));
            if let Ok(dirs) = &dirs {
                let mut node = self.node();
                for id in dirs {
                    node.dirs
                        .entry(id.clone())
                        .or_insert_with(|| named.name.clone());
                }
            }
            all.push((named.name.clone(), dirs));
        }
        all
    }

    /// Plans an environment on the space's backend.
    pub async fn plan(
        &self,
        space: SpaceId,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
    ) -> Result<EnvironmentSpec> {
        self.of_space(space)
            .await?
            .backend
            .plan(plan, bundle_dir, space)
    }

    /// Checks an uploaded program on the backend `name`: against the sandbox
    /// its instances will run in ([`Environments::check_binary`]). By the
    /// backend the plan chose: the space may be on none yet, or move.
    pub async fn check_binary(
        &self,
        name: &str,
        bundle_dir: &Path,
        path: &str,
        max: u64,
    ) -> Result<openseat_types::plan::CheckedBinary> {
        let backend = Arc::clone(&self.named(name)?.backend);
        let (bundle_dir, path) = (bundle_dir.to_path_buf(), path.to_owned());
        // It reads and hashes the whole file: off the runtime's threads.
        tokio::task::spawn_blocking(move || backend.check_binary(&bundle_dir, &path, max))
            .await
            .map_err(|e| {
                Error::new(
                    ErrorCode::InstanceLost,
                    format!("the check of the uploaded program ended early: {e}"),
                )
            })?
    }

    /// Plans an environment with extra build steps on the space's backend.
    pub async fn plan_with_steps(
        &self,
        space: SpaceId,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        steps: &[PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        self.of_space(space)
            .await?
            .backend
            .plan_with_steps(plan, bundle_dir, space, steps, bundle)
    }

    /// Plans an environment inside an image on the space's backend (stage
    /// 4.3). Only a kind with images plans one. The image must be that
    /// backend's (C125(8)): one of another backend is refused as a
    /// mismatch, and no backend is asked.
    pub async fn plan_on_image(
        &self,
        space: SpaceId,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        steps: &[PlanStep],
        bundle: &str,
        image: &ImageUse,
    ) -> Result<EnvironmentSpec> {
        let named = self.of_space(space).await?;
        if image.backend != named.name {
            return Err(BackendError::Mismatch {
                recorded: named.name.clone(),
                chosen: image.backend.clone(),
            }
            .into());
        }
        named
            .backend
            .plan_on_image(plan, bundle_dir, space, steps, bundle, image)
    }

    /// What the backend `name` refuses of a plan on an image, asked when
    /// a deployment is planned (C138(10)): by the backend the plan chose,
    /// as the space may not be recorded on one yet.
    pub fn refused_on_image(
        &self,
        name: &str,
        plan: &EnvironmentPlan,
        steps: &[PlanStep],
    ) -> Result<()> {
        self.named(name)?.backend.refused_on_image(plan, steps)
    }

    /// Whether the backend `name` can build the environment of `plan`
    /// ([`Environments::able_to_build`]): by the backend the plan chose, as
    /// the space may not be recorded on one yet.
    pub async fn able_to_build(&self, name: &str, plan: &EnvironmentPlan) -> Result<()> {
        self.named(name)?.backend.able_to_build(plan).await
    }

    /// The images each configured backend found (stage 4.3): one entry
    /// per backend, empty for a kind without images.
    pub async fn images(&self) -> Vec<(String, Result<Vec<FoundImage>>)> {
        self.images_but(&HashSet::new()).await
    }

    /// As [`Self::images`], without the backends named in `apart`, whose
    /// images are not examined.
    pub async fn images_but(
        &self,
        apart: &HashSet<String>,
    ) -> Vec<(String, Result<Vec<FoundImage>>)> {
        let mut all = Vec::new();
        for named in &self.named {
            if apart.contains(&named.name) {
                continue;
            }
            let found = named
                .backend
                .images()
                .await
                .map_err(|e| of_backend(named, e));
            all.push((named.name.clone(), found));
        }
        all
    }

    /// As [`Self::images`], and starts nothing (C141(4)): an id not
    /// examined yet is shown as such, for `admin images`.
    pub async fn images_listed(&self) -> Vec<(String, Result<Vec<FoundImage>>)> {
        let mut all = Vec::new();
        for named in &self.named {
            let found = named
                .backend
                .images_listed()
                .await
                .map_err(|e| of_backend(named, e));
            all.push((named.name.clone(), found));
        }
        all
    }

    /// The image ids versions need that the backend `name` last found
    /// absent from its runtime's storage (§5, piece 4.3-I).
    pub fn images_absent(&self, name: &str) -> Vec<String> {
        self.records.images_absent(name)
    }

    /// Notes, for the backend `name`, image ids found absent from its
    /// runtime's storage and ids found present again: what a kind learns
    /// in its housekeeping, said by whoever learnt it (§5, piece 4.3-I).
    pub fn note_images(&self, name: &str, absent: &[String], present: &[String]) {
        self.records.note_images(name, absent, present);
    }

    /// The notes each backend keeps of its own that cannot be read
    /// (C139(5)), each said with the backend's name.
    pub async fn unreadable_notes(&self) -> Vec<String> {
        let mut all = Vec::new();
        for named in &self.named {
            for note in named.backend.unreadable_notes().await {
                all.push(format!("backend `{}`: {note}", named.name));
            }
        }
        all
    }

    /// Whether the environment at `path` is surely not there
    /// ([`crate::backend::Environments::environment_missing`]), asked of the
    /// backend `name`. Refused for a backend that is not configured.
    pub async fn environment_missing(&self, name: &str, path: &Path) -> Result<bool> {
        let missing = self.named(name)?.backend.environment_missing(path).await;
        missing.map_err(|e| crate::backend::io_error("cannot look at the environment", &e))
    }

    /// Whether the environment was built for another platform, asked of
    /// the backend recorded for it. `None` when none is recorded or there
    /// is no finished environment.
    pub async fn platform_changed(&self, key: &str) -> Result<Option<bool>> {
        match self.records.environment(key).await? {
            None => Ok(None),
            Some(name) => {
                // The kind reads the environment's record from the data
                // directory: in a guarded call that is awaited, so that
                // no thread of the runtime waits on it (C144(5)).
                let backend = Arc::clone(&self.named(&name)?.backend);
                let key = key.to_owned();
                openseat_types::shared::files::call(move || Ok(backend.platform_changed(&key)))
                    .await
                    .map_err(|e| {
                        crate::backend::io_error("cannot read the environment's record", &e)
                    })
            }
        }
    }

    /// Chooses package versions in a build sandbox of the space's backend.
    /// Refused on a stopped backend.
    pub async fn resolve(
        &self,
        space: SpaceId,
        request: ResolveRequest,
        log: LogSink,
    ) -> Result<Resolved> {
        let named = self.of_space(space).await?;
        self.may_begin("a resolution", &named.name)?;
        let id = request.id;
        match self
            .build(named, || Ok(()), named.backend.resolve(request, log))
            .await
        {
            Build::Done(resolved) => Ok(resolved),
            Build::Refused(e) => Err(e),
            // What the resolution made is discarded: nothing of a stopped
            // backend's work is used.
            Build::Cancelled(mut e) | Build::StoppedAfter(_, mut e) => {
                if let Err(discarded) = named.backend.discard_resolution(id).await {
                    e.message = format!(
                        "{}; what the resolution made could not be discarded: {}",
                        e.message, discarded.message
                    );
                }
                Err(e)
            }
        }
    }

    /// Removes what a resolution for the space left on its backend.
    pub async fn discard_resolution(&self, space: SpaceId, id: BuildId) -> Result<()> {
        let named = self.of_space(space).await?;
        self.may_begin("the removal of a resolution", &named.name)?;
        named.backend.discard_resolution(id).await
    }

    /// Removes an environment on the backend recorded for it. An environment with none recorded is removed
    /// nowhere.
    pub async fn remove_environment(
        &self,
        key: &str,
        still_unused: Option<ReplaceCheck>,
    ) -> Result<()> {
        let name = self.records.environment(key).await?;
        self.remove_environment_on(name.as_deref(), key, still_unused)
            .await
    }

    /// Removes an environment on the backend `name`, read before its
    /// record went. `None` removes nothing. What a build that was cut off
    /// left there is put right first, by its runner, which alone can
    /// remove what is still a build's.
    pub async fn remove_environment_on(
        &self,
        name: Option<&str>,
        key: &str,
        still_unused: Option<ReplaceCheck>,
    ) -> Result<()> {
        let Some(name) = name else {
            return Ok(());
        };
        self.may_begin("the removal of an environment", name)?;
        let backend = Arc::clone(&self.named(name)?.backend);
        if let Err(e) = backend.heal(key).await {
            // A note no build owns stays until an operator clears it: the
            // key is held and named in `admin status` (C129(3)).
            if e.code == ErrorCode::RestoreBuildNoteUnknown {
                self.hold_failed(key, name, e.clone());
            }
            return Err(e);
        }
        // Under the key's lock, which puts right again what a build cut
        // off meanwhile left, and reads there whether the key is still
        // unused (C129(2)).
        backend.remove(key, still_unused).await?;
        // A key that was held is held no longer once it is gone.
        self.put_right(key, name);
        Ok(())
    }

    /// Puts right, on every backend, what an earlier release left under a
    /// bare name ([`Environments::heal_bare`]): once, at start, before
    /// anything is deployed. Each backend with the keys it could not put
    /// right, or with the refusal of a heal skipped while the Hub may not
    /// work.
    pub async fn heal_bare_environments(&self) -> Vec<(String, Result<Vec<(String, Error)>>)> {
        let mut all = Vec::new();
        for named in &self.named {
            // Refused, it is said as skipped (C59(3)): never as a heal
            // with nothing left to put right. It is done at the next start.
            if let Err(e) = self.may_begin("a heal", &named.name) {
                all.push((named.name.clone(), Err(e)));
                continue;
            }
            let failed = named.backend.heal_bare().await;
            // Held as a failure at use is (C129(1)).
            for (key, e) in &failed {
                self.hold_failed(key, &named.name, e.clone());
            }
            all.push((named.name.clone(), Ok(failed)));
        }
        all
    }

    /// Why the backend `name` refuses the runtime of every start until its
    /// check sees one ([`crate::Backend::runtime_refusal`]). Refused for a
    /// backend that is not configured.
    pub fn runtime_refusal(&self, name: &str) -> Result<Option<String>> {
        Ok(self.named(name)?.backend.runtime_refusal())
    }

    /// Has the backend `name` try again a refusal of its runtime that
    /// stands ([`crate::Backend::retry_runtime`], C148(2)). Refused for a
    /// backend that is not configured.
    pub async fn retry_runtime(&self, name: &str) -> Result<()> {
        self.named(name)?.backend.retry_runtime().await
    }

    /// Whether the backend `name`, while it refuses its runtime, lets the
    /// next start through as the test of the refusal
    /// ([`crate::Backend::runtime_test`], C149(1)). Refused for a backend
    /// that is not configured.
    pub fn runtime_test(&self, name: &str) -> Result<bool> {
        Ok(self.named(name)?.backend.runtime_test())
    }

    /// Has every backend establish its protections.
    pub async fn establish_all(&self) -> Vec<(String, Result<Capabilities>)> {
        self.establish_all_but(&HashSet::new()).await
    }

    /// As [`Self::establish_all`], leaving the backends named in `apart`
    /// as they were made: nothing of theirs is probed.
    pub async fn establish_all_but(
        &self,
        apart: &HashSet<String>,
    ) -> Vec<(String, Result<Capabilities>)> {
        let mut all = Vec::new();
        for named in &self.named {
            if apart.contains(&named.name) {
                continue;
            }
            all.push((named.name.clone(), named.backend.establish().await));
        }
        all
    }

    /// Runs every backend's own clean-up.
    pub async fn housekeeping_all(&self) -> Vec<(String, Result<()>)> {
        self.housekeeping_where(|_| true).await
    }

    /// Runs the own clean-up of the backends named in `names` alone: of
    /// the kinds whose clean-up has parts that are due more often than
    /// the Hub's hourly one.
    pub async fn housekeeping_of(&self, names: &HashSet<String>) -> Vec<(String, Result<()>)> {
        self.housekeeping_where(|name| names.contains(name)).await
    }

    async fn housekeeping_where(&self, wanted: impl Fn(&str) -> bool) -> Vec<(String, Result<()>)> {
        let mut all = Vec::new();
        for named in self.named.iter().filter(|named| wanted(&named.name)) {
            let done = match self.may_begin("the backend's own clean-up", &named.name) {
                Ok(()) => named.backend.housekeeping().await,
                Err(e) => Err(e),
            };
            all.push((named.name.clone(), done));
        }
        all
    }
}

/// Prefixes an error with the backend's name, keeping its code.
fn of_backend(named: &Named, mut error: Error) -> Error {
    error.message = format!("the backend `{}`: {}", named.name, error.message);
    error
}

/// Refuses a start whose environment is not on disk, before the backend is
/// asked: a program that is not there would look like a crash of the
/// application. Asked anew by each start, so an environment that is there
/// again is used again. An instance without an environment has an empty
/// path.
async fn environment_there(named: &Named, path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    match named.backend.environment_missing(path).await {
        Ok(false) => Ok(()),
        Ok(true) => {
            tracing::warn!(
                backend = %named.name,
                environment = %path.display(),
                "a start is refused: its environment is not on disk"
            );
            Err(crate::error::environment_missing())
        }
        Err(e) => {
            tracing::warn!(
                backend = %named.name,
                environment = %path.display(),
                "a start is refused: its environment cannot be looked at: {e}"
            );
            Err(crate::error::environment_not_seen())
        }
    }
}

/// Fails with `isolation.protection_missing`, naming the backend, when a protection `named` requires is not in effect for `work`:
/// each column of the protections gates its own work (C139(2)).
fn require(named: &Named, work: Work) -> Result<()> {
    let missing = named
        .backend
        .capabilities()
        .missing_for(&named.required, work);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(protection_missing_for(named, &missing, work))
    }
}

/// How a build ([`Backends::build`]) ended.
enum Build<T> {
    /// Built, and the backend is not stopped.
    Done(T),
    /// Refused before it began, or failed by itself.
    Refused(Error),
    /// Cancelled by a stop of the backend while it ran.
    Cancelled(Error),
    /// Built, but the backend was stopped meanwhile: what it made is not
    /// to be used.
    StoppedAfter(T, Error),
}

/// The refusal of a start because `named` lacks a protection it requires.
/// It carries the mark of a refusal made before the start.
fn protection_missing(named: &Named, missing: &[Protection]) -> Error {
    protection_missing_for(named, missing, Work::Instances)
}

/// [`protection_missing`] for `work`: the refusal names the column.
fn protection_missing_for(named: &Named, missing: &[Protection], work: Work) -> Error {
    let names: Vec<&str> = missing.iter().map(|p| p.as_str()).collect();
    let column = match work {
        Work::Instances => String::new(),
        other => format!(" for {other}"),
    };
    let refusal = Error::new(
        ErrorCode::IsolationProtectionMissing,
        format!(
            "the backend `{}` cannot provide{column}: {}. Fix its host, or remove these from its \
             required protections if this is a development machine",
            named.name,
            names.join(", ")
        ),
    )
    .with_detail(names);
    crate::error::mark_protection(refusal, &named.name)
}

/// The answer of a start that made something, found its backend stopped
/// meanwhile, and could not stop what it made. It keeps the refusal's code
/// but not its mark: something may run, and the caller must stop it.
fn started_then_refused(refusal: &Error, stop: &Error) -> Error {
    Error::new(
        refusal.code,
        format!(
            "{} It was started before the stop and could not be stopped yet: {}",
            refusal.message, stop.message
        ),
    )
}

/// [`Records`] in memory, for tests. A run's backend is its version's, as
/// in the store. Container-side ids answer as the store's do: a space
/// exists once [`MemoryRecords::add_space`] or
/// [`MemoryRecords::set_space`] named it, and until
/// [`MemoryRecords::delete_space`], which moves its id to being released.
#[derive(Debug, Default)]
pub struct MemoryRecords {
    inner: Mutex<MemoryInner>,
    absent: AbsentImages,
}

#[derive(Debug, Default)]
struct MemoryInner {
    spaces: HashMap<SpaceId, String>,
    versions: HashMap<VersionId, String>,
    runs: HashMap<RunId, VersionId>,
    environments: HashMap<String, String>,
    states: HashMap<String, BackendState>,
    /// Spaces that exist, with or without a backend.
    existing: std::collections::HashSet<SpaceId>,
    /// Each space's id and whether it is being released.
    container_uids: HashMap<SpaceId, (u32, bool)>,
    /// The image ids needed, once a test said them; `None`: not known.
    images_needed: Option<Vec<String>>,
    /// The spaces whose move is under way, once a test said them; `None`:
    /// not known.
    moving: Option<std::collections::HashSet<SpaceId>>,
    /// The volumes that exist, each with its group.
    volumes: HashMap<VolumeId, Option<u32>>,
}

impl MemoryRecords {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, MemoryInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records a space's backend, replacing what was there, as a move does.
    pub fn set_space(&self, space: SpaceId, name: &str) {
        let mut inner = self.lock();
        inner.existing.insert(space);
        inner.spaces.insert(space, name.to_owned());
    }

    /// Says whether a move of `space` is under way; the records then know
    /// of every space (C147(4)).
    pub fn set_move_under_way(&self, space: SpaceId, under_way: bool) {
        let mut inner = self.lock();
        let moving = inner.moving.get_or_insert_with(Default::default);
        if under_way {
            moving.insert(space);
        } else {
            moving.remove(&space);
        }
    }

    /// Records a volume with its group, if it has one.
    pub fn set_volume_group(&self, id: VolumeId, group: Option<u32>) {
        self.lock().volumes.insert(id, group);
    }

    /// Records that a space exists, with no backend yet.
    pub fn add_space(&self, space: SpaceId) {
        self.lock().existing.insert(space);
    }

    /// Records an id as the store holds it: for a space that exists, or
    /// being released for one whose row is gone (`check` copies the
    /// store's ids this way, C125(5)).
    pub fn set_container_uid(&self, stored: &StoredUid) {
        self.lock()
            .container_uids
            .insert(stored.space, (stored.uid, stored.releasing));
    }

    /// Deletes a space as the store does: its backend goes, and its id,
    /// if any, is being released until [`MemoryRecords::end_last_data_row`].
    pub fn delete_space(&self, space: SpaceId) {
        let mut inner = self.lock();
        inner.existing.remove(&space);
        inner.spaces.remove(&space);
        if let Some((_, releasing)) = inner.container_uids.get_mut(&space) {
            *releasing = true;
        }
    }

    pub fn set_version(&self, version: VersionId, name: &str) {
        self.lock().versions.insert(version, name.to_owned());
    }

    /// Records the version a run is of.
    pub fn set_run(&self, run: RunId, version: VersionId) {
        self.lock().runs.insert(run, version);
    }

    pub fn set_environment(&self, key: &str, name: &str) {
        self.lock()
            .environments
            .insert(key.to_owned(), name.to_owned());
    }

    pub fn set_state(&self, name: &str, state: BackendState) {
        self.lock().states.insert(name.to_owned(), state);
    }
}

impl Records for MemoryRecords {
    fn volume_group(&self, id: VolumeId) -> BoxFuture<'_, Result<Option<u32>>> {
        let found = self.lock().volumes.get(&id).copied();
        Box::pin(async move {
            found.ok_or_else(|| {
                Error::new(
                    ErrorCode::VolumeNotFound,
                    format!("there is no volume {id}"),
                )
            })
        })
    }

    fn space(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<String>>> {
        let found = self.lock().spaces.get(&space).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn record_space<'a>(&'a self, space: SpaceId, name: &'a str) -> BoxFuture<'a, Result<String>> {
        let recorded = self
            .lock()
            .spaces
            .entry(space)
            .or_insert_with(|| name.to_owned())
            .clone();
        Box::pin(async move { Ok(recorded) })
    }

    fn version(&self, version: VersionId) -> BoxFuture<'_, Result<Option<String>>> {
        let found = self.lock().versions.get(&version).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn run(&self, run: RunId) -> BoxFuture<'_, Result<Option<String>>> {
        let inner = self.lock();
        let found = inner
            .runs
            .get(&run)
            .and_then(|version| inner.versions.get(version))
            .cloned();
        Box::pin(async move { Ok(found) })
    }

    fn environment<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>> {
        let found = self.lock().environments.get(key).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn state<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<BackendState>>> {
        let found = self.lock().states.get(name).copied();
        Box::pin(async move { Ok(found) })
    }

    fn container_uid(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<u32>>> {
        let inner = self.lock();
        let found = match inner.container_uids.get(&space) {
            Some((uid, _)) => Ok(Some(*uid)),
            None if inner.existing.contains(&space) => Ok(None),
            None => Err(no_such_space(space)),
        };
        Box::pin(async move { found })
    }

    fn allocate_container_uid(
        &self,
        space: SpaceId,
        first: u32,
        last: u32,
    ) -> BoxFuture<'_, Result<Option<u32>>> {
        let given = self.allocate(space, first, last);
        Box::pin(async move { given })
    }

    fn container_uids(&self) -> BoxFuture<'_, Result<Vec<StoredUid>>> {
        let mut held: Vec<StoredUid> = self
            .lock()
            .container_uids
            .iter()
            .map(|(space, (uid, releasing))| StoredUid {
                space: *space,
                uid: *uid,
                releasing: *releasing,
            })
            .collect();
        held.sort_by_key(|stored| stored.uid);
        Box::pin(async move { Ok(held) })
    }

    fn move_under_way(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<bool>>> {
        let known = self
            .lock()
            .moving
            .as_ref()
            .map(|moving| moving.contains(&space));
        Box::pin(async move { Ok(known) })
    }

    fn images_needed(&self) -> BoxFuture<'_, Result<Vec<String>>> {
        let needed = self.lock().images_needed.clone();
        Box::pin(async move {
            needed.ok_or_else(|| {
                crate::error::unsupported_here("these records were told of no images needed")
            })
        })
    }

    fn note_images(&self, backend: &str, absent: &[String], present: &[String]) {
        self.absent.note(backend, absent, present);
    }

    fn images_absent(&self, backend: &str) -> Vec<String> {
        self.absent.of(backend)
    }
}

impl MemoryRecords {
    /// The image ids stored versions need, as the store would answer
    /// [`Records::images_needed`] (piece 4.3-I).
    pub fn set_images_needed(&self, ids: &[&str]) {
        self.lock().images_needed = Some(ids.iter().map(|id| (*id).to_owned()).collect());
    }

    /// What the store does when the last row of remains for a deleted
    /// space's data ends (C132(1)): an id being released is released and
    /// may be given again. Nothing for a space that exists, or one whose id
    /// is in use.
    pub fn end_last_data_row(&self, space: SpaceId) {
        let mut inner = self.lock();
        if !inner.existing.contains(&space)
            && matches!(inner.container_uids.get(&space), Some((_, true)))
        {
            inner.container_uids.remove(&space);
        }
    }

    fn allocate(&self, space: SpaceId, first: u32, last: u32) -> Result<Option<u32>> {
        if first > last {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "the first id of the range is greater than its last",
            ));
        }
        let mut inner = self.lock();
        if !inner.existing.contains(&space) {
            return Err(no_such_space(space));
        }
        if let Some((uid, _)) = inner.container_uids.get(&space) {
            let uid = *uid;
            return if (first..=last).contains(&uid) {
                Ok(Some(uid))
            } else {
                Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!(
                        "the space {space} holds the container-side id {uid}, outside the range \
                         [{first}, {last}] asked for: a space keeps its id while anything owned \
                         by it is left"
                    ),
                ))
            };
        }
        let held: std::collections::HashSet<u32> =
            inner.container_uids.values().map(|(uid, _)| *uid).collect();
        let free = (first..=last).find(|uid| !held.contains(uid));
        if let Some(uid) = free {
            inner.container_uids.insert(space, (uid, false));
        }
        Ok(free)
    }
}

/// The store's answer for a space it does not have.
fn no_such_space(space: SpaceId) -> Error {
    Error::new(
        ErrorCode::RequestNotFound,
        format!("no space {space} is recorded"),
    )
}
