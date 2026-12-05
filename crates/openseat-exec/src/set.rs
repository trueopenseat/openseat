//! The Hub's backends by name, and the routing of every operation to one
//! of them.
//!
//! Which backend an operation is for is read, at each call, from what the
//! store records ([`Records`]): a space's backend, a version's, a run's
//! (its version's) and an environment's, and each backend's state. No map
//! of spaces is kept here. The only memory of this node is which backend
//! started or listed an instance here, since an instance id is a fact of
//! the node, not of the store.
//!
//! Nothing falls through: a name that is not configured answers `Missing`,
//! something recorded on no backend answers `Unassigned`, an instance this
//! node does not know answers `instance.lost`, and no operation ever tries
//! another backend instead. Operations that start or prepare something
//! refuse a `stopped` backend; those that stop, list, read or remove work
//! on every backend.

use crate::backend::{
    BoxFuture, Capabilities, Capacity, Check, DynBackend, EnvironmentRef, EnvironmentSpec,
    Environments, HubSocketPlace, InstanceRef, ListedInstance, LogSink, ProbeResult, Protection,
    RunRef, Status, unknown_instance,
};
use crate::error::Error as BackendError;
use crate::logs::LogStream;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, RunId, SpaceId, VersionId};
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::net::UnixStream;

/// A backend's state as the store records it.
///
/// The same values as the API's `BackendState`; this copy goes once that
/// type is shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendState {
    /// Takes new spaces and runs everything.
    Open,
    /// Takes no new space; what is on it goes on.
    Closed,
    /// Starts nothing.
    Stopped,
    /// Its entry is gone from the configuration. Shown, never stored.
    Missing,
}

