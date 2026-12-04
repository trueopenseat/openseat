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
//!
//! At start the Hub calls [`Deployer::recover`], then
//! [`Deployer::wanted_specs`] and hands the result to the dispatcher's
//! `adopt`.

pub mod approval;
pub mod bundle;
pub mod change;
pub mod config;
pub mod deploy_log;
pub mod deployment;
pub mod follower;
pub mod foreign;
pub mod outbox;
pub mod output;
pub mod retention;
pub mod runner;
pub mod scheduler;
pub mod spec_builder;
mod util;
mod variants;

pub use bundle::{BundleLimits, Bundles, StoredBundle, UnpackedBundle, Upload};
pub use change::{SettingsOutcome, WithSettings};
pub use config::{
    AddressRule, DeployConfig, PrimaryAddress, RetentionPeriods, RunLimits, SpaceAddress,
    StepTimeouts,
};
pub use deploy_log::{DeployLog, DeployLogs, LogFollower, LogRecord};
pub use deployment::{RecoveryReport, StartupSpecs};
pub use follower::{FollowParts, FollowReport, HEAD_DEADLINE, MAX_FETCHES, MAX_TRIES};
pub use outbox::{Compose, ComposeFollow, FOLLOW_FAILURES_PER_HOUR, MailParts, OutboxReport};
pub use output::OutputIndex;
pub use retention::RetentionReport;
pub use runner::{JobStatus, ResumeReport, RunRequest, SweepReport, Values};
pub use scheduler::TickReport;
pub use variants::variant_values_hold;

use openseat_content::Registry;
use openseat_dispatch::{Clock, Dispatcher, WantedSpec};
use openseat_exec::env::EnvBuilder;
use openseat_exec::env::{ResolveRequest, Resolved};
use openseat_exec::process::ProcessBackend;
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::{BoxFuture, DynBackend, EnvironmentSpec, LogSink};
use openseat_secrets::{Sealer, secret_binding};
use openseat_store::model::{Millis, Space, Version};
use openseat_store::repo::Store;
use openseat_telemetry::Metrics;
use openseat_types::api::ErrorBody;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{BuildId, ChangeId, DeploymentId, SpaceId, UserId};
use openseat_types::paths::Layout;
use openseat_types::plan::EnvironmentPlan;
use openseat_types::settings::SpaceSettings;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;

/// Planning and removing environments. `DynBackend::prepare` builds one;
/// what comes before a build and after an environment's last use is not
/// part of that interface, so the Hub passes it in beside the backend.
/// Implemented for the environment builder and for the backends that own
/// one.
pub trait Environments: Send + Sync + 'static {
    /// Reads the lockfile a plan names, chooses the interpreter and
    /// computes the environment's key. Nothing is built.
    fn plan(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec>;

    /// As `plan`, for a plan with extra build steps: the environment is
    /// then private to the space and to the bundle `bundle`, and its key
    /// covers the steps. Without steps it is `plan`.
    fn plan_with_steps(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        let spec = self.plan(plan, bundle_dir, space)?;
        Ok(openseat_exec::env::with_steps(
            spec, steps, bundle_dir, bundle,
        ))
    }

    /// Whether the finished environment was built for another platform
    /// than this host's. `None` when there is no finished environment.
    fn platform_changed(&self, key: &str) -> Option<bool>;

    /// Removes an environment's files. Succeeds when there are none.
    fn remove(&self, key: &str) -> Result<()>;

    /// Chooses package versions for a Python package file in the sandbox
    /// of a build (stage 3b): the resolution of a converted bundle that
    /// came without a lockfile. Without an implementation it is refused.
    fn resolve(&self, request: ResolveRequest, log: LogSink) -> BoxFuture<'_, Result<Resolved>> {
        let _ = (request, log);
        Box::pin(async {
            Err(Error::new(
                ErrorCode::ConnectResolveFailed,
                "this server cannot choose package versions",
            ))
        })
    }

    /// Removes what a resolution of this id left when the Hub stopped
    /// during it. Succeeds when there is nothing.
    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
        let _ = id;
        Box::pin(async { Ok(()) })
    }
}

