//! What the scenarios share: a scriptable backend, a signer, an event log
//! and a Hub that tests move through time by hand.

#![allow(dead_code)]

use openseat_dispatch::{
    DispatchOptions, Dispatcher, FakeClock, InstanceState, InstanceStatus, Lease, Request,
    WantedSpec,
};
use openseat_exec::conformance::test_spec;
use openseat_exec::fake::{Call, FakeBackend};
use openseat_exec::set::{Backends, MemoryRecords, Named};
use openseat_exec::{
    Backend, Capabilities, Check, EnvironmentRef, EnvironmentSpec, Environments, InstanceRef,
    ListedInstance, LogSink, LogStream, ProbeResult, Status,
};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::plan::{Readiness, SlotUnit};
use openseat_types::ports::{SignPurpose, Signer};
use openseat_types::settings::{OperatorLimits, ServerDefaults, SpaceSettings, resolve};
use openseat_types::spec::InstanceSpec;
use openseat_types::units;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UnixStream;

/// The fake backend with two faults a test can switch on: a status that
/// cannot be read, and a stop that fails.
#[derive(Clone)]
pub struct Scripted {
    pub fake: FakeBackend,
    pub status_fails: Arc<AtomicBool>,
    pub stop_fails: Arc<AtomicBool>,
}

fn fault(what: &str) -> Error {
    Error::new(ErrorCode::StorageNoSpace, format!("scripted fault: {what}"))
}

impl Backend for Scripted {
    fn capabilities(&self) -> Capabilities {
        Backend::capabilities(&self.fake)
    }
    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        Backend::prepare(&self.fake, spec, log).await
    }
    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        Backend::start(&self.fake, spec).await
    }
    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        if self.stop_fails.load(Ordering::SeqCst) {
            return Err(fault("stop"));
        }
        Backend::stop(&self.fake, instance, grace).await
    }
    async fn list(&self) -> Result<Vec<ListedInstance>> {
        Backend::list(&self.fake).await
    }
    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        if self.status_fails.load(Ordering::SeqCst) {
            return Err(fault("status"));
        }
        Backend::status(&self.fake, instance).await
    }
    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        Backend::probe(&self.fake, instance, check).await
    }
    async fn connect(&self, instance: &InstanceRef) -> Result<UnixStream> {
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
    async fn start_run(
        &self,
        spec: openseat_types::spec::RunSpec,
    ) -> Result<openseat_exec::RunRef> {
        Backend::start_run(&self.fake, spec).await
    }
    async fn run_status(
        &self,
        run: &openseat_exec::RunRef,
    ) -> Result<openseat_types::spec::RunStatus> {
        Backend::run_status(&self.fake, run).await
    }
    async fn run_was_started(&self, run: &openseat_exec::RunRef) -> Option<bool> {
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
    async fn stop_run(&self, run: &openseat_exec::RunRef, grace: Duration) -> Result<()> {
        Backend::stop_run(&self.fake, run, grace).await
    }
    async fn finish_run(
        &self,
        run: &openseat_exec::RunRef,
        keep_output: bool,
    ) -> Result<openseat_types::spec::RunFinished> {
        Backend::finish_run(&self.fake, run, keep_output).await
    }
    async fn remove_run(&self, run: &openseat_exec::RunRef) -> Result<()> {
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
    // It moves no spaces, probes nothing and has no images.
    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        let _ = space;
        Err(openseat_exec::error::unsupported("space_data_empty"))
    }
    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        let _ = space;
        Err(openseat_exec::error::unsupported("hand_over_space"))
    }
    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        let _ = space;
        Err(openseat_exec::error::unsupported("take_space"))
    }
    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        let _ = space;
        Err(openseat_exec::error::unsupported("space_data_size"))
    }
    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        let _ = bytes;
        Err(openseat_exec::error::unsupported("room_for_move"))
    }
    fn move_refusal(
        &self,
        asked: &str,
        space: SpaceId,
        error: openseat_types::error::Error,
    ) -> openseat_types::error::Error {
        let _ = (asked, space);
        error
    }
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
        Ok(Vec::new())
    }
    async fn unreadable_notes(&self) -> Vec<String> {
        Vec::new()
    }
}

