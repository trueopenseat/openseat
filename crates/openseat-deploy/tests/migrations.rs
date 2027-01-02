//! The migration of a deployment (EL5): the command `before_start` of a
//! plan runs once, as a run of the space, before the first instance of the
//! new version starts, and the version before serves meanwhile.
//!
//! The first tests run real processes: programs of the `process` backend,
//! laid out as an environment in place of a build. The rest go through the
//! fake backend and a clock the test moves.

mod common;

use common::*;
use openseat_deploy::{Asked, Deployer, FollowParts, Parts, RunLimits, StoreRecords};
use openseat_dispatch::{Acquired, Request, SystemClock};
use openseat_dispatch::{DispatchOptions, Dispatcher, InstanceState};
use openseat_exec::conformance::http_get;
use openseat_exec::fake::RunBehaviour;
use openseat_exec::process::ProcessBackend;
use openseat_exec::set::{Backends, Named};
use openseat_exec::{
    Backend, BoxFuture, BoxStream, Capabilities, Check, EnvironmentRef, EnvironmentSpec,
    Environments, FoundImage, HubSocketPlace, InstanceRef, LastEstablished, ListedInstance,
    LogSink, LogStream, ProbeResult, ReplaceCheck, RunRef, Status,
};
use openseat_secrets::Keys;
use openseat_store::HubStore;
use openseat_store::model::{
    ChangeState, Deployment, DeploymentState, Integration, NodeId, Run, ServerRole, Source, Space,
    User,
};
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, GalaxyRepo, IntegrationRepo, MemberRepo, PlacementRepo, RunRepo,
    SpaceRepo, UserRepo,
};
use openseat_store::testing_postgres::StoreAt;
use openseat_types::api::deployments::{DeploymentLogEvent, DeploymentTrigger};
use openseat_types::api::integrations::{IntegrationKind, Template};
use openseat_types::api::rebuilds::{RebuildRequest, RebuildState};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::api::sources::FollowStop;
use openseat_types::api::{ErrorBody, Phase};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{BuildId, InstanceId, IntegrationId, SpaceId, UserId};
use openseat_types::paths::Layout;
use openseat_types::ports::{
    FetchedBundle, FollowGuard, FollowedSource, PollError, PortFuture, SourcePoller,
};
use openseat_types::spec::{InstanceSpec, RunEnd, RunFinished, RunSpec, RunStatus};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How both failures of a migration end.
const STILL_ACTIVE: &str = "The previous version is still active. A part of the changes may \
                            already be in the database, and the Hub does not undo them. Correct \
                            the migration and deploy again.";

/// The same for a space that has no version yet.
const NONE_ACTIVE: &str = "No version of this space is active yet. A part of the changes may \
                           already be in the database, and the Hub does not undo them. Correct \
                           the migration and deploy again.";

/// The end of a failure that came after the migration.
const ITS_CHANGES: &str = "The migration of this deployment succeeded, and its changes stay in \
                           the database.";

/// A program that notes its start and answers with its version.
const SERVER: &str = r#"#!/usr/local/bin/python3
import os, socketserver, sys, time
from http.server import BaseHTTPRequestHandler
version = os.environ["OPENSEAT_VERSION"]
with open(os.environ["OPENSEAT_DATA_DIR"] + "/ran", "a") as ran:
    print("instance", version, time.time_ns(), file=ran)
class Page(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(version.encode())
    def log_message(self, *_):
        pass
socketserver.ThreadingUnixStreamServer(sys.argv[1], Page).serve_forever()
"#;

/// A migration that notes its start, and then does `more`.
fn migration(more: &str) -> String {
    format!(
        "#!/bin/sh\n[ \"$1\" = Hello.Release.migrate ] || exit 9\n\
         echo \"migrate $OPENSEAT_VERSION $(date +%s%N) $$\" >> \"$HOME/ran\"\n{more}\n"
    )
}

/// The `process` backend, whose environments are laid out from the bundle
/// and not built.
#[derive(Clone)]
struct LaidOut(ProcessBackend, Layout);

impl Backend for LaidOut {
    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        if let Some(check) = &spec.taking_up {
            check.run().await?;
        }
        let path = self.1.environment(&spec.key);
        let reused = path.exists();
        if !reused {
            elixir::lay_out(spec.bundle.as_deref().unwrap(), &path);
        }
        log.line("the environment is laid out");
        Ok(EnvironmentRef {
            key: spec.key,
            path,
            reused,
        })
    }
    fn capabilities(&self) -> Capabilities {
        Backend::capabilities(&self.0)
    }
    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        Backend::start(&self.0, spec).await
    }
    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        Backend::stop(&self.0, instance, grace).await
    }
    async fn list(&self) -> Result<Vec<ListedInstance>> {
        Backend::list(&self.0).await
    }
    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        Backend::status(&self.0, instance).await
    }
    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        Backend::probe(&self.0, instance, check).await
    }
    async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
        Backend::connect(&self.0, instance).await
    }
    async fn logs(&self, instance: &InstanceRef, from: u64, follow: bool) -> Result<LogStream> {
        Backend::logs(&self.0, instance, from, follow).await
    }
    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        Backend::prepare_space(&self.0, space).await
    }
    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        Backend::remove_space(&self.0, space).await
    }
    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        Backend::space_data_empty(&self.0, space).await
    }
    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        Backend::hand_over_space(&self.0, space).await
    }
    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        Backend::take_space(&self.0, space).await
    }
    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        Backend::space_data_size(&self.0, space).await
    }
    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        Backend::room_for_move(&self.0, bytes).await
    }
    fn move_refusal(&self, asked: &str, space: SpaceId, error: Error) -> Error {
        Backend::move_refusal(&self.0, asked, space, error)
    }
    async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        Backend::start_run(&self.0, spec).await
    }
    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        Backend::run_status(&self.0, run).await
    }
    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        Backend::run_was_started(&self.0, run).await
    }
    fn start_record_lasts(&self) -> bool {
        Backend::start_record_lasts(&self.0)
    }
    fn runtime_refusal(&self) -> Option<String> {
        Backend::runtime_refusal(&self.0)
    }
    async fn retry_runtime(&self) -> Result<()> {
        Backend::retry_runtime(&self.0).await
    }
    fn runtime_test(&self) -> bool {
        Backend::runtime_test(&self.0)
    }
    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        Backend::stop_run(&self.0, run, grace).await
    }
    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        Backend::finish_run(&self.0, run, keep_output).await
    }
    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        Backend::remove_run(&self.0, run).await
    }
    async fn hub_socket_dir(
        &self,
        space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        Backend::hub_socket_dir(&self.0, space, instance).await
    }
    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        Backend::remove_hub_socket_dir(&self.0, instance).await
    }
    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        Backend::hub_socket_dirs(&self.0).await
    }
    async fn establish(&self) -> Result<Capabilities> {
        Backend::establish(&self.0).await
    }
    async fn housekeeping(&self) -> Result<()> {
        Backend::housekeeping(&self.0).await
    }
    fn kind_version(&self) -> String {
        Backend::kind_version(&self.0)
    }
    async fn establish_needed(&self, last: Option<LastEstablished>) -> bool {
        Backend::establish_needed(&self.0, last).await
    }
    fn attempts(&self) -> Option<Vec<openseat_types::helper_protocol::ProbeCheck>> {
        Backend::attempts(&self.0)
    }
    async fn images(&self) -> Result<Vec<FoundImage>> {
        Backend::images(&self.0).await
    }
    async fn unreadable_notes(&self) -> Vec<String> {
        Backend::unreadable_notes(&self.0).await
    }
}

impl Environments for LaidOut {
    fn plan(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        Environments::plan(&self.0, plan, bundle_dir, space)
    }
    fn plan_with_steps(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        Environments::plan_with_steps(&self.0, plan, bundle_dir, space, steps, bundle)
    }
    fn plan_on_image(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
        image: &openseat_exec::ImageUse,
    ) -> Result<EnvironmentSpec> {
        Environments::plan_on_image(&self.0, plan, bundle_dir, space, steps, bundle, image)
    }
    fn refused_on_image(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        steps: &[openseat_types::plan::PlanStep],
    ) -> Result<()> {
        Environments::refused_on_image(&self.0, plan, steps)
    }
    /// Nothing is built here.
    fn able_to_build(
        &self,
        _plan: &openseat_types::plan::EnvironmentPlan,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn platform_changed(&self, _key: &str) -> Option<bool> {
        Some(false)
    }
    fn remove(&self, key: &str, unused: Option<ReplaceCheck>) -> BoxFuture<'_, Result<()>> {
        Environments::remove(&self.0, key, unused)
    }
    fn heal(&self, _key: &str) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn resolve(
        &self,
        request: openseat_exec::env::ResolveRequest,
        log: LogSink,
    ) -> BoxFuture<'_, Result<openseat_exec::env::Resolved>> {
        Environments::resolve(&self.0, request, log)
    }
    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
        Environments::discard_resolution(&self.0, id)
    }
    fn environment_missing(&self, path: &Path) -> BoxFuture<'_, std::io::Result<bool>> {
        Environments::environment_missing(&self.0, path)
    }
}

