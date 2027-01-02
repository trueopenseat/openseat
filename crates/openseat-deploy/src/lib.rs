//! Bundles, deployments, changes and retention.
//!
//! The Hub constructs one [`Deployer`] and calls it from its API:
//!
//! * [`bundle`]: an uploaded archive is unpacked safely and stored once per
//!   content ([`Deployer::bundles`]).
//! * [`deployment`]: a deployment goes through plan, restore, start and
//!   activate, driven by one task; the previous version serves until the
//!   new one is active.
//! * [`deploy_log`]: what a deployment prints, as events a client can
//!   resume.
//! * [`spec_builder`]: a version, its settings and secrets become what the
//!   dispatcher runs.
//! * [`change`]: settings, secrets, rollbacks and restarts.
//! * [`runner`]: runs of scripts and documents.
//! * [`scheduler`]: schedules, and the loop that starts their firings.
//! * [`output`]: what a run published, and what a space serves.
//! * [`outbox`]: mail about runs, and a space's mail settings.
//! * [`follower`]: following a branch of a space's Git source.
//! * [`retention`]: the hourly clean-up, and deleting a space.
//! * [`janitor`]: ending the members of a cluster that went silent, and
//!   cleaning after every ended member (stage 5).
//! * [`rebuild`]: rebuilding spaces against the present platform (stage 4).
//! * [`moving`]: moving spaces to another backend, as a rebuild (stage 4).
//! * [`cargo_cache`]: what Rust builds keep for later ones (RS9).
//! * [`uploaded`]: who may put an uploaded program into service (RS6).
//!
//! At start the Hub calls [`Deployer::recover`], then
//! [`Deployer::wanted_specs`] and hands the result to the dispatcher's
//! `adopt`, then [`Deployer::resume_rebuild`].

pub mod approval;
pub mod backends;
pub mod bundle;
pub mod cargo_cache;
pub mod change;
pub mod config;
pub mod deadlines;
pub mod deploy_log;
pub mod deployment;
pub mod follower;
pub mod foreign;
pub mod generated;
pub mod images;
pub mod janitor;
mod migration;
pub mod moving;
pub mod notifier;
pub mod outbox;
pub mod output;
pub mod rebuild;
pub mod records;
pub mod remains;
pub mod retention;
pub mod runner;
pub mod scheduler;
pub mod spec_builder;
pub mod uploaded;
mod util;
mod variants;
pub mod volumes;

pub use bundle::{BundleLimits, Bundles, StoredBundle, UnpackedBundle, Upload};
pub use cargo_cache::{Pruned, prune_cargo_cache};
pub use change::{SettingsOutcome, WithSettings};
pub use config::{
    AddressRule, DeployConfig, PrimaryAddress, RetentionPeriods, RunLimits, SpaceAddress,
    StepTimeouts, VolumeRules,
};
pub use deploy_log::{DeployLog, DeployLogs, LogFollower, LogRecord};
pub use deployment::{EndedWork, NewOwner, RecoveryReport, RunsTakenUp, StartupSpecs};
pub use follower::{FollowParts, FollowReport, HEAD_DEADLINE, MAX_FETCHES, MAX_TRIES};
pub use notifier::{NotifyAddress, NotifyParts, NotifyReport};
pub use outbox::{Compose, ComposeFollow, FOLLOW_FAILURES_PER_HOUR, MailParts, OutboxReport};
pub use output::OutputIndex;
pub use rebuild::InScope;
pub use records::StoreRecords;
pub use remains::RemainsPass;
pub use retention::Deleted;
pub use retention::RetentionReport;
pub use runner::{JobStatus, ResumeReport, RunRequest, SweepReport, TakeOver, Values};
pub use scheduler::TickReport;
pub use uploaded::{Asked, BinaryMay, MayDeployBinary, allow_binaries};
#[doc(hidden)]
pub use util::set_end_reread_wait;
pub use variants::variant_values_hold;
pub use volumes::{By, KeptVolume, NewMount, NewVolume, VolumeChange, VolumesReport};

use openseat_content::Registry;
use openseat_dispatch::{Clock, Dispatcher, WantedSpec};
use openseat_exec::set::Backends;
use openseat_secrets::{Sealer, secret_binding};
use openseat_store::model::{Millis, MoveEvents, MoveTo, Owner, Space, Version};
use openseat_store::repo::Store;
use openseat_telemetry::Metrics;
use openseat_types::api::ErrorBody;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::{Event, EventSink};
use openseat_types::galaxies::GalaxyName;
use openseat_types::id::{ChangeId, DeploymentId, GalaxyId, SpaceId, UserId, VersionId};
use openseat_types::paths::Layout;
use openseat_types::settings::SpaceSettings;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;

/// Planning and removing environments, beside the backend. It lives with
/// the backend interface, which implements it for the kinds.
pub use openseat_exec::Environments;

/// Counts kept beside the metrics, readable without a collector.
#[derive(Debug, Default)]
pub struct Counters {
    pub deployments_succeeded: AtomicU64,
    pub deployments_failed: AtomicU64,
    pub deployments_cancelled: AtomicU64,
    /// Deployments that found their environment already built.
    pub environments_reused: AtomicU64,
    /// Deployments whose environment was built.
    pub environments_built: AtomicU64,
}

impl Counters {
    pub(crate) fn add(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }
}

/// What the deployer is made of. The Hub fills this in once.
pub struct Parts<S> {
    pub store: Arc<S>,
    /// The Hub's backends: every call to a backend goes through them, to
    /// the one the store records.
    pub backends: Arc<Backends>,
    pub dispatcher: Dispatcher,
    pub registry: Arc<Registry>,
    pub sealer: Sealer,
    pub events: Arc<dyn EventSink>,
    pub clock: Arc<dyn Clock>,
    pub metrics: Option<Metrics>,
    pub layout: Layout,
    pub config: DeployConfig,
}

/// A deployment that a task of this process drives.
pub(crate) struct Running {
    pub space: SpaceId,
    pub cancel: watch::Sender<bool>,
    pub done: watch::Receiver<bool>,
    /// The deployment of a move: a deletion does not cancel it before it
    /// holds the space's gate (C122).
    pub moving: bool,
    /// The error the deployment ended with, set before its state is
    /// stored and kept until the task ends, after the log's result is
    /// written: a deployment read as ended finds its error in one of the
    /// two.
    pub error: Option<ErrorBody>,
}

/// A change this process knows: whether it has ended, and its error.
pub(crate) struct KnownChange {
    pub done: watch::Receiver<bool>,
    pub error: Option<ErrorBody>,
    /// What the change says besides an error (the owner's approval was not
    /// recorded).
    pub note: Option<String>,
}