impl Environments for Scripted {
    fn plan(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &std::path::Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        Environments::plan(&self.fake, plan, bundle_dir, space)
    }
    fn platform_changed(&self, key: &str) -> Option<bool> {
        Environments::platform_changed(&self.fake, key)
    }
    fn plan_with_steps(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &std::path::Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        openseat_exec::backend::plan_then_steps(self, plan, bundle_dir, space, steps, bundle)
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
        let _ = (plan, bundle_dir, space, steps, bundle, image);
        Err(openseat_exec::backend::no_images())
    }
    fn remove(
        &self,
        key: &str,
        still_unused: Option<openseat_exec::ReplaceCheck>,
    ) -> openseat_exec::BoxFuture<'_, Result<()>> {
        Environments::remove(&self.fake, key, still_unused)
    }
    // Nothing it builds is cut off, and it chooses no versions.
    fn heal(&self, key: &str) -> openseat_exec::BoxFuture<'_, Result<()>> {
        let _ = key;
        Box::pin(async { Ok(()) })
    }
    fn heal_all(&self) -> openseat_exec::BoxFuture<'_, Vec<(String, Error)>> {
        Box::pin(async { Vec::new() })
    }
    fn resolve(
        &self,
        request: openseat_exec::env::ResolveRequest,
        log: LogSink,
    ) -> openseat_exec::BoxFuture<'_, Result<openseat_exec::env::Resolved>> {
        let _ = (request, log);
        Box::pin(async { Err(openseat_exec::backend::cannot_resolve()) })
    }
    fn discard_resolution(
        &self,
        id: openseat_types::id::BuildId,
    ) -> openseat_exec::BoxFuture<'_, Result<()>> {
        let _ = id;
        Box::pin(async { Ok(()) })
    }
}

