//! What the tests share: a Hub over the real SQLite store, the real
//! content registry and the real environment planner, with the fake
//! backend and a clock the tests move by hand.

#![allow(dead_code)]

pub mod elixir;

use flate2::Compression;
use flate2::write::GzEncoder;
use openseat_content::Registry;
use openseat_deploy::{
    AddressRule, BundleLimits, DeployConfig, Deployer, Parts, RetentionPeriods, RunLimits,
    StepTimeouts, StoreRecords,
};
use openseat_dispatch::{
    Acquired, Clock, DispatchOptions, Dispatcher, FakeClock, InstanceState, Request,
};
use openseat_exec::env::{BuildSettings, EnvBuilder, Platform};
use openseat_exec::fake::{Call, FakeBackend};
use openseat_exec::set::{BackendState, Backends, Named, Records, StoredUid};
use openseat_exec::{
    Backend, Capabilities, Check, EnvironmentRef, EnvironmentSpec, Environments, InstanceRef,
    Interpreter, ListedInstance, LogSink, LogStream, ProbeResult, Protection, RunRef, Status,
};
use openseat_secrets::Keys;
use openseat_store::model::{
    Change, ChangeState, Deployment, DeploymentState, ServerRole, Space, User, Version,
};
use openseat_store::repo::{BackendRepo, DeploymentRepo, GroupRepo, SpaceRepo, UserRepo};
use openseat_store::testing_faults::Faulty;
use openseat_store::testing_postgres::StoreAt;
use openseat_types::api::deployments::DeploymentLogEvent;
use openseat_types::error::{ErrorCode, Result};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{BundleId, DeploymentId, InstanceId, RunId, SpaceId, UserId, VersionId};
use openseat_types::paths::Layout;
use openseat_types::settings::{OperatorLimits, ServerDefaults};
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

pub const PYTHON: &str = "/usr/local/bin/python3";
/// A real lockfile for `fastapi` and `uvicorn`, made with uv.
pub const UV_LOCK: &str = include_str!("../fixtures/fastapi/uv.lock");
pub const MAIN_PY: &str = include_str!("../fixtures/fastapi/main.py");

pub fn find_uv() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|dir| dir.join("uv"))
        .find(|candidate| candidate.is_file())
        .expect("uv is on the PATH")
}

pub fn python_version() -> String {
    let output = std::process::Command::new(PYTHON)
        .args(["-c", "import platform; print(platform.python_version())"])
        .output()
        .expect("python runs");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// The toolchain that builds the tests, listed as the operator would list
/// one, so that a Rust version can be made. None when there is none.
fn rust_interpreters() -> Vec<Interpreter> {
    let cargo = std::path::PathBuf::from(env!("CARGO"));
    let Ok(output) = std::process::Command::new(&cargo).arg("-V").output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    match text.split_whitespace().nth(1) {
        Some(version) if cargo.is_absolute() => vec![Interpreter {
            version: version.to_owned(),
            path: cargo,
        }],
        _ => Vec::new(),
    }
}

pub fn build_settings() -> BuildSettings {
    let mut settings = BuildSettings {
        uv: find_uv(),
        python: vec![Interpreter {
            version: python_version(),
            path: PYTHON.into(),
        }],
        rust: rust_interpreters(),
        timeout: Duration::from_secs(300),
        ..BuildSettings::default()
    };
    // What an operator behind a TLS-inspecting network would configure.
    for name in ["SSL_CERT_FILE", "UV_NATIVE_TLS", "UV_SYSTEM_CERTS"] {
        if let Ok(value) = std::env::var(name) {
            settings.extra_env.insert(name.to_owned(), value);
        }
    }
    settings
}

/// A `tar.gz` archive of the files, as the CLI would make it.
pub fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// A project file for a `fastapi` space, with more lines appended.
pub fn project(name: &str, more: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"fastapi\"\n\n{more}")
}

/// The files of a small `fastapi` bundle.
pub fn fastapi_files<'a>(project: &'a str, main: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("openseat.toml", project),
        ("main.py", main),
        ("uv.lock", UV_LOCK),
    ]
}

/// The fake backend with what these tests script in addition: a build
/// that waits until the test lets it go on, and output that an instance
/// writes as it starts.
#[derive(Clone)]
pub struct Scripted {
    pub fake: FakeBackend,
    hold_prepare: Arc<watch::Sender<bool>>,
    waiting: Arc<AtomicUsize>,
    start_output: Arc<Mutex<Vec<String>>>,
    /// The real planner, of the Hub process that runs now.
    envs: Arc<Mutex<Option<Arc<EnvBuilder>>>>,
    /// The protections the backend's entry requires.
    required: Arc<Mutex<Vec<Protection>>>,
    /// The runs whose status a Hub has asked for.
    looked_at: Arc<Mutex<std::collections::HashSet<RunId>>>,
    /// The runs whose start a Hub has asked for, held or not.
    starts_asked: Arc<Mutex<std::collections::HashSet<RunId>>>,
    /// Backend states the set of backends is told instead of the store's:
    /// one the store never gives, such as a state that is not known.
    said_states: Arc<Mutex<BTreeMap<String, BackendState>>>,
    /// While set, a removal of a run never returns and removes nothing:
    /// the Hub that asked for it stops there.
    hold_removals: Arc<std::sync::atomic::AtomicBool>,
    removals_held: Arc<AtomicUsize>,
    pause_removals: Arc<std::sync::atomic::AtomicBool>,
    removals_paused: Arc<AtomicUsize>,
    /// The volumes whose calls hang, and how many calls were begun for each.
    held_volumes: Arc<watch::Sender<std::collections::HashSet<openseat_types::id::VolumeId>>>,
    volume_calls: Arc<Mutex<BTreeMap<openseat_types::id::VolumeId, usize>>>,
}