/// What outlives a Hub: its directories and its user.
struct Place {
    dir: tempfile::TempDir,
    layout: Layout,
    user: UserId,
    /// Its database, which the next Hub at the place opens again.
    database: tokio::sync::OnceCell<StoreAt>,
}

impl Place {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("osm")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        Self {
            dir,
            layout,
            user: UserId::new(),
            database: tokio::sync::OnceCell::new(),
        }
    }
}

/// A Hub whose spaces are real processes, as far as deploying goes.
struct Real {
    backend: LaidOut,
    store: Arc<HubStore>,
    events: Arc<EventLog>,
    dispatcher: Dispatcher,
    deployer: Deployer<HubStore>,
    user: UserId,
    layout: Layout,
}

impl Real {
    /// A Hub at `place`, before it takes up what an earlier one left.
    async fn starting(place: &Place, runs: RunLimits) -> Self {
        Self::starting_as(place, runs, "node-1", true).await
    }

    async fn starting_as(place: &Place, runs: RunLimits, node: &str, one_member: bool) -> Self {
        let layout = place.layout.clone();
        let file = layout.database();
        let database = place.database.get_or_init(|| StoreAt::new(&file)).await;
        let store = Arc::new(database.open(0).await.unwrap());
        if store.user(place.user).await.unwrap().is_none() {
            let user = User {
                id: place.user,
                created_at: 0,
                updated_at: 0,
                revision: 1,
                name: "alice".into(),
                email: None,
                role: ServerRole::Publisher,
                password_hash: Some("x".into()),
                must_change_password: false,
                otp_expires_at: None,
                disabled: false,
                mail_off: false,
                email_verified: true,
            };
            store.insert_user(&user).await.unwrap();
            join_node(&store).await;
        }
        let keys = Keys::load_or_create(&place.dir.path().join("keys")).unwrap();
        let process = ProcessBackend::new(layout.clone(), elixir::settings(place.dir.path()));
        let backend = LaidOut(process, layout.clone());
        let events = Arc::new(EventLog::default());
        let clock = Arc::new(SystemClock::new());
        let backends = Arc::new(
            Backends::new(
                vec![Named {
                    name: DEFAULT.to_owned(),
                    required: Vec::new(),
                    backend: Arc::new(backend.clone()),
                }],
                DEFAULT,
                Arc::new(StoreRecords::new(store.clone())),
            )
            .unwrap(),
        );
        let dispatcher = Dispatcher::new(
            backends.clone(),
            clock.clone(),
            events.clone(),
            Arc::new(keys.signer()),
            None,
            DispatchOptions::default(),
        );
        let deployer = Deployer::new(Parts {
            store: store.clone(),
            backends,
            dispatcher: dispatcher.clone(),
            registry: Arc::new(elixir::registry()),
            sealer: keys.sealer(),
            events: events.clone(),
            clock,
            metrics: None,
            layout: layout.clone(),
            config: openseat_deploy::DeployConfig {
                timeouts: Default::default(),
                runs,
                node_id: node.into(),
                one_member,
                ..config()
            },
        });
        deployer.set_public_check(openseat_deploy::allow_public());
        deployer.set_may_deploy(openseat_deploy::allow_deployments());
        Self {
            backend,
            store,
            events,
            dispatcher,
            deployer,
            user: place.user,
            layout,
        }
    }

    async fn at(place: &Place, runs: RunLimits) -> Self {
        Self::started(Self::starting(place, runs).await)
    }

    fn started(real: Self) -> Self {
        real.dispatcher.nothing_to_adopt();
        real.deployer.start_runner();
        real
    }

    async fn space(&self, name: &str) -> Space {
        self.deployer
            .ensure_space(&name.parse().unwrap(), "elixir", None, None, self.user)
            .await
            .unwrap()
            .0
    }

    async fn begin(&self, space: SpaceId, migrate: &str) -> Deployment {
        self.begin_with(space, migrate, "").await
    }

    /// [`Real::begin`] with more lines in the project file.
    async fn begin_with(&self, space: SpaceId, migrate: &str, more: &str) -> Deployment {
        // A comment of its own keeps the bundles apart.
        let project = elixir::project("shop", &format!("{more}# {}\n", UserId::new()));
        let bundle = self
            .deployer
            .bundles()
            .store_archive(
                space,
                &archive(&elixir::files(&project, SERVER, migrate)),
                0,
            )
            .await
            .unwrap()
            .bundle;
        self.deployer
            .create_deployment(space, bundle.id, self.user, false)
            .await
            .unwrap()
    }

    async fn finish(&self, begun: &Deployment) -> Deployment {
        let waiting = self.deployer.wait_deployment(begun.id);
        tokio::time::timeout(Duration::from_secs(120), waiting)
            .await
            .expect("the deployment ends")
            .unwrap()
    }

    /// Deploys a version that must become active.
    async fn deploy(&self, space: SpaceId, migrate: &str) -> Deployment {
        let ended = self.finish(&self.begin(space, migrate).await).await;
        assert_eq!(
            ended.state,
            DeploymentState::Succeeded,
            "{:?}\n{}",
            self.deployer.deployment_error(&ended),
            self.log(&ended).join("\n")
        );
        ended
    }

    /// The error of a deployment that failed.
    async fn failed(&self, ended: &Deployment) -> ErrorBody {
        assert_eq!(ended.state, DeploymentState::Failed);
        self.deployer.deployment_error(ended).unwrap()
    }

    fn log(&self, deployment: &Deployment) -> Vec<String> {
        self.deployer
            .logs()
            .read(deployment.id, 0)
            .into_iter()
            .filter_map(|record| match record.event {
                DeploymentLogEvent::Line(line) => Some(line.text),
                _ => None,
            })
            .collect()
    }

    /// What the programs of the space noted: who, in which version, when.
    fn ran(&self, space: SpaceId) -> Vec<(String, u32, u128)> {
        let text = std::fs::read_to_string(self.layout.space_data(space).join("ran"));
        text.unwrap_or_default()
            .lines()
            .map(|line| {
                let words: Vec<&str> = line.split(' ').collect();
                (
                    words[0].to_owned(),
                    words[1].parse().unwrap(),
                    words[2].parse().unwrap(),
                )
            })
            .collect()
    }

    /// Who ran, and in which version, in order.
    fn order(&self, space: SpaceId) -> Vec<(String, u32)> {
        let ran = self.ran(space);
        ran.into_iter().map(|(who, of, _)| (who, of)).collect()
    }

    /// The version that answers a request to the space.
    async fn answered_by(&self, space: SpaceId) -> String {
        let Acquired::Granted(lease) = self.dispatcher.acquire(space, Request::held()).await else {
            panic!("the space did not grant a slot");
        };
        let (status, body) = http_get(&self.backend, lease.instance(), "/")
            .await
            .unwrap();
        assert_eq!(status, 200, "{body}");
        body
    }