impl Scripted {
    pub fn new(fake: FakeBackend) -> Self {
        Self {
            fake,
            status_fails: Arc::new(AtomicBool::new(false)),
            stop_fails: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// The name of the one backend of most tests.
pub const DEFAULT: &str = "default";

/// The set of backends of a Hub: each given backend by its name, the first
/// the default, over records in memory that record nothing: every
/// instance names its backend in its spec.
pub fn set_of(backends: &[(&str, &Scripted)]) -> Arc<Backends> {
    let named = backends
        .iter()
        .map(|(name, backend)| Named {
            name: (*name).to_owned(),
            required: Vec::new(),
            backend: Arc::new((*backend).clone()),
        })
        .collect();
    Arc::new(Backends::new(named, backends[0].0, Arc::new(MemoryRecords::new())).unwrap())
}

/// Signs with a keyed checksum. Enough to tell the Hub's own values from
/// others; the real signer belongs to another crate.
pub struct TestSigner {
    key: u64,
}

impl TestSigner {
    pub fn new(key: u64) -> Self {
        Self { key }
    }

    fn tag(&self, purpose: SignPurpose, payload: &[u8]) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64 ^ self.key;
        for byte in purpose.label().bytes().chain(payload.iter().copied()) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
}

impl Signer for TestSigner {
    fn sign(&self, purpose: SignPurpose, payload: &[u8]) -> String {
        let mut text: String = payload.iter().map(|b| format!("{b:02x}")).collect();
        text.push_str(&format!(".{:016x}", self.tag(purpose, payload)));
        text
    }

    fn verify(&self, purpose: SignPurpose, signed: &str) -> Option<Vec<u8>> {
        let (hex, tag) = signed.split_once('.')?;
        if hex.len() % 2 != 0 || !hex.is_ascii() {
            return None;
        }
        let payload: Option<Vec<u8>> = (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok())
            .collect();
        let payload = payload?;
        (format!("{:016x}", self.tag(purpose, &payload)) == tag).then_some(payload)
    }
}

/// Keeps every event.
#[derive(Default)]
pub struct EventLog {
    events: Mutex<Vec<Event>>,
}

impl EventSink for EventLog {
    fn record(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

impl EventLog {
    pub fn all(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    /// The events of one kind.
    pub fn of(&self, kind: &str) -> Vec<Event> {
        self.all().into_iter().filter(|e| e.kind == kind).collect()
    }

    pub fn count(&self, kind: &str) -> usize {
        self.of(kind).len()
    }

    /// The `cause` in the detail of the latest event of a kind.
    pub fn last_cause(&self, kind: &str) -> Option<String> {
        self.of(kind)
            .last()
            .and_then(|e| e.detail["cause"].as_str().map(str::to_owned))
    }

    pub fn last_reason(&self, kind: &str) -> Option<ErrorCode> {
        self.of(kind).last().and_then(|e| e.reason)
    }
}

/// One Hub process as far as dispatch goes.
pub struct Hub {
    pub fake: FakeBackend,
    pub backend: Scripted,
    pub clock: FakeClock,
    pub events: Arc<EventLog>,
    pub d: Dispatcher,
}

pub const SIGNING_KEY: u64 = 0x5eed;

impl Hub {
    pub fn new() -> Self {
        Self::with(DispatchOptions::default())
    }

    pub fn with(options: DispatchOptions) -> Self {
        let backend = Scripted::new(FakeBackend::new());
        Self::over(backend, FakeClock::new(), options)
    }

    /// A Hub over an existing backend and clock: a restarted Hub.
    pub fn over(backend: Scripted, clock: FakeClock, options: DispatchOptions) -> Self {
        let set = set_of(&[(DEFAULT, &backend)]);
        Self::over_set(backend, set, clock, options)
    }

    /// A Hub over a set of backends, `backend` the default's: tests of
    /// several backends.
    pub fn over_set(
        backend: Scripted,
        set: Arc<Backends>,
        clock: FakeClock,
        options: DispatchOptions,
    ) -> Self {
        let events = Arc::new(EventLog::default());
        let d = Dispatcher::new(
            set,
            Arc::new(clock.clone()),
            events.clone(),
            Arc::new(TestSigner::new(SIGNING_KEY)),
            None,
            options,
        );
        Self {
            fake: backend.fake.clone(),
            backend,
            clock,
            events,
            d,
        }
    }

    /// Lets every task run until the dispatcher has nothing left to do
    /// at the present time.
    pub async fn settle(&self) {
        let mut quiet = 0;
        for _ in 0..100_000 {
            tokio::task::yield_now().await;
            if self.d.is_quiet() {
                quiet += 1;
                if quiet >= 10 {
                    return;
                }
            } else {
                quiet = 0;
            }
        }
        panic!("the dispatcher did not settle");
    }

    /// Moves time forward in one step.
    pub async fn advance(&self, by: Duration) {
        self.clock.advance(by);
        self.d.poke_all();
        self.settle().await;
    }

    /// Moves time forward second by second, as a running Hub sees it.
    pub async fn run(&self, total: Duration) {
        let mut left = total;
        while !left.is_zero() {
            let step = left.min(Duration::from_secs(1));
            self.advance(step).await;
            left -= step;
        }
    }

    pub fn instances(&self, space: SpaceId) -> Vec<InstanceStatus> {
        self.d
            .status(space)
            .map(|s| s.instances)
            .unwrap_or_default()
    }

    /// Instances that have not ended.
    pub fn live(&self, space: SpaceId) -> Vec<InstanceStatus> {
        self.instances(space)
            .into_iter()
            .filter(|i| !i.state.is_terminal())
            .collect()
    }

    pub fn in_state(&self, space: SpaceId, state: InstanceState) -> Vec<InstanceId> {
        self.instances(space)
            .into_iter()
            .filter(|i| i.state == state)
            .map(|i| i.id)
            .collect()
    }

    pub fn state_of(&self, space: SpaceId, id: &InstanceId) -> Option<InstanceState> {
        self.instances(space)
            .into_iter()
            .find(|i| &i.id == id)
            .map(|i| i.state)
    }

    pub fn starts(&self) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::Start { .. }))
            .count()
    }

    pub fn stops(&self) -> Vec<(InstanceId, Duration)> {
        self.fake
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::Stop { instance, grace } => Some((instance, grace)),
                _ => None,
            })
            .collect()
    }

    pub fn check(&self, space: SpaceId) {
        if let Err(problem) = self.d.check_invariants(space) {
            panic!("{problem}");
        }
    }

    /// A lease, or a panic that says what came instead.
    pub async fn lease(&self, space: SpaceId, request: Request) -> Lease {
        match self.d.acquire(space, request).await {
            openseat_dispatch::Acquired::Granted(lease) => lease,
            other => panic!("expected a lease, got {other:?}"),
        }
    }
}

/// One application: a space and the version it deploys.
#[derive(Clone)]
pub struct App {
    pub space: SpaceId,
    pub version: VersionId,
    pub unit: SlotUnit,
    pub settings: SpaceSettings,
    /// The plan's health check and warm-up request, if any.
    pub health: Option<Readiness>,
    pub warmup: Option<openseat_types::plan::Warmup>,
}

impl App {
    pub fn new(unit: SlotUnit) -> Self {
        let mut settings = SpaceSettings::default();
        settings.capacity.slots_per_instance = Some(5);
        Self {
            space: SpaceId::new(),
            version: VersionId::new(),
            unit,
            settings,
            health: None,
            warmup: None,
        }
    }

