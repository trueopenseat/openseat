//! The `Dispatcher`: what the proxy, the deployer and the Hub's API call.

use crate::clock::Clock;
use crate::rollout::Change;
use crate::scaler::{Budgets, HostBudget};
use crate::space::{Ctx, Shared, SpaceCore, drive};
use openseat_exec::InstanceRef;
use openseat_exec::set::Backends;
use openseat_telemetry::Metrics;
use openseat_types::api::instances::InstanceState;
use openseat_types::api::spaces::SpaceState;
use openseat_types::config::{DispatchConfig, LimitsConfig};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::EventSink;
use openseat_types::id::{ContentSessionId, InstanceId, SpaceId, UserId, VersionId};
use openseat_types::plan::{Readiness, SlotUnit};
use openseat_types::ports::{Signer, Viewer};
use openseat_types::settings::EffectiveSettings;
use openseat_types::spec::{InstanceSpec, VolumeMount};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;
use tokio::sync::oneshot;

/// How long a first page request waits for the claim's answer.
const FIRST_PAGE_MS: u64 = 1_000;
/// How long a first page waits for a start to begin its claim.
const FIRST_PAGE_START_MS: u64 = 150;
/// How often it looks.
const FIRST_PAGE_STEP: Duration = Duration::from_millis(20);

/// Makes the spec of one new instance of a space.
///
/// The deployer knows everything about a version except what differs
/// between instances: the instance id, and with it the socket path that
/// replaces the `{socket}` placeholder and the value of
/// `OPENSEAT_INSTANCE`. The dispatcher picks the id and asks the template
/// for the finished spec. It then writes the instance id, space, version,
/// spec hash and start time into the spec and its metadata itself, so a
/// template cannot get those wrong.
///
/// Called outside every lock; it may read files but should be quick.
pub trait SpecTemplate: Send + Sync {
    fn instance_spec(&self, instance: &InstanceId) -> Result<InstanceSpec>;

    /// The volumes that each instance of the spec mounts, which its status
    /// names: a volume is not removed while an instance has it.
    fn volumes(&self) -> Vec<VolumeMount> {
        Vec::new()
    }
}

impl<F> SpecTemplate for F
where
    F: Fn(&InstanceId) -> Result<InstanceSpec> + Send + Sync,
{
    fn instance_spec(&self, instance: &InstanceId) -> Result<InstanceSpec> {
        self(instance)
    }
}

/// What a space should be running, and how it is dispatched.
#[derive(Clone)]
pub struct WantedSpec {
    /// The space's name, for the `openseat.space` attribute of metrics.
    pub space_name: String,
    /// The content type's name, for metrics.
    pub content_type: String,
    /// Decides whether running instances are replaced.
    pub spec_hash: String,
    pub version_id: VersionId,
    /// The version's number, as people see it.
    pub version: u32,
    pub slot_unit: SlotUnit,
    pub readiness: Readiness,
    /// A check repeated while an instance is ready. An instance that
    /// fails it `health_failures` times in a row counts as crashed.
    pub health: Option<Readiness>,
    /// One request sent to an instance after its readiness check passed
    /// and before it is marked ready.
    pub warmup: Option<openseat_types::plan::Warmup>,
    /// Capacity, session and resource settings. A change to these alone
    /// (same spec hash) applies at once and restarts nothing.
    pub settings: EffectiveSettings,
    pub template: Arc<dyn SpecTemplate>,
    /// The backend the instances run on, as the store records it for the
    /// version (stage 4). Their budget is that backend's.
    pub backend: String,
    /// The space's `wanted` number that the spec was built from (stage
    /// 5, C99). A place among the nodes of a cluster is asked for with
    /// it; it restarts nothing. Zero where no places are asked for.
    pub wanted: i64,
    /// The name of the tree of the environment the spec's instances run
    /// from (`<key>.<claim>`). A tree is held by every spec that names it
    /// (stage 5, C147(2)). `None` where the spec names none.
    pub environment_tree: Option<String>,
}

impl fmt::Debug for WantedSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WantedSpec")
            .field("space_name", &self.space_name)
            .field("spec_hash", &self.spec_hash)
            .field("version", &self.version)
            .field("slot_unit", &self.slot_unit)
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

/// How a change to what is running is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// Start one instance with the new spec and wait until it is ready;
    /// only then drain the existing ones. If it does not become ready the
    /// existing instances keep serving and the change fails. When nothing
    /// is running, nothing is started: the next start uses the new spec.
    ReadyFirst,
    /// As `ReadyFirst`, but one instance is started and must become ready
    /// even when nothing is running. For deployments, whose start phase
    /// ends when one instance of the new version is ready.
    Deploy,
    /// Stop the existing instances at once and start a replacement. For
    /// revoking a leaked secret.
    Force,
}

/// Why a change did not take effect.
#[derive(Clone, Debug, PartialEq)]
pub struct ChangeFailure {
    /// `settings.new_spec_not_ready` when the new instance did not become
    /// ready; `node.at_capacity` when the host budget had no room for it;
    /// `deploy.cancelled` when a newer change replaced this one;
    /// `deploy.interrupted` when the dispatcher shut down;
    /// `space.not_deployed` when the space is being removed.
    pub code: ErrorCode,
    pub message: String,
    /// The instance that was started for the change, if any.
    pub instance: Option<InstanceId>,
    /// Why that instance failed, where a code exists for it, such as
    /// `instance.readiness_timeout`.
    pub reason: Option<ErrorCode>,
    /// The last lines the instance wrote.
    pub output: Vec<String>,
}

impl ChangeFailure {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            instance: None,
            reason: None,
            output: Vec::new(),
        }
    }

    /// The failure as an error for the API, with the instance, its reason
    /// and its output as detail.
    pub fn into_error(self) -> Error {
        let detail = serde_json::json!({
            "instance": self.instance.as_ref().map(InstanceId::as_str),
            "reason": self.reason.map(ErrorCode::as_str),
            "output": self.output,
        });
        Error::new(self.code, self.message).with_detail(detail)
    }
}

/// Resolves when a change sequence has ended.
#[derive(Debug)]
pub struct ChangeHandle {
    rx: oneshot::Receiver<std::result::Result<(), ChangeFailure>>,
}

impl ChangeHandle {
    pub(crate) fn pending() -> (
        oneshot::Sender<std::result::Result<(), ChangeFailure>>,
        Self,
    ) {
        let (tx, rx) = oneshot::channel();
        (tx, Self { rx })
    }