    async fn until_state(&self, deployment: &Deployment, state: DeploymentState) {
        for _ in 0..1200 {
            let now = self.store.deployment(deployment.id).await.unwrap().unwrap();
            if now.state == state {
                return;
            }
            assert!(!now.state.is_terminal(), "it ended {:?}", now.state);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the deployment did not become {state:?}");
    }

    async fn runs(&self, space: SpaceId) -> Vec<Run> {
        self.store.list_runs(space, None, 50).await.unwrap()
    }

    /// Stops every process of the test.
    async fn end(self) {
        self.dispatcher.shutdown();
        for listed in self.backend.list().await.unwrap_or_default() {
            let _ = Backend::stop(&self.backend, &listed.instance, Duration::from_secs(2)).await;
        }
    }
}

fn pairs(expected: &[(&str, u32)]) -> Vec<(String, u32)> {
    let owned = |(who, of): &(&str, u32)| ((*who).to_owned(), *of);
    expected.iter().map(owned).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_runs_once_before_the_new_version_starts() {
    let place = Place::new();
    let hub = Real::at(&place, RunLimits::default()).await;
    let space = hub.space("shop").await;
    // The last line has no line end, and is not lost.
    let begun = hub
        .begin(
            space.id,
            &migration("sleep 1\necho 'made the table'\nprintf 'and the index'"),
        )
        .await;
    hub.until_state(&begun, DeploymentState::Migrating).await;
    let ended = hub.finish(&begun).await;
    let log = hub.log(&ended);
    assert_eq!(ended.state, DeploymentState::Succeeded, "{log:?}");

    assert_eq!(
        hub.order(space.id),
        pairs(&[("migrate", 1), ("instance", 1)])
    );
    let ran = hub.ran(space.id);
    assert!(ran[1].2 - ran[0].2 >= 1_000_000_000, "{ran:?}");
    let states = hub.events.kinds("deployment.");
    let at = |state: &str| states.iter().position(|s| s == state).unwrap();
    assert!(
        at("deployment.restoring") < at("deployment.migrating")
            && at("deployment.migrating") < at("deployment.starting"),
        "{states:?}"
    );
    for line in ["made the table", "and the index"] {
        assert_eq!(log.iter().filter(|l| *l == line).count(), 1, "{log:?}");
    }
    let runs = hub.runs(space.id).await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(
        (runs[0].trigger, runs[0].state, runs[0].version_number),
        (RunTrigger::Migrate, RunState::Succeeded, 1)
    );
    assert_eq!(ended.run_id, Some(runs[0].id));

    // Once for the next deployment too.
    hub.deploy(space.id, &migration("")).await;
    let twice = [
        ("migrate", 1),
        ("instance", 1),
        ("migrate", 2),
        ("instance", 2),
    ];
    assert_eq!(hub.order(space.id), pairs(&twice));
    hub.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_old_version_answers_while_a_slow_migration_runs() {
    let place = Place::new();
    let hub = Real::at(&place, RunLimits::default()).await;
    let space = hub.space("shop").await;
    // Each request is a visitor of its own, and takes a slot.
    let idle = "[capacity]\nidle_timeout = \"1s\"\nslots_per_instance = 100\n";
    let first = hub.begin_with(space.id, "", idle).await;
    assert_eq!(hub.finish(&first).await.state, DeploymentState::Succeeded);
    // Nobody visits, and nothing of the space runs: the first visitor has
    // the old version started while the migration runs.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !hub.backend.list().await.unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the instance was not stopped");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let begun = hub.begin(space.id, &migration("sleep 3")).await;
    hub.until_state(&begun, DeploymentState::Migrating).await;
    let since = Instant::now();
    let mut answers = 0;
    while since.elapsed() < Duration::from_secs(2) {
        assert_eq!(hub.answered_by(space.id).await, "1");
        answers += 1;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(answers > 5, "{answers}");
    let now = hub.store.deployment(begun.id).await.unwrap().unwrap();
    assert_eq!(now.state, DeploymentState::Migrating);

    let ended = hub.finish(&begun).await;
    assert_eq!(ended.state, DeploymentState::Succeeded);
    assert_eq!(hub.answered_by(space.id).await, "2");
    hub.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_migration_leaves_the_old_version() {
    let place = Place::new();
    let hub = Real::at(&place, RunLimits::default()).await;
    let space = hub.space("shop").await;
    let first = hub.deploy(space.id, "").await;

    let begun = hub
        .begin(space.id, &migration("echo 'no such column'; exit 3"))
        .await;
    let ended = hub.finish(&begun).await;
    let error = hub.failed(&ended).await;
    assert_eq!(error.code, ErrorCode::DeployMigrationFailed);
    assert_eq!(error.fault, openseat_types::error::Fault::Bundle);
    assert_eq!(error.phase, Some(Phase::Migrate));
    assert!(error.message.contains("code 3"), "{}", error.message);
    assert!(error.message.ends_with(STILL_ACTIVE), "{}", error.message);
    assert!(
        error.log_tail.iter().any(|line| line == "no such column"),
        "{:?}",
        error.log_tail
    );
    assert_eq!(
        hub.order(space.id),
        pairs(&[("instance", 1), ("migrate", 2)])
    );
    assert_eq!(hub.answered_by(space.id).await, "1");
    let row = hub.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(row.active_version_id, first.version_id);
    // It is not tried again.
    let runs = hub.runs(space.id).await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].state, RunState::Failed);
    hub.end().await;
}

/// Writes a file into `RELEASE_TMP`, as a release does with its settings,
/// and notes the directory.
const WRITES_SETTINGS: &str = "umask 077; mkdir -p \"$RELEASE_TMP\"\n\
                               echo secret > \"$RELEASE_TMP/sys.config\"\n\
                               echo \"$RELEASE_TMP\" > \"$OPENSEAT_DATA_DIR/where\"\n";

/// The files `sys.config` below `dir`.
fn settings_in(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            found.extend(settings_in(&entry.path()));
        } else if entry.file_name() == "sys.config" {
            found.push(entry.path());
        }
    }
    found
}

/// The run that wrote its settings had them in its own directory, and
/// nothing of it is left.
async fn its_settings_are_gone(hub: &Real, place: &Place, space: SpaceId, after: &str) {
    let runs = hub.layout.run_run_dir(&InstanceId::new());
    let runs = runs.parent().unwrap();
    let note = hub.layout.space_data(space).join("where");
    let used = std::fs::read_to_string(&note).unwrap();
    assert!(Path::new(used.trim()).starts_with(runs), "{after}: {used}");
    std::fs::remove_file(note).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let left = std::fs::read_dir(runs).map_or(0, Iterator::count);
        let files = settings_in(place.dir.path());
        if files.is_empty() && left == 0 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "after {after}: {files:?}, {left} directories of runs"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A release may write its settings into `RELEASE_TMP`, secrets included.
/// The directory is the run's own and goes with the run, whatever its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_left_of_the_release_tmp_of_a_migration() {
    let place = Place::new();
    let hub = Real::at(&place, RunLimits::default()).await;
    let space = hub.space("shop").await;
    for (more, state) in [
        ("", DeploymentState::Succeeded),
        ("exit 3", DeploymentState::Failed),
        ("sleep 300", DeploymentState::Cancelled),
    ] {
        let program = migration(&format!("{WRITES_SETTINGS}{more}"));
        let begun = hub.begin(space.id, &program).await;
        if state == DeploymentState::Cancelled {
            hub.until_state(&begun, DeploymentState::Migrating).await;
            let deadline = Instant::now() + Duration::from_secs(30);
            // The note is written last.
            while !hub.layout.space_data(space.id).join("where").exists() {
                assert!(Instant::now() < deadline, "the migration wrote nothing");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(settings_in(place.dir.path()).len(), 1);
            hub.deployer.cancel_deployment(begun.id).await.unwrap();
        }
        assert_eq!(hub.finish(&begun).await.state, state);
        its_settings_are_gone(&hub, &place, space.id, &format!("{state:?}")).await;
    }
    hub.end().await;
}

/// A job in an environment of Elixir has the same directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_of_elixir_has_a_release_tmp_that_goes_with_its_run() {
    let place = Place::new();
    let hub = Real::at(&place, RunLimits::default()).await;
    let space = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "elixir-job",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let project = elixir::project("nightly", "").replace("\"elixir\"", "\"elixir-job\"");
    let program = format!("#!/bin/sh\n{WRITES_SETTINGS}");
    let files = [
        ("openseat.toml", project.as_str()),
        ("mix.exs", "defmodule Nightly.MixProject do\nend\n"),
        ("mix.lock", "%{\n}\n"),
        ("release/job", program.as_str()),
    ];
    let bundles = hub.deployer.bundles();
    let bundle = bundles
        .store_archive(space.id, &archive(&files), 0)
        .await
        .unwrap()
        .bundle;
    let begun = hub
        .deployer
        .create_deployment(space.id, bundle.id, hub.user, false)
        .await
        .unwrap();
    assert_eq!(hub.finish(&begun).await.state, DeploymentState::Succeeded);
    let asked = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let run = hub.store.run(asked.id).await.unwrap().unwrap();
        if run.state.is_terminal() {
            assert_eq!(run.state, RunState::Succeeded, "{run:?}");
            break;
        }
        assert!(Instant::now() < deadline, "the run did not end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    its_settings_are_gone(&hub, &place, space.id, "the job").await;
    hub.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_past_its_time_is_stopped() {
    let place = Place::new();
    let limits = RunLimits {
        migrate_timeout: Duration::from_secs(1),
        ..RunLimits::default()
    };
    let hub = Real::at(&place, limits).await;
    let space = hub.space("shop").await;
    hub.deploy(space.id, "").await;

    // It hears the signal and goes on, so it is ended by force.
    let stubborn = "trap 'echo \"term 2 $(date +%s%N)\" >> \"$HOME/ran\"' TERM\n\
                    while :; do sleep 0.1; done";
    let begun = hub.begin(space.id, &migration(stubborn)).await;
    let ended = hub.finish(&begun).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let error = hub.failed(&ended).await;
    assert_eq!(error.code, ErrorCode::DeployMigrationTimeout);
    assert_eq!(error.phase, Some(Phase::Migrate));
    assert!(
        error.message.contains("elixir.migrate_timeout"),
        "{}",
        error.message
    );
    assert!(error.message.ends_with(STILL_ACTIVE), "{}", error.message);
    let ran = hub.ran(space.id);
    assert_eq!(
        hub.order(space.id),
        pairs(&[("instance", 1), ("migrate", 2), ("term", 2)])
    );
    let second = 1_000_000_000;
    assert!(ran[2].2 - ran[1].2 >= second * 9 / 10, "{ran:?}");
    let grace = now - ran[2].2;
    assert!(grace >= 9 * second && grace < 30 * second, "{grace}");
    assert_eq!(hub.answered_by(space.id).await, "1");
    hub.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_deployment_that_fails_to_migrate_leaves_the_space_undeployed() {
    let place = Place::new();
    let hub = Real::at(&place, RunLimits::default()).await;
    let space = hub.space("shop").await;
    let ended = hub
        .finish(&hub.begin(space.id, &migration("exit 1")).await)
        .await;
    let error = hub.failed(&ended).await;
    assert_eq!(error.code, ErrorCode::DeployMigrationFailed);
    assert!(error.message.ends_with(NONE_ACTIVE), "{}", error.message);
    let row = hub.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(row.active_version_id, None);
    assert_eq!(hub.order(space.id), pairs(&[("migrate", 1)]));
    assert!(hub.backend.list().await.unwrap().is_empty());

    // The next one runs it again.
    hub.deploy(space.id, &migration("")).await;
    hub.end().await;
}

/// The Hub is gone at once, as a process that is killed. The next one ends
/// what it left.
#[test]
fn a_hub_that_stops_during_a_migration_leaves_nothing_running() {
    let place = Place::new();
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    };
    let first = runtime();
    let (space, begun, pid) = first.block_on(async {
        let hub = Real::at(&place, RunLimits::default()).await;
        let space = hub.space("shop").await;
        hub.deploy(space.id, "").await;
        let begun = hub.begin(space.id, &migration("sleep 600")).await;
        let data = hub.layout.space_data(space.id).join("ran");
        let deadline = Instant::now() + Duration::from_secs(30);
        let pid = loop {
            let ran = std::fs::read_to_string(&data).unwrap();
            if let Some(line) = ran.lines().find(|line| line.starts_with("migrate")) {
                break line.split(' ').nth(3).unwrap().to_owned();
            }
            assert!(Instant::now() < deadline, "no migration: {ran}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        (space, begun, pid)
    });
    first.shutdown_timeout(Duration::from_secs(10));
    let process = PathBuf::from("/proc").join(&pid);
    assert!(process.exists(), "the migration outlives the Hub");

    let second = runtime();
    second.block_on(async {
        let hub = Real::starting(&place, RunLimits::default()).await;
        hub.deployer.recover().await.unwrap();
        let specs = hub.deployer.wanted_specs().await.unwrap();
        hub.dispatcher.adopt(specs.wanted).await.unwrap();
        hub.deployer.resume_runs().await.unwrap();
        hub.deployer.start_runner();
        let ended = hub.store.deployment(begun.id).await.unwrap().unwrap();
        assert_eq!(ended.state, DeploymentState::Failed);
        assert_eq!(ended.error_code, Some(ErrorCode::DeployInterrupted));
        let deadline = Instant::now() + Duration::from_secs(30);
        while process.exists() {
            assert!(Instant::now() < deadline, "the migration still runs");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let runs = hub.runs(space.id).await;
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert!(runs[0].state.is_terminal(), "{:?}", runs[0]);
        assert_eq!(hub.answered_by(space.id).await, "1");
        assert_eq!(hub.order(space.id).last().unwrap().0, "migrate");
        hub.end().await;
    });
}

/// A Hub over the fake backend that knows the type `elixir`.
async fn fake(runs: RunLimits) -> Hub {
    let host = Hub::host(elixir::registry()).await;
    let settings = elixir::settings(host.dir.path());
    let mut config = openseat_deploy::DeployConfig { runs, ..config() };
    config.volumes.measured_quotas = true;
    let hub = Hub::on_with_settings(host, config, settings);
    hub.deployer.start_runner();
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    hub
}

async fn elixir_space(hub: &Hub, name: &str) -> Space {
    hub.deployer
        .ensure_space(&name.parse().unwrap(), "elixir", None, None, hub.user)
        .await
        .unwrap()
        .0
}

/// Ends the deployment while the clock goes on.
async fn over(hub: &Hub, begun: &Deployment) -> Deployment {
    hub.until("the deployment to end", || async {
        hub.clock.advance(Duration::from_millis(500));
        hub.deployment(begun.id).await.state.is_terminal()
    })
    .await;
    hub.finish(begun.id).await
}

/// Deploys a version whose program says `text`.
async fn deployed(hub: &Hub, space: &Space, text: &str) -> Deployment {
    let project = elixir::project(space.name.as_str(), "");
    let begun = hub
        .begin(space.id, &elixir::files(&project, text, "migrate"))
        .await;
    let ended = over(hub, &begun).await;
    assert_eq!(
        ended.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&ended)
    );
    ended
}

/// How many migrations the space has had.
async fn migrations(hub: &Hub, space: &Space) -> usize {
    let runs = hub.store.list_runs(space.id, None, 50).await.unwrap();
    assert!(runs.iter().all(|run| run.trigger == RunTrigger::Migrate));
    assert_eq!(runs.len(), hub.fake.run_specs().len());
    runs.len()
}

/// A Git service whose branch is at one commit, with these files.
struct OneCommit {
    deployer: Deployer<TestStore>,
    files: Vec<(String, String)>,
}

impl SourcePoller for OneCommit {
    fn head<'a>(
        &'a self,
        _: &'a FollowedSource,
    ) -> PortFuture<'a, std::result::Result<String, PollError>> {
        Box::pin(async { Ok("c0ffee".to_owned()) })
    }
    fn fetch<'a>(
        &'a self,
        source: &'a FollowedSource,
        _: &'a str,
    ) -> PortFuture<'a, Result<FetchedBundle>> {
        Box::pin(async move {
            let files: Vec<(&str, &str)> = self
                .files
                .iter()
                .map(|(name, text)| (name.as_str(), text.as_str()))
                .collect();
            let bundles = self.deployer.bundles();
            let stored = bundles
                .store_archive(source.space, &archive(&files), 0)
                .await?;
            Ok(FetchedBundle {
                bundle: stored.bundle.id,
                existing: stored.existing,
            })
        })
    }
}

struct MayDeploy;

impl FollowGuard for MayDeploy {
    fn owner_can_deploy<'a>(
        &'a self,
        _: &'a FollowedSource,
        _: i64,
    ) -> PortFuture<'a, Result<Option<FollowStop>>> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_deployment_migrates() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    let first = deployed(&hub, &space, "one").await;
    deployed(&hub, &space, "two").await;
    assert_eq!(migrations(&hub, &space).await, 2);
    let one = hub
        .store
        .version(first.version_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(one.plan.service().unwrap().before_start.is_some());

    // A rollback, and an activation of the later version again.
    for number in [1, 2] {
        let change = hub
            .deployer
            .activate_version(space.id, hub.user, number, true, Asked::by_the_hub())
            .await
            .unwrap();
        assert_eq!(hub.succeeded(&change).await.state, ChangeState::Succeeded);
        assert_eq!(migrations(&hub, &space).await, 2, "version {number}");
    }

    let restart = hub.deployer.restart(space.id, hub.user).await.unwrap();
    hub.succeeded(&restart).await;
    assert_eq!(migrations(&hub, &space).await, 2);

    let secret = hub
        .deployer
        .set_secret(space.id, hub.user, "API_KEY", "x", false)
        .await
        .unwrap();
    hub.succeeded(&secret).await;
    assert_eq!(migrations(&hub, &space).await, 2);

    let mut settings = hub.reload(space.id).await.settings;
    settings.launch.env.insert("COLOUR".into(), "red".into());
    let changed = hub
        .deployer
        .change_settings(space.id, hub.user, settings, None, false)
        .await
        .unwrap();
    let openseat_deploy::SettingsOutcome::Change(change) = changed else {
        panic!("the instances were not replaced: {changed:?}");
    };
    hub.succeeded(&change).await;
    assert_eq!(migrations(&hub, &space).await, 2);

    // A rebuild is a deployment of its own, of the version that is active.
    let admin = hub.administrator("operator").await;
    let request = RebuildRequest {
        spaces: vec!["shop".parse().unwrap()],
        ..RebuildRequest::default()
    };
    let rebuild = hub
        .deployer
        .start_rebuild(admin, request, &|_| true, &|_| true, &|_| true)
        .await
        .unwrap();
    hub.until("the rebuild to end", || async {
        hub.clock.advance(Duration::from_millis(500));
        let now = hub.deployer.rebuild(rebuild.id).await.unwrap().unwrap();
        now.state != RebuildState::Running
    })
    .await;
    let newest = &hub.store.list_deployments(space.id, None, 1).await.unwrap()[0];
    assert_eq!(
        (newest.trigger, newest.state),
        (DeploymentTrigger::Rebuild, DeploymentState::Succeeded),
        "{:?}",
        hub.deployer.deployment_error(newest)
    );
    assert_eq!(migrations(&hub, &space).await, 2);

    // A commit of a followed source is a deployment like any other.
    let project = elixir::project("shop", "");
    let files = elixir::files(&project, "three", "migrate");
    hub.deployer.set_follow(FollowParts {
        poller: Arc::new(OneCommit {
            deployer: hub.deployer.clone(),
            files: files
                .iter()
                .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
                .collect(),
        }),
        guard: Arc::new(MayDeploy),
        interval: Duration::from_secs(300),
    });
    follow(&hub, &space).await;
    hub.deployer.tick_follow().await.unwrap();
    hub.until("the commit to be deployed", || async {
        hub.clock.advance(Duration::from_secs(1));
        hub.deployer.tick_follow().await.unwrap();
        let newest = &hub.store.list_deployments(space.id, None, 1).await.unwrap()[0];
        newest.trigger == DeploymentTrigger::Follow && newest.state.is_terminal()
    })
    .await;
    let newest = &hub.store.list_deployments(space.id, None, 1).await.unwrap()[0];
    assert_eq!(newest.state, DeploymentState::Succeeded);
    assert_eq!(migrations(&hub, &space).await, 3);
}

/// Makes the space follow a branch.
async fn follow(hub: &Hub, space: &Space) {
    let github = Integration {
        id: IntegrationId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        name: "github".into(),
        display_name: "GitHub".into(),
        template: Template::Github,
        kind: IntegrationKind::User,
        base_url: None,
        endpoints: None,
        client_id: "id".into(),
        client_secret_key_id: "k".into(),
        client_secret_ciphertext: vec![1],
        scopes: vec!["repo".into()],
    };
    hub.store.insert_integration(&github).await.unwrap();
    hub.store
        .put_source(&Source {
            space_id: space.id,
            created_at: hub.now(),
            updated_at: hub.now(),
            revision: 1,
            integration_id: github.id,
            repository: "acme/shop".into(),
            git_ref: "main".into(),
            path: ".".into(),
            set_by: hub.user,
            set_at: hub.now(),
            follow: true,
            tried_commit: None,
            tries: 0,
            tried_given_up: false,
            stopped_reason: None,
            poll_requested_at: None,
            early_polled_at: None,
        })
        .await
        .unwrap();
}

/// The only place for a run is taken. The deployment says `migrating`, and
/// a cancel ends it before the migration began.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_cancelled_while_its_migration_waits_runs_nothing() {
    let hub = fake(RunLimits {
        concurrent: 1,
        ..RunLimits::default()
    })
    .await;
    let holder = elixir_space(&hub, "holder").await;
    let space = elixir_space(&hub, "shop").await;
    hub.fake.push_run_behaviour(RunBehaviour::Hangs);
    let project = elixir::project("holder", "");
    let holding = hub
        .begin(holder.id, &elixir::files(&project, "one", "migrate"))
        .await;
    hub.until("the place to be taken", || async {
        hub.clock.advance(Duration::from_millis(500));
        !hub.fake.running_runs().is_empty()
    })
    .await;