    /// With a health check of `path`, repeated at `interval`.
    #[must_use]
    pub fn with_health(mut self, path: &str, interval: Duration) -> Self {
        self.health = Some(Readiness::HttpGet {
            path: path.to_owned(),
            expect_status: vec![200],
            interval: units::Duration::from_millis(interval.as_millis() as u64),
            timeout: None,
        });
        self
    }

    /// With a warm-up request of `path`.
    #[must_use]
    pub fn with_warmup(mut self, path: &str) -> Self {
        self.warmup = Some(openseat_types::plan::Warmup {
            path: path.to_owned(),
            expect_status: vec![200],
            timeout: None,
        });
        self
    }

    pub fn session() -> Self {
        Self::new(SlotUnit::Session)
    }

    pub fn request() -> Self {
        Self::new(SlotUnit::Request)
    }

    /// Changes settings.
    #[must_use]
    pub fn tune(mut self, change: impl FnOnce(&mut SpaceSettings)) -> Self {
        change(&mut self.settings);
        self
    }

    /// The wanted spec with a given spec hash.
    pub fn spec(&self, hash: &str) -> WantedSpec {
        let settings = resolve(
            &self.settings,
            &SpaceSettings::default(),
            &ServerDefaults::default(),
            &OperatorLimits::default(),
        )
        .expect("the test's settings are valid");
        WantedSpec {
            health: self.health.clone(),
            warmup: self.warmup.clone(),
            space_name: "demo".to_owned(),
            content_type: "test".to_owned(),
            spec_hash: hash.to_owned(),
            version_id: self.version,
            version: 1,
            slot_unit: self.unit,
            readiness: Readiness::HttpGet {
                path: "/".to_owned(),
                expect_status: vec![200],
                interval: units::Duration::from_secs(1),
                timeout: None,
            },
            settings,
            template: Arc::new(|_: &InstanceId| {
                Ok(test_spec(vec!["app".to_owned()], BTreeMap::new()))
            }),
            backend: DEFAULT.to_owned(),
            wanted: 0,
        }
    }
}

pub fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

pub fn mins(n: u64) -> Duration {
    Duration::from_secs(n * 60)
}

impl Hub {
    /// The wall time of the Hub's clock.
    pub fn clock_wall(&self) -> i64 {
        use openseat_dispatch::Clock;
        self.clock.wall_ms()
    }
}