impl Environments for EnvBuilder {
    /// The `process` backend's way: a child process of the Hub. Tests
    /// that give the deployer a bare builder get this.
    fn resolve(&self, request: ResolveRequest, log: LogSink) -> BoxFuture<'_, Result<Resolved>> {
        Box::pin(async move {
            EnvBuilder::resolve(self, &request, log, &openseat_exec::env::LocalRunner).await
        })
    }

    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { EnvBuilder::discard_resolution(self, id) })
    }

    fn plan(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        EnvBuilder::plan(self, plan, bundle_dir, space)
    }

    fn platform_changed(&self, key: &str) -> Option<bool> {
        EnvBuilder::platform_changed(self, key)
    }

    fn remove(&self, key: &str) -> Result<()> {
        EnvBuilder::remove(self, key)
    }
}

macro_rules! environments_of_backend {
    ($backend:ty) => {
        impl Environments for $backend {
            fn plan(
                &self,
                plan: &EnvironmentPlan,
                bundle_dir: &Path,
                space: SpaceId,
            ) -> Result<EnvironmentSpec> {
                self.env_builder().plan(plan, bundle_dir, space)
            }

            fn platform_changed(&self, key: &str) -> Option<bool> {
                self.env_builder().platform_changed(key)
            }

            fn remove(&self, key: &str) -> Result<()> {
                self.env_builder().remove(key)
            }

            fn resolve(
                &self,
                request: ResolveRequest,
                log: LogSink,
            ) -> BoxFuture<'_, Result<Resolved>> {
                Box::pin(async move { <$backend>::resolve(self, &request, log).await })
            }

            fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
                Box::pin(async move { <$backend>::discard_resolution(self, id).await })
            }
        }
    };
}

environments_of_backend!(ProcessBackend);
environments_of_backend!(SystemdBackend);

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
    pub backend: Arc<dyn DynBackend>,
    pub environments: Arc<dyn Environments>,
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
}

/// A change this process knows: whether it has ended, and its error.
pub(crate) struct KnownChange {
    pub done: watch::Receiver<bool>,
    pub error: Option<ErrorBody>,
}

pub(crate) struct Inner<S> {
    pub store: Arc<S>,
    pub backend: Arc<dyn DynBackend>,
    pub environments: Arc<dyn Environments>,
    pub dispatcher: Dispatcher,
    pub registry: Arc<Registry>,
    pub sealer: Sealer,
    pub events: Arc<dyn EventSink>,
    pub clock: Arc<dyn Clock>,
    pub metrics: Option<Metrics>,
    pub layout: Layout,
    pub config: DeployConfig,
    pub bundles: Bundles<S>,
    pub logs: DeployLogs,
    pub counters: Counters,
    /// One per space: held by whatever is changing what the space runs.
    gates: Mutex<HashMap<SpaceId, Arc<tokio::sync::Mutex<()>>>>,
    pub running: Mutex<HashMap<DeploymentId, Running>>,
    pub changes: Mutex<BTreeMap<ChangeId, KnownChange>>,
    pub(crate) jobs: runner::Jobs,
    /// Set once the task that looks at schedules was started.
    pub(crate) scheduler_started: std::sync::atomic::AtomicBool,
    /// Set when mail is on.
    pub(crate) mail: std::sync::OnceLock<Arc<outbox::MailParts>>,
    /// Set once the task that sends mail was started.
    pub(crate) outbox_started: std::sync::atomic::AtomicBool,
    /// Set when following is on.
    pub(crate) follow: std::sync::OnceLock<Arc<follower::FollowParts>>,
    /// Set once the task that polls followed sources was started.
    pub(crate) follow_started: std::sync::atomic::AtomicBool,
    pub(crate) follow_state: Mutex<follower::FollowState>,
    /// Held by one look at the followed sources at a time.
    pub(crate) follow_look: tokio::sync::Mutex<()>,
    /// How many fetches of followed commits are under way.
    pub(crate) follow_working: watch::Sender<usize>,
    /// The converters of foreign bundles, one per format (stage 3b).
    pub(crate) converters: Mutex<Vec<Arc<dyn openseat_types::foreign::ForeignConverter>>>,
    /// Held while held archives are stored, claimed, expired, dropped or
    /// swept, while a deployment takes its space's lock, and while the
    /// clean-up deletes a space without a type (stage 3b). Never taken
    /// before a space's gate.
    pub(crate) holding: tokio::sync::Mutex<()>,
    /// The held archives that deployments waiting for their space's lock
    /// name, with how many wait for each (stage 3b).
    pub(crate) claimed: foreign::Counts<openseat_types::id::ForeignBundleId>,
    /// The uploads of foreign bundles in progress, per space (stage 3b).
    pub(crate) held_uploads: foreign::Counts<SpaceId>,
}