    let project = elixir::project("shop", "");
    let begun = hub
        .begin(space.id, &elixir::files(&project, "one", "migrate"))
        .await;
    hub.until("the migration to wait", || async {
        hub.clock.advance(Duration::from_millis(500));
        let waiting = hub.store.list_unfinished_runs_of(space.id).await.unwrap();
        waiting.iter().any(|run| run.state == RunState::Queued)
    })
    .await;
    assert_eq!(
        hub.deployment(begun.id).await.state,
        DeploymentState::Migrating
    );
    hub.deployer.cancel_deployment(begun.id).await.unwrap();
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.state, DeploymentState::Cancelled);
    assert_eq!(ended.error_code, Some(ErrorCode::DeployCancelled));
    assert_eq!(
        message(&hub, &ended),
        "the deployment was cancelled before its migration started. The database was not \
         changed by it. No version of this space is active yet."
    );
    let runs = hub.store.list_runs(space.id, None, 50).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].state, RunState::Cancelled);
    assert_eq!(hub.fake.run_specs().len(), 1, "the holder's alone");
    assert_eq!(hub.starts(), 0);
    assert_eq!(hub.reload(space.id).await.active_version_id, None);

    hub.deployer.cancel_deployment(holding.id).await.unwrap();
    over(&hub, &holding).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_has_the_variables_and_volumes_of_an_instance() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    deployed(&hub, &space, "one").await;
    let secret = hub
        .deployer
        .set_secret(space.id, hub.user, "API_KEY", "hidden", false)
        .await
        .unwrap();
    hub.succeeded(&secret).await;
    // The backend is said to be of the kind that keeps volumes here.
    let kinds = [(DEFAULT.to_owned(), "process".to_owned())];
    hub.store.sync_backends(&kinds, hub.now()).await.unwrap();
    let mut shops = openseat_store::conformance::galaxy("shops");
    shops.bounds.max_volumes = 1;
    shops.bounds.volume_quota = 1 << 30;
    let owner = openseat_store::conformance::galaxy_member(
        &shops,
        openseat_store::model::Principal::User(hub.user),
        "owner",
    );
    hub.store.insert_galaxy(&shops, &owner, 100).await.unwrap();
    let galaxy = shops.id;
    hub.give(space.id, galaxy).await;
    let then = hub.now() - 2 * 60 * 60_000;
    hub.on_the_database(&format!("UPDATE nodes SET created_at = {then}"))
        .await;
    let volume = hub
        .deployer
        .create_volume(
            openseat_deploy::NewVolume {
                galaxy,
                name: "raw-files".parse().unwrap(),
                kind: openseat_types::config::BackendKind::Process,
                backend: None,
                quota: 10 << 20,
                shared_writers: false,
            },
            hub.user,
        )
        .await
        .unwrap();
    let mount = openseat_deploy::NewMount {
        volume: volume.id,
        space: space.id,
        revision: hub.reload(space.id).await.revision,
        path: "/mnt/data".to_owned(),
        read_only: false,
    };
    let (change, _) = hub.deployer.mount(mount, hub.user).await.unwrap();
    if let Some(change) = change {
        hub.succeeded(&change).await;
    }

    let project = elixir::project(
        "shop",
        "[launch]\nenv = { COLOUR = \"red\" }\n\n[resources]\nmemory = \"512MiB\"\ncpu = 0.5\n",
    );
    let begun = hub
        .begin(space.id, &elixir::files(&project, "two", "migrate"))
        .await;
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.state, DeploymentState::Succeeded);

    let run = hub.fake.run_specs().last().unwrap().clone();
    let ready = hub.instances(space.id, InstanceState::Ready);
    let instance = hub.spec_of(ready.last().unwrap());
    assert_eq!(run.version_id, instance.version_id);
    assert_eq!(run.command[1], "Hello.Release.migrate");
    assert_eq!(
        Path::new(&run.command[0]),
        instance.env_path.join("bin/migrate")
    );
    assert_eq!(run.limits, instance.limits);
    assert_eq!(run.network, instance.network);
    assert_eq!(run.workdir, instance.workdir);
    assert_eq!(run.bundle_path, instance.bundle_path);
    assert_eq!(run.env_path.as_ref(), Some(&instance.env_path));
    assert_eq!(run.space_data_path, instance.space_data_path);
    assert_eq!(run.interpreter_path, None);
    assert_eq!(run.volumes, instance.volumes);
    assert_eq!(run.volumes.len(), 1);
    assert_eq!((run.output_path, run.work_path), (None, None));
    assert!(!run.loopback);
    assert_eq!(run.timeout.as_std(), Duration::from_secs(600));

    let data = instance.space_data_path.to_string_lossy();
    assert_eq!(run.env["HOME"], data);
    assert_eq!(run.env["API_KEY"], "hidden");
    assert_eq!(run.env["COLOUR"], "red");
    assert_eq!(run.env["OPENSEAT_VOLUME_RAW_FILES"], "/mnt/data");
    assert!(run.env.contains_key("RELEASE_TMP"));
    // Those of one unit alone, and the variable of the plan that names the
    // socket, which a migration does not have.
    let shared = |env: &BTreeMap<String, String>| {
        let mut env = env.clone();
        for own in [
            "OPENSEAT_SOCKET",
            "OPENSEAT_INSTANCE",
            "RELEASE_TMP",
            "OPENSEAT_RUN",
            "OPENSEAT_VARIANT",
            "ITS_SOCKET",
        ] {
            env.remove(own);
        }
        env
    };
    assert_eq!(shared(&run.env), shared(&instance.env));
    assert!(!run.env.contains_key("OPENSEAT_SOCKET"));
    assert!(!run.env.contains_key("ITS_SOCKET"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_can_ask_for_a_migration_run() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    deployed(&hub, &space, "one").await;
    // A request of the API, of the space on its Hub socket, of its
    // schedule, and one that names the trigger itself.
    for trigger in RunTrigger::ALL {
        let error = hub
            .deployer
            .request_run_by(space.id, Some(hub.user), trigger)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestInvalid, "{trigger:?}");
        assert!(
            error.message.contains("is a service of type `elixir`"),
            "{}",
            error.message
        );
    }
    assert_eq!(migrations(&hub, &space).await, 1);
}