    pub(crate) fn done(result: std::result::Result<(), ChangeFailure>) -> Self {
        let (tx, handle) = Self::pending();
        let _ = tx.send(result);
        handle
    }

    /// Waits for the end of the change: the space now runs the new spec,
    /// or the change failed and what ran before still runs.
    pub async fn wait(self) -> std::result::Result<(), ChangeFailure> {
        self.rx.await.unwrap_or_else(|_| {
            Err(ChangeFailure::new(
                ErrorCode::DeployInterrupted,
                "the Hub stopped before the change ended; make the change again",
            ))
        })
    }
}

/// One request that needs a slot.
///
/// The fields cover the three cases of the interface: a request of an
/// existing session (`routing` holds the routing cookie's value), a new
/// session (no valid `routing`), and a request to a request-unit service
/// (where `routing` is ignored).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    /// The value of the routing cookie, if the request carried one.
    pub routing: Option<String>,
    /// The signed-in user. `None` for an anonymous visitor of a public
    /// space; the per-user session limit does not apply then.
    pub user: Option<UserId>,
    /// The content session the request came with. A routing value is
    /// honoured only with the content session it was issued to.
    pub content_session: Option<ContentSessionId>,
    /// A browser asking for a page: `Accept` prefers `text/html`. Such a
    /// request is never held; it gets the starting page instead.
    pub page: bool,
    /// A WebSocket upgrade. It confirms a session, and keeps the session
    /// or the slot for as long as the lease lives.
    pub websocket: bool,
    /// Something that tells one waiting browser without a user from
    /// another, such as the client's address. Used only to count the
    /// browsers that are looking at the starting page.
    pub client: Option<String>,
    /// The user's name and groups, as they are at this moment. Used only
    /// when an instance is started for this user (`identity = "start"`).
    pub user_name: Option<String>,
    pub groups: Vec<String>,
}

impl Request {
    /// A browser's page request.
    pub fn page() -> Self {
        Self {
            page: true,
            ..Self::default()
        }
    }

    /// Any request that is not a browser's page request.
    pub fn held() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn viewer(mut self, viewer: &Viewer) -> Self {
        self.user = Some(viewer.user_id);
        self.content_session = viewer.content_session();
        self.user_name = Some(viewer.name.clone());
        self.groups.clone_from(&viewer.groups);
        self
    }

    #[must_use]
    pub fn user(mut self, user: UserId) -> Self {
        self.user = Some(user);
        self
    }

    #[must_use]
    pub fn content_session(mut self, session: ContentSessionId) -> Self {
        self.content_session = Some(session);
        self
    }

    #[must_use]
    pub fn routing(mut self, value: impl Into<String>) -> Self {
        self.routing = Some(value.into());
        self
    }

    #[must_use]
    pub fn websocket(mut self) -> Self {
        self.websocket = true;
        self.page = false;
        self
    }

    #[must_use]
    pub fn client(mut self, client: impl Into<String>) -> Self {
        self.client = Some(client.into());
        self
    }
}

/// The right to send one request, or keep one WebSocket, on an instance.
///
/// Give it back with [`Dispatcher::release`] or simply drop it when the
/// response has ended; a lease that is dropped releases itself, so a
/// request that is cancelled half-way cannot leak a slot.
pub struct Lease {
    pub(crate) id: u64,
    pub(crate) space: SpaceId,
    pub(crate) instance: InstanceRef,
    pub(crate) version_id: VersionId,
    pub(crate) routing: Option<String>,
    pub(crate) home: Option<Weak<Shared>>,
}

impl Lease {
    pub fn space(&self) -> SpaceId {
        self.space
    }

    /// What to hand the backend's `connect`.
    pub fn instance(&self) -> &InstanceRef {
        &self.instance
    }

    pub fn instance_id(&self) -> &InstanceId {
        &self.instance.instance_id
    }

    /// The version the instance runs.
    pub fn version_id(&self) -> VersionId {
        self.version_id
    }

    /// The routing value to set as the routing cookie. `Some` only when
    /// this request began a session; later requests of the session carry
    /// the cookie already.
    pub fn routing_value(&self) -> Option<&str> {
        self.routing.as_deref()
    }

    /// Makes dropping the lease do nothing. For the dispatcher itself,
    /// when it has already taken the lease back.
    pub(crate) fn defuse(&mut self) {
        self.home = None;
    }
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease")
            .field("space", &self.space)
            .field("instance", &self.instance.instance_id)
            .field("new_session", &self.routing.is_some())
            .finish()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(shared) = self.home.take().and_then(|home| home.upgrade()) else {
            return;
        };
        {
            let mut core = shared.lock();
            let now = core.ctx.clock.now();
            core.release_lease(self.id, now);
        }
        shared.poke();
    }
}

/// "Show the starting page": an instance is on its way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wait {
    /// When the page should try again.
    pub retry_after: Duration,
}

/// No slot, and none to wait for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// `space.at_capacity`; `node.at_capacity` when the host budget is
    /// what stops the space from growing; `node.space_elsewhere` when
    /// another node holds the space (C75); `space.crash_loop` during the
    /// crash back-off; `space.not_deployed` when the space has nothing to
    /// run.
    pub code: ErrorCode,
    pub message: String,
    /// For the `Retry-After` header.
    pub retry_after: Duration,
    /// With `node.space_elsewhere`: the name of the node that holds the
    /// space (C98).
    pub holder: Option<String>,
}

impl Refusal {
    pub fn into_error(self) -> Error {
        let mut detail = serde_json::json!({ "retry_after_s": self.retry_after.as_secs() });
        if let Some(holder) = self.holder {
            detail["holder"] = serde_json::Value::String(holder);
        }
        Error::new(self.code, self.message).with_detail(detail)
    }
}

/// The answer to [`Dispatcher::acquire`].
#[derive(Debug)]
pub enum Acquired {
    Granted(Lease),
    /// Only for page requests: serve the starting page, which retries.
    Wait(Wait),
    /// Serve the "at capacity" or error page, or `503` with `Retry-After`.
    AtCapacity(Refusal),
}

impl Acquired {
    /// The lease, if one was granted.
    pub fn lease(self) -> Option<Lease> {
        match self {
            Acquired::Granted(lease) => Some(lease),
            _ => None,
        }
    }

    /// The refusal's code, if the request was refused.
    pub fn refused(&self) -> Option<ErrorCode> {
        match self {
            Acquired::AtCapacity(refusal) => Some(refusal.code),
            _ => None,
        }
    }
}