/// What the store records about backends. Implemented over the store by
/// the deployer; [`MemoryRecords`] keeps it in memory for tests.
pub trait Records: Send + Sync + 'static {
    /// The backend recorded for a space, if any.
    fn space(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<String>>>;
    /// Records `name` for a space that has no backend yet, and answers
    /// what is recorded then, which may be another name.
    fn record_space<'a>(&'a self, space: SpaceId, name: &'a str) -> BoxFuture<'a, Result<String>>;
    /// The backend recorded for a version, if any.
    fn version(&self, version: VersionId) -> BoxFuture<'_, Result<Option<String>>>;
    /// The backend of a run: its version's.
    fn run(&self, run: RunId) -> BoxFuture<'_, Result<Option<String>>>;
    /// The backend recorded for an environment, by its key.
    fn environment<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>>;
    /// A backend's state. `None`: not recorded, which is taken as open.
    fn state<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<BackendState>>>;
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

/// The Hub's backends.
pub struct Backends {
    named: Vec<Named>,
    default: String,
    records: Arc<dyn Records>,
    /// The backend of each instance started, listed or given a Hub socket
    /// directory on this node.
    on_node: Mutex<HashMap<InstanceId, String>>,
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
    /// is read only for that choice.
    pub fn new(named: Vec<Named>, default: &str, records: Arc<dyn Records>) -> Self {
        Self {
            named,
            default: default.to_owned(),
            records,
            on_node: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, name: &str) -> Option<&Named> {
        self.named.iter().find(|n| n.name == name)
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

    fn node(&self) -> MutexGuard<'_, HashMap<InstanceId, String>> {
        self.on_node.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn note(&self, instance: &InstanceId, name: &str) {
        self.node().insert(instance.clone(), name.to_owned());
    }

    /// The backend that started or listed the instance on this node.
    fn of_instance(&self, instance: &InstanceId) -> Result<&Named> {
        let name = self
            .node()
            .get(instance)
            .cloned()
            .ok_or_else(|| unknown_instance(&InstanceRef::new(instance.clone())))?;
        self.named(&name)
    }

    /// Refuses a backend that is stopped, or recorded as missing, for an
    /// operation that starts or prepares something.
    async fn check_starting(&self, named: &Named) -> Result<()> {
        match self.records.state(&named.name).await? {
            Some(BackendState::Stopped) => Err(BackendError::Stopped(named.name.clone()).into()),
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

    async fn of_run(&self, run: RunId) -> Result<&Named> {
        match self.records.run(run).await? {
            Some(name) => self.named(&name),
            None => Err(BackendError::Unassigned(format!("the run `{run}`")).into()),
        }
    }

    /// Records `name` as the space's backend, if it has none, before
    /// anything is prepared for the space there. Refuses a name that is
    /// not configured, a stopped backend, and a space recorded on another.
    pub async fn choose_for(&self, space: SpaceId, name: &str) -> Result<&Named> {
        let named = self.named(name)?;
        self.check_starting(named).await?;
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
        require(self.of_space(space).await?)
    }

    /// What a backend's instances are counted against. A name that is not
    /// configured counts against the host: nothing starts there anyway.
    pub fn budget_of(&self, name: &str) -> Budget {
        match self.get(name).map(|n| n.backend.capabilities().capacity) {
            Some(Capacity::Own) => Budget::Own(name.to_owned()),
            Some(Capacity::Host) | None => Budget::Host,
        }
    }

    /// Starts an instance on its version's backend. Refused on a stopped
    /// backend, and when a required protection is established missing or
    /// partial; a pending one does not refuse it.
    pub async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        let named = self.of_version(spec.version_id).await?;
        self.check_starting(named).await?;
        if let Some(refused) = named
            .backend
            .capabilities()
            .refuses_instance(&named.required)
        {
            return Err(protection_missing(named, &refused));
        }
        self.note(&spec.instance_id, &named.name);
        named.backend.start(spec).await
    }

    /// Starts a run on its version's backend. Refused on a stopped backend
    /// and while a required protection is not present.
    pub async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        let named = self.of_version(spec.version_id).await?;
        self.check_starting(named).await?;
        require(named)?;
        self.note(&spec.instance_id, &named.name);
        named.backend.start_run(spec).await
    }

    /// Builds an environment on the backend of the space it is for.
    /// Refused on a stopped backend and while a required protection is not
    /// present.
    pub async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        let named = self.of_space(spec.space_id).await?;
        self.check_starting(named).await?;
        require(named)?;
        named.backend.prepare(spec, log).await
    }

    pub async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        let named = self.of_space(space).await?;
        self.check_starting(named).await?;
        named.backend.prepare_space(space).await
    }

    pub async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        self.of_space(space)
            .await?
            .backend
            .space_data_empty(space)
            .await
    }

    pub async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        self.of_space(space)
            .await?
            .backend
            .hand_over_space(space)
            .await
    }

    /// Takes the space's handed-over data on the backend recorded for the
    /// space. Refused on a stopped backend.
    pub async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        let named = self.of_space(space).await?;
        self.check_starting(named).await?;
        named.backend.take_space(space).await
    }

    /// Makes the directory of a unit's Hub socket on the space's backend.
    pub async fn hub_socket_dir(
        &self,
        space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        let named = self.of_space(space).await?;
        self.note(instance, &named.name);
        named.backend.hub_socket_dir(space, instance).await
    }

    /// Removes a space's data directory on its backend. A space with no
    /// backend recorded has none anywhere: nothing is removed. One on a
    /// backend that is not configured is refused with `Missing`, and can be
    /// asked again once the entry is back.
    pub async fn remove_space(&self, space: SpaceId) -> Result<()> {
        match self.records.space(space).await? {
            None => Ok(()),
            Some(name) => self.named(&name)?.backend.remove_space(space).await,
        }
    }

    pub async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        self.of_instance(&instance.instance_id)?
            .backend
            .stop(instance, grace)
            .await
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

    pub async fn connect(&self, instance: &InstanceRef) -> Result<UnixStream> {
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
        self.of_instance(&instance.instance_id)?
            .backend
            .logs(instance, from_offset, follow)
            .await
    }

    pub async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        self.of_instance(instance)?
            .backend
            .remove_hub_socket_dir(instance)
            .await
    }

    pub async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        self.of_run(run.run_id).await?.backend.run_status(run).await
    }

    pub async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        self.of_run(run.run_id)
            .await?
            .backend
            .stop_run(run, grace)
            .await
    }

    pub async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        self.of_run(run.run_id)
            .await?
            .backend
            .finish_run(run, keep_output)
            .await
    }

    pub async fn remove_run(&self, run: &RunRef) -> Result<()> {
        self.of_run(run.run_id).await?.backend.remove_run(run).await
    }

    /// Every instance of every backend, each with its backend's name. This
    /// node then knows the backend of each.
    pub async fn list(&self) -> Result<Vec<(String, ListedInstance)>> {
        let mut all = Vec::new();
        for named in &self.named {
            let listed = named
                .backend
                .list()
                .await
                .map_err(|e| of_backend(named, e))?;
            for instance in listed {
                self.note(&instance.instance.instance_id, &named.name);
                all.push((named.name.clone(), instance));
            }
        }
        Ok(all)
    }

    /// The Hub socket directories of every backend, as (backend, instance)
    /// pairs. Each is then removed on its own backend.
    pub async fn hub_socket_dirs(&self) -> Result<Vec<(String, InstanceId)>> {
        let mut all = Vec::new();
        for named in &self.named {
            let dirs = named
                .backend
                .hub_socket_dirs()
                .await
                .map_err(|e| of_backend(named, e))?;
            for id in dirs {
                self.note(&id, &named.name);
                all.push((named.name.clone(), id));
            }
        }
        Ok(all)
    }

    /// Removes an environment on the backend recorded for it. An
    /// environment with none recorded is removed nowhere.
    pub async fn remove_environment(&self, key: &str) -> Result<()> {
        match self.records.environment(key).await? {
            None => Ok(()),
            Some(name) => self.named(&name)?.backend.remove(key),
        }
    }

    /// Has every backend establish its protections.
    pub async fn establish_all(&self) -> Vec<(String, Result<Capabilities>)> {
        let mut all = Vec::new();
        for named in &self.named {
            all.push((named.name.clone(), named.backend.establish().await));
        }
        all
    }

    /// Runs every backend's own clean-up.
    pub async fn housekeeping_all(&self) -> Vec<(String, Result<()>)> {
        let mut all = Vec::new();
        for named in &self.named {
            all.push((named.name.clone(), named.backend.housekeeping().await));
        }
        all
    }
}