/// The message of a deployment that did not succeed.
fn message(hub: &Hub, ended: &Deployment) -> String {
    hub.deployer.deployment_error(ended).unwrap().message
}

/// The lines of the deployment's log.
fn lines(hub: &Hub, of: &Deployment) -> Vec<String> {
    let records = hub.deployer.logs().read(of.id, 0);
    let text = records.into_iter().filter_map(|record| match record.event {
        DeploymentLogEvent::Line(line) => Some(line.text),
        _ => None,
    });
    text.collect()
}

/// The migration of the space that is not over.
async fn unfinished(hub: &Hub, space: &Space) -> Option<Run> {
    let runs = hub.store.list_unfinished_runs_of(space.id).await.unwrap();
    runs.into_iter().next()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_migration_says_what_it_may_leave() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    let project = elixir::project("shop", "");
    for active in [
        "No version of this space is active yet.",
        "The previous version is still active.",
    ] {
        hub.fake.push_run_behaviour(RunBehaviour::Hangs);
        let begun = hub
            .begin(space.id, &elixir::files(&project, active, "migrate"))
            .await;
        hub.until("the migration to run", || async {
            hub.clock.advance(Duration::from_millis(500));
            !hub.fake.running_runs().is_empty()
        })
        .await;
        hub.deployer.cancel_deployment(begun.id).await.unwrap();
        let ended = over(&hub, &begun).await;
        assert_eq!(ended.error_code, Some(ErrorCode::DeployCancelled));
        assert_eq!(
            message(&hub, &ended),
            format!(
                "the deployment was cancelled during its migration. {active} A part of the \
                 changes may already be in the database, and the Hub does not undo them. The \
                 next deployment runs the migration again."
            )
        );
        assert!(hub.fake.running_runs().is_empty());
        deployed(&hub, &space, &format!("after: {active}")).await;
    }
}