/// One instance, as the API shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceStatus {
    pub id: InstanceId,
    pub state: InstanceState,
    pub version_id: VersionId,
    /// The version's number. Unknown for an adopted instance of a version
    /// the space no longer wants.
    pub version: Option<u32>,
    pub slots_in_use: u32,
    pub slots: u32,
    /// Milliseconds since the Unix epoch.
    pub started_at: i64,
    /// Whether it matches the spec the space currently wants.
    pub spec_current: bool,
    /// The user the instance was started for (`identity = "start"`).
    pub user: Option<UserId>,
    /// The tree the instance runs from, where its spec is known; `None`
    /// for an adopted instance of a spec the space no longer wants.
    pub environment_tree: Option<String>,
    /// The memory its spec limits it to; `None` for an adopted instance of
    /// a spec the space no longer wants.
    pub memory: Option<openseat_types::units::ByteSize>,
    /// The volumes it mounts; `None` for an adopted instance of a spec the
    /// space no longer wants, which may have any.
    pub volumes: Option<Vec<VolumeMount>>,
}

/// One space, as the API shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceStatus {
    pub space: SpaceId,
    pub state: SpaceState,
    pub spec_hash: Option<String>,
    pub version_id: Option<VersionId>,
    /// The tree the space's spec names (`WantedSpec::environment_tree`).
    pub environment_tree: Option<String>,
    /// The memory each instance of the spec the space wants may use.
    pub memory: Option<openseat_types::units::ByteSize>,
    /// The volumes each instance of the spec the space wants mounts.
    pub volumes: Vec<VolumeMount>,
    /// Live instances first, then the most recent ones that have ended.
    pub instances: Vec<InstanceStatus>,
    pub slots_in_use: u32,
    /// Slots of the ready instances that take new work.
    pub slots_total: u32,
    pub waiting: u32,
    pub sessions: u32,
    /// Whether a change sequence is under way.
    pub changing: bool,
    /// During the crash back-off: when the next probe start is due, in
    /// milliseconds since the Unix epoch.
    pub next_probe_at: Option<i64>,
}

/// What a node publishes of one of its spaces with each heartbeat (stage
/// 5, piece 5.2c2): the instances it runs, counted per version, and the
/// free slots of the ready instances that take new work.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpacePublished {
    pub space: SpaceId,
    /// The versions the node runs instances of, with how many of each.
    pub versions: Vec<(VersionId, u32)>,
    pub free_slots: u32,
}

/// What adoption found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdoptionReport {
    /// Spaces that now have a wanted spec.
    pub spaces: usize,
    /// Instances that passed their readiness check and serve again.
    pub ready: Vec<InstanceId>,
    /// Instances of a wanted spec that failed the one check; they are
    /// checked again like any starting instance.
    pub starting: Vec<InstanceId>,
    /// Instances whose spec is no longer wanted: draining.
    pub draining: Vec<InstanceId>,
    /// Instances that were stopped, each with the reason.
    pub stopped: Vec<(InstanceId, &'static str)>,
    /// Backends that could not list their instances, each with why. Their
    /// spaces are held: nothing starts for them and none of their
    /// instances is taken as gone, until [`Dispatcher::adopt_held`] lists
    /// them.
    pub held: Vec<(String, String)>,
    /// Instances of spaces whose spec could not be read (their version
    /// is recorded on no backend, or on one that is not configured). They
    /// are left running and untouched, and counted against their budget,
    /// until their space gets a spec: see [`Dispatcher::adopt_with`].
    pub kept: Vec<InstanceId>,
}

/// How long a user's own instance is safe from being stopped for another
/// user's arrival after it last served its user: 30 seconds.
pub const EVICTION_GUARD: Duration = Duration::from_secs(30);

/// The server settings the dispatcher needs, and its fixed intervals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchOptions {
    /// `dispatch.crash_threshold`.
    pub crash_threshold: u32,
    /// `dispatch.crash_window`.
    pub crash_window: Duration,
    /// `limits.host_instances`.
    pub host_instances: u32,
    /// `limits.host_memory`, in bytes. `None`: not checked.
    pub host_memory: Option<u64>,
    /// The budgets of backends that count their own capacity (C26), by
    /// name: `max_instances` and `max_memory` in bytes. A backend of its
    /// own capacity that is not here has no room.
    pub budgets: BTreeMap<String, (u32, Option<u64>)>,
    /// The first probe interval of the crash back-off.
    pub backoff_initial: Duration,
    /// The longest probe interval.
    pub backoff_max: Duration,
    /// How often each space is looked at when nothing wakes it. Every
    /// timeout fires within this time of its value.
    pub tick: Duration,
    /// How often the backend is asked for the status of a ready instance.
    pub health_interval: Duration,
    /// How soon the starting page tries again.
    pub page_retry: Duration,
    /// How long a browser on the starting page counts as waiting after its
    /// last request.
    pub page_demand_ttl: Duration,
    /// The `Retry-After` of a refusal.
    pub retry_after: Duration,
    /// One instance per user: how long an instance is kept for its user
    /// after it last served them, or became ready, before it may be
    /// stopped to make room for another user. Without it a user between
    /// two requests, or one whose instance has just started, would lose it
    /// to whoever arrives next.
    pub eviction_guard: Duration,
}

impl Default for DispatchOptions {
    fn default() -> Self {
        Self::from_config(&DispatchConfig::default(), &LimitsConfig::default())
    }
}

impl DispatchOptions {
    pub fn from_config(dispatch: &DispatchConfig, limits: &LimitsConfig) -> Self {
        Self {
            crash_threshold: dispatch.crash_threshold,
            crash_window: dispatch.crash_window.as_std(),
            host_instances: limits.host_instances,
            host_memory: limits.host_memory.map(|m| m.as_bytes()),
            budgets: BTreeMap::new(),
            backoff_initial: Duration::from_secs(30),
            backoff_max: Duration::from_secs(600),
            tick: Duration::from_secs(1),
            health_interval: Duration::from_secs(1),
            page_retry: Duration::from_secs(2),
            page_demand_ttl: Duration::from_secs(10),
            retry_after: Duration::from_secs(10),
            eviction_guard: EVICTION_GUARD,
        }
    }
}

pub(crate) type Registry = Mutex<HashMap<SpaceId, Arc<Shared>>>;