impl Scripted {
    pub fn new(fake: FakeBackend) -> Self {
        Self {
            fake,
            hold_prepare: Arc::new(watch::channel(false).0),
            waiting: Arc::new(AtomicUsize::new(0)),
            start_output: Arc::new(Mutex::new(Vec::new())),
            envs: Arc::new(Mutex::new(None)),
            required: Arc::new(Mutex::new(Vec::new())),
            looked_at: Arc::new(Mutex::new(std::collections::HashSet::new())),
            starts_asked: Arc::new(Mutex::new(std::collections::HashSet::new())),
            said_states: Arc::new(Mutex::new(BTreeMap::new())),
            hold_removals: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            removals_held: Arc::new(AtomicUsize::new(0)),
            pause_removals: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            removals_paused: Arc::new(AtomicUsize::new(0)),
            held_volumes: Arc::new(watch::channel(std::collections::HashSet::new()).0),
            volume_calls: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Lets every measure, resize and removal of the volume hang, until it
    /// is let go.
    pub fn hold_volume(&self, volume: openseat_types::id::VolumeId, hold: bool) {
        self.held_volumes.send_modify(|held| {
            if hold {
                held.insert(volume);
            } else {
                held.remove(&volume);
            }
        });
    }

    /// How many measures, resizes and removals of the volume were asked
    /// for, those that hang included.
    pub fn volume_calls(&self, volume: openseat_types::id::VolumeId) -> usize {
        let calls = self.volume_calls.lock().unwrap();
        calls.get(&volume).copied().unwrap_or(0)
    }

    async fn volume_call(&self, volume: openseat_types::id::VolumeId) {
        *self.volume_calls.lock().unwrap().entry(volume).or_default() += 1;
        let mut held = self.held_volumes.subscribe();
        let _ = held.wait_for(|held| !held.contains(&volume)).await;
    }

    /// While held, every removal of a run asked from now on stops the Hub
    /// that asked for it there: it never returns, and removes nothing.
    pub fn hold_removals(&self, hold: bool) {
        self.hold_removals.store(hold, Ordering::SeqCst);
    }

    /// While paused, every removal of a run waits, and goes on when the
    /// pause is taken away: a removal that takes long.
    pub fn pause_removals(&self, pause: bool) {
        self.pause_removals.store(pause, Ordering::SeqCst);
    }

    /// How many removals of runs wait in the pause now.
    pub fn removals_paused(&self) -> usize {
        self.removals_paused.load(Ordering::SeqCst)
    }

    /// How many removals of runs were held.
    pub fn removals_held(&self) -> usize {
        self.removals_held.load(Ordering::SeqCst)
    }

    /// Whether a Hub has asked how the run is doing: a Hub that started
    /// it does so only once its start is over, the second look at the
    /// backend's state after the start included.
    pub fn looked_at(&self, run: RunId) -> bool {
        self.looked_at.lock().unwrap().contains(&run)
    }

    /// The state the set of backends reads for the backend `name` from
    /// now on, whatever the store says; `None` gives the store's again.
    pub fn say_state(&self, name: &str, state: Option<BackendState>) {
        let mut said = self.said_states.lock().unwrap();
        match state {
            Some(state) => said.insert(name.to_owned(), state),
            None => said.remove(name),
        };
    }

    /// Whether a Hub has asked the backend to start the run: with the
    /// fake's starts held, the start is then under way inside the backend.
    pub fn start_asked(&self, run: RunId) -> bool {
        self.starts_asked.lock().unwrap().contains(&run)
    }

    /// The protections the backend requires from the next Hub process
    /// on.
    pub fn require(&self, required: &[Protection]) {
        *self.required.lock().unwrap() = required.to_vec();
    }

    fn envs(&self) -> Arc<EnvBuilder> {
        self.envs
            .lock()
            .unwrap()
            .clone()
            .expect("a Hub process gives the planner")
    }

    /// While held, every `prepare` waits.
    pub fn hold_prepare(&self, hold: bool) {
        self.hold_prepare.send_replace(hold);
    }

    /// How many builds have been asked for, held ones included.
    pub fn prepares_begun(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// The lines every instance started from now on has written by the
    /// time anyone looks.
    pub fn set_start_output(&self, lines: &[&str]) {
        *self.start_output.lock().unwrap() = lines.iter().map(|l| (*l).to_owned()).collect();
    }
}

/// What runs builds where none may run: the copy of an uploaded program.
struct NoBuild;

impl openseat_exec::env::BuildRunner for NoBuild {
    async fn run(
        &self,
        _job: &openseat_exec::env::BuildJob,
    ) -> Result<openseat_exec::env::BuildOutcome> {
        panic!("a build was started for an uploaded program");
    }
    fn discard(
        &self,
        _key: &str,
        _build: openseat_types::id::BuildId,
    ) -> openseat_exec::BoxFuture<'static, Result<()>> {
        panic!("the runner was asked to discard a copy");
    }
}

impl Backend for Scripted {
    fn capabilities(&self) -> Capabilities {
        Backend::capabilities(&self.fake)
    }
    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let mut held = self.hold_prepare.subscribe();
        let _ = held.wait_for(|held| !*held).await;
        // As the environment builder does, under the key's lock, right
        // before an environment built for another platform is moved aside:
        // the check runs, and without one nothing is built in its place.
        if Environments::platform_changed(&*self.envs(), &spec.key) == Some(true) {
            let Some(check) = &spec.before_replacing else {
                return Err(openseat_types::error::Error::new(
                    openseat_types::error::ErrorCode::DeployUncheckedReplace,
                    "built in place without a check",
                ));
            };
            check.run().await?;
        }
        // An uploaded program is copied for real: that is all its build is.
        if spec.prebuilt.is_some() {
            return self.envs().prepare(spec, log, &NoBuild).await;
        }
        Backend::prepare(&self.fake, spec, log).await
    }
    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        let instance = Backend::start(&self.fake, spec).await?;
        for line in self.start_output.lock().unwrap().iter() {
            self.fake.log(&instance, line);
        }
        Ok(instance)
    }
    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        Backend::stop(&self.fake, instance, grace).await
    }
    async fn list(&self) -> Result<Vec<ListedInstance>> {
        Backend::list(&self.fake).await
    }
    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        Backend::status(&self.fake, instance).await
    }
    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        Backend::probe(&self.fake, instance, check).await
    }
    async fn connect(&self, instance: &InstanceRef) -> Result<openseat_exec::BoxStream> {
        Backend::connect(&self.fake, instance).await
    }
    async fn logs(
        &self,
        instance: &InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> Result<LogStream> {
        Backend::logs(&self.fake, instance, from_offset, follow).await
    }
    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        Backend::prepare_space(&self.fake, space).await
    }
    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        Backend::remove_space(&self.fake, space).await
    }
    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        Backend::space_data_empty(&self.fake, space).await
    }
    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        Backend::hand_over_space(&self.fake, space).await
    }
    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        Backend::take_space(&self.fake, space).await
    }
    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        Backend::space_data_size(&self.fake, space).await
    }
    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        Backend::room_for_move(&self.fake, bytes).await
    }
    async fn volume_support(&self) -> openseat_exec::backend::VolumeSupport {
        Backend::volume_support(&self.fake).await
    }
    async fn create_volume(
        &self,
        volume: openseat_types::id::VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> Result<openseat_exec::backend::MadeVolume> {
        Backend::create_volume(&self.fake, volume, quota, hard, group).await
    }
    async fn resize_volume(
        &self,
        volume: openseat_types::id::VolumeId,
        quota: u64,
        hard: bool,
    ) -> Result<()> {
        self.volume_call(volume).await;
        Backend::resize_volume(&self.fake, volume, quota, hard).await
    }
    async fn measure_volume(
        &self,
        volume: openseat_types::id::VolumeId,
    ) -> Result<openseat_exec::backend::VolumeUse> {
        self.volume_call(volume).await;
        Backend::measure_volume(&self.fake, volume).await
    }
    async fn remove_volume(&self, volume: openseat_types::id::VolumeId) -> Result<bool> {
        self.volume_call(volume).await;
        Backend::remove_volume(&self.fake, volume).await
    }
    fn move_refusal(
        &self,
        asked: &str,
        space: SpaceId,
        error: openseat_types::error::Error,
    ) -> openseat_types::error::Error {
        Backend::move_refusal(&self.fake, asked, space, error)
    }
    async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        self.starts_asked.lock().unwrap().insert(spec.run_id);
        Backend::start_run(&self.fake, spec).await
    }
    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        self.looked_at.lock().unwrap().insert(run.run_id);
        Backend::run_status(&self.fake, run).await
    }
    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        Backend::run_was_started(&self.fake, run).await
    }
    fn runtime_refusal(&self) -> Option<String> {
        Backend::runtime_refusal(&self.fake)
    }
    async fn retry_runtime(&self) -> Result<()> {
        Backend::retry_runtime(&self.fake).await
    }
    fn runtime_test(&self) -> bool {
        Backend::runtime_test(&self.fake)
    }
    fn start_record_lasts(&self) -> bool {
        Backend::start_record_lasts(&self.fake)
    }
    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        Backend::stop_run(&self.fake, run, grace).await
    }
    async fn move_run_deadline(
        &self,
        run: &RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<openseat_exec::backend::DeadlineSet> {
        Backend::move_run_deadline(&self.fake, run, deadline, grace).await
    }
    async fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<openseat_exec::backend::DeadlineSet> {
        Backend::move_instance_deadline(&self.fake, instance, deadline, grace).await
    }
    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        Backend::finish_run(&self.fake, run, keep_output).await
    }
    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        if self.hold_removals.load(Ordering::SeqCst) {
            self.removals_held.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        if self.pause_removals.load(Ordering::SeqCst) {
            self.removals_paused.fetch_add(1, Ordering::SeqCst);
            while self.pause_removals.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            self.removals_paused.fetch_sub(1, Ordering::SeqCst);
        }
        Backend::remove_run(&self.fake, run).await
    }
    async fn hub_socket_dir(
        &self,
        space: openseat_types::id::SpaceId,
        instance: &openseat_types::id::InstanceId,
    ) -> Result<openseat_exec::HubSocketPlace> {
        Backend::hub_socket_dir(&self.fake, space, instance).await
    }
    async fn remove_hub_socket_dir(&self, instance: &openseat_types::id::InstanceId) -> Result<()> {
        Backend::remove_hub_socket_dir(&self.fake, instance).await
    }
    async fn hub_socket_dirs(&self) -> Result<Vec<openseat_types::id::InstanceId>> {
        Backend::hub_socket_dirs(&self.fake).await
    }
    // It probes nothing and has no images.
    async fn establish(&self) -> Result<Capabilities> {
        Ok(Backend::capabilities(self))
    }
    async fn housekeeping(&self) -> Result<()> {
        Ok(())
    }
    fn kind_version(&self) -> String {
        String::new()
    }
    async fn establish_needed(&self, _last: Option<openseat_exec::LastEstablished>) -> bool {
        true
    }
    fn attempts(&self) -> Option<Vec<openseat_types::helper_protocol::ProbeCheck>> {
        None
    }
    async fn images(&self) -> Result<Vec<openseat_exec::FoundImage>> {
        Backend::images(&self.fake).await
    }
    async fn unreadable_notes(&self) -> Vec<String> {
        Backend::unreadable_notes(&self.fake).await
    }
}

