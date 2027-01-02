//! Deployments: `queued → planning → restoring → starting → activating →
//! succeeded | failed | cancelled`, one task per deployment.
//!
//! Every transition is a compare-and-set on the stored state, written to
//! the event log and to the deployment's own log. The previous version
//! stays active, and its instances keep serving, until `activating` has
//! switched the space's active version.

use crate::bundle::{TEMP_PREFIX, UnpackedBundle};
use crate::deploy_log::{DeployLog, LogEnd};
use crate::spec_builder::{effective_settings, install_runtime_scripts};
use crate::util::{internal, remove_tree, tree_size};
use crate::{Asked, Counters, Deployer, Running, locked, uploaded};
use openseat_content::SpaceInfo;
use openseat_dispatch::{Gate, WantedSpec};
use openseat_exec::{EnvKind, EnvironmentSpec, LogSink, ReplaceCheck};
use openseat_store::model::{
    self, ChangeState, ClaimEnd, Deployment, DeploymentState, Environment, EnvironmentClaimed,
    EnvironmentKind, EnvironmentState, NodeId, Owner, Space, SpaceKind, Version,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::deployments::{
    DeploymentState as ApiState, DeploymentTrigger, PhaseStatus, ResultEvent,
};
use openseat_types::api::runs::RunTrigger;
use openseat_types::api::{ErrorBody, LogStream, Phase};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::id::OutputId;
use openseat_types::id::{
    BundleId, DeploymentId, EnvironmentId, ForeignBundleId, GalaxyId, SpaceId, SpaceName, UserId,
    VersionId,
};
use openseat_types::params::ParamDecls;
use openseat_types::plan::{ELIXIR_SOCKET_LINES, EnvironmentPlan, PLAN_VERSION, VersionPlan};
use openseat_types::project::{self, ProjectFile, Visibility};
use openseat_types::settings::{
    EffectiveSettings, Identity, SettingsFor, SpaceSettings, VariantsAllowed, check_schedule,
    check_variants, with_typed_variants,
};
use openseat_types::shared::files as shared_files;
use serde_json::json;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::watch;

/// How often a compare-and-set that lost to another writer is tried again.
const CAS_ATTEMPTS: usize = 8;

/// How often a deployment that waits for another member's build reads
/// the environment's row (C97).
const CLAIM_POLL: Duration = Duration::from_millis(200);

/// What a restore found: a tree that the row records and that is usable,
/// or a build it holds the claim for.
enum Claimed {
    Reuse(String),
    Build {
        number: i64,
        /// The tree the new one replaces.
        replaced: Option<String>,
        /// The row was `ready` when the claim was made.
        was_ready: bool,
    },
}

/// A claim on an environment's build that is let go when the future that
/// holds it is dropped, as a cancelled deployment's is: the member lives
/// and nothing else would let it go, so every other deployment of the
/// environment would wait for it (C97). The build's own guard removes
/// its note and its tree.
struct ClaimHeld<S: Store + 'static> {
    deployer: Deployer<S>,
    environment: EnvironmentId,
    number: i64,
    member: NodeId,
    /// The state the row gets: `ready` again where it had a tree.
    state: EnvironmentState,
    armed: std::sync::atomic::AtomicBool,
}

impl<S: Store + 'static> ClaimHeld<S> {
    /// The claim is ended by the caller, one way or the other.
    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

impl<S: Store + 'static> Drop for ClaimHeld<S> {
    fn drop(&mut self) {
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (deployer, environment, number) =
            (self.deployer.clone(), self.environment, self.number);
        let (member, state) = (self.member.clone(), self.state);
        runtime.spawn(async move {
            let now = deployer.now();
            let _ = deployer
                .inner
                .store
                .release_environment_claim(environment, number, &member, &member, state, now)
                .await;
        });
    }
}

/// What a deployment deploys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeployFrom {
    /// An uploaded bundle.
    Bundle(BundleId),
    /// A held foreign bundle, converted in the `convert` phase (stage 3b).
    Foreign(ForeignBundleId),
}

/// The error of a deployment that a stop or a failure of the Hub cut.
fn interrupted() -> Error {
    Error::new(
        ErrorCode::DeployInterrupted,
        "the Hub stopped or failed while the deployment ran. Nothing was activated; deploy \
         again",
    )
}

/// What [`Deployer::recover`] found and put right.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Deployments marked `failed` with `deploy.interrupted`.
    pub deployments: Vec<DeploymentId>,
    /// Deployments that were ended already, whose log had no result:
    /// the rest of their end was written (stage 5, C121(1)).
    pub ends: Vec<DeploymentId>,
    /// Changes marked `failed` with `deploy.interrupted`.
    pub changes: usize,
    /// Environments whose build was interrupted.
    pub environments: usize,
    /// Temporary directories removed.
    pub temp_dirs: usize,
    /// Held archives that no row named, left by a crash (stage 3b).
    pub held_files: u64,
}

/// What every deployed space should run, for the dispatcher's `adopt`.
#[derive(Debug, Default)]
pub struct StartupSpecs {
    pub wanted: Vec<(SpaceId, WantedSpec)>,
    /// Spaces whose environment was built for another platform than this
    /// host's. They are not in `wanted`: nothing of theirs is run until
    /// they are deployed again, and their state is `platform_changed`.
    pub platform_changed: Vec<SpaceId>,
    /// Spaces whose spec could not be made, each with the reason.
    pub failed: Vec<(SpaceId, Error)>,
    /// Spaces on a stopped backend (C59). They are not in `wanted`:
    /// nothing of theirs runs until the backend is opened.
    pub stopped: Vec<SpaceId>,
    /// Spaces a move held when the Hub stopped (C57). They are not in
    /// `wanted`: [`Deployer::resume_rebuild`] finishes or undoes the move,
    /// and starts them where they are then.
    pub moving: Vec<SpaceId>,
}

/// The most a project file is read as. A longer file is refused.
const PROJECT_FILE_BYTES: u64 = 1024 * 1024;

/// How often the member that drives a deployment looks whether another
/// member cancelled it.
const LOOKS_FOR_A_CANCEL: Duration = Duration::from_secs(1);

/// Who ended a deployment whose end this task could not store.
enum Ended {
    /// Another writer: the row is over, in another state or at another
    /// time than this task's own end.
    Another,
    /// This task: its own write landed and only its answer was lost, or
    /// the row is not over, or another member cancelled it and leaves the
    /// rest of the end to this task.
    Own,
    /// The row could not be read: the outcome is not known.
    Unknown,
}

fn api_state(state: DeploymentState) -> ApiState {
    match state {
        DeploymentState::Queued => ApiState::Queued,
        DeploymentState::Converting => ApiState::Converting,
        DeploymentState::Planning => ApiState::Planning,
        DeploymentState::Restoring => ApiState::Restoring,
        DeploymentState::Migrating => ApiState::Migrating,
        DeploymentState::Starting => ApiState::Starting,
        DeploymentState::Activating => ApiState::Activating,
        DeploymentState::Succeeded => ApiState::Succeeded,
        DeploymentState::Failed => ApiState::Failed,
        DeploymentState::Cancelled => ApiState::Cancelled,
    }
}

/// Says that a wait was given up when it is dropped, however that
/// happens.
struct GivenUpOnDrop(Arc<AtomicBool>);

impl Drop for GivenUpOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub(crate) fn cancelled() -> Error {
    Error::new(
        ErrorCode::DeployCancelled,
        "the deployment was cancelled; the previous version is still active",
    )
}

/// Runs one step of a deployment under its time limit, and gives it up
/// when the deployment is cancelled.
pub(crate) async fn step<T>(
    clock: &dyn openseat_dispatch::Clock,
    cancel: &watch::Receiver<bool>,
    limit: Duration,
    on_timeout: impl FnOnce() -> Error,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let mut cancel = cancel.clone();
    tokio::select! {
        biased;
        _ = cancel.wait_for(|cancelled| *cancelled) => Err(cancelled()),
        done = work => done,
        () = clock.sleep(limit) => Err(on_timeout()),
    }
}

/// What is said more to the publisher of an instance that was not ready in
/// time. The Hub cannot set where an Elixir application listens, because each
/// project names its endpoint itself (EL-12).
fn readiness_hint(environment: Option<&EnvironmentPlan>) -> String {
    match environment {
        Some(EnvironmentPlan::ElixirMix { .. }) => format!(
            " An Elixir application must listen on the socket that `OPENSEAT_SOCKET` names. \
             If the project does not have them yet, add these lines at the end of \
             `config/runtime.exs` (or of `config/releases.exs`, if it has only that), with its \
             own names; without Phoenix, give Bandit or Plug.Cowboy the same `ip` and `port`:\n\n{ELIXIR_SOCKET_LINES}"
        ),
        Some(
            EnvironmentPlan::PythonUv { .. }
            | EnvironmentPlan::RRenv { .. }
            | EnvironmentPlan::RustCargo { .. }
            | EnvironmentPlan::PrebuiltBinary { .. },
        )
        | None => String::new(),
    }
}

/// The key that limits the time of an environment's build.
fn build_time_key(environment: Option<&EnvironmentPlan>) -> &'static str {
    match environment {
        Some(EnvironmentPlan::RustCargo { .. }) => "builds.rust.timeout",
        Some(EnvironmentPlan::ElixirMix { .. }) => "builds.elixir.timeout",
        Some(
            EnvironmentPlan::PythonUv { .. }
            | EnvironmentPlan::RRenv { .. }
            | EnvironmentPlan::PrebuiltBinary { .. },
        )
        | None => "builds.timeout",
    }
}

/// What a deployment says whose restore took too long. The time begins
/// before the build has its turn, so that it can pass while other builds
/// run; an uploaded program waits for no turn.
fn restore_too_long(environment: Option<&EnvironmentPlan>, limit: Duration) -> String {
    let limit = openseat_types::units::Duration::from_millis(
        u64::try_from(limit.as_millis()).unwrap_or(u64::MAX),
    );
    let (turns, time) = (build_turns_key(environment), build_time_key(environment));
    match turns {
        Some(turns) => format!(
            "restoring the environment took longer than {limit} and was given up. The wait for \
             a build's turn counts too: when other builds were running, deploy again once they \
             have ended. The operator can raise {turns}, for more builds at once, or `{time}`"
        ),
        None => format!(
            "restoring the environment took longer than {limit} and was given up. The operator \
             can raise `{time}`"
        ),
    }
}

/// The keys that say how many builds of the plan's kind run at once. `None`
/// for what is not built.
fn build_turns_key(environment: Option<&EnvironmentPlan>) -> Option<&'static str> {
    match environment {
        Some(EnvironmentPlan::RustCargo { .. }) => {
            Some("`builds.concurrent` and `builds.rust.concurrent`")
        }
        Some(EnvironmentPlan::ElixirMix { .. }) => {
            Some("`builds.concurrent` and `builds.elixir.concurrent`")
        }
        Some(EnvironmentPlan::PythonUv { .. } | EnvironmentPlan::RRenv { .. }) => {
            Some("`builds.concurrent`")
        }
        Some(EnvironmentPlan::PrebuiltBinary { .. }) | None => None,
    }
}

/// The state of one running deployment, as its task sees it.
pub(crate) struct Run {
    pub(crate) row: Deployment,
    pub(crate) log: DeployLog,
    pub(crate) cancel: watch::Receiver<bool>,
    /// Its migration ran to its end (EL5).
    pub(crate) migrated: bool,
    /// What the message says last of an instance that was not ready in time
    /// ([`readiness_hint`]). It ends in lines to copy, so nothing follows it.
    hint: String,
    content_type: String,
    phase: Option<Phase>,
    phase_started: u64,
    /// The environment and the tree this deployment starts from; when it
    /// succeeds, the tree is proved with its end (C149(1)).
    proves: Option<(EnvironmentId, String)>,
    /// What the credential that asked for this deployment may do, and where
    /// the request came from. Held in memory only: a deployment this
    /// process did not begin is not carried on.
    asked: Asked,
}

struct Planned {
    project: ProjectFile,
    plan: VersionPlan,
    settings: EffectiveSettings,
    /// The type and kind the space has once this deployment is active:
    /// its own, or for a space without a type the bundle's (stage 3b).
    content_type: String,
    kind: SpaceKind,
    /// Whether the space keeps its settings: the deployment asked for it
    /// and the space has an active version (stage 3b). The project file's
    /// space settings are then replaced by the space's own.
    kept: bool,
    /// Whether `[compat]` comes from the project file even when the
    /// settings are kept: the deployment is of a foreign bundle, and
    /// `[compat]` describes the bundle (stage 3b).
    compat_of_bundle: bool,
    /// The parameters the new version declares (stage 3d): the project
    /// file's, or for a foreign bundle the active version's (C20).
    params: ParamDecls,
    /// The backend the deployment goes to, chosen and checked before the
    /// plan (C28, C29); recorded for the space in the restore phase,
    /// before anything is prepared there (C54).
    backend: String,
    /// The move this deployment is part of: the backend the space is on,
    /// and the target, where everything is prepared (C57).
    moving: Option<crate::moving::MoveEnds>,
    /// The image chosen on a backend whose kind has images (stage 4.3,
    /// §4): the environment is planned and built in it, and the version
    /// records its id.
    image: Option<openseat_store::model::ImageRow>,
}

impl Planned {
    /// The space as this deployment sees it: with its type, also while
    /// the space has none yet.
    fn typed(&self, mut space: Space) -> Space {
        if !space.has_type() {
            space.content_type.clone_from(&self.content_type);
            space.kind = self.kind;
        }
        space
    }
}

/// The environment of the new version, and the backend it is on. A job
/// may have no environment.
struct Restored {
    /// The space's backend, recorded before anything was prepared there.
    backend: String,
    environment_id: Option<EnvironmentId>,
    spec: Option<EnvironmentSpec>,
}

/// The version of what runs or builds the content, as a version keeps it.
fn interpreter_version(spec: &EnvironmentSpec) -> String {
    let version = &spec.interpreter.version;
    match &spec.elixir {
        Some(elixir) => model::elixir_version_text(version, &elixir.toolchain.otp),
        None => version.clone(),
    }
}

/// What an environment is made with, for the log: the interpreter or the
/// toolchain, or the uploaded program, which has neither.
fn made_with(spec: &EnvironmentSpec) -> String {
    match &spec.prebuilt {
        Some(program) => format!("the uploaded program `{}`", program.name),
        None => format!(
            "{} {}",
            spec.interpreter.path.display(),
            interpreter_version(spec)
        ),
    }
}

impl Restored {
    fn interpreter_version(&self) -> Option<String> {
        self.spec.as_ref().map(interpreter_version)
    }

    fn interpreter_path(&self) -> Option<String> {
        self.spec
            .as_ref()
            .map(|s| s.interpreter.path.to_string_lossy().into_owned())
    }
}

struct Started {
    version_id: VersionId,
    number: i64,
    /// What the run of a document's deployment published.
    output: Option<OutputId>,
    /// The settings the version and the space keep.
    settings: SpaceSettings,
}

/// Who owns a space that is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewOwner {
    /// A person: the space is personal.
    User(UserId),
    /// A galaxy. `creator` gets a bound rule that gives `collaborator`
    /// (GX-16).
    Galaxy { galaxy: GalaxyId, creator: UserId },
}