pub(crate) struct Inner<S> {
    pub store: Arc<S>,
    pub backends: Arc<Backends>,
    pub dispatcher: Dispatcher,
    pub registry: Arc<Registry>,
    pub sealer: Sealer,
    pub events: Arc<dyn EventSink>,
    pub clock: Arc<dyn Clock>,
    pub metrics: Option<Metrics>,
    pub layout: Layout,
    pub config: DeployConfig,
    /// The member this process is now: what every row it writes is
    /// stored with. `config.node_id` at first; another id after a rejoin
    /// (stage 5, C92).
    node: std::sync::RwLock<String>,
    pub bundles: Bundles<S>,
    pub logs: DeployLogs,
    pub counters: Counters,
    /// One per space: held by whatever is changing what the space runs.
    gates: Mutex<HashMap<SpaceId, Arc<tokio::sync::Mutex<()>>>>,
    pub running: Mutex<HashMap<DeploymentId, Running>>,
    /// Deployments this process is taking a space's lock for, until they
    /// run: the housekeeping leaves them alone (C56(7)).
    pub locking: Mutex<std::collections::HashSet<DeploymentId>>,
    /// Spaces of this node that are owed their spec anew, because a build
    /// made a new tree and they were busy or refused it (C147(2)).
    /// The spaces whose spec this node is giving anew (C149(4)).
    pub giving: Arc<Mutex<std::collections::HashSet<SpaceId>>>,
    pub changes: Mutex<BTreeMap<ChangeId, KnownChange>>,
    /// The members this process was before it rejoined (stage 5, C92):
    /// what they left unfinished is this process's to end (C116(1)).
    pub(crate) earlier: Mutex<Vec<String>>,
    pub(crate) jobs: runner::Jobs,
    /// Where a run's deadline comes from, once the loop that moves it
    /// runs: on PostgreSQL only (C79). Set once, by [`deadlines::start`].
    pub(crate) deadlines: std::sync::OnceLock<deadlines::Source>,
    /// Set once the task that looks at schedules was started.
    pub(crate) scheduler_started: std::sync::atomic::AtomicBool,
    /// Set when places are asked for among the nodes of a cluster: a spec
    /// is then built with the space's `wanted` number (stage 5, C99).
    pub(crate) numbering: std::sync::atomic::AtomicBool,
    /// Set when mail is on.
    pub(crate) mail: std::sync::OnceLock<Arc<outbox::MailParts>>,
    /// Set once the task that sends mail was started.
    pub(crate) outbox_started: std::sync::atomic::AtomicBool,
    /// Set when notifications are on (webhooks, W4).
    pub(crate) notify: std::sync::OnceLock<Arc<notifier::NotifyParts>>,
    /// Set once the task that sends notifications was started.
    pub(crate) notifier_started: std::sync::atomic::AtomicBool,
    /// Held by a look at the notification outbox, so that two looks of one
    /// process never send two rows of a space at once.
    pub(crate) notifier_look: tokio::sync::Mutex<()>,
    /// Environments recorded on no backend the clean-up has said so of:
    /// once for each while this process runs.
    pub(crate) unplaced_said: Mutex<std::collections::HashSet<openseat_types::id::EnvironmentId>>,
    /// Set when following is on.
    pub(crate) follow: std::sync::OnceLock<Arc<follower::FollowParts>>,
    /// Asked before a first deployment makes its space `public` (C50):
    /// in the plan, and again when the deployment becomes active. While
    /// none is set, no deployment makes its space public.
    pub(crate) public_check: std::sync::RwLock<Option<PublicCheck>>,
    /// Asked before a space moves: whether its target is unprotected while
    /// the safeguards apply (C50, C114).
    pub(crate) unprotected_check: std::sync::OnceLock<UnprotectedCheck>,
    /// Asked before each space of a rebuild: whether the account that
    /// started it may still rebuild.
    pub(crate) may_rebuild: std::sync::OnceLock<Arc<dyn rebuild::MayRebuild>>,
    pub(crate) may_set_visibility: std::sync::OnceLock<Arc<dyn MaySetVisibility>>,
    /// Asked before an uploaded program goes into service.
    pub(crate) may_deploy_binary: std::sync::OnceLock<Arc<dyn MayDeployBinary>>,
    /// Whether an account may still deploy to a space.
    pub(crate) may_deploy: std::sync::OnceLock<Arc<dyn MayDeploy>>,
    /// When a refusal of an uploaded program was last recorded.
    pub(crate) binary_refusals: uploaded::Refusals,
    /// Set once the task that polls followed sources was started.
    pub(crate) follow_started: std::sync::atomic::AtomicBool,
    pub(crate) follow_state: Mutex<follower::FollowState>,
    /// Held by one look at the followed sources at a time.
    pub(crate) follow_look: tokio::sync::Mutex<()>,
    /// How many fetches of followed commits are under way.
    pub(crate) follow_working: watch::Sender<usize>,
    /// The converters of foreign bundles, one per format (stage 3b).
    pub(crate) converters: Mutex<Vec<Arc<dyn openseat_types::foreign::ForeignConverter>>>,
    /// Asked before a waiting run is started and before the schedules are
    /// looked at (stage 5, C57(3)).
    pub(crate) start_gate: std::sync::OnceLock<openseat_dispatch::StartGate>,
    /// Set while the node drains (stage 5, piece 5.2e1): it takes none
    /// of the leases of the cluster, and holds none.
    pub(crate) draining: std::sync::atomic::AtomicBool,
    /// The leases (by their place in the list of `begin_drain`) that the
    /// draining node has given up: asked again until each is.
    pub(crate) leases_given_up: std::sync::atomic::AtomicU8,
    /// Held while held archives are stored, claimed, expired, dropped or
    /// swept, while a deployment takes its space's lock, and while the
    /// clean-up deletes a space without a type (stage 3b). Never taken
    /// before a space's gate.
    pub(crate) holding: tokio::sync::Mutex<()>,
    /// Taken and given back by the clean-up between two of its parts
    /// (stage 5, C125(3)). A test holds it to keep a clean-up between
    /// them; nothing else takes it.
    pub(crate) retention_gate: tokio::sync::Mutex<()>,
    /// The held archives that deployments waiting for their space's lock
    /// name, with how many wait for each (stage 3b).
    pub(crate) claimed: foreign::Counts<openseat_types::id::ForeignBundleId>,
    /// The uploads of foreign bundles in progress, per space (stage 3b).
    pub(crate) held_uploads: foreign::Counts<SpaceId>,
    /// The rebuild this process drives, and the lock of its steps
    /// (stage 4).
    pub(crate) rebuilds: rebuild::Rebuilds,
    /// One per backend: held for the whole of a change of its state, so
    /// that two changes of one backend never overlap (C59). Not the set's
    /// start gate, which starts wait for.
    pub(crate) state_changes: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The moves this process drives (stage 4, C57).
    pub(crate) moves: moving::Moves,
    /// The versions this node cannot start (stage 5, piece 5.2c2), each
    /// with the space whose active version it is: what the node publishes
    /// as unavailable, until it finds that it can start one.
    pub(crate) unavailable: Mutex<BTreeMap<VersionId, SpaceId>>,
    /// What this process knows of volumes (galaxies, §5).
    pub(crate) volumes: volumes::Known,
}

/// What a Hub answers when a first deployment's project file asks for a
/// `public` space: `Err` with the refusal when spaces may not be public
/// there (C50). The Hub sets it when it is built, before any deployment
/// can start; a deployer without one refuses every `public` it is asked
/// for. A deployer used on its own sets [`allow_public`] explicitly.
pub type PublicCheck = Arc<dyn Fn() -> std::result::Result<(), Error> + Send + Sync>;

/// A check of `public` spaces that lets every one through: for a deployer
/// used without a Hub (its tests), set explicitly.
pub fn allow_public() -> PublicCheck {
    Arc::new(|| Ok(()))
}

/// A check of a project file's visibility that lets every one through: for
/// a deployer used without a Hub (its tests), set explicitly.
pub fn allow_visibility() -> Arc<dyn MaySetVisibility> {
    struct Every;
    impl MaySetVisibility for Every {
        fn may_set_visibility(
            &self,
            _: UserId,
            _: SpaceId,
            _: openseat_types::project::Visibility,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
            Box::pin(async { true })
        }
    }
    Arc::new(Every)
}

/// Whether the backend named is unprotected while the safeguards apply:
/// `[safeguards] allow_unprotected` is not set (C50). The Hub answers it;
/// a deployer without one refuses every move (C119). A deployer used on
/// its own sets [`allow_unprotected_moves`] explicitly.
pub type UnprotectedCheck = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A check of unprotected backends that finds none: for a deployer used
/// without a Hub (its tests), set explicitly.
pub fn allow_unprotected_moves() -> UnprotectedCheck {
    Arc::new(|_| false)
}