/// What the dispatcher asks before it starts an instance (stage 5, C57(3)).
pub type StartGate = Arc<dyn Fn() -> bool + Send + Sync>;

/// Where the first moving deadline of an instance comes from (stage 5,
/// piece 5.2d3, C75): the deadline on the clock that counts from boot, and
/// `cluster.run_grace`; `None` before the Hub has sent a heartbeat.
pub type DeadlineSource = Arc<dyn Fn() -> Option<(Duration, Duration)> + Send + Sync>;

/// An instance whose moving deadline the Hub moves on (piece 5.2d3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeadlineTarget {
    pub space: SpaceId,
    pub instance: openseat_exec::InstanceRef,
    /// The backend it runs on.
    pub backend: String,
    /// A deadline was armed for it already by this Hub.
    pub armed: bool,
}

/// Capacity and dispatch for every space of this Hub. Cheap to clone.
#[derive(Clone)]
pub struct Dispatcher {
    pub(crate) ctx: Arc<Ctx>,
    pub(crate) spaces: Arc<Registry>,
}

/// What [`Dispatcher::not_seen`] answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotSeen {
    /// The first adoption has not ended, or another one is under way. It
    /// ends by itself.
    pub adopting: bool,
    /// The backends that have not listed their instances.
    pub backends: Vec<String>,
    /// The spaces whose instances were listed and wait for a spec.
    pub spaces: Vec<SpaceId>,
}