/// Environments are planned and built by the real planner; the fake's
/// `prepare` stands for the build.
impl Environments for Scripted {
    fn plan(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &std::path::Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        Environments::plan(&*self.envs(), plan, bundle_dir, space)
    }
    fn plan_with_steps(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &std::path::Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        Environments::plan_with_steps(&*self.envs(), plan, bundle_dir, space, steps, bundle)
    }
    // As the `systemd` kind, whose Rust builds have a cache when the
    // configuration names one.
    fn caches_rust(&self) -> bool {
        true
    }
    fn plan_with_cache(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &std::path::Path,
        space: SpaceId,
        cache: openseat_exec::env::BuildCache,
    ) -> Result<EnvironmentSpec> {
        self.envs()
            .plan_with_cache(plan, bundle_dir, space, Some(cache))
    }
    fn plan_on_image(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &std::path::Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
        image: &openseat_exec::ImageUse,
    ) -> Result<EnvironmentSpec> {
        // As a kind with images plans (4.3-G): the image's interpreters,
        // platform and uv; R and build steps refused as the `podman` kind
        // refuses them (C138(10)), the only kind with images.
        openseat_exec::podman::kind::build::plan_refused(plan, steps)?;
        let envs = self.envs();
        openseat_exec::env::plan_on_image(
            envs.layout(),
            envs.settings(),
            plan,
            bundle_dir,
            space,
            steps,
            bundle,
            image,
        )
    }
    fn check_binary(
        &self,
        bundle_dir: &std::path::Path,
        path: &str,
        max: u64,
    ) -> Result<openseat_types::plan::CheckedBinary> {
        Environments::check_binary(&*self.envs(), bundle_dir, path, max)
    }
    fn able_to_build(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
    ) -> openseat_exec::backend::BoxFuture<'_, Result<()>> {
        Environments::able_to_build(&self.fake, plan)
    }
    fn refused_on_image(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        steps: &[openseat_types::plan::PlanStep],
    ) -> Result<()> {
        openseat_exec::podman::kind::build::plan_refused(plan, steps)
    }
    fn platform_changed(&self, key: &str) -> Option<bool> {
        Environments::platform_changed(&*self.envs(), key)
            .or_else(|| Environments::platform_changed(&self.fake, key))
    }
    fn remove(
        &self,
        key: &str,
        still_unused: Option<openseat_exec::ReplaceCheck>,
    ) -> openseat_exec::backend::BoxFuture<'_, Result<()>> {
        let (envs, key) = (self.envs(), key.to_owned());
        Box::pin(async move { Environments::remove(&*envs, &key, still_unused).await })
    }
    fn resolve(
        &self,
        request: openseat_exec::env::ResolveRequest,
        log: LogSink,
    ) -> openseat_exec::backend::BoxFuture<'_, Result<openseat_exec::env::Resolved>> {
        let envs = self.envs();
        Box::pin(async move { Environments::resolve(&*envs, request, log).await })
    }
    fn discard_resolution(
        &self,
        id: openseat_types::id::BuildId,
    ) -> openseat_exec::backend::BoxFuture<'_, Result<()>> {
        let envs = self.envs();
        Box::pin(async move { Environments::discard_resolution(&*envs, id).await })
    }
    fn environment_missing(
        &self,
        path: &std::path::Path,
    ) -> openseat_exec::backend::BoxFuture<'_, std::io::Result<bool>> {
        Environments::environment_missing(&self.fake, path)
    }
    fn heal(&self, key: &str) -> openseat_exec::backend::BoxFuture<'_, Result<()>> {
        let (envs, key) = (self.envs(), key.to_owned());
        Box::pin(async move { Environments::heal(&*envs, &key).await })
    }
    fn heal_bare(
        &self,
    ) -> openseat_exec::backend::BoxFuture<'_, Vec<(String, openseat_types::error::Error)>> {
        let envs = self.envs();
        Box::pin(async move { Environments::heal_bare(&*envs).await })
    }
}

/// A check of a project file's visibility with scripted answers.
pub struct Answers {
    left: Mutex<std::collections::VecDeque<bool>>,
    asked: std::sync::atomic::AtomicUsize,
}