/// What the Hub answers a first deployment that carries `[access]`: whether
/// the account that deploys may set the space's visibility, by the same
/// rule as `PUT /access`.
pub trait MaySetVisibility: Send + Sync {
    /// `false` when the account may not, or when this cannot be decided.
    fn may_set_visibility(
        &self,
        user: UserId,
        space: SpaceId,
        to: openseat_types::project::Visibility,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>>;
}

/// Whether the account that asked for a deployment may still deploy to the
/// space, by the permission `space.deploy`. Asked under the space's lock: a
/// rule or a role may have gone while the content was fetched or while the
/// deployment waited for another one.
pub trait MayDeploy: Send + Sync {
    /// The account's own power now, whatever token it uses. `None` when
    /// this cannot be answered, which refuses.
    fn may_still_deploy(
        &self,
        user: UserId,
        space: SpaceId,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<bool>> + Send + '_>>;
}

/// A check that lets every account deploy: for a deployer used without a
/// Hub (its tests), set explicitly.
pub fn allow_deployments() -> Arc<dyn MayDeploy> {
    struct Every;
    impl MayDeploy for Every {
        fn may_still_deploy(
            &self,
            _: UserId,
            _: SpaceId,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<bool>> + Send + '_>>
        {
            Box::pin(async { Some(true) })
        }
    }
    Arc::new(Every)
}

/// Deployments, changes and retention for one Hub. Cheap to clone.
pub struct Deployer<S> {
    pub(crate) inner: Arc<Inner<S>>,
}

/// Where the space's `wanted` number of a spec comes from.
#[derive(Clone, Copy)]
enum Number {
    /// The caller read it already.
    Given(i64),
    /// Read here when places are numbered.
    Ask,
}

impl<S> Clone for Deployer<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// `space.no_type`: the space has no type yet, so it is neither a service
/// nor a job; its kind is only a placeholder (stage 3b).
pub fn no_type_yet(space: &Space) -> Error {
    Error::new(
        ErrorCode::SpaceNoType,
        format!(
            "Space `{}` has no type yet. Deploy to it first; its first deployment gives it a type.",
            space.name
        ),
    )
}

/// Whether this release runs a space of this owner: an account or a galaxy.
/// Every place that decides it by the owner asks this. An owner of a kind
/// that a later release wrote is refused for good (DL-4).
pub fn owner_runs_here(owner: &Owner) -> bool {
    !matches!(owner, Owner::Unknown)
}

/// What became of one try to replace the units of a space that moved.
enum Replaced {
    Yes,
    NothingToDo,
    Busy,
}

/// Refuses with `conflict.revision` when the space moved to another owner
/// since `read`: what was asked for under the former one is not done.
pub(crate) fn same_owner(read: &Space, now: &Space) -> Result<()> {
    owned_by(read.owner, now)
}

/// [`same_owner`] for an `owner` that was read before.
pub(crate) fn owned_by(owner: Owner, now: &Space) -> Result<()> {
    if now.owner == owner {
        return Ok(());
    }
    Err(Error::new(
        ErrorCode::ConflictRevision,
        format!(
            "space `{}` has moved to another owner meanwhile; look at it again",
            now.name
        ),
    ))
}

/// An owner as an event names it.
pub(crate) fn owner_json(owner: &Owner, galaxy: Option<&str>) -> serde_json::Value {
    match owner {
        Owner::User(id) => serde_json::json!({ "kind": "user", "id": id.to_string() }),
        Owner::Galaxy(id) => {
            let mut named = serde_json::json!({ "kind": "galaxy", "id": id.to_string() });
            if let Some(name) = galaxy {
                named["name"] = serde_json::json!(name);
            }
            named
        }
        Owner::Unknown => serde_json::json!({ "kind": "unknown" }),
    }
}

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What taking back the work of an earlier member of this node came to
/// (stage 5, C92, C100): what could not be moved to the new member is
/// stopped first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakeBackReport {
    pub kept: Vec<openseat_types::id::RunId>,
    pub stopped: Vec<openseat_types::id::RunId>,
}

impl<S> Deployer<S> {
    /// The id of the member this process is now.
    pub fn node_id(&self) -> String {
        self.inner
            .node
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// From now on this process works as the member `node` (stage 5,
    /// C92): a Hub that rejoined calls it with its new id. The tasks that
    /// drive a deployment or a change keep the store handle they started
    /// with ([`openseat_store::pin_task`]), so what the earlier member
    /// began commits nothing as the new one.
    pub fn set_member(&self, node: impl Into<String>) {
        let node = node.into();
        let mut now = self.inner.node.write().unwrap_or_else(|e| e.into_inner());
        if *now != node {
            let before = std::mem::replace(&mut *now, node);
            locked(&self.inner.earlier).push(before);
            // The tasks that carry runs for the member before stop
            // (C124(9)): their handle is that member's, and writes
            // nothing more.
            self.inner
                .jobs
                .generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Cancels the deployments that tasks of this process drive: the
    /// first step of a rejoin (C92). Their member is ended, so nothing
    /// they still write is committed; the cancellation stops their work
    /// on the backends.
    pub fn cancel_member_work(&self) -> usize {
        let running = locked(&self.inner.running);
        for run in running.values() {
            let _ = run.cancel.send(true);
        }
        running.len()
    }

    /// The changes that tasks of this process drive now. A Hub that
    /// rejoins reads them before it has its new member: their tasks keep
    /// the earlier member's handle and can write no end (C96).
    pub fn changes_under_way(&self) -> Vec<openseat_types::id::ChangeId> {
        locked(&self.inner.changes)
            .iter()
            .filter(|(_, known)| !*known.done.borrow())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Sets what is asked before work starts: while it answers no, no
    /// waiting run is started, no schedule fires, no mail is sent, the
    /// dispatcher starts no instance and no step on a backend begins; what
    /// runs keeps running (stage 5, C57(3), C58(2)). Set once.
    pub fn gate_starts(&self, gate: openseat_dispatch::StartGate) {
        self.inner.dispatcher.gate_starts(Arc::clone(&gate));
        // Every step on a backend asks it too, whoever begins it: a
        // deployment, a move, a rebuild, a heal, a removal of remains and
        // each backend's housekeeping (C58(2)).
        self.inner.backends.gate_work(Arc::clone(&gate));
        let _ = self.inner.start_gate.set(gate);
    }

    /// Sets what the finish and the removal of a run ask, where a node that
    /// drains still passes (stage 5, piece 5.2e1). Set once.
    pub fn gate_wind_down(&self, gate: openseat_dispatch::StartGate) {
        self.inner.backends.gate_wind_down(gate);
    }

    /// Sets what tells that the node drains, so that a step that is not
    /// begun says so (`node.draining`). Set once.
    pub fn gate_draining(&self, gate: openseat_dispatch::StartGate) {
        self.inner.backends.gate_draining(gate);
    }

    /// The node does not drain any more: it is a new member (C109).
    pub fn end_drain(&self) {
        self.inner
            .draining
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether the node drains.
    pub fn is_draining(&self) -> bool {
        self.inner
            .draining
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether work may start now (stage 5, C57(3)).
    pub(crate) fn may_start(&self) -> bool {
        self.inner.start_gate.get().is_none_or(|gate| gate())
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// From now on a spec carries the space's `wanted` number, read from
    /// the store, because places are asked for among the nodes of a
    /// cluster. A space that has no row yet gets one.
    pub fn number_specs(&self) {
        self.inner
            .numbering
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn new(parts: Parts<S>) -> Self {
        let bundles = Bundles::new(
            Arc::clone(&parts.store),
            parts.layout.clone(),
            parts.config.bundle_limits,
        );
        let logs = DeployLogs::new(&parts.layout);
        Self {
            inner: Arc::new(Inner {
                store: parts.store,
                backends: parts.backends,
                dispatcher: parts.dispatcher,
                registry: parts.registry,
                sealer: parts.sealer,
                events: parts.events,
                clock: parts.clock,
                metrics: parts.metrics,
                layout: parts.layout,
                node: std::sync::RwLock::new(parts.config.node_id.clone()),
                config: parts.config,
                bundles,
                logs,
                counters: Counters::default(),
                gates: Mutex::new(HashMap::new()),
                running: Mutex::new(HashMap::new()),
                locking: Mutex::new(std::collections::HashSet::new()),
                giving: Arc::new(Mutex::new(std::collections::HashSet::new())),
                changes: Mutex::new(BTreeMap::new()),
                earlier: Mutex::new(Vec::new()),
                jobs: runner::Jobs::new(),
                deadlines: std::sync::OnceLock::new(),
                scheduler_started: std::sync::atomic::AtomicBool::new(false),
                numbering: std::sync::atomic::AtomicBool::new(false),
                mail: std::sync::OnceLock::new(),
                outbox_started: std::sync::atomic::AtomicBool::new(false),
                notify: std::sync::OnceLock::new(),
                notifier_started: std::sync::atomic::AtomicBool::new(false),
                notifier_look: tokio::sync::Mutex::new(()),
                unplaced_said: Mutex::new(std::collections::HashSet::new()),
                follow: std::sync::OnceLock::new(),
                public_check: std::sync::RwLock::new(None),
                unprotected_check: std::sync::OnceLock::new(),
                may_rebuild: std::sync::OnceLock::new(),
                may_set_visibility: std::sync::OnceLock::new(),
                may_deploy_binary: std::sync::OnceLock::new(),
                may_deploy: std::sync::OnceLock::new(),
                binary_refusals: uploaded::Refusals::default(),
                follow_started: std::sync::atomic::AtomicBool::new(false),
                follow_state: Mutex::new(follower::FollowState::default()),
                follow_look: tokio::sync::Mutex::new(()),
                follow_working: watch::channel(0).0,
                converters: Mutex::new(Vec::new()),
                start_gate: std::sync::OnceLock::new(),
                draining: std::sync::atomic::AtomicBool::new(false),
                leases_given_up: std::sync::atomic::AtomicU8::new(0),
                holding: tokio::sync::Mutex::new(()),
                retention_gate: tokio::sync::Mutex::new(()),
                claimed: foreign::Counts::default(),
                held_uploads: foreign::Counts::default(),
                rebuilds: rebuild::Rebuilds::default(),
                state_changes: Mutex::new(HashMap::new()),
                moves: moving::Moves::default(),
                unavailable: Mutex::new(BTreeMap::new()),
                volumes: volumes::Known::default(),
            }),
        }
    }

    /// Sets what a first deployment asks before it makes its space
    /// `public` (C50), in its plan and again at its activation. A later
    /// call replaces the check.
    pub fn set_public_check(&self, check: PublicCheck) {
        *self
            .inner
            .public_check
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(check);
    }

    /// Whether a check of `public` spaces is set ([`set_public_check`]).
    pub fn has_public_check(&self) -> bool {
        self.inner
            .public_check
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Asks the check of `public` spaces (C50); without one, the answer
    /// is a refusal.
    pub(crate) fn check_public(&self) -> std::result::Result<(), Error> {
        let check = self
            .inner
            .public_check
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match check {
            Some(check) => check(),
            None => Err(Error::new(
                ErrorCode::IsolationProtectionMissing,
                "no check of public spaces is set on this deployer, so no space is made public",
            )),
        }
    }

    /// Sets what a move asks of its target: whether it is unprotected
    /// while the safeguards apply (C114). Only the first call counts.
    pub fn set_unprotected_check(&self, check: UnprotectedCheck) {
        let _ = self.inner.unprotected_check.set(check);
    }

    /// Sets what a rebuild asks of the account that started it, before each
    /// of its spaces. Only the first call counts.
    pub fn set_may_rebuild(&self, check: Arc<dyn rebuild::MayRebuild>) {
        let _ = self.inner.may_rebuild.set(check);
    }

    /// Sets what a first deployment asks before it applies the project
    /// file's `[access] visibility`. Only the first call counts. The Hub
    /// sets it at start; a deployer without one applies no visibility. A
    /// deployer used on its own sets [`allow_visibility`] explicitly.
    pub fn set_may_set_visibility(&self, check: Arc<dyn MaySetVisibility>) {
        let _ = self.inner.may_set_visibility.set(check);
    }

    /// Sets what a deployment asks once it has the space's lock. Only the
    /// first call counts. The Hub sets it at start; a deployer without one
    /// refuses every deployment. A deployer used on its own sets
    /// [`allow_deployments`] explicitly.
    pub fn set_may_deploy(&self, check: Arc<dyn MayDeploy>) {
        let _ = self.inner.may_deploy.set(check);
    }

    /// Whether `user` may set the visibility of the space to `to` (the
    /// rule of `PUT /access`). A check that cannot say refuses.
    pub(crate) async fn may_set_visibility(
        &self,
        user: UserId,
        space: SpaceId,
        to: openseat_types::project::Visibility,
    ) -> bool {
        match self.inner.may_set_visibility.get() {
            Some(check) => check.may_set_visibility(user, space, to).await,
            None => false,
        }
    }

    /// Uploads and where bundles are on disk.
    pub fn bundles(&self) -> &Bundles<S> {
        &self.inner.bundles
    }

    /// The deployment logs, for the log endpoint.
    pub fn logs(&self) -> &DeployLogs {
        &self.inner.logs
    }

    pub fn counters(&self) -> &Counters {
        &self.inner.counters
    }

    pub fn config(&self) -> &DeployConfig {
        &self.inner.config
    }

    pub(crate) fn now(&self) -> Millis {
        self.inner.clock.wall_ms()
    }

    /// The gate of a space. Whoever changes what the space runs holds it,
    /// so that a deployment's start and a change never overlap.
    pub(crate) fn gate(&self, space: SpaceId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(locked(&self.inner.gates).entry(space).or_default())
    }

    pub(crate) fn forget_gate(&self, space: SpaceId) {
        locked(&self.inner.gates).remove(&space);
    }

    pub(crate) fn event(
        &self,
        kind: &str,
        space: SpaceId,
        actor: Option<UserId>,
        reason: Option<ErrorCode>,
        detail: serde_json::Value,
    ) {
        let mut event = Event::new(kind, self.now()).space(space).detail(detail);
        if let Some(actor) = actor {
            event = event.actor(actor, None);
        }
        if let Some(reason) = reason {
            event = event.reason(reason);
        }
        self.inner.events.record(event);
    }

    pub(crate) async fn space(&self, id: SpaceId) -> Result<Space> {
        self.inner.store.space(id).await?.ok_or_else(|| {
            Error::new(
                ErrorCode::RequestNotFound,
                format!("there is no space `{id}`; it may have been deleted"),
            )
        })
    }

    /// Refuses a space this release cannot run: one whose owner it cannot
    /// read. The node of a newer release that wrote the owner starts it,
    /// runs its jobs and cleans up after it. Every way to a unit asks this,
    /// on a row read for it.
    pub(crate) fn runs_here(&self, space: &Space) -> Result<()> {
        if owner_runs_here(&space.owner) {
            return Ok(());
        }
        Err(Error::new(
            ErrorCode::NodeSpaceElsewhere,
            format!(
                "space `{}` has an owner this release cannot read. Upgrade this node, or use \
                 a node of the newer release",
                space.name
            ),
        ))
    }

    /// The space as it is stored now, refused as [`Deployer::runs_here`]
    /// refuses it: asked right before a write the store itself does not
    /// refuse for such a space.
    pub(crate) async fn space_to_run(&self, id: SpaceId) -> Result<Space> {
        let space = self.space(id).await?;
        self.runs_here(&space)?;
        Ok(space)
    }

    /// The galaxy that owns the space, with its name, which never changes;
    /// `None` for a personal space.
    pub(crate) async fn galaxy_of(&self, space: &Space) -> Result<Option<(GalaxyId, GalaxyName)>> {
        let Owner::Galaxy(id) = space.owner else {
            return Ok(None);
        };
        // Gone with its last space: this one was read before it moved out.
        let name = self.inner.store.galaxy_name(id).await?;
        let name = name.ok_or(openseat_store::repo::StoreError::Conflict)?;
        let name = name.parse().map_err(|e| {
            util::internal(format!(
                "the stored name of the galaxy `{id}` is not valid: {e}"
            ))
        })?;
        Ok(Some((id, name)))
    }

    /// Moves a space to another owner, asked for by the account `by` from
    /// the address `client`: into
    /// a galaxy, or out of one to the account that accepts its offer. The
    /// transaction comes first ([`GalaxyRepo::move_space`], which names
    /// what refuses it and what ends). The events `space.owner_changed` and,
    /// for a space with a notification, `notify.suspended` are written in it.
    ///
    /// Refused with `deploy.in_progress` while a deployment, a change or a
    /// move of the backend of the space is under way. The active version
    /// runs on: what runs of it on this node is replaced after the answer,
    /// by a unit with the variables of the new owner that is ready first
    /// (`replace_units`).
    /// The other nodes follow, since the space's `wanted` number rose.
    ///
    /// The caller drops what it has cached of the space and its access.
    ///
    /// [`GalaxyRepo::move_space`]: openseat_store::repo::GalaxyRepo::move_space
    pub async fn move_space(
        &self,
        space: SpaceId,
        revision: i64,
        to: MoveTo,
        by: UserId,
        client: Option<std::net::IpAddr>,
    ) -> Result<Space> {
        let deployer = self.clone();
        // A task of its own: a caller that goes away in between leaves no
        // moved space without its event and with its old units.
        let moving =
            tokio::spawn(async move { deployer.moved(space, revision, to, by, client).await });
        moving
            .await
            .map_err(|e| util::internal(format!("the move of the space stopped: {e}")))?
    }

    async fn moved(
        &self,
        id: SpaceId,
        revision: i64,
        to: MoveTo,
        by: UserId,
        client: Option<std::net::IpAddr>,
    ) -> Result<Space> {
        use openseat_store::repo::StoreError;
        let store = &self.inner.store;
        // Of another revision than `revision` the store refuses the move,
        // and the events with it.
        let read = self.space(id).await?;
        let from = read.owner;
        let leaves = matches!(from, Owner::Galaxy(_)) && matches!(to, MoveTo::Offered(_));
        // The mounts end with the move, and a unit of the galaxy's volumes
        // must not go on for the new owner. Instances are replaced; a run
        // is waited for.
        if leaves && let Some(run) = self.run_with_a_volume(&read).await? {
            return Err(Error::new(
                ErrorCode::DeployInProgress,
                format!(
                    "the run `{}` of the space may use a volume of the galaxy; wait for it to \
                     end or cancel it, and move the space then",
                    run.id
                ),
            ));
        }
        let owner = match to {
            MoveTo::Galaxy(galaxy) => Owner::Galaxy(galaxy),
            MoveTo::Offered(account) => Owner::User(account),
        };
        let mut said = Vec::new();
        for owner in [from, owner] {
            let name = match owner {
                Owner::Galaxy(galaxy) => store.galaxy_name(galaxy).await?,
                _ => None,
            };
            said.push(owner_json(&owner, name.as_deref()));
        }
        let [from, to_owner] = [0, 1].map(|at| said[at].clone());
        let now = self.now();
        let event = |kind: &str, detail| Event::new(kind, now).space(id).detail(detail);
        let events = MoveEvents {
            moved: event(
                "space.owner_changed",
                serde_json::json!({ "from": from, "to": to_owner }),
            )
            .actor(by, client),
            suspended: event(
                "notify.suspended",
                serde_json::json!({ "reason": "owner_changed", "from": from, "to": to_owner }),
            ),
        };
        // From here on every way out clears it or replaces the units.
        let mark = leaves.then(|| self.mark_changing(id));
        let unmark = || {
            if let Some(number) = mark {
                self.clear_changing(id, number);
            }
        };
        let space = match store.move_space(id, revision, to, now, &events).await {
            Ok(moved) => {
                if moved.suspended {
                    self.inner.events.record(events.suspended);
                }
                if !moved.ended_mounts.is_empty() {
                    self.mounts_ended(&moved.space, &moved.ended_mounts, by, client)
                        .await;
                }
                moved.space
            }
            Err(StoreError::InProgress) => {
                unmark();
                return Err(Error::new(
                    ErrorCode::DeployInProgress,
                    "a deployment, a change or a move of the backend of the space is under way; \
                     wait for it to end, and move the space then",
                ));
            }
            // The outcome may be unknown: the space is read again, and its
            // owner decides.
            Err(e @ StoreError::Unavailable(_)) => match self.space_after_a_move(id).await {
                Some(space) if space.revision > revision && space.owner == owner => space,
                Some(_) => {
                    unmark();
                    return Err(e.into());
                }
                None => {
                    // Whichever it was, the units follow the database.
                    self.replace_units(id, Some(owner));
                    return Err(e.into());
                }
            },
            Err(e) => {
                unmark();
                return Err(e.into());
            }
        };
        // Written with the move; given to the event writer too, which keeps
        // it once.
        self.inner.events.record(events.moved);
        self.replace_units(id, Some(owner));
        Ok(space)
    }

    /// The space after a move whose answer was lost, tried for a while.
    async fn space_after_a_move(&self, id: SpaceId) -> Option<Space> {
        for again in [true, true, false] {
            if let Ok(space) = self.inner.store.space(id).await {
                return space;
            }
            if again {
                self.inner.clock.sleep(util::AFTER_UNAVAILABLE).await;
            }
        }
        None
    }

    /// Replaces what runs of a space on this node after it moved to
    /// `owner`, in a task of its own, until a unit with that owner's
    /// variables is ready: one that is not, or has no room, leaves the old
    /// unit serving. The first tries follow soon after each other; when
    /// they have all failed the event `space.units_not_replaced` says so,
    /// and the tries go on at a slow pace. `space.units_replaced` says that
    /// one succeeded after that.
    ///
    /// Without an owner: after its volumes changed, whoever owns it.
    pub(crate) fn replace_units(&self, space: SpaceId, owner: Option<Owner>) {
        use std::time::Duration;
        const SOON: [Duration; 3] = [
            Duration::from_secs(5),
            Duration::from_secs(15),
            Duration::from_secs(60),
        ];
        const SLOWLY: Duration = Duration::from_secs(5 * 60);
        let deployer = self.clone();
        tokio::spawn(async move {
            let mut failed = 0;
            loop {
                let wait = match deployer.replaced(space, owner).await {
                    Ok(Replaced::Yes) => {
                        if failed > SOON.len() {
                            deployer.event(
                                "space.units_replaced",
                                space,
                                None,
                                None,
                                deployer.replaced_detail(owner.as_ref()).await,
                            );
                        }
                        return;
                    }
                    Ok(Replaced::NothingToDo) => return,
                    // A deployment or a change reads the owner itself; it
                    // is looked at again when it has ended.
                    Ok(Replaced::Busy) => SOON[0],
                    Err(why) => {
                        let wait = SOON.get(failed).copied().unwrap_or(SLOWLY);
                        if failed == SOON.len() {
                            deployer.not_replaced(space, owner.as_ref(), &why).await;
                        }
                        failed += 1;
                        wait
                    }
                };
                deployer.inner.clock.sleep(wait).await;
            }
        });
    }

    /// One try of [`Deployer::replace_units`]. The space's gate is held only
    /// until the spec is handed over.
    async fn replaced(&self, space: SpaceId, owner: Option<Owner>) -> Result<Replaced> {
        let mounts = self.changing_mounts(space);
        let done = self.replaced_now(space, owner, mounts.is_some()).await?;
        if let Some(number) = mounts
            && !matches!(done, Replaced::Busy)
        {
            self.clear_changing(space, number);
        }
        Ok(done)
    }

    async fn replaced_now(
        &self,
        space: SpaceId,
        owner: Option<Owner>,
        mounts: bool,
    ) -> Result<Replaced> {
        let inner = &self.inner;
        if inner.dispatcher.is_shut_down() {
            return Ok(Replaced::NothingToDo);
        }
        // Without a unit here a start reads the space. A later move, or a
        // deletion, has its own way to the units.
        if inner.dispatcher.status(space).is_none() {
            // A deployment under way may have read the mounts of before.
            let deploying = mounts
                && inner
                    .store
                    .list_unfinished_deployments()
                    .await?
                    .iter()
                    .any(|row| row.space_id == space);
            return Ok(if deploying {
                Replaced::Busy
            } else {
                Replaced::NothingToDo
            });
        }
        match inner.store.space(space).await? {
            Some(now) if mounts || owner.is_none_or(|owner| now.owner == owner) => {}
            _ => return Ok(Replaced::NothingToDo),
        }
        let given = match self.hand_spec(space).await? {
            retention::Handing::Busy => return Ok(Replaced::Busy),
            retention::Handing::Nothing => return Ok(Replaced::NothingToDo),
            retention::Handing::Given(given) => given,
        };
        let limit = given.startup + inner.config.timeouts.change_margin;
        tokio::select! {
            ended = given.handle.wait() => match ended {
                Ok(()) => Ok(Replaced::Yes),
                // A newer change took its place.
                Err(failure) if failure.code == ErrorCode::DeployCancelled => Ok(Replaced::Busy),
                Err(failure) => Err(failure.into_error()),
            },
            () = inner.clock.sleep(limit) => Err(Error::new(
                ErrorCode::SettingsNewSpecNotReady,
                "the instance started with the variables of the new owner, or with the volumes of \
                 now, did not become ready in time",
            )),
        }
    }

    /// What an event about the units says of why they are replaced.
    async fn replaced_detail(&self, owner: Option<&Owner>) -> serde_json::Value {
        match owner {
            Some(owner) => serde_json::json!({ "owner": self.said_owner(owner).await }),
            None => serde_json::json!({ "volumes": true }),
        }
    }

    async fn not_replaced(&self, space: SpaceId, owner: Option<&Owner>, why: &Error) {
        let still = match owner {
            Some(_) => "a space that moved still have the variables of its former owner",
            None => "a space whose volumes changed still have the volumes of before",
        };
        tracing::warn!(
            %space,
            code = %why.code,
            "the units of {still}; it is tried again: {}",
            why.message
        );
        let mut detail = self.replaced_detail(owner).await;
        detail["message"] = serde_json::json!(why.message);
        self.event(
            "space.units_not_replaced",
            space,
            None,
            Some(why.code),
            detail,
        );
    }

    /// An owner as an event names it, by id alone when the name cannot be
    /// read.
    async fn said_owner(&self, owner: &Owner) -> serde_json::Value {
        let name = match owner {
            Owner::Galaxy(id) => self.inner.store.galaxy_name(*id).await.ok().flatten(),
            _ => None,
        };
        owner_json(owner, name.as_deref())
    }

    /// Whether the space is there and this release leaves it to a newer
    /// one: the housekeeping and the senders pass over it.
    pub(crate) async fn left_to_newer(&self, id: SpaceId) -> Result<bool> {
        Ok(self.stored_left_to_newer(id).await?)
    }

    /// [`Deployer::left_to_newer`] with the store's own error, which says
    /// whether asking again can help.
    pub(crate) async fn stored_left_to_newer(
        &self,
        id: SpaceId,
    ) -> openseat_store::repo::StoreResult<bool> {
        Ok(self
            .inner
            .store
            .space(id)
            .await?
            .is_some_and(|space| self.runs_here(&space).is_err()))
    }

    /// [`Deployer::left_to_newer`] for a pass over many spaces: one that
    /// cannot be read is passed over too, until the next pass, and does
    /// not end this one.
    pub(crate) async fn passes_over(&self, id: SpaceId) -> bool {
        self.left_to_newer(id).await.unwrap_or_else(|e| {
            tracing::warn!(space = %id, "the space cannot be read and is left for a later pass: {}", e.message);
            true
        })
    }

    /// The space's secrets, opened.
    pub(crate) async fn open_secrets(&self, space: SpaceId) -> Result<BTreeMap<String, String>> {
        let mut opened = BTreeMap::new();
        for secret in self.inner.store.list_secrets(space).await? {
            let value = self.open_secret(&secret)?;
            opened.insert(secret.name, String::from_utf8_lossy(&value).into_owned());
        }
        Ok(opened)
    }

    /// One secret, opened. The value is wiped when it is dropped.
    pub(crate) fn open_secret(
        &self,
        secret: &openseat_store::model::Secret,
    ) -> Result<impl std::ops::Deref<Target = Vec<u8>> + use<S>> {
        let binding = secret_binding(&secret.space_id.to_string(), &secret.name);
        self.inner
            .sealer
            .open(&secret.key_id, &secret.ciphertext, &binding)
            .map_err(|e| {
                // The stored value cannot be used; only the operator
                // can bring the key back.
                Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    format!(
                        "the secret `{}` cannot be opened ({e}). Restore the key file with \
                         id `{}` in the keys directory, or set the secret again",
                        secret.name, secret.key_id
                    ),
                )
            })
    }

    /// The space's primary address, as stored: the one its instances are
    /// told in `OPENSEAT_URL`.
    pub(crate) async fn primary_address(&self, space: &Space) -> Result<PrimaryAddress> {
        let addresses = self.inner.store.addresses_of_space(space.id).await?;
        Ok(addresses.into_iter().find(|a| a.is_primary).map_or_else(
            || PrimaryAddress::generated(space.name.as_str()),
            |a| PrimaryAddress {
                value: a.value.clone(),
                kind: a.kind,
            },
        ))
    }

    /// The URL of the space's primary address, ending with `/`.
    pub async fn primary_url(&self, space: &Space) -> Result<String> {
        let address = self.primary_address(space).await?;
        Ok(self.inner.config.space_address(&address).url)
    }

    /// What the space should run for `version` with the given settings
    /// and secrets, at its stored primary address.
    pub(crate) async fn spec_for(
        &self,
        space: &Space,
        version: &Version,
        settings: &SpaceSettings,
        secrets: BTreeMap<String, String>,
        secrets_revision: i64,
    ) -> Result<WantedSpec> {
        let address = self.primary_address(space).await?;
        self.spec_at(space, version, settings, secrets, secrets_revision, address)
            .await
    }

    /// As [`Deployer::spec_for`], with the space's `wanted` number read by
    /// the caller before it read the settings (C126(1), C144(2)).
    async fn spec_for_numbered(
        &self,
        space: &Space,
        version: &Version,
        settings: &SpaceSettings,
        secrets: BTreeMap<String, String>,
        secrets_revision: i64,
        wanted: Number,
    ) -> Result<WantedSpec> {
        let address = self.primary_address(space).await?;
        self.spec_with(
            space,
            version,
            settings,
            Some(secrets),
            secrets_revision,
            address,
            true,
            wanted,
        )
        .await
    }

    /// As [`Deployer::spec_for`], naming the environment's current tree
    /// and not the proved one: for the deployment that builds it (C149(2)).
    pub(crate) async fn spec_for_current(
        &self,
        space: &Space,
        version: &Version,
        settings: &SpaceSettings,
        secrets: BTreeMap<String, String>,
        secrets_revision: i64,
    ) -> Result<WantedSpec> {
        let address = self.primary_address(space).await?;
        self.spec_with(
            space,
            version,
            settings,
            Some(secrets),
            secrets_revision,
            address,
            false,
            Number::Ask,
        )
        .await
    }

    /// As [`Deployer::spec_for`], at a primary address that may not be
    /// stored yet.
    pub(crate) async fn spec_at(
        &self,
        space: &Space,
        version: &Version,
        settings: &SpaceSettings,
        secrets: BTreeMap<String, String>,
        secrets_revision: i64,
        address: PrimaryAddress,
    ) -> Result<WantedSpec> {
        self.spec_with(
            space,
            version,
            settings,
            Some(secrets),
            secrets_revision,
            address,
            true,
            Number::Ask,
        )
        .await
    }

    /// The spec the space would have with these settings, to compare its
    /// hash with that of another one of this method. The secrets are the
    /// same on both sides, and none is opened.
    pub(crate) async fn spec_to_compare(
        &self,
        space: &Space,
        version: &Version,
        settings: &SpaceSettings,
    ) -> Result<WantedSpec> {
        let address = self.primary_address(space).await?;
        self.spec_with(
            space,
            version,
            settings,
            None,
            0,
            address,
            true,
            Number::Ask,
        )
        .await
    }

    /// `served`: the tree is the one the environment serves, the proved
    /// one; else the current one. `number`: the space's number as the
    /// caller read it, before it read the settings, or read here, or not
    /// at all ([`Number`]). `secrets` is `None` for a spec whose hash alone
    /// is wanted: it has no secret and no value the Hub made.
    #[allow(clippy::too_many_arguments)]
    async fn spec_with(
        &self,
        space: &Space,
        version: &Version,
        settings: &SpaceSettings,
        secrets: Option<BTreeMap<String, String>>,
        secrets_revision: i64,
        address: PrimaryAddress,
        served: bool,
        number: Number,
    ) -> Result<WantedSpec> {
        let inner = &self.inner;
        self.runs_here(space)?;
        let gone = || {
            Error::new(
                ErrorCode::SettingsNewSpecNotReady,
                format!(
                    "version {} has no environment any more; deploy the bundle again",
                    version.number
                ),
            )
        };
        let Some(plan) = version.plan.service().cloned() else {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "space `{}` is a script or a document; it has no instances",
                    space.name
                ),
            ));
        };
        let environment_id = version.environment_id.ok_or_else(gone)?;
        let environment = inner
            .store
            .environment(environment_id)
            .await?
            .ok_or_else(gone)?;
        if !environment.kind.is_known() {
            return Err(backends::environment_not_understood(&environment.key));
        }
        uploaded::may_start(&version.plan, Some(environment.kind))?;
        // The minimum is read before the tree: a proof between the two
        // reads then leaves a spec that has the old minimum and the new
        // tree, which the next poll finds stale and gives again. The other
        // order leaves an old tree with the new minimum, which no poll
        // moves (C150(2)).
        let wanted = match number {
            Number::Given(number) => Some(number),
            Number::Ask if inner.numbering.load(std::sync::atomic::Ordering::SeqCst) => {
                Some(self.wanted_number(space.id).await?)
            }
            // Places are not numbered: the spec has no number.
            Number::Ask => None,
        };
        let tree = if served {
            self.served_tree_of(&environment).await?
        } else {
            self.tree_of(&environment).await?
        };
        let generated = match &secrets {
            Some(secrets) => {
                let given = [
                    secrets,
                    &settings.launch.env,
                    &plan.defaults.launch.env,
                    &plan.launch.env,
                ];
                self.generated_env(space, &plan.environment, &given).await?
            }
            None => BTreeMap::new(),
        };
        let inputs = spec_builder::SpecInputs {
            space_id: space.id,
            space_name: space.name.to_string(),
            galaxy: self.galaxy_of(space).await?,
            address,
            content_type: space.content_type.clone(),
            settings: settings.clone(),
            version_id: version.id,
            version_number: u32::try_from(version.number).unwrap_or(u32::MAX),
            // Recorded on none, it starts nowhere: nothing falls to the
            // default backend.
            backend: version.backend.clone().ok_or_else(|| {
                Error::from(openseat_exec::error::Error::Unassigned(format!(
                    "the version `{}`",
                    version.id
                )))
            })?,
            plan,
            bundle_path: inner.layout.bundle(space.id, version.bundle_id),
            env_path: inner.layout.environment(&tree),
            environment_key: tree,
            interpreter_path: version.interpreter_path.clone().unwrap_or_default().into(),
            space_data_path: inner.layout.space_data(space.id),
            secrets: secrets.unwrap_or_default(),
            secrets_revision: u64::try_from(secrets_revision).unwrap_or(0),
            generated,
            image: version.image_id.clone(),
            volumes: self.mounts_of(space.id).await?,
        };
        let mut spec = spec_builder::build(inputs, &inner.config, &inner.layout)?;
        if let Some(wanted) = wanted {
            spec.wanted = wanted;
        }
        Ok(spec)
    }

    /// The space's `wanted` number. Its row is made with a minimum of 0
    /// when it has none, and one that is there is left as it is, whatever
    /// its minimum: nothing here writes the minimum of a row another node
    /// may have made in the meantime (C126(1), C139(1), C143(3)). The
    /// writes that change a spec write the minimum, from piece 5.2c2 on.
    pub(crate) async fn wanted_number(&self, space: SpaceId) -> Result<i64> {
        Ok(self.inner.store.make_place(space).await?)
    }

    /// What the database says the space should run: its active version
    /// with its stored settings and secrets. `None` for a space that was
    /// never deployed, and for one this release does not run
    /// ([`Deployer::runs_here`]).
    pub async fn wanted_spec(&self, space: SpaceId) -> Result<Option<WantedSpec>> {
        // The number is read before the settings (C126(1), C144(2)): a
        // write of another node between the two reads then leaves new
        // settings with the old number, which the next poll finds stale,
        // and never old settings with the new number, which nothing
        // would move.
        //
        // So the number of a space this release does not run is read too,
        // and its placement row made with a minimum of 0 if it has none:
        // the owner is looked at in the one read of the space below. A
        // read of the space before the number would have to be made again
        // after it.
        let wanted = if self
            .inner
            .numbering
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            Number::Given(self.wanted_number(space).await?)
        } else {
            Number::Ask
        };
        let space = self.space(space).await?;
        if self.runs_here(&space).is_err() {
            return Ok(None);
        }
        let Some(version_id) = space.active_version_id else {
            return Ok(None);
        };
        let Some(version) = self.inner.store.version(version_id).await? else {
            return Ok(None);
        };
        // A version this release cannot read is never run (C13, §7).
        if version.not_understood.is_some() {
            return Ok(None);
        }
        // A job has no instances: nothing for the dispatcher to want.
        if version.plan.is_job() {
            return Ok(None);
        }
        let secrets = self.open_secrets(space.id).await?;
        self.spec_for_numbered(
            &space,
            &version,
            &space.settings,
            secrets,
            space.secrets_revision,
            wanted,
        )
        .await
        .map(Some)
    }

    /// Gives the dispatcher the spec the database says the space should
    /// run, built again: the number a place was claimed with moved on, the
    /// node has no spec of the space (stage 5, C126(6), C131), or the
    /// space's number moved and this node has instances of it (piece
    /// 5.2c2). A spec of the hash the space already has only replaces its
    /// settings, and the node's place is moved to the new number.
    ///
    /// A node that lacks what the space's active version needs keeps the
    /// instances it runs (§6): it records the event
    /// `node.version_unavailable` and publishes the version among those
    /// it cannot start, until it finds that it can.
    ///
    /// Nothing is done for a space that has no spec, or when the database
    /// does not answer; the next poll asks again. Nothing is given while
    /// the space has a deployment or a change under way, or a giving in
    /// flight (C149(4)).
    pub async fn converge(&self, space: SpaceId) {
        let space_row = match self.space(space).await {
            Ok(row) => row,
            Err(e) => {
                // A space that is gone has no version this node cannot
                // start (C144 L3); another error says nothing.
                if e.code == ErrorCode::RequestNotFound {
                    locked(&self.inner.unavailable).retain(|_, of| *of != space);
                }
                return;
            }
        };
        // A space this release does not run: what this node still has of
        // it is stopped, and its version is not one the node lacks
        // something for.
        if self.runs_here(&space_row).is_err() {
            locked(&self.inner.unavailable).retain(|_, of| *of != space);
            self.let_go_of(space).await;
            return;
        }
        let Some(version_id) = space_row.active_version_id else {
            locked(&self.inner.unavailable).retain(|_, of| *of != space);
            return;
        };
        let version = match self.inner.store.version(version_id).await {
            Ok(Some(version)) => version,
            _ => return,
        };
        // A version the next release wrote, with a plan, settings or
        // parameters this release cannot read: it is not run, and the node
        // says so once (§7).
        if let Some(column) = version.not_understood {
            locked(&self.inner.unavailable)
                .retain(|other, of| *of != space || *other == version.id);
            let first = locked(&self.inner.unavailable)
                .insert(version.id, space)
                .is_none();
            if first {
                self.event(
                    "node.version_unavailable",
                    space,
                    None,
                    None,
                    serde_json::json!({
                        "version_id": version.id,
                        "version": version.number,
                        "lacks": "understanding",
                        "not_understood": column,
                    }),
                );
            }
            return;
        }
        // A job has no instances: nothing for the dispatcher to want.
        if version.plan.is_job() {
            return;
        }
        // A version that is not the active one any more is not published
        // as one this node cannot start (Low 3 of the review of 5.2c2).
        locked(&self.inner.unavailable).retain(|other, of| *of != space || *other == version.id);
        match self.lacks(&version).await {
            Ok(None) => {
                locked(&self.inner.unavailable).remove(&version.id);
                // Through the same giving as the clean-up's: nothing is
                // given to a space this node is busy with (C149(4)), and
                // the minimum is read before the tree (C150(2)).
                let _ = self.give_spec(space).await;
            }
            Ok(Some(lacks)) => {
                // Once for each version the node finds it cannot start.
                let first = locked(&self.inner.unavailable)
                    .insert(version.id, space)
                    .is_none();
                if first {
                    self.event(
                        "node.version_unavailable",
                        space,
                        None,
                        None,
                        serde_json::json!({
                            "version_id": version.id,
                            "version": version.number,
                            "lacks": lacks,
                        }),
                    );
                }
            }
            Err(e) => {
                tracing::debug!(%space, "what the space's version needs cannot be read now: {e}");
            }
        }
    }

    /// The spaces whose environment is not on disk, by name: one read of the
    /// database and one look for each environment. The first look that
    /// fails ends it, so that a directory that does not answer is waited for
    /// once.
    pub async fn spaces_without_environment(&self) -> Result<Vec<openseat_types::id::SpaceName>> {
        let inner = &self.inner;
        let mut looked = HashMap::new();
        let mut without = Vec::new();
        for served in inner.store.list_served_trees().await? {
            // A backend that is not configured serves nothing: said elsewhere.
            let Some(backend) = served
                .backend
                .filter(|name| inner.backends.get(name).is_some())
            else {
                continue;
            };
            let missing = match looked.get(&(backend.clone(), served.tree.clone())) {
                Some(missing) => *missing,
                None => {
                    let path = inner.layout.environment(&served.tree);
                    let missing = inner.backends.environment_missing(&backend, &path).await?;
                    looked.insert((backend, served.tree), missing);
                    missing
                }
            };
            if missing {
                without.push(served.space);
            }
        }
        Ok(without)
    }

    /// What this node lacks of what `version` needs to start here, as
    /// the event `node.version_unavailable` says it; `None` when the
    /// node can start it (§6: "A node that lacks what a version needs
    /// reports `node.version_unavailable` for it").
    async fn lacks(&self, version: &Version) -> Result<Option<&'static str>> {
        let inner = &self.inner;
        let Some(backend) = version.backend.as_deref() else {
            return Ok(Some("backend"));
        };
        if inner.backends.get(backend).is_none() {
            return Ok(Some("backend"));
        }
        if let Some(image) = version.image_id.as_deref()
            && inner
                .backends
                .images_absent(backend)
                .iter()
                .any(|id| id == image)
        {
            return Ok(Some("image"));
        }
        let Some(environment_id) = version.environment_id else {
            return Ok(Some("environment"));
        };
        let Some(environment) = inner.store.environment(environment_id).await? else {
            return Ok(Some("environment"));
        };
        // A kind a newer release wrote cannot be started here, nor can an
        // uploaded program that no Hub checked.
        if !environment.kind.is_known()
            || uploaded::may_start(&version.plan, Some(environment.kind)).is_err()
        {
            return Ok(Some("environment_kind"));
        }
        // What is read of the shared data directory is read through the
        // guarded calls, awaited, so that no thread of the runtime waits
        // on a directory that does not answer (C74, C103, C144(5)). A
        // directory that does not answer is an error, not "lacks": the
        // next poll asks again.
        let look = |what: &str, e: std::io::Error| crate::util::io_error(what, &e);
        // The tree a start would run from: the one the environment serves,
        // named by its claim (C97, C149), not the bare key.
        let tree = self.served_tree_of(&environment).await?;
        if inner.backends.platform_changed(&tree).await? == Some(true)
            || !openseat_types::shared::files::is_dir(&inner.layout.environment(&tree))
                .await
                .map_err(|e| look("cannot look at the environment", e))?
        {
            return Ok(Some("environment"));
        }
        if let Some(path) = version
            .interpreter_path
            .as_deref()
            .filter(|path| !path.is_empty())
        {
            match openseat_types::shared::files::metadata(std::path::Path::new(path)).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Some("interpreter"));
                }
                Err(e) => return Err(look("cannot look at the interpreter", e)),
            }
        }
        Ok(None)
    }