/// Prefixes an error with the backend's name, keeping its code.
fn of_backend(named: &Named, mut error: Error) -> Error {
    error.message = format!("the backend `{}`: {}", named.name, error.message);
    error
}

/// Fails with `isolation.protection_missing`, naming the backend, while a
/// required protection is not present for instances.
fn require(named: &Named) -> Result<()> {
    let missing = named.backend.capabilities().missing(&named.required);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(protection_missing(named, &missing))
    }
}

fn protection_missing(named: &Named, missing: &[Protection]) -> Error {
    let names: Vec<&str> = missing.iter().map(|p| p.as_str()).collect();
    Error::new(
        ErrorCode::IsolationProtectionMissing,
        format!(
            "the backend `{}` cannot provide: {}. Fix its host, or remove these from its \
             required protections if this is a development machine",
            named.name,
            names.join(", ")
        ),
    )
    .with_detail(names)
}

/// [`Records`] in memory, for tests. A run's backend is its version's, as
/// in the store.
#[derive(Debug, Default)]
pub struct MemoryRecords {
    inner: Mutex<MemoryInner>,
}

#[derive(Debug, Default)]
struct MemoryInner {
    spaces: HashMap<SpaceId, String>,
    versions: HashMap<VersionId, String>,
    runs: HashMap<RunId, VersionId>,
    environments: HashMap<String, String>,
    states: HashMap<String, BackendState>,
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
        self.lock().spaces.insert(space, name.to_owned());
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
}