impl Answers {
    /// How many times it was asked.
    pub fn asked(&self) -> usize {
        self.asked.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl openseat_deploy::MaySetVisibility for Answers {
    fn may_set_visibility(
        &self,
        _: UserId,
        _: SpaceId,
        _: openseat_types::project::Visibility,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let answer = self.left.lock().unwrap().pop_front().unwrap_or(false);
        Box::pin(async move { answer })
    }
}

/// The name of the one backend of these tests.
pub const DEFAULT: &str = "default";

/// What a test does as an event is recorded, in the task that records it.
pub type OnEvent = Box<dyn Fn(&Event) + Send + Sync>;

/// Keeps every event.
#[derive(Default)]
pub struct EventLog {
    events: Mutex<Vec<Event>>,
    on_event: Mutex<Option<Arc<OnEvent>>>,
    /// Whether the next flush says that an event was dropped.
    drops: std::sync::atomic::AtomicBool,
}

impl EventSink for EventLog {
    fn record(&self, event: Event) {
        // Called without the lock held: a hook may wait (a test stops a
        // task of the Hub at an event), and every other event recorded
        // meanwhile would wait with it, each on a thread of the runtime.
        // With both threads of a test's runtime held so, nothing reads
        // the database connections any more. One held thread is enough to
        // stop a task that waits for its turn on that thread, such as the
        // one that gives the store's only writer back, so the runtime moves
        // the thread's tasks to another before the hook runs.
        let on_event = self.on_event.lock().unwrap().clone();
        if let Some(on_event) = on_event {
            use tokio::runtime::{Handle, RuntimeFlavor};
            let has_others = Handle::try_current()
                .is_ok_and(|handle| handle.runtime_flavor() == RuntimeFlavor::MultiThread);
            if has_others {
                tokio::task::block_in_place(|| on_event(&event));
            } else {
                on_event(&event);
            }
        }
        self.events.lock().unwrap().push(event);
    }

    fn flush(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        let dropped = self.drops.swap(false, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { !dropped })
    }
}

impl EventLog {
    /// Calls `on_event` with each event as it is recorded, before it is
    /// kept.
    pub fn on_event(&self, on_event: Option<OnEvent>) {
        *self.on_event.lock().unwrap() = on_event.map(Arc::new);
    }

    /// The next flush says that an event was dropped, as a sink whose
    /// queue was full or whose store refused the events.
    pub fn drop_at_next_flush(&self) {
        self.drops.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn all(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    pub fn kinds(&self, prefix: &str) -> Vec<String> {
        self.all()
            .into_iter()
            .filter(|e| e.kind.starts_with(prefix))
            .map(|e| e.kind)
            .collect()
    }

    pub fn last(&self, kind: &str) -> Option<Event> {
        self.all().into_iter().rev().find(|e| e.kind == kind)
    }
}

/// Makes the node of [`config`] a member of the database, as a Hub's
/// start does (stage 5, piece 5.2a2): the leases are held by members.
pub async fn join_node(store: &openseat_store::HubStore) {
    join_member_as(store, &config().node_id, "node-1", true).await;
}

/// Makes `id` a member of the name `name`, `active`. With `first`, the
/// only member: it needs no confirmation or witness.
pub async fn join_member_as(store: &openseat_store::HubStore, id: &str, name: &str, first: bool) {
    join_member_of_serial(store, id, name, first, openseat_types::release::SERIAL).await;
}

/// The member `gone` stops answering and `by` declares and cleans it, as a
/// janitor does: its unfinished deployments are ended, and its tasks here
/// are told nothing.
pub async fn goes_away(store: &openseat_store::HubStore, gone: &str, by: &str) {
    use openseat_store::model::{Leased, NodeId};
    use openseat_store::repo::{LeaseRepo, MemberRepo};
    let (gone, by) = (NodeId(gone.to_owned()), NodeId(by.to_owned()));
    let held = store
        .hold_lease(
            openseat_deploy::janitor::LEASE,
            &by,
            openseat_deploy::janitor::LEASE_TTL,
        )
        .await
        .unwrap();
    let Leased::Held(lease) = held else {
        panic!("`by` takes the lease");
    };
    let members = store.members().await.unwrap();
    let seen = members
        .into_iter()
        .find(|(member, _)| member.id == gone)
        .and_then(|(_, beat)| beat)
        .expect("a heartbeat of the member")
        .beat_at;
    assert!(store.declare_gone(&gone, seen, &lease).await.unwrap());
    assert!(store.clean_member(&gone, &lease).await.unwrap().is_some());
}

/// As [`join_member_as`], for a member of the release with this serial.
pub async fn join_member_of_serial(
    store: &openseat_store::HubStore,
    id: &str,
    name: &str,
    first: bool,
    serial: u32,
) {
    use openseat_store::model::{HostMark, JoinRule, Joined, NewMember, NodeId, Release};
    use openseat_store::repo::MemberRepo;
    let id = NodeId(id.to_owned());
    let joined = store
        .join_member(
            &NewMember {
                id: id.clone(),
                name: name.to_owned(),
                release: Release {
                    text: "test".to_owned(),
                    serial,
                },
                platform: "test".to_owned(),
                fingerprints: BTreeMap::new(),
                host: HostMark {
                    boot_id: "test".to_owned(),
                    lock_dev: 0,
                    lock_ino: 0,
                    pid: std::process::id(),
                    process_started: 0,
                },
                proof: "test".to_owned(),
            },
            &JoinRule {
                node_timeout: Duration::from_secs(30),
                succeeds: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(joined, Joined::Member(_)), "{joined:?}");
    if !first {
        // A further member waits for the confirmation of C98 and for a
        // witness; only an active member takes a run (piece 5.2e1).
        store
            .confirm_several_nodes(openseat_types::id::UserId::new())
            .await
            .unwrap();
        store
            .witness_member(&id, &NodeId(config().node_id))
            .await
            .unwrap();
    }
    store.activate_member(&id).await.unwrap();
}

pub fn config() -> DeployConfig {
    DeployConfig {
        node_id: "node-1".into(),
        one_member: true,
        node_timeout: Duration::from_secs(30),
        bundle_limits: BundleLimits {
            archive_bytes: 4 << 20,
            expanded_bytes: 16 << 20,
            files: 1000,
        },
        operator_limits: OperatorLimits::default(),
        server_defaults: ServerDefaults::default(),
        default_env: BTreeMap::new(),
        address: AddressRule::Subdomain {
            scheme: "https".into(),
            domain: "apps.example.com".into(),
        },
        platform: openseat_content::Platform {
            tools: vec!["quarto".into(), "pandoc".into()],
            ..openseat_content::Platform::default()
        },
        // Long enough that only a test that moves the clock on purpose
        // reaches one.
        timeouts: StepTimeouts {
            queue: Duration::from_secs(86_400),
            plan: Duration::from_secs(86_400),
            restore: Duration::from_secs(86_400),
            start_margin: Duration::from_secs(86_400),
            activate: Duration::from_secs(86_400),
            change_margin: Duration::from_secs(86_400),
        },
        retention: RetentionPeriods {
            env_unused: Duration::from_secs(30 * 86_400),
            logs: Duration::from_secs(14 * 86_400),
            events: Duration::from_secs(90 * 86_400),
            unused_bundle: Duration::from_secs(86_400),
        },
        tools: [("quarto", "/opt/quarto/bin"), ("pandoc", "/opt/pandoc/bin")]
            .into_iter()
            .map(|(name, path)| (name.to_owned(), PathBuf::from(path)))
            .collect(),
        runs: RunLimits::default(),
        aliases_per_space: 5,
        domains_per_space: 3,
        domains_upstream: false,
        publishers: Default::default(),
        kinds: Default::default(),
        rust: Default::default(),
        cache: Default::default(),
        volumes: openseat_deploy::VolumeRules::in_dir("/tmp"),
    }
}

/// The platform environments of these tests are planned for.
pub fn platform() -> Platform {
    Platform {
        os: "testos".into(),
        os_version: "1".into(),
        arch: "x86_64".into(),
        libc: None,
    }
}

/// The store of the tests: the Hub's store, SQLite or Postgres, behind a
/// layer that a test can make answer `Unavailable` after a write commits
/// (C41). Nothing is armed unless a test arms it.
pub type TestStore = Faulty;

/// What survives a Hub restart: the data directory, the database, the
/// backend with its instances, the clock and the keys.
#[derive(Clone)]
pub struct Host {
    pub dir: Arc<tempfile::TempDir>,
    pub layout: Layout,
    pub store: Arc<TestStore>,
    /// Where the store is: SQLite, or Postgres when
    /// `OPENSEAT_TEST_POSTGRES` names a server.
    pub at: Arc<StoreAt>,
    pub fake: FakeBackend,
    pub backend: Scripted,
    pub clock: FakeClock,
    pub keys: Arc<Keys>,
    pub user: UserId,
    /// The content types the Hub has.
    pub registry: Arc<Registry>,
    /// The dispatcher's options, such as the host's budget.
    pub dispatch: DispatchOptions,
    /// Whether the deployer is given a check of `public` spaces that
    /// lets every one through, as a deployer without a Hub is (C50).
    pub allow_public: bool,
    /// The deployer's check of a project file's visibility. There are no
    /// accounts' roles to ask here: every one is let through.
    pub visibility_check: Arc<dyn openseat_deploy::MaySetVisibility>,
    /// The deployer's check of who may still deploy, likewise.
    pub deploy_check: Arc<dyn openseat_deploy::MayDeploy>,
}

/// One Hub process as far as deploying goes.
pub struct Hub {
    pub host: Host,
    pub layout: Layout,
    pub store: Arc<TestStore>,
    pub fake: FakeBackend,
    pub backend: Scripted,
    pub clock: FakeClock,
    pub events: Arc<EventLog>,
    pub dispatcher: Dispatcher,
    pub envs: Arc<EnvBuilder>,
    /// The set of backends the deployer goes through.
    pub backends: Arc<Backends>,
    pub deployer: Deployer<TestStore>,
    /// The content types the deployer plans with.
    pub registry: Arc<Registry>,
    pub user: UserId,
}

impl Hub {
    pub async fn new() -> Self {
        Self::with(config()).await
    }

    pub async fn with(config: DeployConfig) -> Self {
        Self::with_types(config, Registry::builtin().unwrap()).await
    }

    /// A Hub with these content types and no others.
    pub async fn with_types(config: DeployConfig, registry: Registry) -> Self {
        Self::on(Self::host(registry).await, config)
    }

    /// A Hub whose set has two backends, each over a fake of its own:
    /// `a`, the default, which is [`Hub::backend`], and `b`, returned.
    pub async fn with_backends_a_and_b() -> (Self, Scripted) {
        Self::with_backends_a_and_b_and(config()).await
    }

    /// [`Hub::with_backends_a_and_b`] with this configuration, such as
    /// `publishers` for `b`.
    pub async fn with_backends_a_and_b_and(config: DeployConfig) -> (Self, Scripted) {
        let host = Self::host(Registry::builtin().unwrap()).await;
        let b = Scripted::new(FakeBackend::new());
        let hub = Self::on_set(
            host,
            config,
            build_settings(),
            platform(),
            "a",
            vec![("b", b.clone())],
        );
        // As a Hub's start records its backends.
        hub.store
            .sync_backends(
                &[("a".into(), "test".into()), ("b".into(), "test".into())],
                hub.now(),
            )
            .await
            .unwrap();
        (hub, b)
    }

    /// [`Hub::with_backends_a_and_b`] whose deployer was given no check
    /// of `public` spaces and of unprotected backends.
    pub async fn with_backends_a_and_b_unchecked() -> (Self, Scripted) {
        let mut host = Self::host(Registry::builtin().unwrap()).await;
        host.allow_public = false;
        let b = Scripted::new(FakeBackend::new());
        let hub = Self::on_set(
            host,
            config(),
            build_settings(),
            platform(),
            "a",
            vec![("b", b.clone())],
        );
        hub.store
            .sync_backends(
                &[("a".into(), "test".into()), ("b".into(), "test".into())],
                hub.now(),
            )
            .await
            .unwrap();
        (hub, b)
    }

    /// The next Hub process on the host of a Hub made by
    /// [`Hub::with_backends_a_and_b`], over the same `b`.
    pub fn on_a_and_b(host: Host, config: DeployConfig, b: &Scripted) -> Self {
        Self::on_set(
            host,
            config,
            build_settings(),
            platform(),
            "a",
            vec![("b", b.clone())],
        )
    }

    pub async fn host(registry: Registry) -> Host {
        let dir = tempfile::Builder::new()
            .prefix("osd")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let clock = FakeClock::new();
        let at = Arc::new(StoreAt::new(&layout.database()).await);
        let opened = at.open(clock.wall_ms()).await.unwrap();
        join_node(&opened).await;
        let store = Arc::new(Faulty::new(opened));
        let user = User {
            id: UserId::new(),
            created_at: clock.wall_ms(),
            updated_at: clock.wall_ms(),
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
        let keys = Arc::new(Keys::load_or_create(&dir.path().join("keys")).unwrap());
        let fake = FakeBackend::new();
        Host {
            dir: Arc::new(dir),
            layout,
            store,
            at,
            backend: Scripted::new(fake.clone()),
            fake,
            clock,
            keys,
            user: user.id,
            registry: Arc::new(registry),
            dispatch: DispatchOptions::default(),
            allow_public: true,
            visibility_check: openseat_deploy::allow_visibility(),
            deploy_check: openseat_deploy::allow_deployments(),
        }
    }

    /// A Hub whose dispatcher has these options, such as a host budget of
    /// memory.
    pub async fn with_dispatch(config: DeployConfig, dispatch: DispatchOptions) -> Self {
        let mut host = Self::host(Registry::builtin().unwrap()).await;
        host.dispatch = dispatch;
        Self::on(host, config)
    }

    /// A Hub whose check of a project file's visibility answers as
    /// `answers` say, one for each time it is asked, and no after them.
    pub async fn with_visibility_answers(answers: &[bool]) -> (Self, Arc<Answers>) {
        let mut host = Self::host(Registry::builtin().unwrap()).await;
        let check = Arc::new(Answers {
            left: Mutex::new(answers.iter().copied().collect()),
            asked: Default::default(),
        });
        host.visibility_check = check.clone();
        (Self::on(host, config()), check)
    }

    /// A Hub whose deployer was given no check of `public` spaces.
    pub async fn without_public_check() -> Self {
        let mut host = Self::host(Registry::builtin().unwrap()).await;
        host.allow_public = false;
        Self::on(host, config())
    }

    /// A Hub process on a host: the first one, or one started after
    /// another stopped.
    pub fn on(host: Host, config: DeployConfig) -> Self {
        Self::on_with_settings(host, config, build_settings())
    }

    /// [`Hub::on`] before its adoption: it does not know what runs.
    pub fn starting(host: Host, config: DeployConfig) -> Self {
        Self::made_on(
            host,
            config,
            build_settings(),
            platform(),
            DEFAULT,
            Vec::new(),
        )
    }

    /// [`Hub::on`] with the build settings given, such as a stand-in
    /// for uv.
    pub fn on_with_settings(host: Host, config: DeployConfig, settings: BuildSettings) -> Self {
        Self::on_platform(host, config, settings, platform())
    }

    /// [`Hub::on_with_settings`] on a host whose platform is `platform`,
    /// such as the same host after an upgrade of its system.
    pub fn on_platform(
        host: Host,
        config: DeployConfig,
        settings: BuildSettings,
        platform: Platform,
    ) -> Self {
        Self::on_set(host, config, settings, platform, DEFAULT, Vec::new())
    }

    /// A Hub process whose set has the host's backend, named `default`,
    /// and `others` beside it. It takes nothing for left to adopt.
    pub fn on_set(
        host: Host,
        config: DeployConfig,
        settings: BuildSettings,
        platform: Platform,
        default: &str,
        others: Vec<(&str, Scripted)>,
    ) -> Self {
        let hub = Self::made_on(host, config, settings, platform, default, others);
        hub.dispatcher.nothing_to_adopt();
        hub
    }

    fn made_on(
        host: Host,
        config: DeployConfig,
        settings: BuildSettings,
        platform: Platform,
        default: &str,
        others: Vec<(&str, Scripted)>,
    ) -> Self {
        let events = Arc::new(EventLog::default());
        let envs = Arc::new(EnvBuilder::with_platform(
            host.layout.clone(),
            settings.clone(),
            platform.clone(),
        ));
        *host.backend.envs.lock().unwrap() = Some(envs.clone());
        let mut set = vec![Named {
            name: default.to_owned(),
            required: host.backend.required.lock().unwrap().clone(),
            backend: Arc::new(host.backend.clone()),
        }];
        for (name, other) in others {
            // Each other backend plans for a platform of its own, so that
            // no environment key is shared between two backends of the
            // `test` kind: the store records one backend per key, and
            // two backends of one kind must not share keys (see
            // `restore` in the deployer).
            let own = Platform {
                os_version: format!("{}-{name}", platform.os_version),
                ..platform.clone()
            };
            *other.envs.lock().unwrap() = Some(Arc::new(EnvBuilder::with_platform(
                host.layout.clone(),
                settings.clone(),
                own,
            )));
            let required = other.required.lock().unwrap().clone();
            set.push(Named {
                name: name.to_owned(),
                required,
                backend: Arc::new(other),
            });
        }
        let backends = Arc::new(
            Backends::new(
                set,
                default,
                Arc::new(SaidRecords {
                    store: StoreRecords::new(host.store.clone()),
                    said: host.backend.said_states.clone(),
                }),
            )
            .unwrap(),
        );
        let dispatcher = Dispatcher::new(
            backends.clone(),
            Arc::new(host.clock.clone()),
            events.clone(),
            Arc::new(host.keys.signer()),
            None,
            host.dispatch.clone(),
        );
        let registry = host.registry.clone();
        let deployer = Deployer::new(Parts {
            store: host.store.clone(),
            backends: backends.clone(),
            dispatcher: dispatcher.clone(),
            registry: host.registry.clone(),
            sealer: host.keys.sealer(),
            events: events.clone(),
            clock: Arc::new(host.clock.clone()),
            metrics: None,
            layout: host.layout.clone(),
            config,
        });
        deployer.set_may_set_visibility(host.visibility_check.clone());
        deployer.set_may_deploy(host.deploy_check.clone());
        // A deployer without a Hub lets every space be public, and every
        // space move, explicitly.
        if host.allow_public {
            deployer.set_public_check(openseat_deploy::allow_public());
            deployer.set_unprotected_check(openseat_deploy::allow_unprotected_moves());
        }
        Self {
            layout: host.layout.clone(),
            store: host.store.clone(),
            fake: host.fake.clone(),
            backend: host.backend.clone(),
            clock: host.clock.clone(),
            user: host.user,
            host,
            events,
            dispatcher,
            envs,
            backends,
            deployer,
            registry,
        }
    }

    pub fn now(&self) -> i64 {
        self.clock.wall_ms()
    }

    /// A new publisher.
    pub async fn user(&self, name: &str) -> UserId {
        self.user_with_role(name, ServerRole::Publisher).await
    }

    /// An administrator: who a rebuild or a backend's state change is by.
    pub async fn administrator(&self, name: &str) -> UserId {
        self.user_with_role(name, ServerRole::Admin).await
    }

    async fn user_with_role(&self, name: &str, role: ServerRole) -> UserId {
        let user = User {
            id: UserId::new(),
            created_at: self.now(),
            updated_at: self.now(),
            revision: 1,
            name: name.into(),
            email: None,
            role,
            password_hash: Some("x".into()),
            must_change_password: false,
            otp_expires_at: None,
            disabled: false,
            mail_off: false,
            email_verified: true,
        };
        self.store.insert_user(&user).await.unwrap();
        user.id
    }

    /// A local group of these members.
    pub async fn group(&self, name: &str, members: &[UserId]) {
        let group = openseat_store::model::Group {
            id: openseat_types::id::GroupId::new(),
            created_at: self.now(),
            updated_at: self.now(),
            revision: 1,
            name: name.into(),
            source: openseat_store::model::LOCAL_SOURCE.into(),
        };
        self.store.insert_group(&group).await.unwrap();
        for member in members {
            self.store
                .add_group_member(group.id, *member, self.now())
                .await
                .unwrap();
        }
    }

    /// Uploads the files and starts a deployment of them by `user`.
    pub async fn begin_as(
        &self,
        space: SpaceId,
        user: UserId,
        files: &[(&str, &str)],
    ) -> Deployment {
        let bundle = self.upload(space, files).await;
        self.deployer
            .create_deployment(space, bundle, user, false)
            .await
            .unwrap()
    }

    /// Runs one statement on the database through a connection of its
    /// own, as another writer would: a trigger, for a test that needs a
    /// write at a moment no call of the store gives. On Postgres through
    /// the administrative role, on the test's schema.
    pub async fn on_the_database(&self, statement: &str) {
        match &*self.host.at {
            StoreAt::Sqlite(path) => {
                let pool = sqlx::sqlite::SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect(&format!("sqlite://{}", path.display()))
                    .await
                    .unwrap();
                sqlx::query(sqlx::AssertSqlSafe(statement))
                    .execute(&pool)
                    .await
                    .unwrap();
                pool.close().await;
            }
            StoreAt::Postgres(db) => {
                use sqlx::Connection;
                let mut conn = db.admin().await;
                sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                    .execute(&mut conn)
                    .await
                    .unwrap();
                let _ = conn.close().await;
            }
        }
    }

    /// Makes the store refuse writes, as a broken database would: a
    /// trigger `name` that fails every `before` (`UPDATE`, `UPDATE OF col`,
    /// `INSERT`, `DELETE`) on `table` where the condition holds. Each
    /// database gets its own syntax: `sqlite_when` is SQLite's `WHEN`,
    /// `postgres_when` a condition in PL/pgSQL, both on `NEW` and `OLD`.
    /// The refusal says `message`.
    pub async fn refuse_writes(
        &self,
        (name, message): (&str, &str),
        before: &str,
        table: &str,
        sqlite_when: Option<&str>,
        postgres_when: Option<&str>,
    ) {
        let statement = match &*self.host.at {
            StoreAt::Sqlite(_) => format!(
                "CREATE TRIGGER {name} BEFORE {before} ON {table} {} \
                 BEGIN SELECT RAISE(ABORT, '{message}'); END",
                sqlite_when.map(|w| format!("WHEN {w}")).unwrap_or_default()
            ),
            StoreAt::Postgres(_) => format!(
                "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $refuse$ \
                 BEGIN IF {} THEN RAISE EXCEPTION '{message}'; END IF; \
                 RETURN COALESCE(NEW, OLD); END $refuse$; \
                 CREATE TRIGGER {name} BEFORE {before} ON {table} \
                 FOR EACH ROW EXECUTE FUNCTION {name}()",
                postgres_when.unwrap_or("true")
            ),
        };
        self.on_the_database(&statement).await;
    }

    /// What an administrator reads of a refusal [`Hub::refuse_writes`]
    /// made: the store's own words and the database's code, never the
    /// trigger's message, which is the database's text (C58(3)).
    pub fn refusal_said(&self) -> &'static str {
        match &*self.host.at {
            StoreAt::Sqlite(_) => "SQLite refused a statement (SQLite code ",
            StoreAt::Postgres(_) => "the database refused a statement (SQLSTATE P0001)",
        }
    }

    /// Removes a trigger [`Hub::refuse_writes`] made.
    pub async fn allow_writes(&self, name: &str, table: &str) {
        let statement = match &*self.host.at {
            StoreAt::Sqlite(_) => format!("DROP TRIGGER {name}"),
            StoreAt::Postgres(_) => {
                format!("DROP TRIGGER {name} ON {table}; DROP FUNCTION {name}()")
            }
        };
        self.on_the_database(&statement).await;
    }

    /// Whether a test that writes a trigger in SQLite's own syntax skips:
    /// on Postgres it does, with a line on the terminal.
    pub fn sqlite_only(&self, test: &str) -> bool {
        if matches!(&*self.host.at, StoreAt::Sqlite(_)) {
            return false;
        }
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED on Postgres (a trigger in SQLite's syntax): {test}"
        );
        true
    }

    /// Whether a test of what only a PostgreSQL store has (the placement
    /// of a cluster) skips: on SQLite it does, with a line on the terminal.
    pub fn postgres_only(&self, test: &str) -> bool {
        if matches!(&*self.host.at, StoreAt::Postgres(_)) {
            return false;
        }
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED on SQLite (no placement there): {test}"
        );
        true
    }

    /// The name of the tree the row of `environment` records (C97): the
    /// key and the number of the claim that built it.
    pub async fn tree(&self, environment: &openseat_store::model::Environment) -> String {
        use openseat_store::repo::EnvironmentRepo;
        self.store
            .environment_claim(environment.id)
            .await
            .unwrap()
            .map_or_else(
                || environment.key.clone(),
                |claim| claim.tree_name(&environment.key),
            )
    }

    /// A new `fastapi` space owned by the test's user.
    pub async fn space(&self, name: &str) -> Space {
        self.deployer
            .ensure_space(&name.parse().unwrap(), "fastapi", None, None, self.user)
            .await
            .unwrap()
            .0
    }

    pub async fn reload(&self, space: SpaceId) -> Space {
        self.store.space(space).await.unwrap().unwrap()
    }

    pub async fn upload(&self, space: SpaceId, files: &[(&str, &str)]) -> BundleId {
        self.deployer
            .bundles()
            .store_archive(space, &archive(files), self.now())
            .await
            .unwrap()
            .bundle
            .id
    }

    /// Uploads the files and starts a deployment of them.
    pub async fn begin(&self, space: SpaceId, files: &[(&str, &str)]) -> Deployment {
        let bundle = self.upload(space, files).await;
        self.deployer
            .create_deployment(space, bundle, self.user, false)
            .await
            .unwrap()
    }

    /// Lets the tasks of the Hub run for a moment of real time.
    pub async fn breathe(&self) {
        self.dispatcher.poke_all();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    /// Waits, in real time and without moving the clock, until `done`.
    pub async fn until<F, Fut>(&self, what: &str, mut done: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        for _ in 0..4000 {
            if done().await {
                return;
            }
            self.breathe().await;
        }
        panic!("timed out waiting for {what}");
    }

    /// Waits, in real time, until the Hub's task for a run that is over
    /// has finished: the run's row says that it is over before the task
    /// has asked the backend to remove the run. A test that then sets what
    /// the backend does next, clears or counts its calls, or leaves files
    /// where the run had its own, would race with that removal.
    pub async fn run_task_over(&self, id: openseat_types::id::RunId) {
        for _ in 0..24000 {
            if !self.deployer.run_in_hand(id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the task of run {id} did not finish");
    }

    /// Waits, while time passes half a second of the clock at a time (a
    /// look of the runner), until the run is over and the Hub's task for
    /// it has finished ([`Hub::run_task_over`]).
    pub async fn run_ended(&self, id: openseat_types::id::RunId) -> openseat_store::model::Run {
        let run = self.run_end_stored(id).await;
        self.run_task_over(id).await;
        run
    }

    /// As [`Hub::run_ended`], but returns as soon as the run's row says
    /// that it is over: for a test that holds the removal which follows.
    pub async fn run_end_stored(
        &self,
        id: openseat_types::id::RunId,
    ) -> openseat_store::model::Run {
        for _ in 0..4000 {
            let run = self.deployer.run(id).await.unwrap();
            if run.state.is_terminal() {
                return run;
            }
            self.clock.advance(Duration::from_millis(500));
            self.breathe().await;
        }
        panic!("run {id} did not end");
    }

    /// Waits for a deletion of `space` that runs in a task of its own.
    /// Time passes, half a second of the clock for each short pause (the
    /// runner's looks, which end the space's runs), only while the space
    /// is still stored. Once its store step is done the deletion has ten
    /// seconds of the clock for its removals, and leaves what it has not
    /// begun by then to the housekeeping: a clock that went on used those
    /// ten seconds up in a tenth of a second of real time, which a slow
    /// machine can take before a removal begins.
    pub async fn deletion_over<T>(&self, space: SpaceId, deleting: &tokio::task::JoinHandle<T>) {
        for _ in 0..4000 {
            if deleting.is_finished() {
                return;
            }
            if self.store.space(space).await.unwrap().is_some() {
                self.clock.advance(Duration::from_millis(500));
            }
            self.breathe().await;
        }
    }

    pub async fn deployment(&self, id: DeploymentId) -> Deployment {
        self.store.deployment(id).await.unwrap().unwrap()
    }

    /// Waits for the deployment to end, without moving the clock.
    pub async fn finish(&self, id: DeploymentId) -> Deployment {
        self.until("the deployment to end", || async {
            self.deployment(id).await.state.is_terminal()
        })
        .await;
        self.deployer.wait_deployment(id).await.unwrap()
    }

    /// Waits for the deployment to end while time passes, a second of
    /// the clock at a time.
    pub async fn finish_as_time_passes(&self, id: DeploymentId) -> Deployment {
        for _ in 0..4000 {
            if self.deployment(id).await.state.is_terminal() {
                return self.deployer.wait_deployment(id).await.unwrap();
            }
            self.clock.advance(Duration::from_secs(1));
            self.breathe().await;
        }
        panic!("the deployment did not end");
    }

    /// Waits until the deployment is in `state` and has begun its phase.
    /// The state is stored first, and the phase's `started` event is
    /// written to the deployment's log after it: a test that acts between
    /// the two (a second Hub that ends the deployment, a cancellation) had
    /// that event written after its own, and a log whose last event is
    /// not the result names no phase.
    pub async fn until_state(&self, id: DeploymentId, state: DeploymentState) {
        use openseat_types::api::Phase;
        use openseat_types::api::deployments::PhaseStatus;
        let phase = match state {
            DeploymentState::Converting => Some(Phase::Convert),
            DeploymentState::Planning => Some(Phase::Plan),
            DeploymentState::Restoring => Some(Phase::Restore),
            DeploymentState::Starting => Some(Phase::Start),
            DeploymentState::Activating => Some(Phase::Activate),
            _ => None,
        };
        self.until("the deployment's state", || async {
            self.deployment(id).await.state == state
                && phase.is_none_or(|phase| {
                    self.deployer.logs().read(id, 0).iter().any(|record| {
                        matches!(&record.event, DeploymentLogEvent::Phase(event)
                            if event.name == phase && event.status == PhaseStatus::Started)
                    })
                })
        })
        .await;
    }

    /// Uploads, deploys and waits; the deployment must succeed.
    pub async fn deploy(&self, space: SpaceId, files: &[(&str, &str)]) -> Deployment {
        let begun = self.begin(space, files).await;
        let ended = self.finish(begun.id).await;
        assert_eq!(
            ended.state,
            DeploymentState::Succeeded,
            "{:?}",
            self.deployer.deployment_error(&ended)
        );
        ended
    }

    pub async fn finish_change(&self, change: &Change) -> Change {
        self.until("the change to end", || async {
            self.store
                .change(change.id)
                .await
                .unwrap()
                .unwrap()
                .state
                .is_terminal()
        })
        .await;
        self.deployer.wait_change(change.id).await.unwrap()
    }

    pub async fn succeeded(&self, change: &Change) -> Change {
        let ended = self.finish_change(change).await;
        assert_eq!(
            ended.state,
            ChangeState::Succeeded,
            "{:?}",
            self.deployer.change_error(&ended)
        );
        ended
    }

    pub async fn active_version(&self, space: SpaceId) -> Version {
        let id = self.reload(space).await.active_version_id.unwrap();
        self.store.version(id).await.unwrap().unwrap()
    }

    /// The ids of the instances in a state.
    pub fn instances(&self, space: SpaceId, state: InstanceState) -> Vec<InstanceId> {
        self.dispatcher
            .status(space)
            .map(|status| status.instances)
            .unwrap_or_default()
            .into_iter()
            .filter(|i| i.state == state)
            .map(|i| i.id)
            .collect()
    }

    /// The spec the backend was given for a running instance.
    pub fn spec_of(&self, instance: &InstanceId) -> InstanceSpec {
        self.fake
            .specs()
            .into_iter()
            .find(|spec| &spec.instance_id == instance)
            .expect("the instance was started and not stopped")
    }

    /// Sends one request to the space as the proxy would and returns the
    /// version that answered `200`.
    pub async fn served_by(&self, space: SpaceId) -> VersionId {
        let Acquired::Granted(lease) = self.dispatcher.acquire(space, Request::held()).await else {
            panic!("the space did not grant a slot");
        };
        let mut stream = Backend::connect(&self.backend, lease.instance())
            .await
            .unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        lease.version_id()
    }

    /// Asserts that `version` is the space's active version and that an
    /// instance of it answers requests.
    pub async fn assert_serving(&self, space: SpaceId, version: &Version) {
        assert_eq!(
            self.reload(space).await.active_version_id,
            Some(version.id),
            "the active version"
        );
        assert_eq!(
            self.served_by(space).await,
            version.id,
            "the serving version"
        );
    }

    pub fn starts(&self) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::Start { .. }))
            .count()
    }

    pub fn stops(&self) -> Vec<InstanceId> {
        self.fake
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Stop { instance, .. } => Some(instance),
                _ => None,
            })
            .collect()
    }

    /// The lines of a deployment's log.
    pub fn log_lines(&self, id: DeploymentId) -> Vec<String> {
        self.deployer
            .logs()
            .read(id, 0)
            .into_iter()
            .filter_map(|record| match record.event {
                DeploymentLogEvent::Line(line) => Some(line.text),
                _ => None,
            })
            .collect()
    }

    /// What a failed deployment must look like to its publisher: the
    /// state, the code, the phase, and at least the given line of output.
    pub async fn assert_failed(
        &self,
        ended: &Deployment,
        code: ErrorCode,
        phase: openseat_types::api::Phase,
    ) -> openseat_types::api::ErrorBody {
        assert_eq!(ended.state, DeploymentState::Failed);
        assert_eq!(ended.error_code, Some(code));
        assert_eq!(ended.fault, Some(code.fault()));
        assert!(ended.finished_at.is_some());
        assert_eq!(ended.version_id, None);
        let error = self.deployer.deployment_error(ended).unwrap();
        assert_eq!(error.code, code);
        assert_eq!(error.phase, Some(phase));
        // The event log lists the failure with the same code.
        let event = self.events.last("deployment.failed").unwrap();
        assert_eq!(event.reason, Some(code));
        assert_eq!(event.detail["deployment"], ended.id.to_string());
        error
    }
}

/// The store's records, with the states a test says in their place.
struct SaidRecords {
    store: StoreRecords<TestStore>,
    said: Arc<Mutex<BTreeMap<String, BackendState>>>,
}

impl Records for SaidRecords {
    fn space(&self, space: SpaceId) -> openseat_exec::BoxFuture<'_, Result<Option<String>>> {
        self.store.space(space)
    }
    fn record_space<'a>(
        &'a self,
        space: SpaceId,
        name: &'a str,
    ) -> openseat_exec::BoxFuture<'a, Result<String>> {
        self.store.record_space(space, name)
    }
    fn version(&self, version: VersionId) -> openseat_exec::BoxFuture<'_, Result<Option<String>>> {
        self.store.version(version)
    }
    fn run(&self, run: RunId) -> openseat_exec::BoxFuture<'_, Result<Option<String>>> {
        self.store.run(run)
    }
    fn environment<'a>(
        &'a self,
        key: &'a str,
    ) -> openseat_exec::BoxFuture<'a, Result<Option<String>>> {
        self.store.environment(key)
    }
    fn state<'a>(
        &'a self,
        name: &'a str,
    ) -> openseat_exec::BoxFuture<'a, Result<Option<BackendState>>> {
        let said = self.said.lock().unwrap().get(name).copied();
        match said {
            Some(state) => Box::pin(async move { Ok(Some(state)) }),
            None => self.store.state(name),
        }
    }
    fn container_uid(&self, space: SpaceId) -> openseat_exec::BoxFuture<'_, Result<Option<u32>>> {
        self.store.container_uid(space)
    }
    fn allocate_container_uid(
        &self,
        space: SpaceId,
        first: u32,
        last: u32,
    ) -> openseat_exec::BoxFuture<'_, Result<Option<u32>>> {
        self.store.allocate_container_uid(space, first, last)
    }
    fn container_uids(&self) -> openseat_exec::BoxFuture<'_, Result<Vec<StoredUid>>> {
        self.store.container_uids()
    }
    fn move_under_way(&self, space: SpaceId) -> openseat_exec::BoxFuture<'_, Result<Option<bool>>> {
        self.store.move_under_way(space)
    }
    fn images_needed(&self) -> openseat_exec::BoxFuture<'_, Result<Vec<String>>> {
        self.store.images_needed()
    }
    fn note_images(&self, backend: &str, absent: &[String], present: &[String]) {
        self.store.note_images(backend, absent, present);
    }
    fn images_absent(&self, backend: &str) -> Vec<String> {
        self.store.images_absent(backend)
    }
}