impl NewOwner {
    /// The account that makes the space.
    const fn maker(self) -> UserId {
        match self {
            NewOwner::User(user) | NewOwner::Galaxy { creator: user, .. } => user,
        }
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// The space with this name, created if the name is free. The caller
    /// becomes the owner of a space that is created. A space that exists
    /// with another content type is refused with `deploy.type_mismatch`:
    /// a name is never reused for a different type.
    ///
    /// The caller's right to create or deploy is checked by the API.
    pub async fn ensure_space(
        &self,
        name: &SpaceName,
        content_type: &str,
        title: Option<String>,
        visibility: Option<Visibility>,
        owner: UserId,
    ) -> Result<(Space, bool)> {
        let owner = NewOwner::User(owner);
        self.ensure_space_with(name, content_type, title, visibility, owner, None)
            .await
    }

    /// [`Deployer::ensure_space`] for stage 3b. An empty `content_type`
    /// makes a space without a type, which its first deployment gives
    /// one; a space without a type that exists is taken whatever type is
    /// asked for. `external` gives a new space an external name, and the
    /// store gives it an external number.
    ///
    /// A space that exists is answered whoever owns it. In a galaxy also:
    /// `request.not_found` for a galaxy or an account that is gone, and
    /// `galaxy.at_limit` when the galaxy has its `max_spaces`.
    pub async fn ensure_space_with(
        &self,
        name: &SpaceName,
        content_type: &str,
        title: Option<String>,
        visibility: Option<Visibility>,
        owner: NewOwner,
        external: Option<String>,
    ) -> Result<(Space, bool)> {
        let store = &self.inner.store;
        for _ in 0..2 {
            if let Some(space) = store.space_by_name(name.as_str()).await? {
                if space.has_type() && space.content_type != content_type {
                    return Err(type_mismatch(&space, content_type));
                }
                return Ok((space, false));
            }
            // Read once: the set of types may be replaced at any moment,
            // and the space gets the kind of the type that was found.
            let defined = self.inner.registry.get(content_type);
            if defined.is_none() && !content_type.is_empty() {
                return Err(Error::new(
                    ErrorCode::PlanUnknownType,
                    format!(
                        "this server has no content type `{}`; `openseat types` lists those \
                         it has",
                        content_type.escape_default()
                    ),
                ));
            }
            // Only a new space is refused such a name; one that has it
            // was found above and keeps it.
            if name.has_encoded_form() {
                return Err(Error::new(
                    ErrorCode::RequestInvalid,
                    format!(
                        "`{name}` cannot be the name of a new space: a name with `--` as its \
                         third and fourth characters is the form of an encoded international \
                         name. Choose another."
                    ),
                ));
            }
            let now = self.now();
            let space = Space {
                id: SpaceId::new(),
                created_at: now,
                updated_at: now,
                revision: 1,
                name: name.clone(),
                content_type: content_type.to_owned(),
                // A space without a type is stored with an empty kind.
                kind: if defined.is_some_and(|d| d.kind == "job") {
                    SpaceKind::Job
                } else {
                    SpaceKind::Service
                },
                title: title.clone(),
                external: external
                    .clone()
                    .map(|name| openseat_store::model::External {
                        name,
                        // The store gives the number.
                        id: 0,
                    }),
                owner: match owner {
                    NewOwner::User(user) => Owner::User(user),
                    NewOwner::Galaxy { galaxy, .. } => Owner::Galaxy(galaxy),
                },
                // Private unless the creator says otherwise.
                visibility: visibility.unwrap_or(Visibility::Private),
                settings: Default::default(),
                active_version_id: None,
                secrets_revision: 0,
                node_id: self.node_id(),
                backend: None,
            };
            let inserted = match owner {
                NewOwner::User(_) => store.insert_space(&space).await,
                NewOwner::Galaxy { creator, .. } => {
                    store.insert_space_in_galaxy(&space, creator).await
                }
            };
            match inserted {
                Ok(()) => {
                    let mut detail = json!({ "name": name.as_str(), "type": content_type });
                    // With it, the event is one of the galaxy's too.
                    if let NewOwner::Galaxy { galaxy, .. } = owner {
                        detail["galaxy_id"] = json!(galaxy.to_string());
                    }
                    self.event("space.created", space.id, Some(owner.maker()), None, detail);
                    // The row as stored, with the revision the store gave.
                    let stored = store.space(space.id).await?.unwrap_or(space);
                    // A job-kind space serves its output, of which it has
                    // none yet; the proxy must know it is not a service.
                    self.refresh_output(stored.id).await?;
                    return Ok((stored, true));
                }
                // Someone else took the name just now: look again.
                Err(StoreError::NameTaken) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(StoreError::NameTaken.into())
    }

    /// Starts a deployment of a bundle to its space and returns it in the
    /// state `queued`. A task carries it out; follow it with
    /// [`Deployer::wait_deployment`] or its log.
    ///
    /// Errors: `request.not_found` for a space or bundle that does not
    /// exist; `deploy.type_mismatch` when the bundle's project file names
    /// another content type than the space's; `deploy.in_progress` when
    /// the space has a deployment that is not over, unless `wait` is set,
    /// in which case the call waits for that one to end.
    pub async fn create_deployment(
        &self,
        space_id: SpaceId,
        bundle_id: BundleId,
        user: UserId,
        wait: bool,
    ) -> Result<Deployment> {
        self.create_deployment_from(space_id, bundle_id, user, wait, None, Asked::by_the_hub())
            .await
    }

    /// [`Deployer::create_deployment`] for a bundle fetched from a Git
    /// source: what was fetched is stored with the deployment's row, in
    /// the same write. `asked` says what the request's credential may do;
    /// the account is asked besides.
    pub async fn create_deployment_from(
        &self,
        space_id: SpaceId,
        bundle_id: BundleId,
        user: UserId,
        wait: bool,
        source: Option<openseat_store::model::DeploymentSource>,
        asked: Asked,
    ) -> Result<Deployment> {
        self.create_deployment_full(
            space_id,
            DeployFrom::Bundle(bundle_id),
            user,
            wait,
            source,
            Default::default(),
            false,
            asked,
        )
        .await
    }

    /// [`Deployer::create_deployment_from`] with what started it. A
    /// deployment of an upload stops the space's following
    /// (`superseded`). One that following started is created only while
    /// the source is still followed by `user` with this commit as the one
    /// tried; otherwise `source.changed`. It waits for no other. `owner` is
    /// the space's when `user` was found to be one that may deploy there.
    pub(crate) async fn create_deployment_with(
        &self,
        space_id: SpaceId,
        bundle_id: BundleId,
        user: UserId,
        source: Option<openseat_store::model::DeploymentSource>,
        trigger: DeploymentTrigger,
        owner: Owner,
    ) -> Result<Deployment> {
        self.create_deployment_full(
            space_id,
            DeployFrom::Bundle(bundle_id),
            user,
            false,
            source,
            trigger,
            false,
            Asked {
                owner: Some(owner),
                ..Asked::by_the_hub()
            },
        )
        .await
    }

    /// [`Deployer::create_deployment`] of a bundle or of a held foreign
    /// bundle, which its `convert` phase turns into a bundle, and with
    /// `keep_settings` (stage 3b). Only the person who uploaded a held
    /// archive may deploy it; to anyone else it is `foreign.not_held`.
    pub async fn create_deployment_of(
        &self,
        space_id: SpaceId,
        from: DeployFrom,
        user: UserId,
        wait: bool,
        keep_settings: bool,
        asked: Asked,
    ) -> Result<Deployment> {
        self.create_deployment_full(
            space_id,
            from,
            user,
            wait,
            None,
            DeploymentTrigger::Request,
            keep_settings,
            asked,
        )
        .await
    }

    /// The deployment of every path: what it deploys, by whom, whether
    /// it waits for one in progress, the source it came from, what
    /// started it and whether it keeps the space's settings.
    ///
    /// A deployment with the trigger `rebuild` (stage 4) does not stop
    /// following, whether or not it names a source (C58), records no
    /// approval of the owner, and leaves the source's tried commit alone.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_deployment_full(
        &self,
        space_id: SpaceId,
        from: DeployFrom,
        user: UserId,
        wait: bool,
        source: Option<openseat_store::model::DeploymentSource>,
        trigger: DeploymentTrigger,
        keep_settings: bool,
        asked: Asked,
    ) -> Result<Deployment> {
        let inner = &self.inner;
        let space = self.space_to_run(space_id).await?;
        let allowed_under = asked.owner.unwrap_or(space.owner);
        crate::owned_by(allowed_under, &space)?;
        // A held archive is kept for this deployment from its check until
        // the deployment's row names it, also while it waits for the
        // space's lock.
        let mut _claim = None;
        let (bundle_id, foreign_bundle_id) = match from {
            DeployFrom::Bundle(bundle_id) => {
                let bundle = inner
                    .store
                    .bundle(bundle_id)
                    .await?
                    .filter(|b| b.space_id == space_id);
                let bundle_dir = inner.layout.bundle(space_id, bundle_id);
                // On the request's thread, through a guarded call (C132(2)):
                // a directory that stands still must not hold the thread.
                let there = shared_files::is_dir(&bundle_dir)
                    .await
                    .map_err(|e| crate::util::io_error("cannot look for the bundle", &e))?;
                if bundle.is_none() || !there {
                    return Err(Error::new(
                        ErrorCode::RequestNotFound,
                        format!(
                            "space `{}` has no bundle `{bundle_id}`; upload the bundle again",
                            space.name
                        ),
                    ));
                }
                // What can be refused at once is refused before anything
                // is stored. A project file that cannot be read fails the
                // plan phase.
                let project_path = bundle_dir.join(project::FILE_NAME);
                match shared_files::read(&project_path, PROJECT_FILE_BYTES).await {
                    Ok(bytes) => {
                        if let Ok(text) = String::from_utf8(bytes)
                            && let Ok(project) = ProjectFile::parse(&text)
                        {
                            check_project(&space, &project)?;
                            // A request for an uploaded program is refused
                            // as one. Following and a rebuild are refused in
                            // the plan, where their failure is recorded.
                            if trigger == DeploymentTrigger::Request
                                && uploaded::names_one(
                                    &inner.registry,
                                    &space.content_type,
                                    &project,
                                )
                            {
                                self.may_put_in_service(&space, user, &asked).await?;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) if shared_files::is_stuck(&e) => {
                        return Err(crate::util::io_error("cannot read the project file", &e));
                    }
                    Err(_) => {}
                }
                (Some(bundle_id), None)
            }
            DeployFrom::Foreign(id) => {
                _claim = Some(self.claim_held(space_id, id, user).await?);
                (None, Some(id))
            }
        };

        let deadline = inner
            .clock
            .now()
            .saturating_add(inner.config.timeouts.behind_another().as_millis() as u64);
        // From before its lock is asked for until it runs, the deployment
        // is this process's to drive: the housekeeping leaves it alone.
        let mut locking = Locking::new(&inner.locking);
        let row = loop {
            let now = self.now();
            let row = Deployment {
                id: DeploymentId::new(),
                created_at: now,
                updated_at: now,
                revision: 1,
                space_id,
                bundle_id,
                foreign_bundle_id,
                keep_settings,
                user_id: user,
                state: DeploymentState::Queued,
                error_code: None,
                fault: None,
                version_id: None,
                finished_at: None,
                node_id: self.node_id(),
                run_id: None,
                source: source.clone(),
                trigger,
            };
            locking.set(row.id);
            // Under `holding`, so that the clean-up does not delete a space
            // without a type in between its last look and the deletion.
            let taken = {
                let _holding = inner.holding.lock().await;
                inner.store.lock_space(&row).await
            };
            match taken {
                Ok(()) => break inner.store.deployment(row.id).await?.unwrap_or(row),
                // The outcome is unknown (C41): the lock is this
                // deployment's if its row is stored, which is read again
                // like the others (C56(7)). A commit that lands later
                // leaves a row nothing drives, which the housekeeping
                // ends ([`Deployer::release_undriven_locks`]).
                Err(StoreError::Unavailable(why)) => match self.reread_lock(row.id).await {
                    Some(stored) => break stored,
                    None => return Err(StoreError::Unavailable(why).into()),
                },
                Err(StoreError::InProgress) if wait && inner.clock.now() < deadline => {
                    self.wait_for_space(space_id).await;
                }
                Err(StoreError::Conflict) if trigger == DeploymentTrigger::Follow => {
                    return Err(Error::new(
                        ErrorCode::SourceChanged,
                        format!(
                            "space `{}` no longer follows its source with this commit",
                            space.name
                        ),
                    ));
                }
                Err(e) => return Err(e.into()),
            }
        };
        // From here on nothing moves the space: its row is its lock.
        if let Err(refused) = self.still_allowed(allowed_under, space_id, user).await {
            self.end_before_it_begins(row, &refused).await;
            return Err(refused);
        }
        // A person's deployment from the source: following does not deploy
        // this commit again unless it fails for a reason that may pass.
        // Noted only once the deployment exists, so that one that is
        // refused changes nothing.
        if trigger == DeploymentTrigger::Request
            && let Some(fetched) = &row.source
            && let Err(e) = inner
                .store
                .note_tried_commit(space_id, &fetched.commit, self.now())
                .await
        {
            tracing::warn!(space = %space.name, "the commit tried could not be noted: {e}");
        }
        // A rebuild deploys what is active again: following goes on (C58).
        let superseded = if row.source.is_none() && trigger != DeploymentTrigger::Rebuild {
            self.follow_superseded(space_id, user)
                .await
                .unwrap_or_else(|e| {
                    // The deployment goes ahead; following may undo it at
                    // the next push.
                    tracing::warn!(space = %space.name, "following could not be stopped: {e}");
                    false
                })
        } else {
            false
        };

        let log = match inner.logs.open(row.id).await {
            Ok(log) => log,
            Err(error) => {
                // Without its log the deployment does not run; the lock
                // it took is given back.
                let _ = self.mark_interrupted(row).await;
                return Err(error);
            }
        };
        if trigger == DeploymentTrigger::Rebuild {
            log.hub(&self.rebuild_line(&space, user).await);
        }
        if superseded {
            log.hub(&format!(
                "notice: space `{}` no longer follows its Git source, so the next push does not \
                 replace this deployment. Set the source again with `--follow` to resume",
                space.name
            ));
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        locked(&inner.running).insert(
            row.id,
            Running {
                space: space_id,
                cancel: cancel_tx,
                done: done_rx,
                moving: trigger == DeploymentTrigger::Rebuild && self.is_moving(space_id),
                error: None,
            },
        );
        drop(locking);
        self.event(
            "deployment.queued",
            space_id,
            Some(user),
            None,
            json!({
                "deployment": row.id.to_string(),
                "bundle": bundle_id.map(|b| b.to_string()),
                "foreign_bundle": foreign_bundle_id.map(|b| b.to_string()),
            }),
        );
        let run = Run {
            row: row.clone(),
            log,
            cancel: cancel_rx,
            content_type: space.content_type.clone(),
            phase: None,
            migrated: false,
            hint: String::new(),
            phase_started: inner.clock.now(),
            proves: None,
            asked,
        };
        let deployer = self.clone();
        tokio::spawn(async move {
            let id = run.row.id;
            // The deployment is the work of the member that began it: its
            // task keeps that member's store handle (stage 5, C96).
            let worker = {
                let deployer = deployer.clone();
                tokio::spawn(openseat_store::pin_task(async move {
                    deployer.run_deployment(run).await
                }))
            };
            let ended = worker.await;
            if ended.is_err() {
                // The task broke off. The deployment must still end, or
                // its space could never be deployed again.
                if let Ok(Some(row)) = deployer.inner.store.deployment(id).await
                    && !row.state.is_terminal()
                {
                    let _ = deployer.mark_interrupted(row).await;
                }
            }
            locked(&deployer.inner.running).remove(&id);
            deployer.inner.logs.close(id);
            if ended.is_ok_and(|by_another| by_another) {
                // Another ended it: the one writer of such an end writes
                // what is still owed here, which is the log's result
                // where the event is stored (C130(3)).
                if let Err(e) = deployer.write_end(id, None, None, false).await {
                    tracing::warn!(
                        deployment = %id,
                        "the end of a deployment that another member ended could not be \
                         written; the next start tries again: {}",
                        e.message
                    );
                }
            }
            let _ = done_tx.send(true);
        });
        Ok(row)
    }

    /// Waits until the deployment of the space that this process runs has
    /// ended, or a moment if another process holds the lock.
    pub(crate) async fn wait_for_space(&self, space: SpaceId) {
        let done = locked(&self.inner.running)
            .values()
            .find(|running| running.space == space)
            .map(|running| running.done.clone());
        match done {
            Some(mut done) => {
                let _ = done.wait_for(|done| *done).await;
            }
            None => self.inner.clock.sleep(Duration::from_secs(1)).await,
        }
    }

    /// Asks a deployment to stop. It stops if it has not reached
    /// `activating`; the previous version stays active. Returns the
    /// deployment as it is now; it becomes `cancelled` shortly after.
    ///
    /// One that another living member drives is `cancelled` in its row at
    /// once: its task finds that ([`Deployer::cancelled_elsewhere`]), stops,
    /// and writes the event and the log's result of the cancel.
    pub async fn cancel_deployment(&self, id: DeploymentId) -> Result<Deployment> {
        let mut row = self.deployment(id).await?;
        if row.state.is_terminal() {
            return Ok(row);
        }
        let known = match locked(&self.inner.running).get(&id) {
            Some(running) => {
                let _ = running.cancel.send(true);
                true
            }
            None => false,
        };
        if known {
            return self.deployment(id).await;
        }
        for attempt in 1..=CAS_ATTEMPTS {
            if !self.driven_elsewhere(&row).await? {
                // Nothing that lives drives it: an earlier process did, or
                // a member that no longer answers.
                self.mark_interrupted(row).await?;
                return self.deployment(id).await;
            }
            // Too late, as on the node that drives it: its version may be
            // the active one already.
            if row.state == DeploymentState::Activating {
                return Ok(row);
            }
            let ended = self.mark_cancelled(&row).await?;
            // Not ended: it went on to its next state in between.
            row = self.deployment(id).await?;
            if ended || row.state.is_terminal() {
                return Ok(row);
            }
            tokio::time::sleep(Duration::from_millis(50 * attempt as u64)).await;
        }
        Err(StoreError::Conflict.into())
    }

    /// Whether another member that lives drives the deployment: it is not
    /// ended, and its heartbeat is as young as the janitor asks of it.
    async fn driven_elsewhere(&self, row: &Deployment) -> Result<bool> {
        let inner = &self.inner;
        if inner.config.one_member || row.node_id == self.node_id() {
            return Ok(false);
        }
        let members = inner.store.members().await?;
        let Some(beat) = members
            .iter()
            .find(|(member, _)| member.id.as_str() == row.node_id && !member.state.is_ended())
            .and_then(|(_, beat)| beat.as_ref())
        else {
            return Ok(false);
        };
        let timeout = i64::try_from(inner.config.node_timeout.as_millis()).unwrap_or(i64::MAX);
        let now = inner.store.database_now().await?;
        Ok(now.saturating_sub(beat.beat_at) <= timeout)
    }

    /// Ends the row of a deployment that another member drives as
    /// `cancelled`. That member writes the event and the log. `false` when
    /// the row was no longer as `row` says.
    async fn mark_cancelled(&self, row: &Deployment) -> Result<bool> {
        let error = cancelled();
        let mut last = row.clone();
        last.state = DeploymentState::Cancelled;
        last.error_code = Some(error.code);
        last.fault = Some(error.fault);
        last.updated_at = self.now();
        last.finished_at = Some(last.updated_at);
        match self.store_deployment_end(&last, row.state, None).await {
            Ok(()) => {}
            Err(StoreError::Conflict) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        // The commit is given up now, before a poll finds the space free and
        // tries it again. The node that drove it records the failed try.
        if let Some(fetched) = &row.source
            && row.trigger != DeploymentTrigger::Rebuild
            && let Err(e) = self
                .followed_try_failed(
                    row.space_id,
                    row.user_id,
                    &fetched.commit,
                    &error,
                    Some(row.id),
                    false,
                )
                .await
        {
            tracing::warn!(deployment = %row.id, "the commit was not given up: {}", e.message);
        }
        self.inner.jobs.wake.notify_one();
        Ok(true)
    }

    /// Whether the row of the deployment says `cancelled`. `false` also when
    /// it cannot be read.
    pub(crate) async fn is_deployment_cancelled(&self, id: DeploymentId) -> bool {
        let row = self.inner.store.deployment(id).await;
        matches!(row, Ok(Some(row)) if row.state == DeploymentState::Cancelled)
    }

    /// Follows the row of a deployment that this process drives, and asks its
    /// task to stop once another member has cancelled it. Never returns.
    async fn cancelled_elsewhere(&self, id: DeploymentId) -> std::convert::Infallible {
        if !self.inner.config.one_member {
            loop {
                self.inner.clock.sleep(LOOKS_FOR_A_CANCEL).await;
                if self.is_deployment_cancelled(id).await {
                    break;
                }
            }
            if let Some(running) = locked(&self.inner.running).get(&id) {
                let _ = running.cancel.send(true);
            }
        }
        std::future::pending().await
    }

    async fn deployment(&self, id: DeploymentId) -> Result<Deployment> {
        self.inner.store.deployment(id).await?.ok_or_else(|| {
            Error::new(
                ErrorCode::RequestNotFound,
                format!("there is no deployment `{id}`"),
            )
        })
    }

    /// Waits until the deployment has ended and returns it.
    pub async fn wait_deployment(&self, id: DeploymentId) -> Result<Deployment> {
        let done = locked(&self.inner.running)
            .get(&id)
            .map(|running| running.done.clone());
        if let Some(mut done) = done {
            let _ = done.wait_for(|done| *done).await;
        }
        self.deployment(id).await
    }

    /// Whether a task of this process drives the deployment and it was
    /// asked to stop. For tests: a cancel is seen only between the steps
    /// of a deployment, and a test that lets a held step go on waits for
    /// the cancel first.
    #[doc(hidden)]
    pub fn cancel_asked(&self, id: DeploymentId) -> bool {
        locked(&self.inner.running)
            .get(&id)
            .is_some_and(|running| *running.cancel.borrow())
    }

    /// Whether a task of this process drives the deployment. For tests.
    #[doc(hidden)]
    pub fn drives(&self, id: DeploymentId) -> bool {
        locked(&self.inner.running).contains_key(&id)
    }

    /// The error of a deployment that failed or was cancelled, with its
    /// phase and the last lines of output. The deployment's log holds it;
    /// if the log is gone, the code stored with the deployment is all
    /// there is.
    ///
    /// Not for a task: the read of the log waits in the caller's thread.
    /// A task awaits [`Deployer::error_of`].
    pub fn deployment_error(&self, deployment: &Deployment) -> Option<ErrorBody> {
        let code = deployment.error_code?;
        let logged = self.inner.logs.result(deployment.id);
        Some(self.error_from(deployment, code, logged))
    }

    /// [`Deployer::deployment_error`] for a task (stage 5, C128(4)):
    /// the read of the log is awaited.
    pub async fn error_of(&self, deployment: &Deployment) -> Option<ErrorBody> {
        let code = deployment.error_code?;
        let logged = self.inner.logs.result_of(deployment.id).await;
        Some(self.error_from(deployment, code, logged))
    }

    fn error_from(
        &self,
        deployment: &Deployment,
        code: ErrorCode,
        logged: Option<openseat_types::api::deployments::ResultEvent>,
    ) -> ErrorBody {
        let stored = logged.and_then(|result| result.error).or_else(|| {
            // Ended a moment ago: the log's result is being written.
            locked(&self.inner.running)
                .get(&deployment.id)
                .and_then(|running| running.error.clone())
        });
        stored.unwrap_or_else(|| {
            // No result in the log: the Hub stopped before it wrote one,
            // or the log is past its retention.
            let message = match code {
                ErrorCode::DeployInterrupted => {
                    "the Hub stopped while the deployment was in progress; deploy again"
                }
                ErrorCode::DeployCancelled => "the deployment was cancelled",
                _ => "the deployment failed; its log is no longer kept",
            };
            ErrorBody::from(Error::new(code, message))
        })
    }

    /// Moves the deployment to its next state: stored, logged and written
    /// to the event log.
    /// Records the bundle a conversion stored on the deployment, in the
    /// state it is in.
    async fn record_bundle(&self, run: &mut Run, bundle: BundleId) -> Result<()> {
        let mut next = run.row.clone();
        next.bundle_id = Some(bundle);
        next.updated_at = self.now();
        run.row = self
            .inner
            .store
            .update_deployment(&next, run.row.state)
            .await
            .map_err(|e| match e {
                StoreError::Conflict => {
                    internal("the deployment was changed by another process and cannot continue")
                }
                other => other.into(),
            })?;
        Ok(())
    }

    pub(crate) async fn enter(&self, run: &mut Run, to: DeploymentState) -> Result<()> {
        let now_ms = self.inner.clock.now();
        if let Some(phase) = run.phase.take() {
            run.log.phase(
                phase,
                PhaseStatus::Succeeded,
                Some(now_ms.saturating_sub(run.phase_started)),
            );
        }
        let expected = run.row.state;
        let mut next = run.row.clone();
        next.state = to;
        next.updated_at = self.now();
        run.row = self
            .inner
            .store
            .update_deployment(&next, expected)
            .await
            .map_err(|e| match e {
                // Someone else ended the deployment; this task must not
                // carry on with it.
                StoreError::Conflict => {
                    internal("the deployment was changed by another process and cannot continue")
                }
                other => other.into(),
            })?;
        run.phase = api_state(to).phase();
        run.phase_started = now_ms;
        // An error carries the output of the phase it happened in.
        run.log.take_tail();
        if let Some(phase) = run.phase {
            run.log.phase(phase, PhaseStatus::Started, None);
        }
        self.event(
            &format!("deployment.{}", to.as_str()),
            run.row.space_id,
            Some(run.row.user_id),
            None,
            json!({ "deployment": run.row.id.to_string() }),
        );
        Ok(())
    }

    /// Drives the deployment to its end and writes that end. `true`
    /// when another writer ended the deployment first, and this task
    /// wrote no end of its own (stage 5, C130(3)).
    async fn run_deployment(&self, mut run: Run) -> bool {
        let id = run.row.id;
        let mut outcome = tokio::select! {
            outcome = self.drive(&mut run) => outcome,
            never = self.cancelled_elsewhere(id) => match never {},
        };
        // Cancelled at another member: a write of this task may have found
        // that before the look at the row did.
        if let Err(error) = &outcome
            && error.code != ErrorCode::DeployCancelled
            && self.is_deployment_cancelled(id).await
        {
            outcome = Err(cancelled());
        }
        let inner = &self.inner;
        let now_ms = inner.clock.now();
        let took = Some(now_ms.saturating_sub(run.phase_started));
        let (state, error) = match outcome {
            Ok(version) => {
                run.row.version_id = Some(version.id);
                if let Some(phase) = run.phase.take() {
                    run.log.phase(phase, PhaseStatus::Succeeded, took);
                }
                run.log
                    .hub(&format!("version {} is active", version.number));
                (DeploymentState::Succeeded, None)
            }
            Err(mut error) => {
                if run.migrated {
                    error.message = crate::migration::with_its_changes(&error.message);
                }
                if error.code == ErrorCode::InstanceReadinessTimeout {
                    error.message.push_str(&run.hint);
                }
                let mut body = ErrorBody::from(error).log_tail(run.log.take_tail());
                if let Some(phase) = run.phase.take() {
                    run.log.phase(phase, PhaseStatus::Failed, took);
                    body = body.phase(phase);
                }
                let state = if body.code == ErrorCode::DeployCancelled {
                    DeploymentState::Cancelled
                } else {
                    DeploymentState::Failed
                };
                (state, Some(body))
            }
        };

        let failed = error.as_ref().map(|body| {
            let mut e = Error::new(body.code, body.message.clone());
            e.fault = body.fault;
            e.detail.clone_from(&body.detail);
            e
        });
        // What a failure means for the source's commit is recorded while
        // the deployment is still in progress: a poll in between would try
        // the commit once more.
        if let Some(failed) = &failed {
            self.source_deployment_failed(&run.row, failed).await;
        }
        // The error is known before the state that makes the deployment
        // read as ended is stored; the log has it only a moment later.
        if let Some(running) = locked(&inner.running).get_mut(&run.row.id) {
            running.error.clone_from(&error);
        }
        let expected = run.row.state;
        let mut last = run.row.clone();
        last.state = state;
        last.error_code = error.as_ref().map(|e| e.code);
        last.fault = error.as_ref().map(|e| e.fault);
        last.updated_at = self.now();
        last.finished_at = Some(last.updated_at);
        // The lock of the space is given up by this write, so it is tried
        // for as long as the database refuses it for a passing reason:
        // while it is away, as long as the other readers of C41 wait
        // (stage 5, C57(4)). A write whose commit landed with its answer
        // lost is found by the next try, which then conflicts.
        let mut other_errors = 0;
        let mut unavailable = 0;
        let mut conflict = false;
        loop {
            // The end of a deployment that succeeded proves the tree it
            // ran from, in the same transaction (C149(1)).
            let proves = match (&run.proves, state) {
                (Some((environment, tree)), DeploymentState::Succeeded) => {
                    Some(openseat_store::model::Proves {
                        environment: *environment,
                        tree,
                    })
                }
                _ => None,
            };
            let written = self
                .store_deployment_end(&last, expected, proves.as_ref())
                .await;
            match written {
                Ok(_) | Err(StoreError::NotFound) => break,
                Err(StoreError::Conflict) => {
                    conflict = true;
                    break;
                }
                Err(StoreError::Unavailable(_)) if unavailable < crate::util::REREADS => {
                    unavailable += 1;
                    tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await;
                }
                Err(_) if other_errors + 1 < CAS_ATTEMPTS => {
                    other_errors += 1;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(e) => {
                    tracing::warn!(
                        deployment = %last.id,
                        "the end of the deployment could not be written: {e}; the \
                         housekeeping writes it from what is active"
                    );
                    break;
                }
            }
        }
        // The refresh runs of the space waited for this (C18).
        inner.jobs.wake.notify_one();
        if conflict {
            match self.who_ended(&last).await {
                // This member was declared gone while its task went on,
                // and the cleaning ended the deployment: whoever writes
                // the end of that row writes its event and the log's
                // result, once (C130(3)). This task adds no second end.
                Ended::Another => {
                    tracing::warn!(
                        deployment = %last.id,
                        "the deployment was ended by another member while this one drove it; \
                         its end is not written a second time"
                    );
                    return true;
                }
                // An unreadable row is an unknown outcome (C134(1)). The
                // end this task computed may not be the one the row has,
                // so none is published; the end stays owed, and the
                // writer of owed ends writes what the row says.
                Ended::Unknown => {
                    tracing::warn!(
                        deployment = %last.id,
                        "the row of the deployment could not be read after its end conflicted; \
                         no end is written by this task, and the end stays owed"
                    );
                    return true;
                }
                Ended::Own => {}
            }
        }

        let result = match state {
            DeploymentState::Succeeded => {
                Counters::add(&inner.counters.deployments_succeeded);
                "succeeded"
            }
            DeploymentState::Cancelled => {
                Counters::add(&inner.counters.deployments_cancelled);
                "cancelled"
            }
            _ => {
                Counters::add(&inner.counters.deployments_failed);
                "failed"
            }
        };
        if let Some(metrics) = &inner.metrics {
            // A space's first deployment that failed before its plan
            // has no type yet.
            let content_type = match run.content_type.as_str() {
                "" => "none",
                other => other,
            };
            metrics.deployment(
                content_type,
                result,
                error.as_ref().map(|e| e.code.as_str()),
            );
        }
        self.event(
            &format!("deployment.{}", state.as_str()),
            run.row.space_id,
            Some(run.row.user_id),
            error.as_ref().map(|e| e.code),
            json!({
                "deployment": run.row.id.to_string(),
                "phase": error.as_ref().and_then(|e| e.phase).map(Phase::as_str),
                "message": error.as_ref().map(|e| e.message.clone()),
                "log_tail": error.as_ref().map(|e| e.log_tail.clone()),
            }),
        );
        let taken = run.log.result(api_state(state), error.clone()).await;
        if !taken {
            // The row and the event are stored. The next start adds the
            // result alone, and no second event (C132(1)).
            let noted = self
                .inner
                .logs
                .note_owed_result(
                    run.row.id,
                    &ResultEvent {
                        state: api_state(state),
                        error,
                    },
                )
                .await;
            if !noted {
                tracing::warn!(
                    deployment = %run.row.id,
                    "the log did not take the result, and the note of that end could not be \
                     written"
                );
            }
        }
        if state == DeploymentState::Succeeded {
            // Versions beyond `versions_kept` go now, not an hour later.
            let _ = self.prune_versions(run.row.space_id).await;
            // The tree this deployment built is shown to work: the other
            // spaces of the node that use the environment follow it (C147(2)).
            // It does not delay this end: a task of its own gives it.
            if let Some(version) = run.row.version_id {
                let deployer = self.clone();
                let space = run.row.space_id;
                tokio::spawn(async move { deployer.respec_users_after(version, space).await });
            }
        }
        false
    }

    /// Who ended the row of a deployment that this task could not end,
    /// because the row was not in the state the task left it in. `mine`
    /// is what the task tried to store. A try whose commit landed and
    /// whose answer was lost conflicts as well: the row then has the
    /// task's own end, which is not another's ([`Ended::Own`]). A row
    /// that cannot be read is read again, as the write was (C134(1)); one
    /// that stays unreadable is [`Ended::Unknown`], not the task's own.
    async fn who_ended(&self, mine: &Deployment) -> Ended {
        let mut unreadable = 0;
        loop {
            match self.inner.store.deployment(mine.id).await {
                Ok(Some(row)) => {
                    // A cancel at another member ends the row alone: the
                    // task that stopped for it writes the rest of the end.
                    let same = row.state == mine.state
                        && (row.finished_at == mine.finished_at
                            || row.state == DeploymentState::Cancelled);
                    return if row.state.is_terminal() && !same {
                        Ended::Another
                    } else {
                        Ended::Own
                    };
                }
                // The row is gone: nobody else ended it.
                Ok(None) => return Ended::Own,
                Err(_) if unreadable < crate::util::REREADS => {
                    unreadable += 1;
                    tokio::time::sleep(crate::util::end_reread_wait()).await;
                }
                Err(_) => return Ended::Unknown,
            }
        }
    }

    async fn drive(&self, run: &mut Run) -> Result<Version> {
        let inner = &self.inner;
        let timeouts = inner.config.timeouts;
        let clock = inner.clock.as_ref();
        let space = self.space_to_run(run.row.space_id).await?;
        if run.row.bundle_id.is_none() {
            let Some(held) = run.row.foreign_bundle_id else {
                return Err(internal("the deployment has no bundle"));
            };
            self.enter(run, DeploymentState::Converting).await?;
            // A conversion may choose Python package versions, which is a
            // build's work: it has the time of a plan and of a restore.
            let limit = timeouts.plan + timeouts.restore;
            let (bundle, held) = step(
                clock,
                &run.cancel,
                limit,
                || {
                    Error::new(
                        ErrorCode::ForeignConvertTimeout,
                        format!(
                            "converting the archive took longer than {} seconds and was given \
                             up; the archive is still held. Most of that time goes to choosing \
                             package versions for a bundle without a lockfile: pin the \
                             versions in the package file (such as `fastapi==0.115.0`), or \
                             send a lockfile, and publish again; if it happens every time, \
                             tell the operator",
                            limit.as_secs()
                        ),
                    )
                },
                self.convert(&space, held, run.row.id, run.row.user_id, &run.log),
            )
            .await?;
            // The bundle is recorded before the archive goes: a restart
            // in between leaves a deployment that names its bundle.
            self.record_bundle(run, bundle).await?;
            self.drop_held(&held).await;
        }
        let Some(bundle_id) = run.row.bundle_id else {
            return Err(internal("the deployment has no bundle"));
        };
        let bundle_dir = inner.layout.bundle(space.id, bundle_id);
        // A rebuild's deployment that a move registered is the move's.
        let moving = if run.row.trigger == DeploymentTrigger::Rebuild {
            self.move_of(space.id)
        } else {
            None
        };

        self.enter(run, DeploymentState::Planning).await?;
        // C21: every deployment says what its backend lacks, first. A
        // move's deployment runs on the move's target. A space on no
        // backend yet is told once its backend is chosen, which the
        // project file decides (`plan_inputs`).
        match &moving {
            Some(ends) => {
                for line in self.backend_lines_of(&ends.to, space.kind == SpaceKind::Job) {
                    run.log.hub(&line);
                }
            }
            None if space.backend.is_some() => {
                for line in self.backend_lines(&space) {
                    run.log.hub(&line);
                }
            }
            None => {}
        }
        let planned = step(
            clock,
            &run.cancel,
            timeouts.plan,
            || {
                Error::new(
                    ErrorCode::PlanScriptLimit,
                    "planning took too long and was given up; deploy again, and tell the \
                     operator if it happens every time",
                )
            },
            self.plan(
                &space,
                &bundle_dir,
                &run.log,
                run.row.keep_settings,
                run.row.foreign_bundle_id.is_some(),
                run.row.trigger == DeploymentTrigger::Rebuild,
                // The backend admits the user who started the deployment,
                // the follower for one that following started, and for a
                // rebuild the space's owner (C29). A galaxy has no account:
                // there it is the administrator who started the rebuild.
                match space.owner.user() {
                    Some(owner) if run.row.trigger == DeploymentTrigger::Rebuild => owner,
                    _ => run.row.user_id,
                },
                moving.clone(),
                run.row.user_id,
                run.asked,
            ),
        )
        .await?;
        let space = planned.typed(space);
        run.content_type.clone_from(&planned.content_type);
        self.stored_values_open(&space, &planned.plan, &planned.project.launch.env)
            .await?;

        self.enter(run, DeploymentState::Restoring).await?;
        let restored = step(
            clock,
            &run.cancel,
            timeouts.restore,
            || {
                Error::new(
                    ErrorCode::RestoreTimeout,
                    restore_too_long(planned.plan.environment(), timeouts.restore),
                )
            },
            self.restore(&space, &planned, &bundle_dir, &run.log, &run.asked),
        )
        .await
        .inspect_err(|e| {
            if uploaded::is_uploaded(&planned.plan) {
                self.file_refused(space.id, (run.row.user_id, &run.asked), e);
            }
        })?;

        // With a migration, `migrating` comes first, once the gate is held.
        if !crate::migration::applies(&planned.plan, run.row.trigger) {
            self.enter(run, DeploymentState::Starting).await?;
        }
        // From here to the end nothing else changes what the space runs.
        let gate = self.gate(space.id);
        let held = step(
            clock,
            &run.cancel,
            timeouts.queue,
            || {
                Error::new(
                    ErrorCode::DeployInProgress,
                    "a change to the space did not end in time; deploy again",
                )
            },
            async { Ok(Arc::clone(&gate).lock_owned().await) },
        )
        .await?;
        // A space given away while it was built is a newer node's: a move
        // does not stop it, and nothing of it is prepared or started.
        self.space_to_run(space.id).await?;
        // A rollback, an upload or a change of the source that came first
        // wins over following, and so does a source owner who may no
        // longer deploy.
        if run.row.trigger == DeploymentTrigger::Follow
            && let Some(error) = self.followed_may_not_go_on(&run.row).await?
        {
            return Err(error);
        }
        // So does any change of the active version since a rebuild began:
        // the rebuild does not put back what it replaced.
        if run.row.trigger == DeploymentTrigger::Rebuild
            && let Some(error) = self.rebuilt_may_not_go_on(&run.row).await?
        {
            return Err(error);
        }
        if planned.moving.is_some() {
            // From here the move holds the gate, to its end (C57).
            return self
                .drive_move(run, &space, &planned, &restored, held)
                .await;
        }
        let _held = held;
        let started = self.start(run, &planned, &restored).await?;

        self.enter(run, DeploymentState::Activating).await?;
        let activated = tokio::select! {
            done = self.activate(run, &planned, &restored, &started) => done,
            () = clock.sleep(timeouts.activate) => Err(internal(
                "switching the active version took too long and was given up",
            )),
        };
        if activated.is_err() {
            // The dispatcher already runs the new version; the database
            // does not name it. The database is what counts.
            self.resync(space.id).await;
        } else {
            self.record_approval(&run.row, planned.kept, &restored.backend)
                .await;
        }
        activated
    }

    /// The rest of a move's deployment, from the stop of the space to its
    /// activation on the target, under the space's gate. Then the move
    /// ends as the store says (C114): it finishes when the space's active
    /// version or its backend names the target, and is undone otherwise.
    /// When that cannot be read, or the undo cannot finish, the space stays
    /// held for the task that tries again.
    async fn drive_move(
        &self,
        run: &mut Run,
        space: &Space,
        planned: &Planned,
        restored: &Restored,
        gate: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<Version> {
        let clock = self.inner.clock.as_ref();
        let timeouts = self.inner.config.timeouts;
        let cancel = run.cancel.clone();
        let moved = async {
            self.move_out(space, run.row.id, gate, &cancel, &run.log)
                .await?;
            let started = self.start(run, planned, restored).await?;
            self.enter(run, DeploymentState::Activating).await?;
            tokio::select! {
                done = self.activate(run, planned, restored, &started) => done,
                () = clock.sleep(timeouts.activate) => Err(internal(
                    "switching the active version took too long and was given up",
                )),
            }
        }
        .await;
        let Some(ends) = planned.moving.as_ref() else {
            return moved;
        };
        let Some(mut row) = self.move_row(space.id).await else {
            return moved;
        };
        // Nothing stopped: the space still serves on its source.
        if row.phase.is_none() {
            return moved;
        }
        let reason = moved.as_ref().err().map(|error| {
            format!(
                "the move to `{}` failed and was undone: {}",
                ends.to, error.message
            )
        });
        match self
            .settle_move_with(&mut row, &ends.to, None, reason.as_deref())
            .await
        {
            Ok(Some(crate::moving::MoveEnd::Undone(_))) => run.log.hub(&format!(
                "the move was undone: the space is back on `{}` with its data",
                ends.from
            )),
            // A move that finished never leaves its deployment failed
            // (C119): its activation was stored, and the version it made is
            // the space's active one.
            Ok(Some(crate::moving::MoveEnd::Moved)) if moved.is_err() => {
                if let Some(version) = self.active_version_of(space.id).await {
                    run.log.hub(&format!(
                        "the activation was stored although its answer was an error ({}); the \
                         move finished",
                        moved.as_ref().err().map_or("", |e| e.message.as_str())
                    ));
                    return Ok(version);
                }
            }
            Ok(_) => {}
            Err(e) => run.log.hub(&format!(
                "the move could not be finished or undone yet ({}); the space stays stopped, \
                 and the Hub tries again",
                e.message
            )),
        }
        moved
    }

    /// The space's active version, if it can be read.
    async fn active_version_of(&self, space: SpaceId) -> Option<Version> {
        let store = &self.inner.store;
        let active = store.space(space).await.ok().flatten()?.active_version_id?;
        store.version(active).await.ok().flatten()
    }

    /// What a publisher is told when the definition of an operator's
    /// type is at fault. The evaluator's full diagnostic quotes lines of
    /// the definition, a file of the server that a publisher cannot
    /// read; it goes to the Hub's log, and the publisher gets the first
    /// line. An administrator sees the whole with
    /// `openseat content-types check <file> --project <dir>`.
    fn without_operator_source(&self, space: &Space, mut error: Error) -> Error {
        let of_the_definition = matches!(
            error.code,
            ErrorCode::PlanScriptError | ErrorCode::PlanScriptLimit
        );
        let operator = self
            .inner
            .registry
            .get(&space.content_type)
            .is_some_and(|info| info.origin == openseat_content::Origin::Operator);
        if of_the_definition && operator && error.detail.is_some() {
            tracing::warn!(
                space = %space.name,
                content_type = %space.content_type,
                detail = ?error.detail,
                "the operator's content type `{}` failed to plan: {}",
                space.content_type,
                error.message
            );
            error.detail = None;
        }
        error
    }

    /// A project file that names the backend the space was moved away
    /// from is told so in one line, and the name is not used: the space
    /// deploys where it is (C114). The space left a backend when one of
    /// its versions was built there.
    async fn left_backend_named(
        &self,
        space: &Space,
        project: &mut ProjectFile,
        log: &DeployLog,
    ) -> Result<()> {
        let store = &self.inner.store;
        let Some(asked) = project.backend.name.clone() else {
            return Ok(());
        };
        let Some(recorded) = store.space_backend(space.id).await? else {
            return Ok(());
        };
        if recorded == asked
            || !store
                .list_versions(space.id)
                .await?
                .iter()
                .any(|v| v.backend.as_deref() == Some(asked.as_str()))
        {
            return Ok(());
        }
        log.hub(&format!(
            "`[backend] name = \"{}\"` in the project file is not used: the space moved from \
             `{}` to `{recorded}`, and deploys there. Change the project file to name \
             `{recorded}`",
            asked.escape_default(),
            asked.escape_default()
        ));
        project.backend.name = None;
        Ok(())
    }

    /// The plan phase: the project file, the space's backend, the content
    /// type's plan, and the settings checked against the operator's
    /// limits. `user` is who the backend must admit; `by` is who asked for
    /// the deployment, the starter of a rebuild, who must be allowed to put
    /// an uploaded program into service.
    #[allow(clippy::too_many_arguments)]
    async fn plan(
        &self,
        space: &Space,
        bundle_dir: &std::path::Path,
        log: &DeployLog,
        keep_settings: bool,
        from_foreign: bool,
        rebuild: bool,
        user: UserId,
        moving: Option<crate::moving::MoveEnds>,
        by: UserId,
        credential: Asked,
    ) -> Result<Planned> {
        let inner = &self.inner;
        // The plan's task, through a guarded call (C132(2)).
        let project_path = bundle_dir.join(project::FILE_NAME);
        let bytes = shared_files::read(&project_path, PROJECT_FILE_BYTES)
            .await
            .map_err(|e| {
                // The text of an error that the guarded read made names the
                // file's path; the user is told the file, not the path
                // (C135(5)).
                let why = if e.kind() == std::io::ErrorKind::InvalidData {
                    format!("is longer than {PROJECT_FILE_BYTES} bytes")
                } else {
                    format!("cannot be read as text: {e}")
                };
                Error::new(
                    ErrorCode::PlanInvalidProjectFile,
                    format!("{} {why}", project::FILE_NAME),
                )
            })?;
        let text = String::from_utf8(bytes).map_err(|e| {
            Error::new(
                ErrorCode::PlanInvalidProjectFile,
                format!("{} cannot be read as text: {e}", project::FILE_NAME),
            )
        })?;
        let mut project = ProjectFile::parse(&text)?;
        check_project(space, &project)?;
        // Before the type looks at the bundle: whoever may not put a
        // program into service learns nothing about the file.
        let named = uploaded::names_one(&inner.registry, &space.content_type, &project);
        if named {
            self.may_put_in_service(space, by, &credential).await?;
        }
        // The backend is chosen before anything is planned for it, and
        // nothing falls through to another (C28, C31).
        let backend = match &moving {
            // A move's target was checked for the owner at its turn; the
            // project file's backend does not apply to a move.
            Some(ends) => {
                if let Some(asked) = project.backend.name.as_deref()
                    && asked != ends.to
                {
                    log.hub(&format!(
                        "`[backend] name = \"{}\"` in the project file is not used: the space \
                         moves to `{}`",
                        asked.escape_default(),
                        ends.to
                    ));
                }
                ends.to.clone()
            }
            None => {
                self.left_backend_named(space, &mut project, log).await?;
                self.choose_backend(space, &project, user).await?
            }
        };
        if space.backend.is_none() {
            for line in self.backend_lines_of(&backend, space.kind == SpaceKind::Job) {
                log.hub(&line);
            }
        }
        // The image, on a backend whose kind has images (§4): chosen
        // before the content type plans, which sees its platform.
        let image = self
            .choose_image_for(&backend, &project, bundle_dir, log)
            .await?;
        if image.is_none()
            && let Some(name) = &project.backend.image
        {
            log.hub(&format!(
                "`[backend] image = \"{}\"` has no effect: the backend `{backend}` has no images",
                name.escape_default()
            ));
        }
        // A space without a type takes the bundle's, and the kind of that
        // type as it is defined now.
        let typed;
        let space = if space.has_type() {
            space
        } else {
            let Some(defined) = inner.registry.get(&project.space.content_type) else {
                return Err(Error::new(
                    ErrorCode::PlanUnknownType,
                    format!(
                        "this server has no content type `{}`; `openseat types` lists those it \
                         has",
                        project.space.content_type.escape_default()
                    ),
                ));
            };
            let mut with_type = space.clone();
            with_type
                .content_type
                .clone_from(&project.space.content_type);
            with_type.kind = if defined.kind == "job" {
                SpaceKind::Job
            } else {
                SpaceKind::Service
            };
            log.hub(&format!(
                "the space has no type yet; it takes `{}` from this deployment",
                with_type.content_type
            ));
            typed = with_type;
            &typed
        };
        // Kept settings replace the project file's, which are ignored.
        // `[compat]` describes a converted bundle, not the owner's choice:
        // a deployment from a foreign bundle takes it from the generated
        // project file even then.
        let kept = keep_settings && space.active_version_id.is_some();
        if kept {
            let mut settings = space.settings.clone();
            if from_foreign {
                settings.compat = project.compat.clone();
            }
            if project.settings() != settings {
                log.hub(
                    "notice: the space keeps its current settings; the settings of the \
                     project file are ignored",
                );
            }
            replace_settings(&mut project, &settings);
        } else if keep_settings {
            log.hub(
                "notice: the space has no active version, so there are no settings to keep; \
                 the project file's are taken",
            );
        }

        // A converted project file has no `[params]`: a foreign bundle
        // takes the declarations of the active version (C20). So does a
        // rebuild, which deploys the active version's bundle again, also
        // when that bundle was converted.
        let params = if from_foreign || rebuild {
            match space.active_version_id {
                Some(id) => match inner.store.version(id).await? {
                    Some(v) if v.not_understood.is_some() => {
                        return Err(crate::backends::not_understood(&v, &space.name.to_string()));
                    }
                    other => other.map(|v| v.params).unwrap_or_default(),
                },
                None => ParamDecls::default(),
            }
        } else {
            project.params()?
        };
        let carried = from_foreign && !params.is_empty();

        let registry = inner.registry.clone();
        let primary = self.primary_address(space).await?;
        let info = SpaceInfo {
            name: space.name.to_string(),
            base_path: inner.config.space_address(&primary).base_path,
            params: params.clone(),
        };
        let platform = match &image {
            Some(row) => crate::images::content_platform(row),
            None => inner.config.platform.clone(),
        };
        let content_type = space.content_type.clone();
        let runtime = project.runtime.clone();
        let dir = bundle_dir.to_path_buf();
        // A script is evaluated on a thread of its own: it computes and
        // must not hold up the Hub. The thread cannot be stopped, so it
        // is told when the deployment was cancelled or ran out of time
        // and this wait was dropped: a process that evaluates the type's
        // definition is ended then and its place is free for another
        // deployment, not only when its own time limit passes.
        let given_up = GivenUpOnDrop(Arc::new(AtomicBool::new(false)));
        let flag = Arc::clone(&given_up.0);
        let mut plan = tokio::task::spawn_blocking(move || {
            let facts = UnpackedBundle::open(&dir)?.given_up_when(flag);
            registry.plan(&content_type, &facts, &runtime, &info, &platform)
        })
        .await
        .map_err(|e| Error::new(ErrorCode::PlanScriptError, format!("planning failed: {e}")))?
        .map_err(|error| self.without_operator_source(space, error))
        .map_err(|error| {
            // Only the refusal that the type takes no parameters has the
            // cure of a deployment without `[params]`; every other
            // `params.invalid` says what it says.
            if carried && openseat_content::is_takes_no_params(&error) {
                carried_params_refused(&space.content_type)
            } else {
                error
            }
        })?;
        drop(given_up);
        // The type sees the bundle's files only, so a directory of the
        // name the Hub writes the values to, even an empty one, is looked
        // for here: the file could not be written into the copy.
        let params_file = bundle_dir.join(openseat_types::params::FILE_NAME);
        let params_there = match shared_files::symlink_metadata(&params_file).await {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(crate::util::io_error(
                    "cannot look at the bundle's parameter file",
                    &e,
                ));
            }
        };
        if let VersionPlan::Job(job) = &plan
            && job.params == Some(openseat_types::plan::ParamDelivery::File)
            && params_there
        {
            return Err(Error::new(
                ErrorCode::ParamsInvalid,
                format!(
                    "the bundle has an entry `{}` at its top; the Hub writes the values of the \
                     parameters there. Rename or remove it",
                    openseat_types::params::FILE_NAME
                ),
            ));
        }
        // A space is a service or a job for good: its address, its
        // instances or its runs depend on it. The set of types can be
        // replaced between the creation of a space and its plan, so the
        // rule that a type keeps its kind is held here, where a plan is
        // accepted, and not only when definitions are loaded.
        let planned_kind = match &plan {
            VersionPlan::Service(_) => SpaceKind::Service,
            VersionPlan::Job(_) => SpaceKind::Job,
        };
        if planned_kind != space.kind {
            let word = |kind: SpaceKind| match kind {
                SpaceKind::Service => "service",
                SpaceKind::Job => "job",
            };
            return Err(Error::new(
                ErrorCode::PlanScriptError,
                format!(
                    "the content type `{}` now plans a {}, but the space `{}` is a {}, and a \
                     space cannot change its kind. The type's definition was replaced after the \
                     space was made. An administrator can put the earlier definition back; \
                     otherwise delete the space and deploy again",
                    space.content_type.escape_default(),
                    word(planned_kind),
                    space.name,
                    word(space.kind),
                ),
            ));
        }

        // An operator's type brings a program without the project file
        // naming one. The gate comes before the file is opened, below.
        if uploaded::is_uploaded(&plan) {
            if !named {
                self.may_put_in_service(space, by, &credential).await?;
            }
            uploaded::must_start_its_program(&space.content_type, &plan)?;
        }
        self.check_cluster_knows(&plan).await?;

        let definition = inner
            .registry
            .get(&space.content_type)
            .map(|t| t.definition_version)
            .unwrap_or_default();
        log.hub(&format!("content type {} {definition}", space.content_type));
        // A type that cannot run under a path prefix is refused where
        // every space is served under one. Only the operator can change
        // that, by the content mode.
        if let VersionPlan::Service(plan) = &plan
            && !plan.routing.path_prefix
            && inner.config.address.under_prefix()
        {
            return Err(Error::new(
                ErrorCode::PlanModeUnsupported,
                format!(
                    "the content type `{}` cannot run under a path prefix, and this server \
                     serves every space under one (`content.mode` is \"host\" or \
                     \"same-origin\"). It can be deployed only where spaces have a host name \
                     of their own: `content.mode = \"subdomain\"`",
                    space.content_type
                ),
            ));
        }
        // A setting of the project file that breaks a rule is a fault of
        // the project file; a kept one is a fault of the space's own.
        let decided = match &plan {
            VersionPlan::Service(plan) => {
                effective_settings(&project.settings(), plan, &inner.config)
            }
            VersionPlan::Job(job) => self.resolve_job(&project.settings(), &job.defaults),
        };
        // A schedule is checked where it is set, here and in the API: its
        // grammar, zone, that it fires, and the daily limit.
        let decided = decided.and_then(|settings| {
            let kind = if plan.is_job() {
                SettingsFor::Job
            } else {
                SettingsFor::Service
            };
            check_schedule(kind, &project.settings().job, &inner.config.operator_limits)?;
            Ok(settings)
        });
        let settings = decided.map_err(|mut e| {
            if e.code == ErrorCode::SettingsInvalid {
                e = if kept {
                    Error::new(
                        ErrorCode::SettingsInvalid,
                        format!(
                            "{}. This is one of the space's own settings, which this deployment \
                             keeps, and they do not go with this version: change them with \
                             `openseat settings set`, or deploy without keeping them",
                            e.message
                        ),
                    )
                } else {
                    Error::new(
                        ErrorCode::PlanInvalidProjectFile,
                        format!("{}: {}", project::FILE_NAME, e.message),
                    )
                };
            }
            e
        })?;
        // Variants are checked against the parameters of this version, and
        // against the limit, which a space over a lowered limit may keep
        // but not add to (C31).
        self.check_variants_of(&project.settings(), &space.settings, &params, &plan)?;
        // The visibility the space has once this deployment is active:
        // the first deployment applies the project file's.
        let first = space.active_version_id.is_none();
        // A move between private and open gives or takes the `viewer` role
        // from everyone: a deployer who may not do that through `PUT
        // /access` does not do it through the project file. The space keeps
        // its visibility (fail closed) and the deployment goes on.
        if first
            && let Some(asked) = project.access.visibility
            && asked != space.visibility
            && !(credential.sets_visibility && self.may_set_visibility(user, space.id, asked).await)
        {
            log.hub(&format!(
                "notice: `[access] visibility` in the project file was not applied: the \
                 account that deployed may not open the space to everyone, or close it again; \
                 the space keeps its visibility, `{}`. An owner of the space can change it \
                 under Access",
                visibility_word(space.visibility)
            ));
            project.access.visibility = None;
        }
        let visibility = match project.access.visibility {
            Some(asked) if first => asked,
            _ => space.visibility,
        };
        // A first deployment may not make its space public where the Hub
        // would refuse that through the API (C50): refused here, in the
        // plan, before anything is built or the space changes.
        if first && visibility == Visibility::Public && space.visibility != Visibility::Public {
            self.check_public().map_err(|e| {
                Error::new(
                    e.code,
                    format!(
                        "{}: `[access] visibility = \"public\"` is refused: {}",
                        project::FILE_NAME,
                        e.message
                    ),
                )
            })?;
        }
        per_user_fits(settings.identity, visibility)?;
        if let Some(asked) = project.access.visibility
            && !first
            && asked != space.visibility
        {
            log.hub(
                "notice: `[access]` in the project file differs from the space's access \
                 and is ignored; it applies only when a space is created. Use \
                 `openseat access` to change who may open the space",
            );
        }
        // What the backend's kind does not build on an image is refused
        // here, in the plan, with the cause's code (C138(10)).
        if image.is_some()
            && let Some(env_plan) = plan.environment()
        {
            inner
                .backends
                .refused_on_image(&backend, env_plan, plan.build())?;
        }
        // So is what the backend cannot build as it is installed, such as
        // Elixir with a helper of an earlier release.
        if let Some(env_plan) = plan.environment() {
            inner.backends.able_to_build(&backend, env_plan).await?;
        }
        // Last: what was found is the Hub's word, and replaces whatever the
        // plan says. The restore copies the file and compares it with this.
        self.check_program(
            space.id,
            (by, &credential),
            &backend,
            bundle_dir,
            &mut plan,
            log,
        )
        .await?;
        Ok(Planned {
            project,
            plan,
            settings,
            content_type: space.content_type.clone(),
            kind: space.kind,
            kept,
            compat_of_bundle: from_foreign,
            params,
            backend,
            moving,
            image,
        })
    }

    /// The image of a deployment to `backend` (§4, [`crate::images`]):
    /// `None` when its kind has no images. Every image id the backend
    /// reports is recorded first, so that a version refers to a row.
    async fn choose_image_for(
        &self,
        backend: &str,
        project: &ProjectFile,
        bundle_dir: &std::path::Path,
        log: &DeployLog,
    ) -> Result<Option<openseat_store::model::ImageRow>> {
        let inner = &self.inner;
        let Some(named) = inner.backends.get(backend) else {
            return Ok(None);
        };
        if named.backend.capabilities().platforms.is_empty() {
            return Ok(None);
        }
        let found = named.backend.images().await?;
        let now = self.now();
        for image in &found {
            if let Some(row) = crate::images::row_of(backend, image, now) {
                inner.store.record_image(&row).await?;
            }
        }
        let records = inner.store.images(backend).await?;
        let needs = crate::images::Needs::of_bundle(bundle_dir, &project.runtime);
        let chosen = crate::images::choose_image(
            backend,
            project.backend.image.as_deref(),
            &needs,
            &found,
            &records,
        )?;
        if let Some(row) = &chosen {
            log.hub(&format!(
                "the image `{}` ({}) is chosen: {} {} on {}",
                row.name,
                &row.image_id[..row.image_id.len().min(12)],
                row.os,
                row.os_version,
                row.arch
            ));
        }
        Ok(chosen)
    }

    /// Checks the variants of `settings` for a version with `params` and
    /// `plan`; `current` are the space's settings now.
    pub(crate) fn check_variants_of(
        &self,
        settings: &SpaceSettings,
        current: &SpaceSettings,
        params: &ParamDecls,
        plan: &VersionPlan,
    ) -> Result<()> {
        let allowed = match plan {
            VersionPlan::Job(job) => VariantsAllowed {
                publishes: job.outputs.is_some(),
                takes_params: job.params.is_some(),
            },
            VersionPlan::Service(_) => VariantsAllowed {
                publishes: false,
                takes_params: false,
            },
        };
        let config = &self.inner.config;
        check_variants(
            &settings.variants,
            &current.variants,
            params,
            allowed,
            config.runs.queue,
            &config.operator_limits,
        )?;
        // The default's and the variants' schedules share one budget (C7).
        openseat_types::settings::check_schedule_budget_over(
            settings,
            current,
            &config.operator_limits,
        )
    }

    /// Prints and records the variants that an activation added, changed
    /// and removed: their names, never their values. `by` is who activated
    /// and how: `"deployment"` or `"rollback"`.
    pub(crate) fn report_variants_change(
        &self,
        space: SpaceId,
        before: (&SpaceSettings, &ParamDecls),
        after: (&SpaceSettings, &ParamDecls),
        (actor, by): (Option<UserId>, &str),
        mut detail: serde_json::Value,
        log: Option<&DeployLog>,
    ) {
        self.report_variant_schedule_changes(space, before.0, after.0, actor, by, log);
        let (added, changed, removed) = variants_changed(before.0, before.1, after.0, after.1);
        if added.is_empty() && changed.is_empty() && removed.is_empty() {
            return;
        }
        if let Some(log) = log {
            for (what, names) in [
                ("added", &added),
                ("changed", &changed),
                ("removed", &removed),
            ] {
                if !names.is_empty() {
                    log.hub(&format!("variants {what}: {}", names.join(", ")));
                }
            }
        }
        detail["added"] = json!(added);
        detail["changed"] = json!(changed);
        detail["removed"] = json!(removed);
        self.event("variants.changed", space, actor, None, detail);
    }

    /// The name of the tree the row `environment` records: the name a
    /// claim gave it, else the key of the releases before claims (C97).
    /// Everything that uses the environment reads the name from here.
    pub(crate) async fn tree_of(&self, environment: &Environment) -> Result<String> {
        Ok(self
            .inner
            .store
            .environment_claim(environment.id)
            .await?
            .map_or_else(
                || environment.key.clone(),
                |claim| claim.tree_name(&environment.key),
            ))
    }

    /// The name of the tree the spaces of `environment` run from: the
    /// proved tree, else the current one (C149(2)).
    pub(crate) async fn served_tree_of(&self, environment: &Environment) -> Result<String> {
        Ok(self
            .inner
            .store
            .environment_claim(environment.id)
            .await?
            .map_or_else(
                || environment.key.clone(),
                |claim| claim.served_name(&environment.key),
            ))
    }

    /// Stores a new state of an environment, whoever else writes to it.
    async fn set_environment_state(
        &self,
        id: EnvironmentId,
        state: EnvironmentState,
        size: Option<i64>,
    ) -> Result<Environment> {
        let store = &self.inner.store;
        for _ in 0..CAS_ATTEMPTS {
            let Some(current) = store.environment(id).await? else {
                return Err(StoreError::NotFound.into());
            };
            let size = size.or(current.size);
            match store
                .set_environment_state(id, current.revision, state, size, self.now())
                .await
            {
                Ok(stored) => return Ok(stored),
                Err(StoreError::Conflict) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(StoreError::Conflict.into())
    }

    /// The check a deployment runs, under the environment key's lock, when
    /// it takes the environment `row` up (C129(2)). A row that the
    /// clean-up marked for removal is `building` again, so that the
    /// clean-up, which reads under the same lock whether it is still
    /// unused, leaves it; a row it deleted meanwhile is stored again, and
    /// the environment is built anew, since its files are gone.
    fn taking_up(&self, row: &Environment) -> ReplaceCheck {
        let (deployer, row) = (self.clone(), row.clone());
        ReplaceCheck::new(move || {
            let (deployer, row) = (deployer.clone(), row.clone());
            Box::pin(async move {
                let store = &deployer.inner.store;
                match store.environment(row.id).await? {
                    Some(current) if current.state == EnvironmentState::Deleting => {
                        deployer
                            .set_environment_state(row.id, EnvironmentState::Building, None)
                            .await?;
                    }
                    Some(_) => {}
                    None => {
                        let now = deployer.now();
                        let again = Environment {
                            created_at: now,
                            updated_at: now,
                            revision: 1,
                            state: EnvironmentState::Building,
                            size: None,
                            last_used_at: now,
                            ..row
                        };
                        match store.insert_environment(&again).await {
                            // Another deployment stored the key just now.
                            Ok(()) | Err(StoreError::NameTaken) => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                }
                Ok(())
            })
        })
    }

    /// The lines a deployment of the space is told about its backend
    /// ([`crate::deploy_log::backend_lines`]): the backend recorded for the
    /// space, or for a space on none yet the default, where the restore
    /// phase puts it. None for a backend that is not configured, which the
    /// restore phase refuses.
    pub fn backend_lines(&self, space: &Space) -> Vec<String> {
        let name = space
            .backend
            .clone()
            .unwrap_or_else(|| self.inner.backends.default_name().to_owned());
        self.backend_lines_of(&name, space.kind == SpaceKind::Job)
    }

    /// [`Deployer::backend_lines`] of the backend `name`; `jobs` for a
    /// space with jobs, whose runs' column counts too (R9).
    fn backend_lines_of(&self, name: &str, jobs: bool) -> Vec<String> {
        self.inner
            .backends
            .get(name)
            .map(|named| {
                crate::deploy_log::backend_lines(name, &named.backend.capabilities(), jobs)
            })
            .unwrap_or_default()
    }

    /// The restore phase: the environment is found or built.
    async fn restore(
        &self,
        space: &Space,
        planned: &Planned,
        bundle_dir: &std::path::Path,
        log: &DeployLog,
        asked: &Asked,
    ) -> Result<Restored> {
        let inner = &self.inner;
        // The space's backend is recorded before anything is prepared for
        // it there (C54): its data directory or a private environment. It
        // is the one the plan phase chose; a space recorded on another
        // meanwhile is refused with `backend.mismatch`.
        // A move's target is not recorded until its activation (C57).
        let named = match &planned.moving {
            Some(ends) => inner.backends.get(&ends.to).ok_or_else(|| {
                Error::from(openseat_exec::error::Error::Missing(ends.to.clone()))
            })?,
            None => {
                inner
                    .backends
                    .choose_for(space.id, &planned.backend)
                    .await?
            }
        };
        let backend = named.name.clone();
        let Some(env_plan) = planned.plan.environment().cloned() else {
            // A backend that lacks a protection it requires refuses here,
            // in the Restore phase, as it does for content with an
            // environment when the environment is prepared.
            match &planned.moving {
                Some(ends) => inner.backends.require_on(&ends.to)?,
                None => inner.backends.require_for(space.id).await?,
            }
            log.hub("this content needs no environment; nothing is restored");
            return Ok(Restored {
                backend,
                environment_id: None,
                spec: None,
            });
        };
        let environments = Arc::clone(&named.backend);
        // The backend that builds: asked whether the environment at the
        // key's place was built for another platform (C124(4)).
        let building = Arc::clone(&named.backend);
        let dir = bundle_dir.to_path_buf();
        let space_id = space.id;
        // Reading the lockfile and asking the tool for its version block.
        let steps = planned.plan.build().to_vec();
        let caches = environments.caches_rust();
        let cache = self.cache_for(space, &env_plan, caches, asked, log).await?;
        let cached = cache.is_some();
        // The bundle's directory is named by the bundle's id.
        let bundle = bundle_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !steps.is_empty() {
            log.hub(&format!(
                "the content type adds {} build step(s); the environment is built for this \
                 space and this bundle alone",
                steps.len()
            ));
        }
        // The commands are the operator's text. They are written here,
        // to the Hub's log; the build log and the publisher's messages
        // name a step by its number and its program.
        for (n, step) in steps.iter().enumerate() {
            tracing::info!(
                space = %space_id,
                step = n + 1,
                "build step {} of {} of the content type: `{}`",
                n + 1,
                steps.len(),
                step.command.join(" ").escape_default()
            );
        }
        // On a backend with images, inside the image chosen (§4).
        let image = planned.image.as_ref().map(crate::images::use_of);
        let spec = tokio::task::spawn_blocking(move || match (&image, cache) {
            (None, Some(cache)) => {
                openseat_exec::env::refuse_steps_for_programs(&env_plan, &steps)?;
                environments.plan_with_cache(&env_plan, &dir, space_id, cache)
            }
            (Some(image), _) => {
                environments.plan_on_image(&env_plan, &dir, space_id, &steps, &bundle, image)
            }
            (None, None) => {
                environments.plan_with_steps(&env_plan, &dir, space_id, &steps, &bundle)
            }
        })
        .await
        .map_err(|e| internal(format!("planning the environment failed: {e}")))??;
        let (kind, kind_name) = match spec.kind {
            EnvKind::PythonUvLock | EnvKind::PythonPylock => {
                (EnvironmentKind::PythonUv, "python_uv")
            }
            EnvKind::RRenv => (EnvironmentKind::RRenv, "r_renv"),
            EnvKind::RustCargo => (EnvironmentKind::RustCargo, "rust_cargo"),
            EnvKind::PrebuiltBinary => (EnvironmentKind::PrebuiltBinary, "prebuilt_binary"),
            EnvKind::ElixirMix => (EnvironmentKind::ElixirMix, "elixir_mix"),
        };
        log.hub(&format!(
            "environment {} with {}",
            &spec.key[..spec.key.len().min(12)],
            made_with(&spec)
        ));

        let now = self.now();
        // One row per key, recorded on the backend that first built it.
        // This holds only while no two configured backends can plan the
        // same key, which is true while every kind is configured at most
        // once (the key's `backend` part is the kind, C63). Before two
        // backends of one kind may share a Hub, either the backend's name
        // must be part of the key, or environments must be recorded and
        // routed per key and backend: otherwise a space on one backend
        // reuses, and retention and recovery remove, the environment of
        // another, whose content may have changed it.
        let row = match inner.store.environment_by_key(&spec.key).await? {
            // A row of a kind a newer release wrote is not built on, taken
            // up or replaced here (RS-36).
            Some(row) if !row.kind.is_known() => {
                return Err(crate::backends::environment_not_understood(&row.key));
            }
            Some(row) => row,
            None => {
                let row = Environment {
                    id: EnvironmentId::new(),
                    created_at: now,
                    updated_at: now,
                    revision: 1,
                    key: spec.key.clone(),
                    kind,
                    private_space_id: spec.private_space_id,
                    state: EnvironmentState::Building,
                    size: None,
                    last_used_at: now,
                    backend: Some(backend.clone()),
                    // The image the environment is built in, as its key has it
                    // (C81): the rows of images it refers to are kept.
                    image_id: spec.image.clone(),
                };
                match inner.store.insert_environment(&row).await {
                    Ok(()) => row,
                    // Another deployment stored the same key just now.
                    Err(StoreError::NameTaken) => inner
                        .store
                        .environment_by_key(&spec.key)
                        .await?
                        .ok_or_else(|| Error::from(StoreError::Conflict))?,
                    Err(e) => return Err(e.into()),
                }
            }
        };
        // Used from now on, so that the clean-up leaves it alone.
        inner.store.touch_environment(row.id, now).await?;
        let content_key = spec.key.clone();
        let mut spec = spec;
        let sink = {
            let log = log.clone();
            LogSink::new(move |line| log.line(LogStream::Stdout, line))
        };

        // The tree: a finished one that the row records, or a build under
        // a claim of this member (C97). Nothing is built in place, and
        // nobody looks at a directory to learn whether another member is
        // building: the row says (C69).
        let began = inner.clock.now();
        let node = NodeId(self.node_id());
        let mut told = false;
        let claimed = loop {
            // A row that the clean-up marked for removal is `building`
            // again, and one it deleted is stored again (C129(2)).
            self.taking_up(&row).run().await?;
            let current = inner.store.environment(row.id).await?;
            let tree_row = inner.store.environment_claim(row.id).await?;
            let recorded = tree_row
                .as_ref()
                .map(|claim| claim.tree_name(&content_key))
                .unwrap_or_else(|| content_key.clone());
            let was_ready = current
                .as_ref()
                .is_some_and(|row| row.state == EnvironmentState::Ready);
            let mut replaced = None;
            if was_ready {
                // The record of the tree the row names is on its backend:
                // a name the row records exists, so looking is safe.
                match building.platform_changed(&recorded) {
                    Some(false) => break Claimed::Reuse(recorded),
                    // Built for another platform: a rebuild, a new tree
                    // beside it; instances run on from the old one.
                    Some(true) => replaced = Some(recorded),
                    None => {}
                }
            }
            match inner
                .store
                .claim_environment(row.id, &node, self.now())
                .await?
            {
                EnvironmentClaimed::Yes(number) => {
                    break Claimed::Build {
                        number,
                        replaced,
                        was_ready,
                    };
                }
                EnvironmentClaimed::Held(by, number) => {
                    if !told {
                        told = true;
                        log.hub(&format!(
                            "the environment is being built under claim {number} of member \
                             {}; this deployment waits for it",
                            by.as_str()
                        ));
                    }
                    tokio::time::sleep(CLAIM_POLL).await;
                }
            }
        };
        // Made right after the claim, before anything else can fail: the
        // claim is let go also when this future is dropped, as a
        // cancelled deployment's is.
        let held = match &claimed {
            Claimed::Build {
                number, was_ready, ..
            } => Some(ClaimHeld {
                deployer: self.clone(),
                environment: row.id,
                number: *number,
                member: node.clone(),
                state: if *was_ready {
                    EnvironmentState::Ready
                } else {
                    EnvironmentState::Failed
                },
                armed: std::sync::atomic::AtomicBool::new(true),
            }),
            Claimed::Reuse(_) => None,
        };
        if let Claimed::Build { was_ready, .. } = &claimed
            && !was_ready
        {
            let state = inner.store.environment(row.id).await?.map(|row| row.state);
            if state != Some(EnvironmentState::Ready) && state != Some(EnvironmentState::Building) {
                self.set_environment_state(row.id, EnvironmentState::Building, None)
                    .await?;
            }
        }
        let tree = match &claimed {
            Claimed::Reuse(tree) => tree.clone(),
            Claimed::Build { number, .. } => {
                openseat_types::paths::tree_name(&content_key, Some(*number))
            }
        };
        spec.key = tree.clone();
        // A reused tree is taken up under the tree's lock, as before; a
        // new one is nobody else's.
        if matches!(claimed, Claimed::Reuse(_)) {
            spec.taking_up = Some(self.taking_up(&row));
        }
        let builds_with_cache = cached && matches!(claimed, Claimed::Build { .. });
        if builds_with_cache {
            self.make_room_in_cache(space_id, log).await;
        }
        let built = match &planned.moving {
            Some(ends) => {
                inner
                    .backends
                    .prepare_on(&ends.to, spec.clone(), sink)
                    .await
            }
            None => inner.backends.prepare(spec.clone(), sink).await,
        };
        let took = Duration::from_millis(inner.clock.now().saturating_sub(began));
        if builds_with_cache {
            // A failed build may have kept something too.
            self.make_room_in_cache(space_id, log).await;
        }
        // Let go of the claim when the build did not finish: the row is
        // `ready` again where it had a tree, else `failed`.
        let let_go = async |this: &Self| {
            if let Claimed::Build {
                number, was_ready, ..
            } = &claimed
            {
                let state = if *was_ready {
                    EnvironmentState::Ready
                } else {
                    EnvironmentState::Failed
                };
                let _ = inner
                    .store
                    .release_environment_claim(row.id, *number, &node, &node, state, this.now())
                    .await;
            }
            // Only after the release was awaited: a future dropped while
            // it ran still lets the claim go.
            if let Some(held) = &held {
                held.disarm();
            }
        };
        // The space may have been deleted while its environment was built:
        // the deletion made the environment's row of remains from its row
        // and may have removed the environment before this build ended.
        // What this build made is named again, so that the housekeeping
        // removes it (C131(1)).
        if spec.private_space_id.is_some()
            && inner.store.environment(row.id).await?.is_none()
            && inner.store.space(space_id).await?.is_none()
        {
            self.left_by_build(space, &backend, &spec.key).await;
            let_go(self).await;
            return Err(Error::new(
                ErrorCode::RequestNotFound,
                format!(
                    "space `{}` was deleted while its environment was built; what the build \
                     made is removed",
                    space.name
                ),
            ));
        }
        let environment = match built {
            Ok(environment) => environment,
            Err(mut error) => {
                let_go(self).await;
                if let Some(metrics) = &inner.metrics {
                    metrics.build(kind_name, "failed", took);
                }
                if error.cause() == Some(openseat_exec::env::rust_cargo::KEPT_TARGET) {
                    let hint = crate::cargo_cache::kept_target_hint(space.name.as_str());
                    log.hub(&hint);
                    error.message = format!("{}. {hint}", error.message.trim_end_matches('.'));
                    error.internal = None;
                }
                return Err(error);
            }
        };
        if environment.reused {
            Counters::add(&inner.counters.environments_reused);
            if let Some(metrics) = &inner.metrics {
                metrics.environment_reuse(kind_name);
            }
            log.hub("the environment exists already; nothing is built");
        } else {
            Counters::add(&inner.counters.environments_built);
            if let Some(metrics) = &inner.metrics {
                metrics.build(kind_name, "succeeded", took);
            }
            log.hub("the environment is built");
        }

        // The launch scripts of the content type, where its plans name
        // them. The path is the layout's: the same at build and at run.
        let env_dir = inner.layout.environment(&spec.key);
        let content_type = space.content_type.clone();
        let size = tokio::task::spawn_blocking(move || {
            install_runtime_scripts(&content_type, &env_dir)?;
            Ok::<_, Error>(tree_size(&env_dir))
        })
        .await
        .map_err(|e| internal(format!("finishing the environment failed: {e}")))
        .and_then(|done| done);
        let size = match size {
            Ok(size) => size,
            Err(error) => {
                let_go(self).await;
                return Err(error);
            }
        };
        let size = i64::try_from(size).ok().filter(|size| *size > 0);
        match &claimed {
            Claimed::Reuse(_) => {
                self.set_environment_state(row.id, EnvironmentState::Ready, size)
                    .await?;
            }
            Claimed::Build {
                number, replaced, ..
            } => {
                // One transaction: the row records the tree, the tree it
                // replaces is old, the spaces that use the environment
                // have their number raised (C97).
                let end = ClaimEnd {
                    number: *number,
                    member: &node,
                    tree: &tree,
                    replaced: replaced.as_deref(),
                    size,
                };
                let finished = inner
                    .store
                    .finish_environment_claim(row.id, &end, self.now())
                    .await;
                // The claim is ended, or it is not this member's any more.
                if matches!(finished, Ok(_) | Err(StoreError::Conflict))
                    && let Some(held) = &held
                {
                    held.disarm();
                }
                match finished {
                    Ok(_) => {}
                    // The claim is not this member's any more: the member
                    // was declared gone and cleaned (a member that was
                    // declared gone is refused by the fence earlier, so
                    // this is mostly a row that was deleted meanwhile).
                    // What this build made has a name no row records, and
                    // is removed by the holder of `retention`.
                    Err(StoreError::Conflict) => {
                        return Err(Error::new(
                            ErrorCode::DeployInterrupted,
                            "this member's claim on the environment's build ended while it \
                             was built: the member was declared gone, or the environment's row \
                             was removed",
                        ));
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(Restored {
            backend,
            environment_id: Some(row.id),
            spec: Some(spec),
        })
    }

    /// What a build made for a space deleted meanwhile (C131(1)): a row of
    /// remains names it, and the housekeeping removes it; when the row
    /// cannot be written, it is removed now (by the retention code).
    async fn left_by_build(&self, space: &Space, backend: &str, key: &str) {
        let row = openseat_store::model::Remain::new(
            space.id,
            space.name.as_str(),
            Some(backend),
            openseat_store::model::RemainKind::Environment,
            Some(key),
            self.now(),
        );
        if let Err(e) = self.inner.store.insert_remain(&row).await {
            tracing::warn!(space = %space.name, "a row of remains for the environment of a deleted space could not be written: {e}; it is removed now");
            self.discard_tree_on(backend, key).await;
        }
    }

    /// The start phase: one instance of the new version must become
    /// ready. What ran before keeps serving meanwhile, and afterwards if
    /// it does not.
    async fn start(
        &self,
        run: &mut Run,
        planned: &Planned,
        restored: &Restored,
    ) -> Result<Started> {
        let inner = &self.inner;
        // Read again: a change may have ended while this deployment built,
        // and the space may have been given away.
        let space = planned.typed(self.space_to_run(run.row.space_id).await?);
        match &planned.moving {
            // The target took the data, or prepared an empty directory.
            Some(ends) => {
                inner.backends.require_on(&ends.to)?;
                inner
                    .backends
                    .prepare_space_for_move(&ends.to, space.id)
                    .await?;
            }
            None => {
                inner.backends.require_for(space.id).await?;
                inner.backends.prepare_space(space.id).await?;
            }
        }
        // Kept settings are read here, under the space's gate, so that
        // a change that ended meanwhile is kept and not undone.
        let settings = if planned.kept {
            let mut kept = space.settings.clone();
            if planned.compat_of_bundle {
                kept.compat = planned.project.compat.clone();
            }
            kept
        } else {
            own_settings(planned)
        };
        if planned.kept {
            // Kept variants must fit the new version's parameters; they were
            // read again just now.
            self.check_variants_of(&settings, &space.settings, &planned.params, &planned.plan)?;
        }
        // The variants' values are written as their parameters' types, so
        // that every reader after this one agrees with the check.
        let settings = with_typed_variants(settings, &planned.params)?;

        // The version's number is known before the version is stored,
        // because the instance is told it. Only a deployment stores
        // versions, and this one holds the space's deploy lock.
        let versions = inner.store.list_versions(space.id).await?;
        let number = versions.iter().map(|v| v.number).max().unwrap_or(0) + 1;
        let version = Version {
            id: VersionId::new(),
            created_at: self.now(),
            space_id: space.id,
            bundle_id: run
                .row
                .bundle_id
                .ok_or_else(|| internal("the deployment has no bundle"))?,
            number,
            plan: planned.plan.clone(),
            plan_version: PLAN_VERSION,
            definition_version: String::new(),
            environment_id: restored.environment_id,
            interpreter_version: restored.interpreter_version(),
            interpreter_path: restored.interpreter_path(),
            settings: if planned.kept {
                settings.clone()
            } else {
                planned.project.settings()
            },
            params: planned.params.clone(),
            backend: Some(restored.backend.clone()),
            image_id: planned.image.as_ref().map(|row| row.image_id.clone()),
            not_understood: None,
        };
        if let VersionPlan::Job(job) = &planned.plan {
            // A job starts no instance. A document is rendered now, so
            // that a version whose render fails never becomes active; a
            // script runs only when a run is asked for.
            if !job.run_on_deploy {
                run.log
                    .hub("nothing to start: a script runs when a run is asked for");
                return Ok(Started {
                    version_id: version.id,
                    number,
                    output: None,
                    settings,
                });
            }
            let cancel = run.cancel.clone();
            let log = run.log.clone();
            let (rendered, output) = self
                .run_for(
                    &space,
                    &version,
                    RunTrigger::Deploy,
                    run.row.user_id,
                    Some(crate::runner::RenderOf {
                        deployment: run.row.id,
                        log: &log,
                        cancel: &cancel,
                    }),
                )
                .await?;
            run.row.run_id = Some(rendered.id);
            let Some(output) = output else {
                return Err(internal(
                    "the run succeeded and its output is not stored; deploy again",
                ));
            };
            run.log.hub("the render succeeded");
            return Ok(Started {
                version_id: version.id,
                number,
                output: Some(output.id),
                settings,
            });
        }
        let space = if crate::migration::applies(&planned.plan, run.row.trigger) {
            self.migrate(run, &space, &version).await?;
            self.enter(run, DeploymentState::Starting).await?;
            // Read again: it may have been given away meanwhile, or have
            // another name or address.
            planned.typed(self.space_to_run(space.id).await?)
        } else {
            space
        };
        let secrets = self.open_secrets(space.id).await?;
        let spec = self
            .spec_for_current(
                &space,
                &version,
                &version.settings,
                secrets,
                space.secrets_revision,
            )
            .await?;
        if let (Some(id), Some(tree)) = (version.environment_id, spec.environment_tree.clone()) {
            run.proves = Some((id, tree));
        }
        run.log.hub("starting one instance of the new version");

        run.hint = readiness_hint(version.plan.environment());
        let active = crate::migration::still_active(space.active_version_id.is_some());
        let limit = planned.settings.startup_timeout.as_std() + inner.config.timeouts.start_margin;
        if planned.moving.is_some() {
            // The one version whose instances start while the move holds
            // the space.
            self.allow_moved_version(space.id, version.id);
        }
        let change = inner.dispatcher.set_spec(space.id, spec, Gate::Deploy);
        let mut cancel = run.cancel.clone();
        let ended = tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => Err(cancelled()),
            ended = change.wait() => match ended {
                Ok(()) => Ok(()),
                Err(failure) => {
                    if !failure.output.is_empty() {
                        run.log.hub("the last output of the instance that did not become ready:");
                    }
                    for line in &failure.output {
                        run.log.line(LogStream::Stdout, line);
                    }
                    // A failed start is reported with the instance's own
                    // reason, where there is one.
                    let code = failure.reason.unwrap_or(match failure.code {
                        ErrorCode::SettingsNewSpecNotReady => ErrorCode::InstanceReadinessTimeout,
                        other => other,
                    });
                    let detail = json!({
                        "instance": failure.instance.as_ref().map(|i| i.to_string()),
                    });
                    return Err(Error::new(
                        code,
                        format!(
                            "the new version did not start: {} {active}",
                            crate::migration::sentence(&failure.message)
                        ),
                    )
                    .with_detail(detail));
                }
            },
            () = inner.clock.sleep(limit) => Err(Error::new(
                ErrorCode::InstanceReadinessTimeout,
                format!(
                    "the new version did not become ready in time. {active}"
                ),
            )),
        };
        if let Err(error) = ended {
            // The dispatcher still waits for the instance: take the
            // change back.
            self.resync(space.id).await;
            return Err(error);
        }
        Ok(Started {
            version_id: version.id,
            number,
            output: None,
            settings,
        })
    }

    /// A deployment by the space's owner puts its state in place (B13).
    /// A deployment from a source counts as the owner's only if the owner
    /// also set the source. One that following started never counts: its
    /// code was put in place by whoever pushed (C14).
    ///
    /// A deployment that kept the space's settings approves the version
    /// alone: the settings may be a collaborator's that the owner never
    /// saw (stage 3b).
    ///
    /// A rebuild never counts either: an administrator started it, and
    /// the owner approves again as after any deployment by someone else
    /// (stage 4, §5).
    ///
    /// The backend is approved only by the owner's first deployment of the
    /// space, whose backend the owner chose (C56): one while every
    /// deployment of the space so far was the owner's own request, with no
    /// source. A later one, or one after anyone else's, approves no
    /// backend, so that a space moved to another backend needs the
    /// owner's `approve` there. The backend approved is the one the
    /// deployment ran on, `used`, recorded for the space before anything
    /// was prepared (C54); if the space's record names another by now,
    /// no backend is approved.
    async fn record_approval(&self, row: &Deployment, kept: bool, used: &str) {
        let inner = &self.inner;
        if matches!(
            row.trigger,
            DeploymentTrigger::Follow | DeploymentTrigger::Rebuild
        ) {
            return;
        }
        let Ok(space) = self.space(row.space_id).await else {
            return;
        };
        if !space.owner.is_user(row.user_id) {
            return;
        }
        if row.source.is_some() {
            match inner.store.source(space.id).await {
                Ok(Some(source)) if space.owner.is_user(source.set_by) => {}
                _ => return,
            }
        }
        let part = if kept {
            crate::approval::Part::VersionAlone
        } else {
            crate::approval::Part::Version
        };
        let first = space.backend.as_deref() == Some(used)
            && self.only_owners_deployments(&space, row).await;
        let recorded = if first {
            crate::approval::record_first_deployment(
                &*inner.store,
                &space,
                row.user_id,
                part,
                self.now(),
            )
            .await
        } else {
            crate::approval::record(&*inner.store, &space, row.user_id, part, self.now()).await
        };
        if let Err(e) = recorded {
            tracing::warn!(space = %space.name, "the owner's approval was not recorded: {e}");
        }
    }

    /// Whether every deployment of `space` so far, `row` among them, was
    /// its owner's own request with no source: the backend the space was
    /// given was then chosen by its owner (C56). A failure to tell is a
    /// no, which approves no backend.
    async fn only_owners_deployments(&self, space: &Space, row: &Deployment) -> bool {
        const AT_MOST: u32 = 20;
        let Ok(rows) = self
            .inner
            .store
            .list_deployments(space.id, None, AT_MOST)
            .await
        else {
            return false;
        };
        rows.len() < AT_MOST as usize
            && rows.iter().all(|d| {
                d.id == row.id
                    || (space.owner.is_user(d.user_id)
                        && d.trigger == DeploymentTrigger::Request
                        && d.source.is_none())
            })
    }

    /// The activate phase: the version is stored and becomes the space's
    /// active version.
    async fn activate(
        &self,
        run: &mut Run,
        planned: &Planned,
        restored: &Restored,
        started: &Started,
    ) -> Result<Version> {
        let inner = &self.inner;
        let space_id = run.row.space_id;
        // A version stored early, for the holder's run, is not an earlier one,
        // and nor is one whose migration has not succeeded.
        let first = self
            .versions_of(space_id)
            .await?
            .iter()
            .all(|v| v.id == started.version_id);
        let definition = inner
            .registry
            .get(&run.content_type)
            .map(|t| t.definition_version)
            .unwrap_or_default();
        // A version that was stored for the holder's run of its render
        // (C102) is the one that becomes active.
        let early = inner
            .store
            .version(started.version_id)
            .await?
            .filter(|stored| stored.space_id == space_id);
        let version = match early {
            Some(stored) => stored,
            None => {
                inner
                    .store
                    .insert_version(&Version {
                        id: started.version_id,
                        created_at: self.now(),
                        space_id,
                        bundle_id: run
                            .row
                            .bundle_id
                            .ok_or_else(|| internal("the deployment has no bundle"))?,
                        number: started.number,
                        plan: planned.plan.clone(),
                        plan_version: PLAN_VERSION,
                        definition_version: definition,
                        environment_id: restored.environment_id,
                        interpreter_version: restored.interpreter_version(),
                        interpreter_path: restored.interpreter_path(),
                        settings: started.settings.clone(),
                        params: planned.params.clone(),
                        backend: Some(restored.backend.clone()),
                        image_id: planned.image.as_ref().map(|row| row.image_id.clone()),
                        not_understood: None,
                    })
                    .await?
            }
        };
        if version.number != started.number {
            // The instances were told another number than was stored.
            self.remove_early(space_id, version.id, Some(run.row.id))
                .await;
            return Err(internal(
                "the version's number changed while it was started; deploy again",
            ));
        }

        // The visibility the project file asks for, and whether the log
        // already says that a refusal kept the space's own.
        let asked = planned.project.access.visibility.filter(|_| first);
        let mut said_public = false;
        let mut said_account = false;

        let mut switched = false;
        let mut before = self.space(space_id).await?;
        let mut activated = None;
        // For a job, what an activation found by reading again did is
        // rebuilt from these (C56(7)).
        let outputs_before = if planned.plan.is_job() {
            inner.store.list_outputs(space_id).await.ok()
        } else {
            None
        };
        let mut sent_refresh = Vec::new();
        // Whether `now` shows this activation done: the space's active
        // version is this one, and, for a service's move, on its new
        // backend, which the same write sets. A job's backend record
        // follows its activation below (C56(7)).
        let shows_activated = |now: &Space| {
            now.active_version_id == Some(version.id)
                && (planned.plan.is_job()
                    || planned
                        .moving
                        .as_ref()
                        .is_none_or(|ends| now.backend.as_deref() == Some(&ends.to)))
        };
        // Who the version's settings start an instance for. These are what
        // is written, which kept settings read at the start may make other
        // than the plan's.
        let identity = started
            .settings
            .clone()
            .or(planned.plan.defaults())
            .session
            .identity
            .unwrap_or(Identity::Header);
        for attempt in 0..CAS_ATTEMPTS {
            if attempt > 0 {
                // Another member may be writing the space's row: a
                // moment, so that the tries are not all within it.
                tokio::time::sleep(std::time::Duration::from_millis(50 * attempt as u64)).await;
            }
            let mut space = self.space(space_id).await?;
            // An attempt before whose commit landed after it was read
            // again is found here, before another is tried: a commit
            // under way holds the space's row, and this read follows it
            // (stage 5, C57(4)). No job's refresh runs are made twice.
            if attempt > 0 && shows_activated(&space) {
                switched = true;
                if planned.plan.is_job() {
                    activated = Some(
                        self.activation_found(
                            space,
                            version.id,
                            &sent_refresh,
                            outputs_before.clone(),
                        )
                        .await,
                    );
                }
                break;
            }
            before = space.clone();
            space.active_version_id = Some(version.id);
            // A deployment takes the space's settings from the project
            // file, unless it keeps the space's own.
            space.settings = started.settings.clone();
            // The first deployment of a space without a type gives it one.
            if !space.has_type() {
                space.content_type.clone_from(&planned.content_type);
                space.kind = planned.kind;
            }
            if let Some(title) = &planned.project.space.title {
                space.title = Some(title.clone());
            }
            // `[access]` applies only to a space that has never served.
            // The plan's checks are made again here, each try against the
            // row it has just read: the space, the deployer's roles and
            // the Hub's protections may have changed since. A refusal
            // keeps the space's visibility and the deployment goes on.
            let mut apply = asked;
            // The check of `public` spaces (C50).
            if apply == Some(Visibility::Public)
                && space.visibility != Visibility::Public
                && let Err(e) = self.check_public()
            {
                if !std::mem::replace(&mut said_public, true) {
                    run.log.hub(&format!(
                        "{}: `[access] visibility = \"public\"` was not applied: {}; the space keeps its visibility",
                        project::FILE_NAME,
                        e.message
                    ));
                }
                apply = None;
            }
            if let Some(to) = apply
                && space.visibility != to
                && !(run.asked.sets_visibility
                    && self.may_set_visibility(run.row.user_id, space_id, to).await)
            {
                if !std::mem::replace(&mut said_account, true) {
                    run.log.hub(
                        "notice: `[access] visibility` in the project file was not applied: the \
                         account that deployed may not open the space to everyone, or close it \
                         again; the space keeps its visibility. An owner of the space can change \
                         it under Access",
                    );
                }
                apply = None;
            }
            if let Some(to) = apply {
                space.visibility = to;
            }
            // What the space keeps has to suit the settings, as the plan
            // requires of the visibility it expected.
            if let Err(e) = per_user_fits(identity, space.visibility) {
                // Nothing of the refused deployment stays, as when the
                // plan refuses it.
                let _ = inner.store.delete_version(version.id, self.now()).await;
                return Err(e);
            }
            space.updated_at = self.now();
            // For a job the version becomes active and its output current
            // in one update, with the refresh of its variants (C18).
            let stored = if planned.plan.is_job() {
                sent_refresh = self.refresh_runs(&space, &version);
                self.activate_job_with(&space, started.output, &sent_refresh)
                    .await
                    .map(|done| {
                        let stored = done.space.clone();
                        activated = Some(done);
                        stored
                    })
            } else if let Some(ends) = &planned.moving {
                // The activation and the change of the space's backend in
                // one step (C57).
                space.backend = Some(ends.to.clone());
                inner
                    .store
                    .update_space_moved(&space, &ends.from, &ends.to)
                    .await
            } else {
                inner.store.update_space(&space).await
            };
            match stored {
                Ok(_) => {
                    switched = true;
                    break;
                }
                Err(StoreError::Conflict) => {}
                // The outcome is unknown (C41): activated if the space's
                // active version is this one, and, for a service's move,
                // on its new backend, which the same write sets. A job's
                // backend record follows its activation below (C56(7)).
                Err(StoreError::Unavailable(why)) => match self.reread_space(space_id).await {
                    Some(now) if shows_activated(&now) => {
                        switched = true;
                        if planned.plan.is_job() {
                            activated = Some(
                                self.activation_found(
                                    now,
                                    version.id,
                                    &sent_refresh,
                                    outputs_before.clone(),
                                )
                                .await,
                            );
                        }
                        break;
                    }
                    Some(_) => {}
                    None => return Err(StoreError::Unavailable(why).into()),
                },
                // The store refuses a version that is not stored: it was
                // deleted before it became active.
                Err(StoreError::NotFound) if inner.store.version(version.id).await?.is_none() => {
                    return Err(internal(format!(
                        "version {} was deleted before it became active; deploy again",
                        version.number
                    )));
                }
                Err(e) => return Err(e.into()),
            }
        }
        if !switched {
            return Err(StoreError::Conflict.into());
        }
        // A script or a document: the record follows its activation, also
        // one found by a reread (C56(7)). A Hub stopped in between finishes
        // this at its next start. Its failure does not fail the activation,
        // which is stored: the move's end tries the write again (C114).
        if planned.plan.is_job()
            && let Some(ends) = &planned.moving
        {
            match inner
                .store
                .set_space_backend(space_id, &ends.from, &ends.to)
                .await
            {
                Ok(_) | Err(StoreError::Conflict) => {}
                Err(e) => tracing::warn!(
                    space = %space_id,
                    "the moved space's backend could not be recorded yet: {e}; \
                     the move's end tries again"
                ),
            }
        }
        self.report_schedule_change(
            &before,
            &before.settings.job,
            &started.settings.job,
            Some(run.row.user_id),
            "deployment",
            Some(&run.log),
        );
        // The version is active already: a store error here must not fail
        // the deployment, and costs only the event's precision.
        let before_params = match before.active_version_id {
            Some(id) => inner
                .store
                .version(id)
                .await
                .ok()
                .flatten()
                .filter(|v| v.not_understood.is_none())
                .map(|v| v.params)
                .unwrap_or_default(),
            None => ParamDecls::default(),
        };
        self.report_variants_change(
            space_id,
            (&before.settings, &before_params),
            (&started.settings, &planned.params),
            (Some(run.row.user_id), "deployment"),
            json!({ "deployment": run.row.id.to_string() }),
            Some(&run.log),
        );
        if let Some(activated) = &activated {
            self.after_activation(
                activated,
                Some(run.row.user_id),
                &json!({ "deployment": run.row.id.to_string() }),
            )
            .await;
        }
        if let Some(environment) = restored.environment_id {
            inner
                .store
                .touch_environment(environment, self.now())
                .await?;
        }
        if planned.plan.is_job() {
            self.refresh_output(space_id).await?;
            if let Some(output) = started.output {
                self.event(
                    "output.published",
                    space_id,
                    Some(run.row.user_id),
                    None,
                    json!({ "output": output.to_string(), "version": version.number }),
                );
            }
        }
        self.event(
            "version.activated",
            space_id,
            Some(run.row.user_id),
            None,
            json!({
                "version": version.number,
                "deployment": run.row.id.to_string(),
            }),
        );
        self.binary_in_service("binary.deployed", &version, run.row.user_id, &run.asked);
        Ok(version)
    }

    /// Ends a deployment that nothing drives (the start, the
    /// housekeeping) by what is active (stage 5, C57(4)): one whose version
    /// is the space's active version did activate it, and is recorded as
    /// succeeded, with a note that its end was written late; any other is
    /// failed as interrupted. How it was ended now, if it was.
    async fn end_undriven(&self, row: Deployment) -> Result<Option<DeploymentState>> {
        let active = match row.version_id {
            Some(version) => self
                .inner
                .store
                .space(row.space_id)
                .await?
                .is_some_and(|space| space.active_version_id == Some(version)),
            None => false,
        };
        Ok(if active {
            self.mark_succeeded_late(row)
                .await?
                .then_some(DeploymentState::Succeeded)
        } else {
            self.mark_interrupted(row)
                .await?
                .then_some(DeploymentState::Failed)
        })
    }

    /// Records as succeeded a deployment whose version is active but whose
    /// end was not written by what drove it.
    async fn mark_succeeded_late(&self, row: Deployment) -> Result<bool> {
        let inner = &self.inner;
        let expected = row.state;
        let mut last = row.clone();
        last.state = DeploymentState::Succeeded;
        last.error_code = None;
        last.fault = None;
        last.updated_at = self.now();
        last.finished_at = Some(last.updated_at);
        // The end proves the tree as the end of a live deployment does,
        // under the same rule (C150(6)). What the deployment ran from is not
        // known after the crash. The environment's current tree is taken
        // only when the environment was not built again after the version
        // was made: a rebuild by another space since then made a tree that
        // this deployment never ran from, and the end is written without a
        // proof (C152). A space's own rebuild finishes before its version
        // is made, so it still proves.
        let proves = match row.version_id {
            Some(version) => match inner.store.version(version).await? {
                Some(version)
                    if version.not_understood.is_none() && version.plan.service().is_some() =>
                {
                    match version.environment_id {
                        Some(id) => match inner.store.environment(id).await? {
                            Some(environment) if environment.updated_at <= version.created_at => {
                                Some((id, self.tree_of(&environment).await?))
                            }
                            _ => None,
                        },
                        None => None,
                    }
                }
                _ => None,
            },
            None => None,
        };
        let written = self
            .store_deployment_end(
                &last,
                expected,
                proves
                    .as_ref()
                    .map(|(environment, tree)| openseat_store::model::Proves {
                        environment: *environment,
                        tree,
                    })
                    .as_ref(),
            )
            .await;
        match written {
            Ok(_) => {}
            Err(StoreError::Conflict) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        // What this start tried and could not write whole is noted
        // there (C127(1)).
        let _ = self.write_end_of(&last, None, false, true).await;
        Ok(true)
    }

    /// Whether the event that says the deployment `row` ended, as the
    /// row says it ended, is stored (stage 5, C125(2), C130(2)): the
    /// fact that every node reads. The deployment and the kind of the
    /// event are the key, not the event's id: any event of that kind
    /// that names the deployment counts, whoever stored it.
    async fn end_event_stored(&self, row: &Deployment) -> Result<bool> {
        let kind = format!("deployment.{}", row.state.as_str());
        Ok(self.inner.store.end_event_stored(row.id, &kind).await?)
    }

    /// Stores the event that says the deployment `row` ended, unless
    /// one is stored (C125(2), C130(2)). Whether this call stored it:
    /// of two writers at once, on one node or two, one is answered
    /// `true`. It is written to the store here, with an answer, and not
    /// put on the queue of events: the queue may drop it, and this
    /// event is what says to every node that the end is written. Its id
    /// is of the time it is written, so that it comes last in the list
    /// of events and whoever follows the list gets it. The sink gets a
    /// copy, for a sink that is not the store's queue.
    async fn store_end_event(
        &self,
        row: &Deployment,
        kind: &str,
        actor: Option<UserId>,
        reason: Option<ErrorCode>,
        detail: serde_json::Value,
    ) -> Result<bool> {
        let mut event = Event::new(kind, self.now())
            .space(row.space_id)
            .detail(detail);
        if let Some(actor) = actor {
            event = event.actor(actor, None);
        }
        if let Some(reason) = reason {
            event = event.reason(reason);
        }
        let stored = self.inner.store.insert_end_event(row.id, &event).await?;
        if stored {
            self.inner.events.record_stored(event);
        }
        Ok(stored)
    }

    /// What follows the row of a deployment recorded as succeeded late:
    /// its event, the end of its log, and a wake of the jobs. In this
    /// order (stage 5, C122(1), C127): the Hub's line about the late
    /// end and the mark in the log, the event, the log's result, which
    /// is what says that the end is written here. `log`, `late`,
    /// `stored`, what stops the end and the answer are as for
    /// [`Deployer::write_interrupted`].
    async fn write_succeeded_late(
        &self,
        row: &Deployment,
        log: Option<&DeployLog>,
        late: bool,
        stored: bool,
    ) -> bool {
        let inner = &self.inner;
        if let Some(log) = log
            && !late
        {
            log.hub(
                "the version of this deployment is active; its end was written late, from \
                 the stored record",
            );
            if !stored && !log.end_begun().await {
                inner.logs.close(row.id);
                return false;
            }
        }
        if !stored
            && let Err(e) = self
                .store_end_event(
                    row,
                    "deployment.succeeded",
                    Some(row.user_id),
                    None,
                    json!({ "deployment": row.id.to_string(), "written_late": true }),
                )
                .await
        {
            tracing::warn!(
                deployment = %row.id,
                "the event of a deployment's end could not be stored; the end is written \
                 again later: {}",
                e.message
            );
            inner.logs.close(row.id);
            return false;
        }
        let written = match log {
            Some(log) => log.result(ApiState::Succeeded, None).await,
            None => true,
        };
        inner.logs.close(row.id);
        inner.jobs.wake.notify_one();
        written
    }

    /// What follows the row of a deployment that its task ended as
    /// `failed` with its own error or as `cancelled`, when the task did
    /// not write the end (C137(1)). The row has the code, not the
    /// message: the event and the log's result say that the end was
    /// written late, with the code the row has and the phase the log
    /// shows as failed. Order and arguments are those of
    /// [`Deployer::write_succeeded_late`].
    async fn write_ended_late(
        &self,
        row: &Deployment,
        cut: Option<(Phase, bool)>,
        log: Option<&DeployLog>,
        late: bool,
        stored: bool,
    ) -> bool {
        let inner = &self.inner;
        let (state, kind) = match row.state {
            DeploymentState::Cancelled => (ApiState::Cancelled, "deployment.cancelled"),
            _ => (ApiState::Failed, "deployment.failed"),
        };
        let code = row.error_code.unwrap_or(ErrorCode::DeployInterrupted);
        let error = Error::new(
            code,
            "the end of this deployment was written late; the message of its error was not kept",
        );
        let mut body = ErrorBody::from(error);
        if row.state == DeploymentState::Failed
            && let Some((phase, true)) = cut
        {
            body = body.phase(phase);
        }
        if let Some(log) = log
            && !late
        {
            log.hub("the end of this deployment was written late, from the stored record");
            if !stored && !log.end_begun().await {
                inner.logs.close(row.id);
                return false;
            }
        }
        if !stored
            && let Err(e) = self
                .store_end_event(
                    row,
                    kind,
                    Some(row.user_id),
                    row.error_code,
                    json!({ "deployment": row.id.to_string(), "written_late": true }),
                )
                .await
        {
            tracing::warn!(
                deployment = %row.id,
                "the event of a deployment's end could not be stored; the end is written \
                 again later: {}",
                e.message
            );
            inner.logs.close(row.id);
            return false;
        }
        let written = match log {
            Some(log) => {
                let error = (row.state == DeploymentState::Failed).then_some(body);
                log.result(state, error).await
            }
            None => true,
        };
        inner.logs.close(row.id);
        inner.jobs.wake.notify_one();
        written
    }

    /// Whether a deployment that has the space's lock may begin: the space
    /// has the owner it was allowed under, and the account may still deploy
    /// there. The deployment was allowed before a fetch or a wait of any
    /// length, in which the space may move and a rule may go.
    async fn still_allowed(&self, owner: Owner, space: SpaceId, user: UserId) -> Result<()> {
        let now = self.space_to_run(space).await?;
        crate::owned_by(owner, &now)?;
        let answer = match self.inner.may_deploy.get() {
            Some(check) => check.may_still_deploy(user, space).await,
            None => None,
        };
        match answer {
            Some(true) => Ok(()),
            Some(false) => Err(Error::new(
                ErrorCode::AuthForbidden,
                "the account that asked for this deployment lost the permission `space.deploy` \
                 in the space before the deployment began. Ask an administrator of the space for \
                 a role that has it",
            )),
            None => Err(Error::new(
                ErrorCode::AuthForbidden,
                "the Hub could not find out whether the account that asked for this deployment \
                 may still deploy to the space. Try again",
            )),
        }
    }

    /// Ends a deployment that has the space's lock and is refused before
    /// its log is opened and its task started: the lock is given back, and
    /// the one event of its end says why. It is no failed try of a followed
    /// commit. A row that cannot be ended here is one that nothing drives,
    /// which the housekeeping ends.
    async fn end_before_it_begins(&self, row: Deployment, why: &Error) {
        let expected = row.state;
        let mut last = row;
        last.state = DeploymentState::Failed;
        last.error_code = Some(why.code);
        last.fault = Some(why.fault);
        last.updated_at = self.now();
        last.finished_at = Some(last.updated_at);
        let ended = match self.store_deployment_end(&last, expected, None).await {
            Ok(()) => {
                let detail = json!({ "deployment": last.id.to_string(), "message": why.message });
                let user = Some(last.user_id);
                self.store_end_event(&last, "deployment.failed", user, Some(why.code), detail)
                    .await
                    .map(|_| ())
            }
            Err(e) => Err(e.into()),
        };
        if let Err(e) = ended {
            tracing::warn!(
                deployment = %last.id,
                "the end of a refused deployment could not be written; it is written later: {}",
                e.message
            );
        }
        self.inner.jobs.wake.notify_one();
    }

    async fn mark_interrupted(&self, row: Deployment) -> Result<bool> {
        let error = interrupted();
        let expected = row.state;
        let mut last = row.clone();
        last.state = DeploymentState::Failed;
        last.error_code = Some(error.code);
        last.fault = Some(error.fault);
        last.updated_at = self.now();
        last.finished_at = Some(last.updated_at);
        match self.store_deployment_end(&last, expected, None).await {
            Ok(_) => {}
            Err(StoreError::Conflict) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        // What this start tried and could not write whole is noted
        // there, and its event is not written a second time (C127(1)).
        let _ = self.write_end_of(&last, Some(expected), false, true).await;
        Ok(true)
    }

    /// What follows the row of a deployment failed as interrupted while
    /// it was in the phase `phase`: its event, the failed try of a
    /// followed commit, and the failed phase and the result in its log.
    ///
    /// The event is the fact that every node reads (stage 5, C125(2),
    /// C130(2)): the store takes one event of an end for a deployment,
    /// whoever writes it and however often. `stored` says that it is
    /// there already, as when the janitor of another node wrote it and
    /// this node holds the log: then only the log is written. `log` is
    /// `None` where this node has no log of the deployment and makes
    /// none: then only the database is written.
    ///
    /// In this order (C122(1), C127, C130(3)): the failed phase, unless
    /// the log says already that it failed (`phase_written`, C130(5)),
    /// and then the mark, the line [`crate::deploy_log::END_BEGUN`], in
    /// the log; the event of the end; the failed try; the log's result,
    /// which is what says that the end is written here. The failed try
    /// is part of what the stored event marks as done: the writer whose
    /// event the store took records it, and no other does, so two
    /// writers at once record one try. A writer cut between the event
    /// and the try loses the try, and the commit is then tried once
    /// more than it would have been. A process cut before the result
    /// leaves a log that ends with the mark, and the next writer adds
    /// the result; `late` says that this is such a repeat: the phase
    /// and the mark are there, and the event, if it is not stored yet,
    /// says `written_late`.
    ///
    /// Two things stop the end before its result: a mark that the log
    /// did not take, and then nothing else is written; and an event
    /// that the store did not take. The log stays on its mark then. An
    /// event of another kind that the queue dropped does not stop it
    /// (C130(4)): it is logged. Whether all that was asked is written:
    /// the result where there is a log, the event where there is none.
    #[allow(clippy::too_many_arguments)]
    async fn write_interrupted(
        &self,
        row: &Deployment,
        phase: Option<Phase>,
        phase_written: bool,
        error: &Error,
        log: Option<&DeployLog>,
        late: bool,
        stored: bool,
    ) -> bool {
        let inner = &self.inner;
        let mut body = ErrorBody::from(error.clone());
        if let Some(phase) = phase {
            body = body.phase(phase);
        }
        if let Some(log) = log
            && !late
        {
            if let Some(phase) = body.phase
                && !phase_written
            {
                log.phase(phase, PhaseStatus::Failed, None);
            }
            if !stored && !log.end_begun().await {
                inner.logs.close(row.id);
                return false;
            }
        }
        if !stored {
            let mut detail = json!({ "deployment": row.id.to_string() });
            if late {
                detail["written_late"] = json!(true);
            }
            let stored = self
                .store_end_event(
                    row,
                    "deployment.failed",
                    None,
                    Some(ErrorCode::DeployInterrupted),
                    detail,
                )
                .await;
            match stored {
                Ok(true) => {
                    // A deployment from a source counts as a failed try
                    // of its commit, as any other: following records
                    // it, and gives the commit up after its third try.
                    self.source_deployment_failed(row, error).await;
                    if !inner.events.flush().await {
                        tracing::warn!(
                            deployment = %row.id,
                            "an event was dropped while the end of a deployment was written; \
                             the end itself is stored"
                        );
                    }
                }
                // Another writer stored it between the question and now:
                // the failed try is that writer's.
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(
                        deployment = %row.id,
                        "the event of a deployment's end could not be stored; the end is \
                         written again later: {}",
                        e.message
                    );
                    inner.logs.close(row.id);
                    return false;
                }
            }
        }
        let written = match log {
            Some(log) => log.result(ApiState::Failed, Some(body)).await,
            None => true,
        };
        inner.logs.close(row.id);
        written
    }

    /// Writes the end of each deployment that the join of this process
    /// ended in the database (stage 5, C120(3)): a start that succeeds
    /// the earlier process of its node, or on SQLite cleans the rows left
    /// behind, ends their deployments in the joining transaction, so
    /// [`Deployer::recover`] finds them finished. Each gets here what the
    /// recovery writes for a deployment it ends itself: for one failed as
    /// interrupted, the failed phase and the result in its log, the event
    /// `deployment.failed`, the failed try of a followed commit, and the
    /// removal of what a cut-off resolution left; for one whose version
    /// is active, the note and the result in its log and the event
    /// `deployment.succeeded` with `written_late`.
    ///
    /// The list is a help and no more (C121(1)): it carries the state
    /// each deployment was in, and names one that was cut before its log
    /// had a file. [`Deployer::recover`] finds every other end that is
    /// owed by asking the logs, so a list that was lost loses nothing.
    /// An end is written only where the log has no result, so giving a
    /// list twice writes nothing twice. The result is the last thing
    /// written (C122(1)): a start cut before it leaves the end owed. An end that cannot be written is
    /// logged and the next is written. Call it at start, before
    /// [`Deployer::recover`]. The deployments written.
    pub async fn write_ends(
        &self,
        ended: &[openseat_store::model::EndedDeployment],
    ) -> Vec<DeploymentId> {
        let mut written = Vec::new();
        for end in ended {
            match self.write_end(end.id, Some(end.was), None, false).await {
                Ok(true) => {
                    written.push(end.id);
                    self.notify_swept_end(end.id).await;
                }
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    deployment = %end.id,
                    "the end of a deployment that was cut could not be written; the next start \
                     tries again: {}",
                    e.message
                ),
            }
        }
        written
    }

    /// Writes the end of every deployment that is ended in the database
    /// and whose log has no result (stage 5, C121(1)): one that a join
    /// ended with the member that drove it, at this start or at one
    /// before that was refused or killed before it wrote the end, or that
    /// another member ended. The logs are asked, not a list in memory:
    /// each log file of this data directory whose last record is not the
    /// result names a deployment; where its row is `failed` with
    /// `deploy.interrupted`, or `succeeded`, and is this start's work
    /// ([`Earlier::takes`]), it gets what [`Deployer::write_ends`] writes.
    /// The result in the log is what is asked, and it is written last
    /// (C122(1)): an end is written again only where a start was cut
    /// between the event and the result, or the log did not take the
    /// result. An end that cannot be written is logged and the next is
    /// written. The deployments written.
    async fn write_owed_ends(
        &self,
        earlier: &Earlier,
        open: Vec<DeploymentId>,
    ) -> Vec<DeploymentId> {
        let mut written = Vec::new();
        for id in open {
            match self.write_end(id, None, Some(earlier), false).await {
                Ok(true) => {
                    written.push(id);
                    self.notify_swept_end(id).await;
                }
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    deployment = %id,
                    "the end of a deployment that was cut could not be written; the next start \
                     tries again: {}",
                    e.message
                ),
            }
        }
        written
    }

    /// The deployments whose log has no result, and those whose result a
    /// note holds. Read at a start BEFORE the members, with the rest of
    /// the work it judges (C129(2), C149(6)): a member that joins after
    /// the reading has none of it, and its work is not ended here.
    async fn logs_without_result(&self) -> Vec<DeploymentId> {
        let inner = &self.inner;
        let dir = inner.layout.deployment_logs();
        let notes = inner.logs.notes_dir();
        let open = tokio::task::spawn_blocking(move || {
            let mut open = Vec::new();
            for path in read_dir(&dir) {
                let id = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".log"))
                    .and_then(|name| name.parse::<DeploymentId>().ok());
                if let Some(id) = id
                    && !crate::deploy_log::ends_with_result(&path)
                {
                    open.push(id);
                }
            }
            open
        })
        .await
        .unwrap_or_default();
        // The notes of results the log did not take are in the node's
        // runtime directory (C135(1)).
        let mut open = open;
        open.extend(crate::deploy_log::noted_in(notes).await);
        open.sort();
        open.dedup();
        open
    }

    /// Writes the ends that are owed to the deployments of the ended
    /// member `member`, for the janitor (stage 5, C125(2)): each one
    /// stored with that member that is failed as interrupted gets what
    /// [`Deployer::write_end`] writes. The rows are asked, not a list
    /// that one pass of the janitor remembers: a janitor that was
    /// killed after its cleaning committed, or never got the answer,
    /// left the ends owed, and the next pass of any janitor finds them.
    /// The deployments whose end was written now, and whether none is
    /// left owed that this node can write.
    pub(crate) async fn write_ends_of(&self, member: &NodeId) -> (Vec<DeploymentId>, bool) {
        let rows = match self.inner.store.interrupted_deployments_of(member).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(
                    member = %member.as_str(),
                    "the deployments that a cleaning failed could not be read: {e}"
                );
                return (Vec::new(), false);
            }
        };
        let mut written = Vec::new();
        let mut all = true;
        for row in rows {
            match self.write_end(row.id, None, None, true).await {
                Ok(true) => {
                    written.push(row.id);
                    self.notify_swept_end(row.id).await;
                }
                Ok(false) => {}
                Err(e) => {
                    all = false;
                    tracing::warn!(
                        deployment = %row.id,
                        "the end of a deployment of a member that is gone could not be \
                         written; the janitor tries again: {}",
                        e.message
                    );
                }
            }
        }
        (written, all)
    }

    /// Writes the end of the deployment `id` if it is owed: the row is
    /// `succeeded`, or `failed` with `deploy.interrupted`, no task of
    /// this process drives it, and its log has no result. `was` is the
    /// state it was cut in, where that is known; else the phase is the
    /// one its log says began last and did not succeed. With `earlier`,
    /// only for a row that is this start's work. Whether anything of
    /// the end was written.
    ///
    /// This is the one writer of an end that what drove the deployment
    /// did not write (stage 5, C125(2)): a start calls it for its own
    /// node's deployments, and the janitor for those of a member that
    /// is gone. An end has two parts, and each is asked for by itself:
    ///
    /// *   In the database, the event `deployment.failed` or
    ///     `deployment.succeeded` and, after it, the failed try of a
    ///     followed commit (recorded once the event is stored, as the
    ///     order below says). Whether it is written is asked of the
    ///     database, which every node reads: the store takes one
    ///     event of an end for a deployment (C130(2)). Two writers at
    ///     once, on one node or two, store one event, and the one
    ///     whose event it is records the failed try.
    /// *   In the log, the failed phase and the result. Whether it is
    ///     written is asked of the log's file.
    ///
    /// The janitor (`janitor`) writes the log only where the file is in
    /// this node's log directory, and makes no file: without a shared
    /// data directory the log is on the node that drove the deployment,
    /// and that node writes it at its next start, with no second event
    /// since the event is stored. A start makes the file when it is not
    /// there. A log that has its result is an end that is written: the
    /// result is written last.
    ///
    /// The order is (C122(1), C127, C130(3)): the failed phase and the
    /// mark in the log, the event, the failed try, then the log's result. A
    /// start cut before the result leaves the end owed; the log ends
    /// with the mark then, and the next writer adds the result. It
    /// writes the event only if the event is not stored, and its detail
    /// says `written_late` then.
    ///
    /// An error when the row, the events or the log could not be read
    /// or opened: nothing was written then, so that a later try writes
    /// the whole end. An error also when the end could not be written
    /// whole (C122(2), C127): the mark, the event or the result was
    /// refused. A start does not try that end again in the same
    /// process; a later start does. The janitor tries again after a
    /// while, and for it that memory is not asked.
    async fn write_end(
        &self,
        id: DeploymentId,
        was: Option<DeploymentState>,
        earlier: Option<&Earlier>,
        janitor: bool,
    ) -> Result<bool> {
        let inner = &self.inner;
        if locked(&inner.running).contains_key(&id) {
            return Ok(false);
        }
        let Some(row) = inner.store.deployment(id).await? else {
            return Ok(false);
        };
        if earlier.is_some_and(|earlier| !earlier.takes(&row.node_id)) {
            return Ok(false);
        }
        if !janitor && inner.logs.unended(id) {
            // This process tried this end and it was not written whole:
            // a later start tries again, not this one.
            return Ok(false);
        }
        // The task stored the end and the log did not take the result.
        // The result alone is added, and no second event (C132(1)).
        if let Some(written) = self.write_noted_result(&row).await? {
            return Ok(written);
        }
        self.write_end_of(&row, was, janitor, false).await
    }

    /// Writes the result the task noted, and nothing else. `Ok(None)`
    /// when the task left no note. `Ok(Some(false))` when the log already
    /// has its result. `Ok(Some(true))` when the result was added now.
    async fn write_noted_result(&self, row: &Deployment) -> Result<Option<bool>> {
        if !row.state.is_terminal() {
            return Ok(None);
        }
        let owed = match self.inner.logs.owed_result(row.id).await {
            Ok(Some(result)) => result,
            Ok(None) => return Ok(None),
            // A note that is not a note (a cut that left it short, or a
            // file that is none of ours) must not stop the end of its
            // deployment at every start: it is set aside, and the end is
            // written as for a deployment that has none (C135(2)).
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                tracing::warn!(
                    deployment = %row.id,
                    "the note of a result the log did not take is not readable and is removed: {e}"
                );
                self.inner.logs.clear_owed_result(row.id).await;
                return Ok(None);
            }
            Err(e) => {
                return Err(crate::util::io_error(
                    "cannot read the note of a result the log did not take",
                    &e,
                ));
            }
        };
        let id = row.id;
        let end = self.inner.logs.end(id).await;
        if end == LogEnd::NotRead {
            return Err(internal("the end of the deployment log could not be read"));
        }
        if end == LogEnd::Result {
            self.inner.logs.clear_owed_result(id).await;
            return Ok(Some(false));
        }
        let log = self.inner.logs.open(id).await?;
        let Some(lock) = self.lock_end(id).await? else {
            self.inner.logs.close(id);
            return Err(internal("the deployment log could not be locked"));
        };
        let end = self.inner.logs.end(id).await;
        if end == LogEnd::NotRead {
            release(Some(lock)).await;
            self.inner.logs.close(id);
            return Err(internal("the end of the deployment log could not be read"));
        }
        if end == LogEnd::Result {
            release(Some(lock)).await;
            self.inner.logs.close(id);
            self.inner.logs.clear_owed_result(id).await;
            return Ok(Some(false));
        }
        // What the task's own end would have written before its result
        // (C135(3)): the phase that failed, if the log does not have it,
        // and the mark. Both were refused with the result, or never tried.
        let cut = tokio::task::spawn_blocking({
            let path = self.inner.logs.path(id);
            move || crate::deploy_log::phase_cut(&path)
        })
        .await
        .unwrap_or_default();
        if let Some(phase) = owed.error.as_ref().and_then(|body| body.phase)
            && !cut.is_some_and(|(name, failed)| failed && name == phase)
        {
            log.phase(phase, PhaseStatus::Failed, None);
        }
        if !log.end_begun().await {
            release(Some(lock)).await;
            self.inner.logs.close(id);
            return Err(internal(
                "the log did not take the mark of the end of a deployment that was noted",
            ));
        }
        let written = log.result(owed.state, owed.error).await;
        release(Some(lock)).await;
        self.inner.logs.close(id);
        if !written {
            return Err(internal(
                "the log did not take the result of a deployment that was noted",
            ));
        }
        self.inner.logs.clear_owed_result(id).await;
        Ok(Some(true))
    }

    /// The work of [`Deployer::write_end`] for the row `row`, which no
    /// task of this process drives. Also what follows a row that this
    /// process ended itself (`ended_here`): then an end is written also
    /// where the log cannot be opened, in the database alone, as nothing
    /// else would write it.
    ///
    /// The log's end is read and written under the lock of its file
    /// (stage 5, C130(3)): with a shared data directory a start and the
    /// janitor of another node may both come here for one deployment.
    /// The second waits, reads the end again, and finds what the first
    /// wrote. A writer that cannot get the lock writes nothing now.
    ///
    /// A log that went away between the look at it and the lock on it
    /// is looked at again, once: the decision whether the log is here,
    /// and with it whose file is locked, is made again, and nothing is
    /// appended to a file that no lock holds (C134(2)).
    async fn write_end_of(
        &self,
        row: &Deployment,
        was: Option<DeploymentState>,
        janitor: bool,
        ended_here: bool,
    ) -> Result<bool> {
        for _ in 0..2 {
            if let Some(written) = self.write_end_once(row, was, janitor, ended_here).await? {
                return Ok(written);
            }
        }
        // Nothing was written; the same process does not ask again at
        // its next start, a later one does (C137(3)).
        self.inner.logs.note_unended(row.id);
        Err(internal(
            "the deployment log went away while its end was written; a later try asks again",
        ))
    }

    /// One look and one write of [`Deployer::write_end_of`]. `Ok(None)`
    /// when the log went away before it could be locked.
    async fn write_end_once(
        &self,
        row: &Deployment,
        was: Option<DeploymentState>,
        janitor: bool,
        ended_here: bool,
    ) -> Result<Option<bool>> {
        let inner = &self.inner;
        let id = row.id;
        let interrupted_row = match row.state {
            DeploymentState::Succeeded => false,
            DeploymentState::Failed if row.error_code == Some(ErrorCode::DeployInterrupted) => true,
            // A row the task ended with its own failure or a cancel: the
            // task writes that end. Where it did not (it left the end
            // owed after an unreadable row, C134(1), or was cut between
            // the row and the event), a later writer writes it late, from
            // what the row says (C137(1)).
            DeploymentState::Failed | DeploymentState::Cancelled => false,
            // Not ended: what ends it writes its end.
            _ => return Ok(Some(false)),
        };
        let mut end = inner.logs.end(id).await;
        if end == LogEnd::Result {
            return Ok(Some(false));
        }
        if end == LogEnd::NotRead {
            // The log may end with its result (C128(3)): nothing is
            // written, and a later try asks again.
            return Err(internal("the end of the deployment log could not be read"));
        }
        let Some(here) = inner.logs.is_here(id).await else {
            return Err(internal("the deployment log could not be read"));
        };
        let cut_of = |path: std::path::PathBuf| async move {
            tokio::task::spawn_blocking(move || crate::deploy_log::phase_cut(&path))
                .await
                .map_err(|e| internal(format!("the deployment log could not be read: {e}")))
        };
        let mut cut = cut_of(inner.logs.path(id)).await?;
        // The fact that every node reads.
        let mut stored = self.end_event_stored(row).await?;
        if stored && !here {
            // The database has the end, and no log here waits for one.
            // A start that was given the deployment by its join makes
            // the log only together with the event.
            return Ok(Some(false));
        }
        // The log is opened before anything is written: an end whose log
        // cannot be opened is not written in part.
        let mut log = None;
        let mut lock = None;
        if here || !janitor {
            if !here {
                // A start makes the file, and the lock is on the file.
                match inner.logs.open(id).await {
                    Ok(made) => log = Some(made),
                    Err(_) if ended_here => {}
                    Err(e) => return Err(e),
                }
            }
            if here || log.is_some() {
                lock = self.lock_end(id).await?;
                if lock.is_none() {
                    // The file went away between the look (or the making
                    // of it) and the lock (C134(2), C137(2)). Nothing is
                    // appended to a file that no lock holds: the look is
                    // made again.
                    inner.logs.close(id);
                    return Ok(None);
                }
            }
            if here {
                // Opened under the lock: it counts what is in the file
                // now.
                match inner.logs.open(id).await {
                    Ok(opened) => log = Some(opened),
                    Err(_) if ended_here => {}
                    Err(e) => {
                        release(lock).await;
                        return Err(e);
                    }
                }
            }
        }
        if lock.is_some() {
            // Another writer may have held the lock until now: what it
            // wrote is read, not what was there before.
            let again = async {
                let end = inner.logs.end(id).await;
                if end == LogEnd::NotRead {
                    return Err(internal("the end of the deployment log could not be read"));
                }
                let cut = cut_of(inner.logs.path(id)).await?;
                Ok((end, cut, self.end_event_stored(row).await?))
            };
            match again.await {
                Ok(again) => (end, cut, stored) = again,
                Err(e) => {
                    release(lock).await;
                    return Err(e);
                }
            }
            if end == LogEnd::Result {
                release(lock).await;
                inner.logs.close(id);
                return Ok(Some(false));
            }
        }
        // A writer that was cut after the mark may have stored the
        // event. If it did not, this one says that it writes it late.
        let late = end == LogEnd::Begun;
        let written = if interrupted_row {
            let (phase, phase_written) = match (was, cut) {
                (Some(was), cut) => {
                    let phase = api_state(was).phase();
                    (
                        phase,
                        cut.is_some_and(|(name, failed)| failed && Some(name) == phase),
                    )
                }
                (None, Some((name, failed))) => (Some(name), failed),
                (None, None) => (None, false),
            };
            self.write_interrupted(
                row,
                phase,
                phase_written,
                &interrupted(),
                log.as_ref(),
                late,
                stored,
            )
            .await
        } else if row.state == DeploymentState::Succeeded {
            self.write_succeeded_late(row, log.as_ref(), late, stored)
                .await
        } else {
            self.write_ended_late(row, cut, log.as_ref(), late, stored)
                .await
        };
        release(lock).await;
        if interrupted_row && !ended_here && row.foreign_bundle_id.is_some() {
            self.discard_resolution_of(row.id, row.space_id).await;
        }
        if !written {
            inner.logs.note_unended(id);
            return Err(internal(
                "the end of the deployment could not be written whole: the log did not take \
                 the mark or the result, or the event could not be stored",
            ));
        }
        Ok(Some(true))
    }

    /// Lets go of the claims on builds that members whose work this start
    /// takes held (C97, C116(2)): the process that made them has ended,
    /// so nothing is being built. The tree such a build was making,
    /// `<key>.<number>`, is removed on its backend; a row that has a tree
    /// is `ready` again, one without is `failed`. How many were let go.
    async fn release_earlier_builds(
        &self,
        earlier: &Earlier,
        held: Vec<(EnvironmentId, NodeId, i64)>,
    ) -> Result<usize> {
        let inner = &self.inner;
        let mut released = 0;
        let me = NodeId(self.node_id());
        for (id, by, number) in held {
            if !earlier.takes(by.as_str()) {
                continue;
            }
            let Some(row) = inner.store.environment(id).await? else {
                continue;
            };
            // A row of a kind a newer release wrote is that release's: its
            // claim is not let go and its tree is not removed here.
            if !row.kind.is_known() {
                continue;
            }
            let had_tree = row.state == EnvironmentState::Ready
                || inner
                    .store
                    .environment_claim(id)
                    .await?
                    .is_some_and(|claim| claim.tree.is_some());
            let state = if had_tree {
                EnvironmentState::Ready
            } else {
                EnvironmentState::Failed
            };
            if inner
                .store
                .release_environment_claim(id, number, &by, &me, state, self.now())
                .await?
            {
                let tree = openseat_types::paths::tree_name(&row.key, Some(number));
                self.discard_released_tree(&tree).await;
                released += 1;
            }
        }
        Ok(released)
    }

    /// The lock of the log of the deployment `id`, see
    /// [`crate::deploy_log::DeployLogs::lock_end`].
    async fn lock_end(&self, id: DeploymentId) -> Result<Option<crate::deploy_log::EndLock>> {
        self.inner.logs.lock_end(id).await
    }

    /// Removes what the resolution of a foreign deployment left, if it
    /// left anything. Idempotent.
    /// It is asked of the space's backend: a space with none recorded had
    /// no resolution anywhere.
    async fn discard_resolution_of(&self, id: DeploymentId, space: SpaceId) {
        let resolution = crate::foreign::resolution_id(id);
        let discarded = self
            .inner
            .backends
            .discard_resolution(space, resolution)
            .await;
        if let Err(e) = discarded
            && !matches!(
                openseat_exec::error::Error::of(&e),
                Some(openseat_exec::error::Error::Unassigned(_))
            )
        {
            tracing::warn!(
                deployment = %id,
                "what an interrupted resolution left was not removed: {e}"
            );
        }
    }

    /// Deployments of foreign bundles that are over, not running here,
    /// and whose resolution's scratch directory is still there.
    async fn leftover_resolutions(&self) -> Vec<(DeploymentId, SpaceId)> {
        let inner = &self.inner;
        let builds = inner.layout.data_dir().join("builds");
        let names = tokio::task::spawn_blocking(move || {
            read_dir(&builds)
                .into_iter()
                .filter_map(|path| path.file_name()?.to_str()?.parse::<DeploymentId>().ok())
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        let mut found = Vec::new();
        for id in names {
            if locked(&inner.running).contains_key(&id) {
                continue;
            }
            if let Ok(Some(row)) = inner.store.deployment(id).await
                && row.foreign_bundle_id.is_some()
                && row.state.is_terminal()
            {
                found.push((id, row.space_id));
            }
        }
        found
    }

    /// Puts right what a Hub that stopped half-way left behind. Call it
    /// once at start, before anything is deployed: every deployment and
    /// change that was not over is marked `failed` with
    /// `deploy.interrupted`, environments whose build was interrupted are
    /// marked failed, and temporary directories of uploads and builds are
    /// removed. Of the trees under the environments' directory a start
    /// touches only those of the claims it lets go, which are of members
    /// whose work it takes (C97, C145); it heals no other note and removes
    /// no other tree: a build of another member is its own, and what no
    /// one owns is the retention pass's.
    ///
    /// Whose work that is (stage 5, C116(2)), see [`Earlier`]:
    ///
    /// *   In a build that admits one member, all of it, as before the
    ///     members: nothing else will ever end it.
    /// *   Among several nodes, the work of this node's own earlier
    ///     members: the row it succeeded (the succession has failed its
    ///     deployments and moved its runs here already), ended rows of
    ///     this node's name, and rows that name no member at all. Work of
    ///     an ended member of another name is the janitor's (5.2a3), which
    ///     can see whether it ended. Work of a member that is not ended is
    ///     that member's.
    ///
    /// What names no member is judged so among several nodes: a build's
    /// directory is the deployment's whose id it carries, and is kept
    /// while a member that is not ended drives that deployment. A change,
    /// an environment that is `building` and an unfinished upload cannot
    /// be told from those of a member that lives, so they are put right
    /// only when no other member lives; else they are left and the log
    /// says so. With one member all of this is as before.
    pub async fn recover(&self) -> Result<RecoveryReport> {
        let inner = &self.inner;
        let mut report = RecoveryReport::default();
        // The work is read before the members (C129(2)): a member that
        // joins between the two readings has none of it.
        let unfinished = inner.store.list_unfinished_deployments().await?;
        let held_builds = inner.store.held_builds().await?;
        let open_logs = self.logs_without_result().await;
        let mut earlier = self.earlier_work().await?;
        earlier.seen = unfinished.iter().map(|row| row.id).collect();
        for row in unfinished {
            if locked(&inner.running).contains_key(&row.id) || !earlier.takes(&row.node_id) {
                continue;
            }
            let id = row.id;
            let space = row.space_id;
            // A conversion that was cut off may have left a resolution:
            // its unit, its scratch and its output directories.
            let foreign = row.foreign_bundle_id.is_some();
            if let Some(ended) = self.end_undriven(row).await? {
                report.deployments.push(id);
                if foreign && ended == DeploymentState::Failed {
                    self.discard_resolution_of(id, space).await;
                }
            }
        }
        // A foreign deployment that ended (failed or cancelled) while its
        // resolution ran removes what it left in a task of its own, which
        // a stop of the Hub may have cut off. Its scratch directory, named
        // by the deployment, is still there then.
        for (id, space) in self.leftover_resolutions().await {
            self.discard_resolution_of(id, space).await;
        }
        // Deployments that something else ended in the database, and
        // whose log has no result: the rest of their end (C121(1)).
        report.ends = self.write_owed_ends(&earlier, open_logs).await;
        // The builds that members of this start's work were making are not
        // being made (C97).
        report.environments += self.release_earlier_builds(&earlier, held_builds).await?;
        // What a build in place of an earlier release left under a bare
        // name (no claim number), once: no member builds under such a name
        // any more, so it is no other member's build, also on a shared
        // directory. A tree with a claim number is never touched here
        // (C147(4)).
        for (backend, failed) in inner.backends.heal_bare_environments().await {
            // A heal skipped because the Hub may not work leaves it to
            // the next start (C59(3)). A node that comes back draining
            // builds nothing: it starts, and leaves it too.
            let failed = match failed {
                Err(e) if e.code == ErrorCode::NodeDraining => continue,
                failed => failed?,
            };
            for (key, e) in failed {
                tracing::warn!(
                    backend = %backend,
                    environment = %key,
                    "what a build of an earlier release left could not be put right: {e}"
                );
            }
        }
        // The members are read again for the branch: a member that joined
        // since the first reading shares the directory, and its work is
        // not wiped or failed here (C149(6)).
        let joined_since = self.earlier_work().await?;
        if !earlier.others.is_empty() || !joined_since.others.is_empty() {
            // Build directories of deployments that no living member
            // drives: this node's own cut-off builds among them.
            report.temp_dirs = self.remove_undriven_builds(&earlier).await;
            let changes = inner.store.list_unfinished_changes().await?.len();
            let building = inner
                .store
                .list_environments_in_state(EnvironmentState::Building)
                .await?
                .len();
            if changes > 0 || building > 0 {
                tracing::warn!(
                    changes,
                    building,
                    "unfinished changes and builds are left as they are: they name no member, \
                     and other members live that may drive them"
                );
            }
            return Ok(report);
        }
        for change in inner.store.list_unfinished_changes().await? {
            if locked(&inner.changes).contains_key(&change.id) {
                continue;
            }
            let expected = change.state;
            let mut last = change.clone();
            last.state = ChangeState::Failed;
            last.error_code = Some(ErrorCode::DeployInterrupted);
            last.updated_at = self.now();
            last.finished_at = Some(last.updated_at);
            if inner.store.update_change(&last, expected).await.is_ok() {
                report.changes += 1;
                self.event(
                    "change.failed",
                    change.space_id,
                    None,
                    Some(ErrorCode::DeployInterrupted),
                    json!({ "change": change.id.to_string() }),
                );
            }
        }
        // Rows that are `building` and that no claim holds: the build that
        // made them was cut off. A row whose claim a member that lives
        // holds is that member's, and a row whose claim a member of this
        // start's work held is let go above. No tree is looked at under
        // the bare key and none is removed here: a row with a recorded tree
        // is judged by that tree, and what a cut-off build left under its
        // own name is the retention pass's (C97, C145).
        let held: std::collections::HashSet<_> = inner
            .store
            .held_builds()
            .await?
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        for environment in inner
            .store
            .list_environments_in_state(EnvironmentState::Building)
            .await?
        {
            // A row of an unknown kind is never changed by this release.
            if held.contains(&environment.id) || !environment.kind.is_known() {
                continue;
            }
            let tree = inner
                .store
                .environment_claim(environment.id)
                .await?
                .map(|claim| claim.tree_name(&environment.key))
                .unwrap_or_else(|| environment.key.clone());
            // A finished tree has its record on its backend; a row
            // without one was cut off. One whose backend is not
            // configured is left as it is, for when it is back.
            match inner.backends.platform_changed(&tree).await {
                Ok(Some(_)) => {
                    self.set_environment_state(environment.id, EnvironmentState::Ready, None)
                        .await?;
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        environment = %environment.key,
                        "an interrupted build was left as it is: {e}"
                    );
                    continue;
                }
            }
            // The member whose build it was is not known once its claim
            // is let go. Where an ended member of another name may have
            // been it, the row is the janitor's and is left (C116(2)).
            if !earlier.one_member && !earlier.of_other_nodes.is_empty() {
                tracing::warn!(
                    environment = %environment.key,
                    "a build that was cut off is left as it is: a member of another name \
                     that ended may have made it"
                );
                continue;
            }
            self.set_environment_state(environment.id, EnvironmentState::Failed, None)
                .await?;
            report.environments += 1;
        }

        let data = inner.layout.data_dir().to_path_buf();
        let layout = inner.layout.clone();
        report.temp_dirs = tokio::task::spawn_blocking(move || {
            // What Rust builds had beside their own directories.
            let mut removed = openseat_exec::env::crate_store::clear_leftovers(&layout);
            // Build directories: no build survives the Hub.
            for entry in read_dir(&data.join("builds")) {
                if remove_tree(&entry).is_ok() {
                    removed += 1;
                }
            }
            // Uploads that were never finished, of bundles and of held
            // archives, and conversions that were cut off.
            for space in read_dir(&data.join("bundles"))
                .into_iter()
                .chain(read_dir(&data.join("held")))
            {
                for entry in read_dir(&space) {
                    let temporary = entry
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(TEMP_PREFIX));
                    if temporary && remove_tree(&entry).is_ok() {
                        removed += 1;
                    }
                }
            }
            removed
        })
        .await
        .unwrap_or(0);
        // No upload is under way at start: any archive no row names was
        // left by a crash.
        report.held_files = self.sweep_held(Duration::ZERO).await?;
        Ok(report)
    }

    /// Removes the build directories that no deployment of a living
    /// member needs: the start's part among several nodes (C116(2)).
    async fn remove_undriven_builds(&self, earlier: &Earlier) -> usize {
        let inner = &self.inner;
        let builds = inner.layout.data_dir().join("builds");
        let entries = tokio::task::spawn_blocking(move || read_dir(&builds))
            .await
            .unwrap_or_default();
        let mut undriven = Vec::new();
        for entry in entries {
            let id = entry
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse::<DeploymentId>().ok());
            let Some(id) = id else {
                // Not named by a deployment: it cannot be told whose it is.
                continue;
            };
            if locked(&inner.running).contains_key(&id) {
                continue;
            }
            match inner.store.deployment(id).await {
                // A finished deployment's, or one this start takes.
                Ok(Some(row))
                    if row.state.is_terminal()
                        || (earlier.seen.contains(&id) && earlier.takes(&row.node_id)) =>
                {
                    undriven.push(entry);
                }
                // A living member's deployment; or no deployment at all:
                // an environment's build has a name of the same form, and
                // it may be a living member's.
                Ok(_) | Err(_) => {}
            }
        }
        tokio::task::spawn_blocking(move || {
            undriven
                .iter()
                .filter(|entry| remove_tree(entry).is_ok())
                .count()
        })
        .await
        .unwrap_or(0)
    }

    /// The rule by which [`Deployer::resume_runs`] takes up a run, by the
    /// member its row names, read now: what else at a start is bound to
    /// the runs it takes up (a run's Hub socket) is bound to the same
    /// runs, and to no run another node's member left (C74, C75).
    pub async fn runs_taken_up(&self) -> Result<RunsTakenUp> {
        Ok(RunsTakenUp(self.earlier_work().await?))
    }

    /// A Rust program is built and started by a release that knows the
    /// kind, and so are an uploaded one and an Elixir release. While a live
    /// member runs an earlier release, a plan of a `rust_cargo`, a
    /// `prebuilt_binary` or an `elixir_mix` environment is refused with
    /// `plan.cluster_mixed`, for a deployment and for a rollback to a version
    /// that has one.
    pub(crate) async fn check_cluster_knows(&self, plan: &VersionPlan) -> Result<()> {
        use openseat_types::release::{
            ELIXIR_KINDS_SERIAL, PREBUILT_KINDS_SERIAL, RUST_KINDS_SERIAL,
        };
        let (serial, lacks) = match plan.environment() {
            Some(EnvironmentPlan::RustCargo { .. }) => {
                (RUST_KINDS_SERIAL, "cannot build or start Rust content")
            }
            Some(EnvironmentPlan::PrebuiltBinary { .. }) => {
                (PREBUILT_KINDS_SERIAL, "does not know uploaded programs")
            }
            Some(EnvironmentPlan::ElixirMix { .. }) => {
                (ELIXIR_KINDS_SERIAL, "cannot build or start Elixir content")
            }
            Some(EnvironmentPlan::PythonUv { .. } | EnvironmentPlan::RRenv { .. }) | None => {
                return Ok(());
            }
        };
        let mut names: Vec<String> = self
            .inner
            .store
            .members()
            .await?
            .into_iter()
            .filter(|(member, _)| !member.state.is_ended() && member.release.serial < serial)
            .map(|(member, _)| format!("`{}`", member.name))
            .collect();
        names.sort();
        names.dedup();
        if names.is_empty() {
            return Ok(());
        }
        Err(Error::new(
            ErrorCode::PlanClusterMixed,
            format!(
                "{} {} a release that {lacks}; finish the upgrade of every node, then deploy again",
                if names.len() == 1 {
                    format!("node {}", names[0])
                } else {
                    format!("nodes {}", names.join(", "))
                },
                if names.len() == 1 { "runs" } else { "run" },
            ),
        ))
    }

    /// Whose unfinished work this process puts right at its start.
    pub(crate) async fn earlier_work(&self) -> Result<Earlier> {
        let me = self.node_id();
        let members = self.inner.store.members().await?;
        let name = members
            .iter()
            .find(|(member, _)| member.id.as_str() == me)
            .map(|(member, _)| member.name.clone());
        let mut earlier = Earlier {
            one_member: self.inner.config.one_member,
            ..Earlier::default()
        };
        for (member, _) in members {
            let id = member.id.as_str().to_owned();
            if id == me {
                continue;
            }
            if !member.state.is_ended() {
                earlier.others.insert(id);
                continue;
            }
            if name.as_ref().is_some_and(|name| *name != member.name) {
                earlier.of_other_nodes.insert(id);
            }
        }
        Ok(earlier)
    }

    /// Ends what the member `earlier` of this process left unfinished
    /// when the process rejoined as another member (stage 5, C92,
    /// C116(1)): its deployments, whether a task still holds them or not,
    /// and the changes in `changes`, which the caller read before the
    /// rejoin ([`Deployer::changes_under_way`]). The tasks that drove them
    /// keep the earlier member's handle and can write no end (C96); this
    /// writes it through the handle of the member the process is now. A
    /// deployment whose version is active is recorded as succeeded, any
    /// other as failed with `deploy.interrupted`; either way its space can
    /// be deployed again. The housekeeping ends what this leaves
    /// ([`Deployer::release_undriven_locks`]).
    pub async fn end_member_work(
        &self,
        earlier: &str,
        changes: &[openseat_types::id::ChangeId],
    ) -> Result<EndedWork> {
        let inner = &self.inner;
        let mut ended = EndedWork::default();
        for row in inner.store.list_unfinished_deployments().await? {
            if row.node_id != earlier || locked(&inner.locking).contains(&row.id) {
                continue;
            }
            let id = row.id;
            if self.end_undriven(row).await?.is_some() {
                ended.deployments.push(id);
            }
        }
        for id in changes {
            let Some(change) = inner.store.change(*id).await? else {
                continue;
            };
            if change.state.is_terminal() {
                continue;
            }
            let expected = change.state;
            let mut last = change.clone();
            last.state = ChangeState::Failed;
            last.error_code = Some(ErrorCode::DeployInterrupted);
            last.updated_at = self.now();
            last.finished_at = Some(last.updated_at);
            match inner.store.update_change(&last, expected).await {
                Ok(_) => {
                    ended.changes += 1;
                    self.event(
                        "change.failed",
                        change.space_id,
                        None,
                        Some(ErrorCode::DeployInterrupted),
                        json!({ "change": change.id.to_string() }),
                    );
                }
                Err(StoreError::Conflict) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(ended)
    }

    /// What every deployed space should run, made from its active version
    /// and its stored settings and secrets. The Hub hands `wanted` to the
    /// dispatcher's `adopt` at start; a space that has scaled to zero
    /// starts from the same spec on its first request.
    pub async fn wanted_specs(&self) -> Result<StartupSpecs> {
        let inner = &self.inner;
        let mut specs = StartupSpecs::default();
        let moving = self.moving_spaces().await?;
        for space in inner.store.list_spaces().await? {
            if space.active_version_id.is_none() || self.runs_here(&space).is_err() {
                continue;
            }
            if moving.contains(&space.id) {
                specs.moving.push(space.id);
                continue;
            }
            match self.platform_changed(space.id).await {
                Ok(true) => {
                    specs.platform_changed.push(space.id);
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    specs.failed.push((space.id, error));
                    continue;
                }
            }
            // A space on a stopped backend runs nothing until the backend
            // is opened again (C59).
            match self.backend_stopped(space.id).await {
                Ok(true) => {
                    specs.stopped.push(space.id);
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    specs.failed.push((space.id, error));
                    continue;
                }
            }
            match self.wanted_spec(space.id).await {
                Ok(Some(spec)) => specs.wanted.push((space.id, spec)),
                Ok(None) => {}
                Err(error) => specs.failed.push((space.id, error)),
            }
        }
        Ok(specs)
    }

    /// Whether the space's active version has an environment that was
    /// built for another platform than this host's: the space's state is
    /// then `platform_changed` until it is deployed again. So is a space
    /// on a backend that is no longer configured (C32), with the detail
    /// `backend_missing` ([`Deployer::backend_missing`]).
    /// Whether the runtime no longer holds the image id the space's active
    /// version runs on (§5, piece 4.3-I): `platform_changed` with the detail
    /// `image_missing`. Its backend said so at its last keep tags' pass (at
    /// start and in each housekeeping) or when a start or a run of that id
    /// was refused for it; it is said present again once found.
    pub async fn image_missing(&self, space: SpaceId) -> Result<bool> {
        let inner = &self.inner;
        let space = self.space(space).await?;
        let Some(version_id) = space.active_version_id else {
            return Ok(false);
        };
        let Some(version) = inner.store.version(version_id).await? else {
            return Ok(false);
        };
        let (Some(backend), Some(image)) = (version.backend, version.image_id) else {
            return Ok(false);
        };
        Ok(inner.backends.images_absent(&backend).contains(&image))
    }

    pub async fn platform_changed(&self, space: SpaceId) -> Result<bool> {
        self.platform_changed_with(space, true).await
    }

    /// As [`Self::platform_changed`]; with `image_mark` false the mark of
    /// an image found absent is not trusted (C141(3)): reopening a backend
    /// asks the backend again, at the start of the space, which says the
    /// image missing if it still is.
    pub(crate) async fn platform_changed_with(
        &self,
        space: SpaceId,
        image_mark: bool,
    ) -> Result<bool> {
        let inner = &self.inner;
        let space = self.space(space).await?;
        let Some(version_id) = space.active_version_id else {
            return Ok(false);
        };
        if self.backend_missing(space.id).await?
            || (image_mark && self.image_missing(space.id).await?)
        {
            return Ok(true);
        }
        let environment_id = inner
            .store
            .version(version_id)
            .await?
            .and_then(|version| version.environment_id);
        let Some(environment_id) = environment_id else {
            return Ok(false);
        };
        let Some(environment) = inner.store.environment(environment_id).await? else {
            return Ok(false);
        };
        let tree = self.tree_of(&environment).await?;
        Ok(inner.backends.platform_changed(&tree).await? == Some(true))
    }
}

/// The settings of the project file as the space keeps them: a schedule
/// written canonically.
/// The refusal of a foreign bundle whose type takes no parameters, on a
/// space whose active version declares some (C36). Its message names the
/// cure.
fn carried_params_refused(content_type: &str) -> Error {
    Error::new(
        ErrorCode::ParamsInvalid,
        format!(
            "the bundle is of the type `{}`, which takes no parameters, and the space's \
             active version declares some. A bundle published this way keeps the \
             declarations of the active version. Deploy once with the CLI and a project \
             file without `[params]` to clear them",
            content_type.escape_default()
        ),
    )
}

fn own_settings(planned: &Planned) -> SpaceSettings {
    let mut settings = planned.project.settings();
    settings.job = settings.job.with_canonical_schedule();
    settings
}

/// Puts the space settings into the project file in place of its own.
fn replace_settings(project: &mut ProjectFile, settings: &SpaceSettings) {
    project.capacity = settings.capacity.clone();
    project.session = settings.session.clone();
    project.launch = settings.launch.clone();
    project.resources = settings.resources.clone();
    project.retention = settings.retention.clone();
    project.job = settings.job.clone();
    project.compat = settings.compat.clone();
    project.variants = settings
        .variants
        .iter()
        .map(|(name, variant)| (name.clone(), project::VariantEntry::from_settings(variant)))
        .collect();
}

/// The names of the variants added, changed and removed between two
/// settings, each with the declarations of the version it runs with. A
/// variant is changed when its own settings or its complete values differ,
/// so a default that moves changes the variants that do not set it. Names
/// only, never values.
pub(crate) fn variants_changed(
    before: &SpaceSettings,
    before_params: &ParamDecls,
    after: &SpaceSettings,
    after_params: &ParamDecls,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut removed = Vec::new();
    for (name, variant) in &after.variants {
        match before.variants.get(name) {
            None => added.push(name.to_string()),
            Some(old) => {
                let values = |decls: &ParamDecls, v: &openseat_types::settings::VariantSettings| {
                    decls.complete(&v.given()).ok()
                };
                if old != variant || values(before_params, old) != values(after_params, variant) {
                    changed.push(name.to_string());
                }
            }
        }
    }
    for name in before.variants.keys() {
        if !after.variants.contains_key(name) {
            removed.push(name.to_string());
        }
    }
    (added, changed, removed)
}

fn read_dir(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default()
}

fn type_mismatch(space: &Space, asked: &str) -> Error {
    Error::new(
        ErrorCode::DeployTypeMismatch,
        format!(
            "space `{}` has the content type `{}`, and the deployment is of type `{}`. A \
             space keeps its type: deploy under another name, or delete the space first",
            space.name,
            space.content_type,
            asked.escape_default()
        ),
    )
}

/// The project file must be for this space and its type.
fn check_project(space: &Space, project: &ProjectFile) -> Result<()> {
    // A space without a type takes the bundle's (stage 3b).
    if space.has_type() && project.space.content_type != space.content_type {
        return Err(type_mismatch(space, &project.space.content_type));
    }
    if project.space.name != space.name {
        return Err(Error::new(
            ErrorCode::RequestInvalid,
            format!(
                "the bundle's {} names the space `{}`, and it was uploaded to `{}`. Deploy \
                 it to the space it names, or change `[space] name`",
                project::FILE_NAME,
                project.space.name,
                space.name
            ),
        ));
    }
    Ok(())
}

impl<S: Store + 'static> Deployer<S> {
    /// The deployment whose lock was asked for, read again after
    /// `Unavailable` up to [`crate::util::REREADS`] times
    /// [`crate::util::AFTER_UNAVAILABLE`] apart (C56(7)): a row that is not
    /// there yet may be committed late, so its absence is read again too.
    async fn reread_lock(&self, id: DeploymentId) -> Option<Deployment> {
        for _ in 0..crate::util::REREADS {
            tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await;
            if let Ok(Some(found)) = self.inner.store.deployment(id).await {
                return Some(found);
            }
        }
        None
    }

    /// Ends the unfinished deployments of this process that nothing
    /// drives: a lock whose commit landed after the Hub had given it up
    /// (C56(7)). Called by the housekeeping. Answers how many it ended.
    pub async fn release_undriven_locks(&self) -> Result<usize> {
        let inner = &self.inner;
        let mut released = 0;
        // Also those of the members this process was before a rejoin
        // (C116(1)): nothing else ends them before the next start.
        let mut mine = locked(&inner.earlier).clone();
        mine.push(self.node_id());
        for row in inner.store.list_unfinished_deployments().await? {
            if !mine.contains(&row.node_id)
                || locked(&inner.running).contains_key(&row.id)
                || locked(&inner.locking).contains(&row.id)
            {
                continue;
            }
            tracing::warn!(
                deployment = %row.id,
                "a deployment that nothing drives holds its space's lock: it is ended by what \
                 is active"
            );
            if self.end_undriven(row).await?.is_some() {
                released += 1;
            }
        }
        Ok(released)
    }

    /// A space read again after `Unavailable`, waiting between reads while
    /// the database is out, for up to a minute (C41).
    async fn reread_space(&self, id: SpaceId) -> Option<Space> {
        for _ in 0..crate::util::REREADS {
            tokio::time::sleep(crate::util::AFTER_UNAVAILABLE).await;
            match self.inner.store.space(id).await {
                Ok(found) => return found,
                Err(StoreError::Unavailable(_)) => {}
                Err(_) => return None,
            }
        }
        None
    }
}

/// Gives up the lock of a log's end, if one is held.
async fn release(lock: Option<crate::deploy_log::EndLock>) {
    if let Some(lock) = lock {
        lock.release().await;
    }
}

/// Whose unfinished work a start puts right (stage 5, C116(2)).
#[derive(Clone, Debug, Default)]
pub(crate) struct Earlier {
    /// The build admits one member: everything is this start's.
    pub one_member: bool,
    /// The members that are not ended, other than this process's own.
    pub others: std::collections::HashSet<String>,
    /// The ended members of other names than this node's.
    pub of_other_nodes: std::collections::HashSet<String>,
    /// The unfinished deployments read BEFORE the members were: a member
    /// that joined after that reading cannot have one of them, and a
    /// deployment that is not here is not judged by this snapshot
    /// (C147(3)).
    pub seen: std::collections::HashSet<DeploymentId>,
}

impl Earlier {
    /// Whether work stored with the member `node` is this start's: never
    /// that of a member that is not ended, and among several nodes never
    /// that of an ended member of another name. An id that is in no row of
    /// the members (a row of a release before the members, `local`, or of
    /// a member whose row was deleted) is never a member that lives: ended
    /// rows are deleted only after cleaning and only when nothing
    /// unfinished names them. The work to judge is read before the members
    /// are (C129(2)), so that a member that joins between the two readings
    /// has none of it.
    pub fn takes(&self, node: &str) -> bool {
        !self.others.contains(node) && (self.one_member || !self.of_other_nodes.contains(node))
    }
}

/// Which runs [`Deployer::resume_runs`] takes up, by the member a run's row
/// names: see [`Deployer::runs_taken_up`].
#[derive(Clone, Debug)]
pub struct RunsTakenUp(Earlier);

impl RunsTakenUp {
    /// Whether a run whose row names the member `node` is taken up.
    pub fn takes(&self, node: &str) -> bool {
        self.0.takes(node)
    }
}

/// What [`Deployer::end_member_work`] ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EndedWork {
    pub deployments: Vec<DeploymentId>,
    pub changes: usize,
}

/// A deployment whose space's lock this process is asking for, marked in
/// [`crate::Inner::locking`] until it runs or is given up.
struct Locking<'a> {
    set: &'a std::sync::Mutex<std::collections::HashSet<DeploymentId>>,
    id: Option<DeploymentId>,
}

impl<'a> Locking<'a> {
    fn new(set: &'a std::sync::Mutex<std::collections::HashSet<DeploymentId>>) -> Self {
        Locking { set, id: None }
    }

    /// Marks `id`, in place of the deployment marked before.
    fn set(&mut self, id: DeploymentId) {
        let mut set = locked(self.set);
        if let Some(before) = self.id.replace(id) {
            set.remove(&before);
        }
        set.insert(id);
    }
}

impl Drop for Locking<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            locked(self.set).remove(&id);
        }
    }
}

/// [`crate::change::per_user_needs_sign_in`] as a deployment says it: a
/// fault of the project file.
fn per_user_fits(identity: Identity, visibility: Visibility) -> Result<()> {
    crate::change::per_user_needs_sign_in(identity, visibility).map_err(|e| {
        Error::new(
            ErrorCode::PlanInvalidProjectFile,
            format!("{}: {}", project::FILE_NAME, e.message),
        )
    })
}

/// A visibility as the project file and the API write it.
fn visibility_word(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Private => "private",
        Visibility::AllUsers => "all_users",
        Visibility::Public => "public",
    }
}

#[cfg(test)]
mod tests {
    use super::{Earlier, build_time_key};

    #[test]
    fn a_restore_that_took_too_long_names_the_key_of_its_kind() {
        use openseat_types::plan::EnvironmentPlan;
        let key = |plan: serde_json::Value| {
            let plan: EnvironmentPlan = serde_json::from_value(plan).unwrap();
            build_time_key(Some(&plan))
        };
        let rust = serde_json::json!({
            "kind": "rust_cargo", "lockfile": "Cargo.lock", "bin": "app", "profile": "release"
        });
        assert_eq!(key(rust), "builds.rust.timeout");
        let elixir = serde_json::json!({ "kind": "elixir_mix", "lockfile": "mix.lock" });
        assert_eq!(key(elixir), "builds.elixir.timeout");
        for (kind, lockfile) in [("python_uv", "uv.lock"), ("r_renv", "renv.lock")] {
            let plan = serde_json::json!({ "kind": kind, "lockfile": lockfile });
            assert_eq!(key(plan), "builds.timeout");
        }
        assert_eq!(build_time_key(None), "builds.timeout");
    }

    /// A start takes the work of every id that is not a member that lives:
    /// ended members, and ids that are in no row (`local` of a release
    /// before the members); not that of a member that lives, nor, among
    /// several nodes, that of an ended member of another name.
    #[test]
    fn a_start_takes_the_work_of_every_id_that_is_not_a_living_member() {
        let mut earlier = Earlier::default();
        earlier.others.insert("living".into());
        assert!(!earlier.takes("living"));
        assert!(earlier.takes("old"));
        assert!(earlier.takes("local"));
        earlier.of_other_nodes.insert("elsewhere".into());
        assert!(!earlier.takes("elsewhere"));
        earlier.one_member = true;
        assert!(earlier.takes("elsewhere"));
        assert!(!earlier.takes("living"));
    }
}