    /// The versions this node cannot start: what it publishes with each
    /// heartbeat (stage 5, piece 5.2c2).
    pub fn unavailable_versions(&self) -> Vec<VersionId> {
        locked(&self.inner.unavailable).keys().copied().collect()
    }

    /// One look at the `wanted` numbers of the spaces this node has
    /// instances of (stage 5, piece 5.2c2): they are read in one
    /// statement, and each space whose number is not the one of this
    /// node's spec is converged. Nothing is asked where places are not
    /// asked for.
    pub async fn converge_once(&self) {
        if !self
            .inner
            .numbering
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let spaces = self.inner.dispatcher.numbered_spaces();
        if spaces.is_empty() {
            return;
        }
        let ids: Vec<SpaceId> = spaces.iter().map(|(space, _)| *space).collect();
        let rows = match self.inner.store.wanted_of(&ids).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::debug!("the wanted numbers cannot be read now: {e}");
                return;
            }
        };
        for (space, wanted) in &spaces {
            let stored = rows
                .iter()
                .find(|(id, _)| id == space)
                .map_or(*wanted, |(_, number)| *number);
            if stored != *wanted {
                self.converge(*space).await;
            }
        }
    }

    /// Starts the task that reads the `wanted` numbers of the spaces
    /// this node has instances of every `every` (stage 5, piece 5.2c2).
    /// It ends with the dispatcher.
    pub fn start_converging(&self, every: std::time::Duration) {
        let deployer = self.clone();
        tokio::spawn(async move {
            loop {
                deployer.inner.clock.sleep(every).await;
                if deployer.inner.dispatcher.is_shut_down() {
                    return;
                }
                deployer.converge_once().await;
            }
        });
    }