/// A person can cancel the run of the migration instead of its deployment:
/// that is a cancel of the deployment too, and no fault of the bundle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_cancelled_by_its_run_cancels_the_deployment() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    let (begun, run) = hanging(&hub, &space).await;
    hub.deployer
        .cancel_run(run.id, Some(hub.user))
        .await
        .unwrap();
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.state, DeploymentState::Cancelled);
    assert_eq!(ended.error_code, Some(ErrorCode::DeployCancelled));
    assert_eq!(
        message(&hub, &ended),
        "the deployment was cancelled during its migration. No version of this space is active \
         yet. A part of the changes may already be in the database, and the Hub does not undo \
         them. The next deployment runs the migration again."
    );
}

/// The first version of a project without the lines for the socket: its
/// migration succeeds and its instance is never ready. The lines can be
/// copied: nothing stands behind them. No earlier version is spoken of.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lines_of_the_socket_end_the_message_after_a_migration() {
    use openseat_types::plan::ELIXIR_SOCKET_LINES;
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    hub.fake
        .push_behaviour(openseat_exec::fake::Behaviour::NeverReady);
    let project = elixir::project("shop", "");
    let begun = hub
        .begin(space.id, &elixir::files(&project, "one", "migrate"))
        .await;
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.error_code, Some(ErrorCode::InstanceReadinessTimeout));
    let said = message(&hub, &ended);
    assert!(
        said.ends_with(&format!("\n\n{ELIXIR_SOCKET_LINES}")),
        "{said}"
    );
    let (before, _) = said.split_once("\n\n").unwrap();
    let then = "No version of this space is active yet. The migration of this deployment \
                succeeded, and its changes stay in the database. An Elixir application must listen";
    assert!(before.contains(then), "{said}");
    assert!(!said.contains("previous version"), "{said}");
}

/// The runs of a service are its migrations. A migration that ends leaves
/// `runs_kept` of them; when the number is made smaller, the housekeeping
/// does it. A version whose run is gone is still a target of a rollback, and
/// its deployment names no run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_housekeeping_keeps_as_many_migrations_as_the_space_says() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    let mut begun = Vec::new();
    for text in ["one", "two", "three", "four"] {
        begun.push(deployed(&hub, &space, text).await.id);
    }
    let kept = async || {
        let runs = hub.store.list_runs(space.id, None, 50).await.unwrap();
        runs.len()
    };
    assert_eq!(kept().await, 4);
    let oldest = hub.deployment(begun[0]).await.run_id.unwrap();
    let log = openseat_exec::runs::run_log(&hub.layout, oldest);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "ran\n").unwrap();

    let mut space = hub.store.space(space.id).await.unwrap().unwrap();
    space.settings.retention.runs_kept = Some(2);
    let space = hub.store.update_space(&space).await.unwrap();
    let report = hub.deployer.run_once(hub.now()).await;
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(kept().await, 2);
    assert!(!log.exists(), "its log goes with it");
    for (n, id) in begun.iter().enumerate() {
        assert_eq!(hub.deployment(*id).await.run_id.is_some(), n >= 2);
    }
    let change = hub
        .deployer
        .activate_version(space.id, hub.user, 1, true, Asked::by_the_hub())
        .await
        .unwrap();
    assert_eq!(hub.succeeded(&change).await.state, ChangeState::Succeeded);
}

/// The space's gate is held while a migration waits, so the wait has an
/// end: `timeouts.queue`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_that_finds_no_place_says_so_and_ends_with_nothing_run() {
    let host = Hub::host(elixir::registry()).await;
    let settings = elixir::settings(host.dir.path());
    let mut config = config();
    config.runs.concurrent = 0;
    config.timeouts.queue = Duration::from_secs(120);
    let hub = Hub::on_with_settings(host, config, settings);
    hub.deployer.start_runner();
    let space = elixir_space(&hub, "shop").await;
    let project = elixir::project("shop", "");
    let begun = hub
        .begin(space.id, &elixir::files(&project, "one", "migrate"))
        .await;
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::DeployInProgress));
    let said = message(&hub, &ended);
    assert!(said.contains("no free place for a run in 2m"), "{said}");
    assert!(
        said.contains("The database was not changed by it. No version of this space is active"),
        "{said}"
    );
    let log = lines(&hub, &ended);
    let waits = "the migration waits for a free place for a run";
    assert_eq!(log.iter().filter(|l| *l == waits).count(), 1, "{log:?}");
    let runs = hub.store.list_runs(space.id, None, 50).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        (runs[0].state, runs[0].started_at),
        (RunState::Cancelled, None)
    );
    assert!(hub.fake.run_specs().is_empty());
    assert_eq!(hub.starts(), 0);
}

/// The unit of an earlier migration that could not be stopped may still
/// change the database: the next one waits for it, and not for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_waits_for_the_unit_of_an_earlier_one() {
    let host = Hub::host(elixir::registry()).await;
    let settings = elixir::settings(host.dir.path());
    let mut config = config();
    config.timeouts.queue = Duration::from_secs(120);
    let hub = Hub::on_with_settings(host, config, settings);
    hub.deployer.start_runner();
    hub.fake.set_run_behaviour(RunBehaviour::succeeds(&[]));
    let space = elixir_space(&hub, "shop").await;
    deployed(&hub, &space, "one").await;
    let first = hub
        .store
        .list_runs(space.id, None, 1)
        .await
        .unwrap()
        .remove(0);
    let unit = openseat_store::model::StrayUnit {
        run_id: first.id,
        space_id: space.id,
        instance_id: InstanceId::new(),
        until: hub.now() + 24 * 60 * 60_000,
    };
    hub.store.put_stray_unit(&unit, hub.now()).await.unwrap();
    let project = elixir::project("shop", "");
    let begun = hub
        .begin(space.id, &elixir::files(&project, "two", "migrate"))
        .await;
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.error_code, Some(ErrorCode::DeployInProgress));
    let said = message(&hub, &ended);
    assert!(
        said.contains("an earlier migration of this space may still be running")
            && said.contains("The previous version is still active."),
        "{said}"
    );
    assert_eq!(hub.fake.run_specs().len(), 1, "nothing was run");

    let begun = hub
        .begin(space.id, &elixir::files(&project, "three", "migrate"))
        .await;
    let waits = "the migration waits until an earlier migration of this space has ended";
    hub.until("the wait to be said", || async {
        hub.clock.advance(Duration::from_millis(500));
        lines(&hub, &begun).iter().any(|line| line == waits)
    })
    .await;
    assert_eq!(hub.fake.run_specs().len(), 1);
    hub.store.delete_stray_unit(first.id).await.unwrap();
    assert_eq!(over(&hub, &begun).await.state, DeploymentState::Succeeded);
    assert_eq!(hub.fake.run_specs().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_after_the_migration_says_that_its_changes_stay() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    deployed(&hub, &space, "one").await;
    hub.fake
        .set_behaviour(openseat_exec::fake::Behaviour::ExitsAtStart { code: 1 });
    let project = elixir::project("shop", "");
    let begun = hub
        .begin(space.id, &elixir::files(&project, "two", "migrate"))
        .await;
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    let said = message(&hub, &ended);
    assert!(said.ends_with(ITS_CHANGES), "{said}");

    // Without a migration there is nothing to say.
    let begun = hub
        .begin(space.id, &elixir::files(&project, "three", ""))
        .await;
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    let said = message(&hub, &ended);
    assert!(!said.contains("migration"), "{said}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_timeout_names_the_key_that_applied() {
    let hub = fake(RunLimits {
        migrate_timeout: Duration::from_secs(60),
        migrate_timeout_key: "limits.run_timeout",
        ..RunLimits::default()
    })
    .await;
    let space = elixir_space(&hub, "shop").await;
    hub.fake.push_run_behaviour(RunBehaviour::Hangs);
    let project = elixir::project("shop", "");
    let begun = hub
        .begin(space.id, &elixir::files(&project, "one", "migrate"))
        .await;
    hub.until("the migration to run", || async {
        hub.clock.advance(Duration::from_millis(500));
        !hub.fake.running_runs().is_empty()
    })
    .await;
    let going = unfinished(&hub, &space).await.unwrap();
    assert!(hub.fake.end_run(going.id, RunEnd::TimedOut, None));
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.error_code, Some(ErrorCode::DeployMigrationTimeout));
    let said = message(&hub, &ended);
    assert!(
        said.contains("(`limits.run_timeout`)") && !said.contains("migrate_timeout"),
        "{said}"
    );
}