/// A poster that answers `2xx` to everything, for tests of which ends write
/// a row.
pub struct OkPoster;

impl openseat_types::ports::NotifyPoster for OkPoster {
    fn post<'a>(
        &'a self,
        _post: &'a openseat_types::ports::NotifyPost,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::ports::NotifyAnswer> {
        Box::pin(async {
            openseat_types::ports::NotifyAnswer::Status {
                status: 200,
                retry_after: None,
            }
        })
    }
}

impl Hub {
    /// Turns notifications on, with a poster that always succeeds.
    pub fn notifications_on(&self) {
        self.deployer
            .set_notifications(openseat_deploy::NotifyParts {
                poster: Arc::new(OkPoster),
                hub_host: "hub.example.com".into(),
                caps: openseat_store::model::NotifyCaps::STANDARD,
            });
    }

    /// A notification `on = always` for the space, with stand-in sealed
    /// values (nothing is sent in the tests that use it).
    pub async fn notify_always(&self, space: SpaceId) {
        use openseat_store::model::{NotifyWait, SpaceNotify};
        use openseat_store::repo::NotifyRepo;
        let owner = self.store.space(space).await.unwrap().unwrap().owner;
        let notify = SpaceNotify {
            space_id: space,
            created_at: 1,
            updated_at: 1,
            revision: 0,
            host: "hooks.example.com".to_owned(),
            url_key_id: String::new(),
            url_ciphertext: Vec::new(),
            secret_key_id: String::new(),
            secret_ciphertext: Vec::new(),
            on: openseat_types::api::hooks::NotifyOn::Always,
            set_by: Some(self.user),
            owner,
            suspended: None,
            failures: 0,
            next_attempt_at: 0,
            dead: false,
            delivered_once: false,
            last_outcome: None,
            last_outcome_at: None,
            given_up: 0,
            dropped: 0,
            told_hour: 0,
        };
        self.store
            .put_notify(&notify, 0, NotifyWait::Keep)
            .await
            .unwrap();
    }
}