impl Dispatcher {
    /// Must be called inside a tokio runtime; the tasks that look after
    /// the spaces are spawned on it.
    pub fn new(
        backends: Arc<Backends>,
        clock: Arc<dyn Clock>,
        events: Arc<dyn EventSink>,
        signer: Arc<dyn Signer>,
        metrics: Option<Metrics>,
        options: DispatchOptions,
    ) -> Self {
        let host = HostBudget::new(options.host_instances, options.host_memory);
        let own = options
            .budgets
            .iter()
            .map(|(name, (instances, memory))| (name.clone(), HostBudget::new(*instances, *memory)))
            .collect();
        let budgets = Budgets::new(host, own);
        Self {
            ctx: Arc::new(Ctx::new(
                backends, clock, events, signer, metrics, options, budgets,
            )),
            spaces: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Sets what is asked before an instance is started: while it answers
    /// no, nothing starts, and what runs keeps running and is served
    /// (stage 5, C57(3)). Set once; later calls do nothing.
    pub fn gate_starts(&self, gate: StartGate) {
        let _ = self.ctx.start_gate.set(gate);
    }

    /// Says where the first deadline of an instance of a space that one
    /// node holds comes from (C75, piece 5.2d3). Set once; later calls do
    /// nothing. Without it no instance gets one at its start, and the
    /// Hub's rounds give the deadlines.
    pub fn deadlines_from(&self, source: DeadlineSource) {
        let _ = self.ctx.deadline_source.set(source);
    }

    /// Lets an instance of a space on one node run with no deadline, as the
    /// builds that test clusters do on a backend that has none. A release
    /// never calls it: its nodes fail closed (C141(1), piece 5.2d3).
    pub fn allow_one_node_without_deadline(&self) {
        self.ctx
            .one_without_deadline
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stops, at once, an instance of a space on one node that has no
    /// deadline and cannot be given one (C141(1), piece 5.2d3). Where places
    /// are asked for among nodes and the exception for tests is not set;
    /// otherwise nothing is done. Whether it was stopped.
    pub fn stop_unarmed(&self, space: SpaceId, instance: &InstanceId) -> bool {
        if self.ctx.placement.get().is_none()
            || self
                .ctx
                .one_without_deadline
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return false;
        }
        self.stop_instance_now(space, instance)
    }

    /// The instances this node runs that carry, or should carry, a moving
    /// deadline (C75, piece 5.2d3): those of a space whose spec now says
    /// one node, which takes in the instances that ran before the space
    /// was set to one, and those a deadline was armed for, which are moved
    /// on until they end, so that a space set back to any node does not
    /// have them stopped by a deadline nobody moves. An instance that is
    /// not launched yet, has ended or is being stopped is left out.
    pub fn deadline_targets(&self) -> Vec<DeadlineTarget> {
        let spaces: Vec<Arc<Shared>> = self.registry().values().cloned().collect();
        let mut found: Vec<DeadlineTarget> = Vec::new();
        for shared in spaces {
            let core = shared.lock();
            let one = core
                .current
                .as_ref()
                .is_some_and(|spec| spec.settings.nodes == openseat_types::settings::Nodes::One);
            for instance in core.instances.values() {
                if !instance.launched
                    || instance.stop_sent
                    || instance.state.is_terminal()
                    || !(one || instance.armed)
                {
                    continue;
                }
                found.push(DeadlineTarget {
                    space: shared.id,
                    instance: instance.iref.clone(),
                    backend: instance.backend.clone(),
                    armed: instance.armed,
                });
            }
        }
        found.sort_by(|a, b| a.instance.instance_id.cmp(&b.instance.instance_id));
        found
    }

    /// Whether the space's spec, as this node has it, keeps the space on
    /// one node; `None` when this node has no spec of it. A draining node
    /// sends no browser of such a space to another node itself: the
    /// holder's redirect does (stage 6, piece 6.3-C).
    pub fn on_one_node(&self, space: SpaceId) -> Option<bool> {
        let shared = self.find(space)?;
        let core = shared.lock();
        core.current
            .as_ref()
            .map(|spec| spec.settings.nodes == openseat_types::settings::Nodes::One)
    }

    /// The instances of this node that are not retired (one that crashed
    /// is there until its stop is confirmed), with whether the space's spec
    /// as this node has it says one node (C75, piece 5.2d3). What a node
    /// that rejoined compares with the holder before it is active again.
    /// The spec may be old: the store decides.
    pub fn live_instances_with_nodes(&self) -> Vec<(SpaceId, InstanceId, bool)> {
        let spaces: Vec<Arc<Shared>> = self.registry().values().cloned().collect();
        let mut found = Vec::new();
        for shared in spaces {
            let core = shared.lock();
            let one = core
                .current
                .as_ref()
                .is_some_and(|spec| spec.settings.nodes == openseat_types::settings::Nodes::One);
            for instance in core.instances.values() {
                found.push((shared.id, instance.id.clone(), one));
            }
        }
        found
    }

    /// Whether the instance is still on this node's books: it is retired
    /// once its stop is confirmed.
    pub fn instance_present(&self, space: SpaceId, instance: &InstanceId) -> bool {
        self.find(space)
            .is_some_and(|shared| shared.lock().instances.contains_key(instance))
    }

    /// Stops the instance now, with no grace and without draining, as a
    /// crash is stopped (C75, piece 5.2d3). Whether it is on the books.
    pub fn stop_instance_now(&self, space: SpaceId, instance: &InstanceId) -> bool {
        let Some(shared) = self.find(space) else {
            return false;
        };
        let present = {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            match core.instances.get_mut(instance) {
                Some(found) => {
                    found.quick_stop = true;
                    core.stop(instance, "requested", now);
                    true
                }
                None => false,
            }
        };
        shared.poke();
        present
    }

    /// Notes that a deadline was armed for the instance: the Hub moves it
    /// on from now on (C75, piece 5.2d3).
    pub fn deadline_armed(&self, space: SpaceId, instance: &InstanceId) {
        if let Some(shared) = self.find(space)
            && let Some(found) = shared.lock().instances.get_mut(instance)
        {
            found.armed = true;
        }
    }

    fn registry(&self) -> MutexGuard<'_, HashMap<SpaceId, Arc<Shared>>> {
        self.spaces.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn all_spaces(&self) -> Vec<Arc<Shared>> {
        self.registry().values().cloned().collect()
    }

    /// The passes the task of `space` has made. For tests.
    #[doc(hidden)]
    pub fn passes_of(&self, space: SpaceId) -> u64 {
        self.find(space).map_or(0, |shared| shared.passes())
    }

    pub(crate) fn find(&self, space: SpaceId) -> Option<Arc<Shared>> {
        self.registry().get(&space).cloned()
    }

    /// The space's state, created empty if this is the first mention.
    pub(crate) fn find_or_create(&self, space: SpaceId) -> Arc<Shared> {
        let mut registry = self.registry();
        if let Some(shared) = registry.get(&space) {
            return Arc::clone(shared);
        }
        let shared = Shared::new(space, Arc::clone(&self.ctx));
        registry.insert(space, Arc::clone(&shared));
        if !self.ctx.stopped.load(Ordering::SeqCst) {
            tokio::spawn(drive(
                Arc::clone(&shared),
                Arc::clone(&self.ctx),
                Arc::downgrade(&self.spaces),
            ));
        }
        shared
    }

    fn change(&self, space: SpaceId, change: Change) -> ChangeHandle {
        if self.ctx.stopped.load(Ordering::SeqCst) {
            return ChangeHandle::done(Err(ChangeFailure::new(
                ErrorCode::DeployInterrupted,
                "the Hub is stopping; make the change again after it has started",
            )));
        }
        let shared = match &change {
            Change::Spec(..) => self.find_or_create(space),
            Change::Restart(..) => match self.find(space) {
                Some(shared) => shared,
                None => return ChangeHandle::done(Ok(())),
            },
        };
        if let Change::Spec(spec, _) = &change {
            self.place_held(&shared, spec);
        }
        let handle = {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            core.begin_change(change, now)
        };
        shared.poke();
        handle
    }

    /// Says what a space should run from now on. The handle resolves when
    /// the change sequence of the core specification, section 9, has
    /// ended. A spec with the hash the space already wants only replaces
    /// the dispatch settings, at once.
    pub fn set_spec(&self, space: SpaceId, spec: WantedSpec, gate: Gate) -> ChangeHandle {
        self.change(space, Change::Spec(Arc::new(spec), gate))
    }

    /// Replaces every instance of the space with a fresh one of the same
    /// spec, by the same sequence as a changed spec. Ends a crash
    /// back-off at once.
    pub fn restart(&self, space: SpaceId, gate: Gate) -> ChangeHandle {
        self.change(space, Change::Restart(None, gate))
    }

    /// As [`Dispatcher::restart`], with `spec` in place of the spec the
    /// space has: the same space's spec built again from the database.
    /// Where places are asked for among nodes, the space's `wanted` number
    /// may have moved on since the spec in hand was given (an activation
    /// raises it after its instance started), and a claim with the old
    /// number is refused as stale (C99). A space that has no spec here
    /// runs nothing, and nothing is restarted.
    pub fn restart_with(&self, space: SpaceId, spec: WantedSpec, gate: Gate) -> ChangeHandle {
        self.change(space, Change::Restart(Some(Arc::new(spec)), gate))
    }

    /// Stops one instance now, without draining. Its sessions close; the
    /// scaler starts another if the space needs one.
    pub fn stop_instance(&self, space: SpaceId, instance: &InstanceId) -> Result<()> {
        let unknown = || {
            Error::new(
                ErrorCode::RequestNotFound,
                format!("space `{space}` has no running instance `{instance}`"),
            )
        };
        let shared = self.find(space).ok_or_else(unknown)?;
        let stopped = {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            core.stop(instance, "requested", now)
        };
        shared.poke();
        if stopped { Ok(()) } else { Err(unknown()) }
    }

    /// Stops everything of a space and forgets it. Returns when its
    /// instances have been stopped.
    pub async fn remove_space(&self, space: SpaceId) {
        // The instances of a held space go with it, on the backend that
        // listed them.
        let held = self
            .ctx
            .held_spaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&space);
        for (backend, listed) in held.unwrap_or_default() {
            self.ctx.release(&backend, 0);
            let _ = self
                .ctx
                .backend
                .stop(&listed.instance, Duration::from_secs(10))
                .await;
        }
        let Some(shared) = self.find(space) else {
            return;
        };
        let mut gone = shared.gone.subscribe();
        {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            core.remove(now);
        }
        shared.poke();
        if self.ctx.stopped.load(Ordering::SeqCst) {
            return;
        }
        let _ = gone.wait_for(|gone| *gone).await;
    }

    /// Holds the space for a move (C57) until the [`Hold`] is dropped:
    /// its instances drain, as after a change of spec, and no instance of
    /// it starts but those of the version [`Hold::allow`] names, the
    /// move's own deployment's. Requests wait meanwhile, as they wait for
    /// a start, until their time runs out. A change of spec to another
    /// version fails with `deploy.in_progress`. A newer hold of the space
    /// replaces this one.
    pub fn hold(&self, space: SpaceId) -> Hold {
        let token = self.ctx.next_hold.fetch_add(1, Ordering::SeqCst);
        if let Some(shared) = self.find(space) {
            let mut core = shared.lock();
            self.ctx.holds().insert(space, (token, None));
            let now = self.ctx.clock.now();
            core.cancel_rollout(
                ErrorCode::DeployInProgress,
                "the space is being moved to another backend",
                now,
            );
            let ids: Vec<_> = core.instances.keys().cloned().collect();
            for id in ids {
                core.drain(&id, "space_moving", now);
            }
            drop(core);
            shared.poke();
        } else {
            self.ctx.holds().insert(space, (token, None));
        }
        Hold {
            dispatcher: self.clone(),
            space,
            token,
        }
    }

    /// Asks for a slot.
    ///
    /// A request of an existing session is granted at once. Otherwise a
    /// free slot is granted if there is one. If there is none, a page
    /// request gets [`Acquired::Wait`] at once (the starting page), and
    /// any other request is held here for up to `wait_timeout`.
    pub async fn acquire(&self, space: SpaceId, request: Request) -> Acquired {
        let Some(shared) = self.find(space) else {
            return Acquired::AtCapacity(Refusal {
                code: ErrorCode::SpaceNotDeployed,
                message: "the space has no active version; deploy it first".to_owned(),
                retry_after: self.ctx.options.retry_after,
                holder: None,
            });
        };
        let asked = self.ctx.clock.now();
        let attempt = shared.lock().acquire(&request, asked);
        shared.poke();
        let (mut rx, waiter, timeout) = match attempt {
            crate::assign::Attempt::Done(Acquired::Wait(first)) => {
                return self.hold_first_page(&shared, &request, first).await;
            }
            crate::assign::Attempt::Done(answer) => {
                if matches!(answer, Acquired::Granted(_)) {
                    self.record_wait(&shared, Duration::ZERO);
                }
                return answer;
            }
            crate::assign::Attempt::Queued {
                rx,
                waiter,
                timeout,
            } => (rx, waiter, timeout),
        };
        // If the caller gives up, the waiter leaves the queue at once, so
        // that it no longer counts as demand.
        let mut guard = WaitGuard {
            shared: &shared,
            waiter: Some(waiter),
        };
        let answer = tokio::select! {
            biased;
            sent = &mut rx => sent.ok(),
            () = self.ctx.clock.sleep(timeout) => None,
        };
        let answer = answer.or_else(|| {
            // Leave the queue first; a grant made just before that is
            // still in the channel.
            guard.leave();
            rx.try_recv().ok()
        });
        guard.waiter = None;
        match answer {
            Some(Ok(lease)) => {
                let waited = self.ctx.clock.now().saturating_sub(asked);
                self.record_wait(&shared, Duration::from_millis(waited));
                Acquired::Granted(lease)
            }
            Some(Err(refusal)) => Acquired::AtCapacity(refusal),
            None => Acquired::AtCapacity(shared.lock().capacity_refusal()),
        }
    }

    /// A page request that would get the starting page at a node that is
    /// to ask for a place first (a one-node space, C158(2)) waits for the
    /// claim's answer, at most `FIRST_PAGE_MS`: when another node holds
    /// the space it is told so at once, and not on its next request. It
    /// waits only for a claim that is in flight, or a start that is about
    /// to claim (`FIRST_PAGE_START_MS`); the wait ends as soon as the place
    /// is held. After the wait the space is asked once more.
    async fn hold_first_page(&self, shared: &Shared, request: &Request, first: Wait) -> Acquired {
        use crate::assign::ClaimWait;
        let started = self.ctx.clock.now();
        let mut answer = Acquired::Wait(first);
        let mut waited = false;
        loop {
            let elapsed = self.ctx.clock.now().saturating_sub(started);
            let wanted = match shared.lock().claim_wait() {
                ClaimWait::No => false,
                ClaimWait::Coming => elapsed < FIRST_PAGE_START_MS,
                ClaimWait::Asked => elapsed < FIRST_PAGE_MS,
            };
            if !wanted {
                break;
            }
            waited = true;
            self.ctx.clock.sleep(FIRST_PAGE_STEP).await;
            let now = self.ctx.clock.now();
            let again = shared.lock().acquire(request, now);
            shared.poke();
            match again {
                crate::assign::Attempt::Done(Acquired::Wait(wait)) => {
                    answer = Acquired::Wait(wait);
                }
                crate::assign::Attempt::Done(other) => return other,
                crate::assign::Attempt::Queued { .. } => return answer,
            }
        }
        if waited {
            // The answer may have come in the last step.
            let now = self.ctx.clock.now();
            let last = shared.lock().acquire(request, now);
            shared.poke();
            if let crate::assign::Attempt::Done(other) = last
                && !matches!(other, Acquired::Wait(_))
            {
                return other;
            }
        }
        answer
    }

    fn record_wait(&self, shared: &Shared, waited: Duration) {
        if let Some(metrics) = &self.ctx.metrics {
            let name = shared.lock().name.clone();
            if let Some(name) = name {
                metrics.slot_wait(&name, waited);
            }
        }
    }

    /// Gives a lease back. The same as dropping it.
    pub fn release(&self, lease: Lease) {
        drop(lease);
    }

    /// Reports traffic on a lease that stays open, such as a WebSocket, so
    /// that its session does not count as idle.
    pub fn activity(&self, lease: &Lease) {
        if let Some(shared) = lease.home.as_ref().and_then(Weak::upgrade) {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            core.lease_activity(lease.id, now);
        }
    }

    /// Ends the session a routing value names, freeing its slot. For
    /// sign-out. Returns whether a session was ended.
    pub fn end_session(&self, space: SpaceId, routing: &str) -> bool {
        let Some(shared) = self.find(space) else {
            return false;
        };
        let ended = {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            core.end_session(routing, now)
        };
        shared.poke();
        ended
    }

    /// Stops the instances that were started for `user` on a space, and
    /// with them that user's connections. For a user who was disabled or
    /// may no longer open the space. Returns how many were stopped.
    pub fn drop_user(&self, space: SpaceId, user: UserId) -> usize {
        let Some(shared) = self.find(space) else {
            return 0;
        };
        let stopped = {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            core.drop_user(user, now)
        };
        shared.poke();
        stopped
    }

    /// Every user that has an instance of their own, with its space.
    pub fn bound_users(&self) -> Vec<(SpaceId, UserId)> {
        let spaces: Vec<Arc<Shared>> = self.registry().values().cloned().collect();
        let mut found: Vec<(SpaceId, UserId)> = spaces
            .iter()
            .flat_map(|shared| {
                let core = shared.lock();
                core.bound_users()
                    .into_iter()
                    .map(|user| (shared.id, user))
                    .collect::<Vec<_>>()
            })
            .collect();
        found.sort();
        found.dedup();
        found
    }

    /// What the space is doing. `None` for a space the dispatcher has
    /// never been told about.
    pub fn status(&self, space: SpaceId) -> Option<SpaceStatus> {
        self.find(space).map(|shared| shared.lock().status())
    }

    /// The spaces the dispatcher knows.
    pub fn spaces(&self) -> Vec<SpaceId> {
        self.registry().keys().copied().collect()
    }

    /// The spaces this node has instances of, with the `wanted` number
    /// of the spec each works to (stage 5, piece 5.2c2): the number of the
    /// change under way when there is one, and else of the spec in use
    /// (C144(1)). An instance that has ended is not one.
    pub fn numbered_spaces(&self) -> Vec<(SpaceId, i64)> {
        let mut found: Vec<(SpaceId, i64)> = self
            .registry()
            .values()
            .filter_map(|shared| {
                let core = shared.lock();
                let wanted = core.number_in_hand()?;
                let has = core.instances.values().any(|i| !i.state.is_terminal());
                has.then_some((shared.id, wanted))
            })
            .collect();
        found.sort();
        found
    }

    /// The `wanted` number and the `spare_slots` of the spec `space`
    /// runs under (stage 5, piece 5.2c2); `None` for a space the
    /// dispatcher has no spec of.
    pub fn spare_of(&self, space: SpaceId) -> Option<(i64, u32)> {
        let shared = self.find(space)?;
        let core = shared.lock();
        core.current
            .as_ref()
            .map(|spec| (spec.wanted, spec.settings.spare_slots))
    }

    /// What this node publishes of the spaces it has instances of (stage
    /// 5, piece 5.2c2): for each, the instances counted per version and
    /// the free slots. A space whose instances have all ended is not
    /// published.
    pub fn published_spaces(&self) -> Vec<SpacePublished> {
        let mut found: Vec<SpacePublished> = self
            .registry()
            .values()
            .filter_map(|shared| {
                let core = shared.lock();
                let slots = core.slots_per_instance();
                let mut versions: BTreeMap<VersionId, u32> = BTreeMap::new();
                let mut free_slots = 0_u32;
                for i in core.instances.values() {
                    if i.state.is_terminal() {
                        continue;
                    }
                    *versions.entry(i.version_id).or_default() += 1;
                    // An instance that is starting is counted with its
                    // slots: the others do not start one more for the
                    // same missing slots in the meantime (C144 L9).
                    if matches!(i.state, InstanceState::Ready | InstanceState::Starting)
                        && core.takes_new_work(i)
                    {
                        free_slots = free_slots.saturating_add(slots.saturating_sub(i.in_use));
                    }
                }
                (!versions.is_empty()).then(|| SpacePublished {
                    space: shared.id,
                    versions: versions.into_iter().collect(),
                    free_slots,
                })
            })
            .collect();
        found.sort_by_key(|published| published.space);
        found
    }

    /// Whether this node can still start an instance within its host
    /// limits (stage 5, piece 5.2c2): what it publishes as `can_start`.
    /// A node that drains cannot.
    pub fn can_start(&self) -> bool {
        !self.ctx.is_draining() && self.ctx.budgets().host_has_room()
    }

    /// From now on this node drains (stage 5, piece 5.2e1, §7): no
    /// instance starts, and each instance that has no session is
    /// drained once the other nodes have replaced it. What serves goes
    /// on serving. Nothing here is undone but by [`Dispatcher::end_drain`],
    /// which a Hub calls when it is a new member.
    pub fn begin_drain(&self) {
        self.ctx.draining.store(true, Ordering::SeqCst);
        self.poke_all();
    }

    /// The node does not drain any more: it is a new member (C109).
    pub fn end_drain(&self) {
        self.ctx.draining.store(false, Ordering::SeqCst);
        self.poke_all();
    }

    /// Whether this node drains.
    pub fn is_draining(&self) -> bool {
        self.ctx.is_draining()
    }

    /// Stops dispatching and leaves every instance running, for a Hub
    /// that is about to exit. Waiting requests are refused and pending
    /// changes end as interrupted.
    pub fn shutdown(&self) {
        self.ctx.stopped.store(true, Ordering::SeqCst);
        let spaces: Vec<_> = self.registry().values().cloned().collect();
        for shared in spaces {
            shared.lock().halt();
            shared.poke();
        }
    }

    /// Runs a pass over every space now instead of at its next tick.
    /// Tests call it after moving a fake clock.
    pub fn poke_all(&self) {
        let spaces: Vec<_> = self.registry().values().cloned().collect();
        for shared in spaces {
            shared.poke();
        }
    }

    /// The places of `space` that were given up and are not yet given
    /// back to the store. For tests.
    #[doc(hidden)]
    pub fn backs_owed(&self, space: SpaceId) -> u32 {
        self.find(space)
            .map_or(0, |shared| shared.lock().backs_owed.values().sum())
    }

    /// How many instances of `space` hold a place or have a claim under
    /// way: the Hub's own account of its places. For tests.
    #[doc(hidden)]
    pub fn places_held(&self, space: SpaceId) -> usize {
        self.find(space).map_or(0, |shared| {
            shared
                .lock()
                .instances
                .values()
                .filter(|i| !matches!(i.place, crate::place::Place::None))
                .count()
        })
    }

    /// The backend and placement calls that are under way. For tests.
    #[doc(hidden)]
    pub fn calls_in_flight(&self) -> usize {
        self.ctx.in_flight.load(Ordering::SeqCst)
    }

    /// Whether nothing is in progress: no backend call in flight and no
    /// pass owed to any space. For tests that wait for the dispatcher to
    /// settle.
    pub fn is_quiet(&self) -> bool {
        self.ctx.in_flight.load(Ordering::SeqCst) == 0
            && (self.ctx.stopped.load(Ordering::SeqCst)
                || self.registry().values().all(|shared| shared.is_settled()))
    }

    /// Checks the slot accounting of a space against its sessions and
    /// leases. For tests.
    pub fn check_invariants(&self, space: SpaceId) -> std::result::Result<(), String> {
        match self.find(space) {
            Some(shared) => SpaceCore::check_invariants(&shared.lock()),
            None => Ok(()),
        }
    }

    /// Instances counted against the host budget.
    pub fn host_instances(&self) -> u64 {
        self.ctx.budgets().host_instances()
    }

    /// The backends whose instances are held because they could not be
    /// listed.
    pub fn held_backends(&self) -> Vec<String> {
        self.ctx.budgets().held()
    }

    /// Whether this node may run instances of the space that
    /// [`Dispatcher::status`] does not say: it has not yet adopted what ran
    /// before its start, a backend has not listed its instances, or
    /// instances of the space wait for its spec.
    pub fn may_run_unseen(&self, space: SpaceId) -> bool {
        self.knows_not_all() || self.keeps_unread(|id| id == space)
    }

    /// Whether this node may run instances that none of its places shows,
    /// of whichever space: what [`Dispatcher::may_run_unseen`] says of a
    /// space, or an instance that runs without a place. The node says so
    /// with its heartbeat.
    pub fn runs_unseen(&self) -> bool {
        self.knows_not_all()
            || self.keeps_unread(|_| true)
            || self.ctx.placement.get().is_some()
                && self.all_spaces().iter().any(|shared| {
                    let core = shared.lock();
                    let mut live = core.instances.values().filter(|i| !i.state.is_terminal());
                    live.any(|i| i.place == crate::place::Place::None)
                })
    }

    /// What keeps this node from knowing all it runs, by name: for whoever
    /// waits until nothing is left, and has to say for what. An instance
    /// without a place is not part of it, since it is counted.
    pub fn not_seen(&self) -> NotSeen {
        let mut spaces: Vec<SpaceId> = {
            let held = self.held_spaces();
            let listed = held.iter().filter(|(_, listed)| !listed.is_empty());
            listed.map(|(space, _)| *space).collect()
        };
        spaces.sort_by_key(ToString::to_string);
        NotSeen {
            adopting: !self.ctx.adopted.load(Ordering::SeqCst)
                || self.ctx.adopting.load(Ordering::SeqCst) > 0,
            backends: self.held_backends(),
            spaces,
        }
    }

    fn knows_not_all(&self) -> bool {
        !self.ctx.adopted.load(Ordering::SeqCst)
            || self.ctx.adopting.load(Ordering::SeqCst) > 0
            || !self.held_backends().is_empty()
    }

    /// Takes room for one run of a job in the budget of the backend it
    /// runs on, the host's or the backend's own; a run counts as one
    /// instance with this memory limit. `None` when the budget has no
    /// room. The room is given back when the reservation is dropped.
    pub fn reserve_run(&self, backend: &str, memory: u64) -> Option<RunReservation> {
        if !self.ctx.try_reserve(backend, memory) {
            return None;
        }
        Some(RunReservation {
            dispatcher: self.clone(),
            backend: backend.to_owned(),
            memory,
        })
    }

    /// Counts a run that is going already, such as one a restarted Hub
    /// finds, whether or not the budget has room for it.
    pub fn count_run(&self, backend: &str, memory: u64) -> RunReservation {
        self.ctx.reserve(backend, memory);
        RunReservation {
            dispatcher: self.clone(),
            backend: backend.to_owned(),
            memory,
        }
    }
}

/// Room in a budget held by one run of a job.
pub struct RunReservation {
    dispatcher: Dispatcher,
    backend: String,
    memory: u64,
}

impl Drop for RunReservation {
    fn drop(&mut self) {
        self.dispatcher.ctx.release(&self.backend, self.memory);
        // A space may have been waiting for this room.
        self.dispatcher.poke_all();
    }
}

/// A pod of a backend that is not an instance (a build's pod, a
/// maintenance pod of the `kubernetes` kind) is counted as a run is: one
/// of the backend's instances, with its memory (stage 6, C37).
impl openseat_exec::kubernetes::tasks::PodRoom for Dispatcher {
    fn take(&self, backend: &str, memory: u64) -> Option<Box<dyn Send + Sync>> {
        self.reserve_run(backend, memory)
            .map(|room| Box::new(room) as Box<dyn Send + Sync>)
    }