/// The Hub does not know how far a lost migration came: its own fault, and
/// still nothing that is tried again by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_migration_of_a_followed_commit_is_not_tried_again() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    hub.fake.set_run_behaviour(RunBehaviour::Lost);
    let project = elixir::project("shop", "");
    let files = elixir::files(&project, "one", "migrate");
    hub.deployer.set_follow(FollowParts {
        poller: Arc::new(OneCommit {
            deployer: hub.deployer.clone(),
            files: files
                .iter()
                .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
                .collect(),
        }),
        guard: Arc::new(MayDeploy),
        interval: Duration::from_secs(300),
    });
    follow(&hub, &space).await;
    hub.until("the commit to be tried", || async {
        hub.clock.advance(Duration::from_secs(1));
        hub.deployer.tick_follow().await.unwrap();
        let all = hub.store.list_deployments(space.id, None, 5).await.unwrap();
        all.first().is_some_and(|newest| newest.state.is_terminal())
    })
    .await;
    let ended = hub
        .store
        .list_deployments(space.id, None, 5)
        .await
        .unwrap()
        .remove(0);
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert_eq!(error.code, ErrorCode::RunLost);
    assert_eq!(error.fault, openseat_types::error::Fault::Hub);
    assert!(
        error.message.contains("does not know how far it came")
            && error
                .message
                .contains("No version of this space is active yet."),
        "{}",
        error.message
    );
    for _ in 0..60 {
        hub.clock.advance(Duration::from_secs(60));
        hub.deployer.tick_follow().await.unwrap();
        hub.breathe().await;
    }
    let all = hub.store.list_deployments(space.id, None, 5).await.unwrap();
    assert_eq!(all.len(), 1, "it was tried again");
    let source = hub.store.source(space.id).await.unwrap().unwrap();
    assert!(source.tried_given_up, "{source:?}");
}

/// A migration that only waited ran nothing: following tries its commit
/// again, as after any other cause that passes, three times in all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_commit_whose_migration_only_waited_is_tried_again() {
    let host = Hub::host(elixir::registry()).await;
    let settings = elixir::settings(host.dir.path());
    let mut config = config();
    config.runs.concurrent = 0;
    config.timeouts.queue = Duration::from_secs(120);
    let hub = Hub::on_with_settings(host, config, settings);
    hub.deployer.start_runner();
    let space = elixir_space(&hub, "shop").await;
    let project = elixir::project("shop", "");
    let files = elixir::files(&project, "one", "migrate");
    hub.deployer.set_follow(FollowParts {
        poller: Arc::new(OneCommit {
            deployer: hub.deployer.clone(),
            files: files
                .iter()
                .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
                .collect(),
        }),
        guard: Arc::new(MayDeploy),
        interval: Duration::from_secs(300),
    });
    follow(&hub, &space).await;
    hub.until("the commit to be tried", || async {
        hub.clock.advance(Duration::from_secs(1));
        hub.deployer.tick_follow().await.unwrap();
        let all = hub.store.list_deployments(space.id, None, 5).await.unwrap();
        all.first().is_some_and(|newest| newest.state.is_terminal())
    })
    .await;
    let ended = hub.store.list_deployments(space.id, None, 5).await.unwrap();
    let error = hub.deployer.deployment_error(&ended[0]).unwrap();
    assert_eq!(error.code, ErrorCode::DeployInProgress);
    let source = hub.store.source(space.id).await.unwrap().unwrap();
    assert!(!source.tried_given_up, "{source:?}");
    hub.until("the commit to be given up", || async {
        hub.clock.advance(Duration::from_secs(1));
        hub.deployer.tick_follow().await.unwrap();
        let source = hub.store.source(space.id).await.unwrap().unwrap();
        source.tried_given_up
    })
    .await;
    let all = hub.store.list_deployments(space.id, None, 5).await.unwrap();
    assert_eq!(all.len(), 3, "three tries");
    assert!(hub.fake.run_specs().is_empty());
}

/// Nobody takes a migration that its deployment does not name, so a
/// deployment that cannot name it ends, and its run does too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_that_its_deployment_cannot_name_is_not_run() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    let names = Some("NEW.run_id IS NOT NULL");
    hub.refuse_writes(
        ("names_no_run", "no run is named"),
        "UPDATE",
        "deployments",
        names,
        names,
    )
    .await;
    let project = elixir::project("shop", "");
    let begun = hub
        .begin(space.id, &elixir::files(&project, "one", "migrate"))
        .await;
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    let said = message(&hub, &ended);
    assert!(
        said.starts_with("the migration was not started:")
            && said.contains("The database was not changed by it."),
        "{said}"
    );
    let runs = hub.store.list_runs(space.id, None, 5).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        (runs[0].state, runs[0].started_at),
        (RunState::Cancelled, None)
    );
    assert!(hub.fake.run_specs().is_empty());
    hub.allow_writes("names_no_run", "deployments").await;
    deployed(&hub, &space, "two").await;
}

/// The deployment names its migration right after the run is stored. A node
/// that stopped in between leaves a run that nobody takes: it is ended after
/// a minute, and not before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_that_no_deployment_names_is_ended_after_a_minute() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    deployed(&hub, &space, "one").await;
    let runs = hub.store.list_runs(space.id, None, 5).await.unwrap();
    let left = Run {
        id: openseat_types::id::RunId::new(),
        state: RunState::Queued,
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        started_at: None,
        finished_at: None,
        instance_id: None,
        exit_code: None,
        time_limit: None,
        ..runs[0].clone()
    };
    hub.store.insert_run(&left).await.unwrap();
    let state = async || hub.store.run(left.id).await.unwrap().unwrap().state;
    while hub.now() < left.created_at + 58_000 {
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
        assert_eq!(state().await, RunState::Queued);
    }
    hub.until("the run to be ended", || async {
        hub.clock.advance(Duration::from_millis(500));
        state().await == RunState::Cancelled
    })
    .await;
    assert!(hub.now() > left.created_at + 60_000);
    assert_eq!(hub.fake.run_specs().len(), 1, "nothing was run");
}

/// The migration that runs on the fake backend, with its deployment.
async fn hanging(hub: &Hub, space: &Space) -> (Deployment, Run) {
    hub.fake.push_run_behaviour(RunBehaviour::Hangs);
    let project = elixir::project("shop", "");
    let begun = hub
        .begin(space.id, &elixir::files(&project, "one", "migrate"))
        .await;
    hub.until("the migration to run", || async {
        hub.clock.advance(Duration::from_millis(500));
        !hub.fake.running_runs().is_empty()
    })
    .await;
    (begun, unfinished(hub, space).await.unwrap())
}

/// A unit that may still run is recorded, so that no other migration starts
/// beside it. When it is neither stopped nor recorded, the run does not end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_whose_unit_is_neither_stopped_nor_recorded_does_not_end() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    let (begun, run) = hanging(&hub, &space).await;
    let refused = ("records_no_unit", "no unit is recorded");
    hub.refuse_writes(refused, "INSERT", "stray_units", None, None)
        .await;
    hub.fake.fail_stops_of(run.id);
    // The backend does not know the run any more: it is given up.
    hub.fake
        .fail_run_status(Some(openseat_types::error::Error::new(
            ErrorCode::RunLost,
            "no such run",
        )));
    for _ in 0..200 {
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
    }
    let row = hub.store.run(run.id).await.unwrap().unwrap();
    assert_eq!(row.state, RunState::Running, "{row:?}");
    assert!(!hub.deployment(begun.id).await.state.is_terminal());

    hub.allow_writes("records_no_unit", "stray_units").await;
    let ended = over(&hub, &begun).await;
    assert_eq!(ended.error_code, Some(ErrorCode::RunLost));
    let units = hub.store.stray_units(space.id, hub.now()).await.unwrap();
    let units: Vec<_> = units.iter().map(|unit| unit.run_id).collect();
    assert_eq!(units, [run.id]);
}