/// Deployments, changes and retention for one Hub. Cheap to clone.
pub struct Deployer<S> {
    pub(crate) inner: Arc<Inner<S>>,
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

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl<S: Store + 'static> Deployer<S> {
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
                backend: parts.backend,
                environments: parts.environments,
                dispatcher: parts.dispatcher,
                registry: parts.registry,
                sealer: parts.sealer,
                events: parts.events,
                clock: parts.clock,
                metrics: parts.metrics,
                layout: parts.layout,
                config: parts.config,
                bundles,
                logs,
                counters: Counters::default(),
                gates: Mutex::new(HashMap::new()),
                running: Mutex::new(HashMap::new()),
                changes: Mutex::new(BTreeMap::new()),
                jobs: runner::Jobs::new(),
                scheduler_started: std::sync::atomic::AtomicBool::new(false),
                mail: std::sync::OnceLock::new(),
                outbox_started: std::sync::atomic::AtomicBool::new(false),
                follow: std::sync::OnceLock::new(),
                follow_started: std::sync::atomic::AtomicBool::new(false),
                follow_state: Mutex::new(follower::FollowState::default()),
                follow_look: tokio::sync::Mutex::new(()),
                follow_working: watch::channel(0).0,
                converters: Mutex::new(Vec::new()),
                holding: tokio::sync::Mutex::new(()),
                claimed: foreign::Counts::default(),
                held_uploads: foreign::Counts::default(),
            }),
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

    /// The space's secrets, opened.
    pub(crate) async fn open_secrets(&self, space: SpaceId) -> Result<BTreeMap<String, String>> {
        let mut opened = BTreeMap::new();
        for secret in self.inner.store.list_secrets(space).await? {
            let binding = secret_binding(&space.to_string(), &secret.name);
            let value = self
                .inner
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
                })?;
            opened.insert(secret.name, String::from_utf8_lossy(&value).into_owned());
        }
        Ok(opened)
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
        let inner = &self.inner;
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
        let inputs = spec_builder::SpecInputs {
            space_id: space.id,
            space_name: space.name.to_string(),
            address,
            content_type: space.content_type.clone(),
            settings: settings.clone(),
            version_id: version.id,
            version_number: u32::try_from(version.number).unwrap_or(u32::MAX),
            plan,
            bundle_path: inner.layout.bundle(space.id, version.bundle_id),
            env_path: inner.layout.environment(&environment.key),
            environment_key: environment.key,
            interpreter_path: version.interpreter_path.clone().unwrap_or_default().into(),
            space_data_path: inner.layout.space_data(space.id),
            secrets,
            secrets_revision: u64::try_from(secrets_revision).unwrap_or(0),
        };
        spec_builder::build(inputs, &inner.config, &inner.layout)
    }

    /// What the database says the space should run: its active version
    /// with its stored settings and secrets. `None` for a space that was
    /// never deployed.
    pub async fn wanted_spec(&self, space: SpaceId) -> Result<Option<WantedSpec>> {
        let space = self.space(space).await?;
        let Some(version_id) = space.active_version_id else {
            return Ok(None);
        };
        let Some(version) = self.inner.store.version(version_id).await? else {
            return Ok(None);
        };
        // A job has no instances: nothing for the dispatcher to want.
        if version.plan.is_job() {
            return Ok(None);
        }
        let secrets = self.open_secrets(space.id).await?;
        self.spec_for(
            &space,
            &version,
            &space.settings,
            secrets,
            space.secrets_revision,
        )
        .await
        .map(Some)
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