    /// Gives the dispatcher the spec the database says the space should
    /// run, built anew, without the check of what this node lacks
    /// ([`Deployer::converge`] makes it). Nothing is done for a space that
    /// has no spec, or when it cannot be read; the next poll asks again.
    ///
    /// Nothing is given while the space has a deployment or a change under
    /// way, or a giving in flight (C149(4)): the next poll asks again.
    pub async fn respec(&self, space: SpaceId) {
        let _ = self.give_spec(space).await;
    }

    /// Stops what this node has of a space it does not run, when it has
    /// anything of it.
    pub(crate) async fn let_go_of(&self, space: SpaceId) {
        if self.inner.dispatcher.status(space).is_some() {
            self.inner.dispatcher.remove_space(space).await;
        }
    }

    /// Makes the dispatcher want what the database says, after something
    /// went wrong half-way. An instance that was started for the
    /// abandoned change is stopped.
    pub(crate) async fn resync(&self, space: SpaceId) {
        match self.wanted_spec(space).await {
            Ok(Some(spec)) => {
                let _ = self
                    .inner
                    .dispatcher
                    .set_spec(space, spec, openseat_dispatch::Gate::ReadyFirst)
                    .wait()
                    .await;
            }
            Ok(None) => self.inner.dispatcher.remove_space(space).await,
            // The space keeps running what it runs.
            Err(_) => {}
        }
    }
}