/// A node that was declared gone comes back and stops the migration it ran:
/// the next one need not wait for that unit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_returns_stops_its_lost_migration_and_removes_the_record() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    let (_, run) = hanging(&hub, &space).await;
    // What the janitor of another node writes of it.
    let node = NodeId("node-1".into());
    assert!(hub.store.leave_member(&node, true).await.unwrap());
    let lost = Run {
        state: RunState::Lost,
        reason: Some(ErrorCode::RunLost),
        finished_at: Some(hub.now()),
        ..run.clone()
    };
    hub.store
        .update_run(&lost, RunState::Running)
        .await
        .unwrap();
    let unit = openseat_store::model::StrayUnit {
        run_id: run.id,
        space_id: space.id,
        instance_id: run.instance_id.clone().unwrap(),
        until: hub.now() + 24 * 60 * 60_000,
    };
    hub.store.put_stray_unit(&unit, hub.now()).await.unwrap();
    assert_eq!(hub.fake.running_runs(), [run.id]);

    hub.deployer.set_member("node-1b");
    let report = hub.deployer.take_back_member("node-1").await;
    assert_eq!(report.stopped, [run.id], "{report:?}");
    assert!(hub.fake.running_runs().is_empty());
    let units = hub.store.stray_units(space.id, hub.now()).await.unwrap();
    assert!(units.is_empty(), "{units:?}");
}

/// A node that was declared gone comes back and takes its migration back, but
/// can neither stop its unit nor record it. The row stays, and the node goes
/// on trying: the space's next migration waits no longer than that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_taken_back_that_cannot_be_ended_yet_is_tried_again() {
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    let (begun, run) = hanging(&hub, &space).await;
    let node = NodeId("node-1".into());
    assert!(hub.store.leave_member(&node, true).await.unwrap());
    let refused = ("records_no_unit", "no unit is recorded");
    hub.refuse_writes(refused, "INSERT", "stray_units", None, None)
        .await;
    hub.fake.fail_stops_of(run.id);

    hub.deployer.set_member("node-1b");
    let deployer = hub.deployer.clone();
    let back = tokio::spawn(async move { deployer.take_back_member("node-1").await });
    hub.until("the run to be taken back", || async {
        hub.clock.advance(Duration::from_millis(500));
        back.is_finished()
    })
    .await;
    assert_eq!(back.await.unwrap().kept, [run.id]);
    for _ in 0..20 {
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
    }
    let row = hub.store.run(run.id).await.unwrap().unwrap();
    assert_eq!(row.state, RunState::Running, "{row:?}");

    hub.allow_writes("records_no_unit", "stray_units").await;
    hub.fake.allow_stops_of(run.id);
    hub.until("the run to end", || async {
        hub.clock.advance(Duration::from_millis(500));
        let row = hub.store.run(run.id).await.unwrap().unwrap();
        row.state == RunState::Cancelled
    })
    .await;
    assert!(hub.fake.running_runs().is_empty());
    over(&hub, &begun).await;
    deployed(&hub, &space, "two").await;
}

/// The value that the Hub makes for a release (EL-14) is the migration's
/// too. One that does not open fails the deployment before anything of the
/// migration is started, with what to do about it: before the build, and
/// also when its key goes while the build runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_has_the_key_that_the_hub_made_or_does_not_start() {
    const NAME: &str = "SECRET_KEY_BASE";
    let hub = fake(RunLimits::default()).await;
    let space = elixir_space(&hub, "shop").await;
    // The first deployment makes it, for its migration.
    deployed(&hub, &space, "one").await;
    let made = hub.fake.run_specs()[0].env[NAME].clone();
    assert_eq!(made.len(), 64);
    let ready = hub.instances(space.id, InstanceState::Ready);
    let instance = hub.spec_of(ready.last().unwrap());
    assert!(instance.env[NAME] == made, "the two have other values");
    deployed(&hub, &space, "two").await;
    assert!(hub.fake.run_specs()[1].env[NAME] == made, "another value");

    let project = elixir::project("shop", "");
    let built = hub.backend.prepares_begun();
    hub.backend.hold_prepare(true);
    let begun = hub
        .begin(space.id, &elixir::files(&project, "three", "migrate"))
        .await;
    hub.until("the build to begin", || async {
        hub.backend.prepares_begun() == built + 1
    })
    .await;
    hub.on_the_database("UPDATE space_generated_values SET key_id = '77'")
        .await;
    hub.backend.hold_prepare(false);
    let ended = over(&hub, &begun).await;
    assert_eq!(
        ended.error_code,
        Some(ErrorCode::StorageDatabaseUnavailable)
    );
    let said = message(&hub, &ended);
    for part in [
        "the migration was not started: the value the Hub made for `SECRET_KEY_BASE`",
        "id `77`",
        "set a secret of that name",
        "The database was not changed by it. The previous version is still active.",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert_eq!(migrations(&hub, &space).await, 2, "nothing was run");

    // The next one is not built.
    let begun = hub
        .begin(space.id, &elixir::files(&project, "three", "migrate"))
        .await;
    let ended = over(&hub, &begun).await;
    assert_eq!(
        ended.error_code,
        Some(ErrorCode::StorageDatabaseUnavailable)
    );
    let said = message(&hub, &ended);
    assert!(
        said.contains("the value the Hub made for `SECRET_KEY_BASE`"),
        "{said}"
    );
    assert_eq!(hub.backend.prepares_begun(), built + 1, "nothing was built");
    assert_eq!(migrations(&hub, &space).await, 2, "nothing was run");

    // A secret of that name takes its place, for the migration too.
    let secret = hub
        .deployer
        .set_secret(space.id, hub.user, NAME, "its own", false)
        .await
        .unwrap();
    hub.succeeded(&secret).await;
    deployed(&hub, &space, "four").await;
    assert_eq!(hub.fake.run_specs()[2].env[NAME], "its own");
}

/// Two nodes. The process of the one that deploys is killed while the other
/// one runs its migration, and the space is deployed again at once. The
/// first migration does not hear the signal: the second one starts only
/// after its end.
#[test]
fn two_migrations_of_a_space_never_run_at_the_same_time() {
    let place = Place::new();
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    };
    let (first, second) = (runtime(), runtime());
    let node = async |name: &str| {
        Real::started(Real::starting_as(&place, RunLimits::default(), name, false).await)
    };
    let one = first.block_on(node("node-1"));
    if matches!(place.database.get().unwrap(), StoreAt::Sqlite(_)) {
        eprintln!("skipped: SQLite admits one member; the test needs OPENSEAT_TEST_POSTGRES");
        return;
    }
    let slow = migration(
        "trap '' TERM\nsleep 3\necho \"end $OPENSEAT_VERSION $(date +%s%N)\" >> \"$HOME/ran\"",
    );
    let alone = "[capacity]\nnodes = \"one\"\n";
    let two = second.block_on(node("node-2"));
    let holder = NodeId("node-2".into());
    let (space, begun) = first.block_on(async {
        join_member_as(&one.store, "node-2", "node-2", false).await;
        one.store.activate_member(&holder).await.unwrap();
        let space = one.space("shop").await;
        let held = one.store.hold_space(space.id, &holder).await.unwrap();
        assert_eq!(held.as_ref(), Some(&holder));
        let begun = one.begin_with(space.id, &slow, alone).await;
        let deadline = Instant::now() + Duration::from_secs(60);
        while one.ran(space.id).is_empty() {
            assert!(Instant::now() < deadline, "{:?}", one.log(&begun));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let runs = one.runs(space.id).await;
        assert_eq!(runs[0].node_id, "node-2", "the holder runs it");
        (space, begun)
    });
    first.shutdown_timeout(Duration::from_secs(10));

    second.block_on(async {
        goes_away(&two.store, "node-1", "node-2").await;
        let row = two.store.deployment(begun.id).await.unwrap().unwrap();
        assert_eq!(row.error_code, Some(ErrorCode::DeployInterrupted));
        let again = two.begin_with(space.id, &slow, alone).await;
        let ended = two.finish(&again).await;
        let who: Vec<String> = two.ran(space.id).into_iter().map(|ran| ran.0).collect();
        assert_eq!(
            ended.state,
            DeploymentState::Succeeded,
            "{who:?}: {:?}",
            two.deployer.deployment_error(&ended)
        );
        assert_eq!(who, ["migrate", "end", "migrate", "end", "instance"]);
        // The version of the node that went away is not kept.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let versions = two.store.list_versions(space.id).await.unwrap();
            let numbers: Vec<i64> = versions.iter().map(|version| version.number).collect();
            if numbers == [2] {
                break;
            }
            assert!(Instant::now() < deadline, "{numbers:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        two.end().await;
    });
}