    fn count(&self, backend: &str, memory: u64) -> Box<dyn Send + Sync> {
        Box::new(self.count_run(backend, memory))
    }
}

/// Removes a waiter from its queue when the caller stops waiting.
struct WaitGuard<'a> {
    shared: &'a Arc<Shared>,
    waiter: Option<u64>,
}

impl WaitGuard<'_> {
    fn leave(&mut self) {
        if let Some(waiter) = self.waiter.take() {
            self.shared.lock().leave_queue(waiter);
            self.shared.poke();
        }
    }
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.leave();
    }
}

/// A space held for a move (C57). Dropping it lets the space start
/// instances again.
pub struct Hold {
    dispatcher: Dispatcher,
    space: SpaceId,
    token: u64,
}

impl fmt::Debug for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hold")
            .field("space", &self.space)
            .finish_non_exhaustive()
    }
}

impl Hold {
    pub fn space(&self) -> SpaceId {
        self.space
    }

    /// Lets instances of `version` start: the move's own deployment's.
    /// Instances of any other version still do not.
    pub fn allow(&self, version: VersionId) {
        if let Some(held) = self.dispatcher.ctx.holds().get_mut(&self.space)
            && held.0 == self.token
        {
            held.1 = Some(version);
        }
        if let Some(shared) = self.dispatcher.find(self.space) {
            shared.poke();
        }
    }

    /// How many instances of the space are left that are not of the
    /// version allowed: starting, ready, draining or stopping.
    pub fn others_left(&self) -> usize {
        let allowed = self
            .dispatcher
            .ctx
            .holds()
            .get(&self.space)
            .and_then(|(_, allowed)| *allowed);
        self.dispatcher.find(self.space).map_or(0, |shared| {
            shared
                .lock()
                .instances
                .values()
                .filter(|i| Some(i.version_id) != allowed)
                .count()
        })
    }

    /// Waits until every instance of the space that is not of the version
    /// allowed has ended: drained, then stopped. A drain ends when the
    /// instance's sessions end or its drain time runs out.
    pub async fn drained(&self) {
        loop {
            if self.others_left() == 0 {
                return;
            }
            if let Some(shared) = self.dispatcher.find(self.space) {
                shared.poke();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        {
            let mut holds = self.dispatcher.ctx.holds();
            if holds
                .get(&self.space)
                .is_some_and(|(t, _)| *t == self.token)
            {
                holds.remove(&self.space);
            }
        }
        if let Some(shared) = self.dispatcher.find(self.space) {
            shared.poke();
        }
    }
}