impl Hub {
    /// The galaxy `name`, which `owner` owns.
    pub async fn galaxy(&self, name: &str, owner: UserId) -> openseat_types::id::GalaxyId {
        use openseat_store::repo::GalaxyRepo;
        let galaxy = openseat_store::conformance::galaxy(name);
        let first = openseat_store::conformance::galaxy_member(
            &galaxy,
            openseat_store::model::Principal::User(owner),
            "owner",
        );
        self.store
            .insert_galaxy(&galaxy, &first, 100)
            .await
            .unwrap();
        galaxy.id
    }

    /// The offer of a galaxy's space to an account.
    pub async fn offer(&self, space: SpaceId, to: UserId, by: UserId) {
        use openseat_store::repo::GalaxyRepo;
        let now = self.now();
        let offer = openseat_store::model::SpaceOffer {
            space_id: space,
            created_at: now,
            updated_at: now,
            revision: 1,
            to_user: to,
            by_user: by,
            expires_at: now + openseat_store::model::OFFER_LASTS_MS,
        };
        self.store.put_offer(&offer).await.unwrap();
    }

    /// Moves the space, as it is stored now.
    pub async fn move_space(
        &self,
        space: SpaceId,
        to: openseat_store::model::MoveTo,
        by: UserId,
    ) -> openseat_types::error::Result<Space> {
        let revision = self.reload(space).await.revision;
        self.deployer
            .move_space(space, revision, to, by, None)
            .await
    }

    /// The galaxy `name` without a member, as a test writes it beside the
    /// store.
    pub async fn newer_galaxy(&self, name: &str) -> openseat_types::id::GalaxyId {
        use openseat_store::testing_galaxies as newer;
        let id = openseat_types::id::GalaxyId::new();
        newer::add_newer_schema(&self.store.inner).await.unwrap();
        newer::insert_galaxy(&self.store.inner, id, name)
            .await
            .unwrap();
        id
    }

    /// The space belongs to the galaxy from now on, in one write and
    /// without what a move asks and ends ([`Hub::move_space`]).
    pub async fn give(&self, space: SpaceId, galaxy: openseat_types::id::GalaxyId) {
        openseat_store::testing_galaxies::give_to_galaxy(&self.store.inner, space, galaxy)
            .await
            .unwrap();
    }

    /// The space belongs to the account of the tests again.
    pub async fn give_back(&self, space: SpaceId) {
        openseat_store::testing_galaxies::write_owners(
            &self.store.inner,
            space,
            Some(self.user),
            None,
        )
        .await
        .unwrap();
    }

    /// The row of the space cannot be read from now on: a character stands
    /// before the JSON of its settings, until [`Hub::readable`].
    pub async fn unreadable(&self, space: SpaceId) {
        self.on_the_database(&format!(
            "UPDATE spaces SET settings = '!' || settings WHERE id = '{space}'"
        ))
        .await;
        assert!(self.store.space(space).await.is_err());
    }

    /// Takes back what [`Hub::unreadable`] did.
    pub async fn readable(&self, space: SpaceId) {
        self.on_the_database(&format!(
            "UPDATE spaces SET settings = substr(settings, 2) WHERE id = '{space}'"
        ))
        .await;
    }

    /// The space has an owner this release cannot read from now on.
    pub async fn give_to_an_unknown_owner(&self, space: SpaceId) {
        let store = &self.store.inner;
        openseat_store::testing_galaxies::add_newer_schema(store)
            .await
            .unwrap();
        openseat_store::testing_galaxies::write_owners(store, space, None, None)
            .await
            .unwrap();
        assert_eq!(
            self.reload(space).await.owner,
            openseat_store::model::Owner::Unknown
        );
    }
}
