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

/// The fake backend with two faults a test can switch on: a status that
/// cannot be read, and a stop that fails.
#[derive(Clone)]
pub struct Scripted {
    pub fake: FakeBackend,
    /// While set, `list` does not return.
    pub list_held: Arc<AtomicBool>,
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
    async fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<openseat_exec::backend::DeadlineSet> {
        Backend::move_instance_deadline(&self.fake, instance, deadline, grace).await
    }
    fn arms_new_instances(&self) -> bool {
        Backend::arms_new_instances(&self.fake)
    }
    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        if self.stop_fails.load(Ordering::SeqCst) {
            return Err(fault("stop"));
        }
        Backend::stop(&self.fake, instance, grace).await
    }
    async fn list(&self) -> Result<Vec<ListedInstance>> {
        while self.list_held.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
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
    fn refused_on_image(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        steps: &[openseat_types::plan::PlanStep],
    ) -> openseat_types::error::Result<()> {
        Environments::refused_on_image(&self.fake, plan, steps)
    }
    fn able_to_build(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
    ) -> openseat_exec::BoxFuture<'_, openseat_types::error::Result<()>> {
        Environments::able_to_build(&self.fake, plan)
    }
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
    fn check_binary(
        &self,
        bundle_dir: &std::path::Path,
        path: &str,
        max: u64,
    ) -> Result<openseat_types::plan::CheckedBinary> {
        Environments::check_binary(&self.fake, bundle_dir, path, max)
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
    fn environment_missing(
        &self,
        path: &std::path::Path,
    ) -> openseat_exec::BoxFuture<'_, std::io::Result<bool>> {
        Environments::environment_missing(&self.fake, path)
    }
}

impl Scripted {
    pub fn new(fake: FakeBackend) -> Self {
        Self {
            fake,
            list_held: Arc::default(),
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
            environment_tree: None,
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

// ---------------------------------------------------------------------
// Places kept in memory (stage 5, piece 5.2c1): what the store decides
// under the lock of a space's placement row, for dispatchers that share
// one `Places`.

use openseat_types::id::{NodeId, UserId};
use openseat_types::ports::{
    ClaimReason, Claimed, Dropped, PlaceLimits, Placement, PortFuture, Restamped, RunningPlaces,
};

/// How the claims of a `Places` are answered, apart from its other calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Claims {
    #[default]
    ByTheRules,
    /// Every claim is refused as full.
    Full,
    /// Every claim is refused as stale, with the row's number.
    Stale,
    /// Every claim fails, as while the database cannot be reached.
    Fail,
    /// Every claim is refused as held by another member, named "the-holder".
    Held,
    /// Every claim is refused as the user's row being on another node.
    UserElsewhere,
}

/// How a `Places` answers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Answers {
    #[default]
    Yes,
    /// Every call fails, as while the database cannot be reached.
    Fails,
    /// No call is answered.
    Never,
    /// A call waits until [`Places::release`], and is then answered as with
    /// `Yes`.
    Held,
}

/// One call a `Places` got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    Claim {
        node: NodeId,
        wanted: i64,
        reason: ClaimReason,
        /// The user the instance is started for, if any (piece 5.2c2).
        user: Option<UserId>,
        answer: Claimed,
    },
    GiveBack {
        node: NodeId,
        wanted: i64,
        user: Option<UserId>,
    },
    Shrink {
        node: NodeId,
        answer: bool,
    },
    Restamp {
        from: i64,
        to: i64,
        /// The number was the row's.
        answer: bool,
        /// The places that did not fit under the maximum (C131(5)).
        left: u32,
    },
    Declare {
        wanted: i64,
        min: u32,
    },
    Compare,
}

#[derive(Default)]
struct PlacesInner {
    on: BTreeMap<SpaceId, String>,
    wanted: BTreeMap<SpaceId, i64>,
    minimum: BTreeMap<SpaceId, u32>,
    /// The nodes of the cluster, which all have every space's spec.
    nodes: Vec<String>,
    /// By space, node, version and `wanted` number.
    entries: BTreeMap<(SpaceId, String, VersionId, i64), u32>,
    answers: Answers,
    /// How claims are answered, whatever `answers` says: for the tests of
    /// a claim that is refused, or that gets no answer, after a question
    /// that was answered.
    claims: Claims,
    asked: Vec<Asked>,
    /// The most current entries a space had after any claim.
    peak: BTreeMap<SpaceId, u32>,
    /// Whose each user's own instance is, and how many claims it has, by
    /// space and user (piece 5.2c2, C131(6)).
    bound: BTreeMap<(SpaceId, UserId), (NodeId, u32)>,
}

impl PlacesInner {
    /// Takes one from the count of `node`'s row of `user`, and removes
    /// the row at zero.
    fn unbind_one(&mut self, space: SpaceId, user: UserId, node: &NodeId) {
        if let Some(row) = self.bound.get_mut(&(space, user))
            && &row.0 == node
        {
            row.1 = row.1.saturating_sub(1);
            if row.1 == 0 {
                self.bound.remove(&(space, user));
            }
        }
    }

    fn current(&self, space: SpaceId) -> u32 {
        let wanted = self.wanted.get(&space).copied().unwrap_or(0);
        self.entries
            .iter()
            .filter(|((s, _, _, w), _)| *s == space && *w == wanted)
            .map(|(_, count)| *count)
            .sum()
    }

    /// What `node` has of the space for the space's present number.
    fn of_current(&self, space: SpaceId, node: &str) -> u32 {
        let wanted = self.wanted.get(&space).copied().unwrap_or(0);
        self.entries
            .iter()
            .filter(|((s, n, _, w), _)| *s == space && n == node && *w == wanted)
            .map(|(_, count)| *count)
            .sum()
    }

    fn all(&self, space: SpaceId) -> u32 {
        self.entries
            .iter()
            .filter(|((s, ..), _)| *s == space)
            .map(|(_, count)| *count)
            .sum()
    }
}

/// The places of a cluster, shared by its nodes.
#[derive(Clone, Default)]
pub struct Places {
    inner: Arc<Mutex<PlacesInner>>,
    notify: Arc<tokio::sync::Notify>,
}

impl Places {
    fn lock(&self) -> std::sync::MutexGuard<'_, PlacesInner> {
        self.inner.lock().unwrap()
    }

    /// The backend that the store has recorded for the versions of a space.
    pub fn is_on(&self, space: SpaceId, backend: &str) {
        self.lock().on.insert(space, backend.to_owned());
    }

    /// The port of a new node, which samples `starts` at every claim.
    pub fn node(&self, starts: Arc<dyn Fn() -> usize + Send + Sync>) -> NodePlaces {
        let id = NodeId::new();
        self.lock().nodes.push(id.as_str().to_owned());
        NodePlaces {
            id,
            places: self.clone(),
            starts,
            seen: Arc::default(),
        }
    }

    pub fn answer(&self, answers: Answers) {
        self.lock().answers = answers;
    }

    /// How claims are answered from now on.
    pub fn claims(&self, claims: Claims) {
        self.lock().claims = claims;
    }

    /// Lets the calls that wait under [`Answers::Held`] go on, and answers
    /// the next as `Yes`.
    pub fn release(&self) {
        self.lock().answers = Answers::Yes;
        self.notify.notify_waiters();
    }

    /// Waits until the calls are released, or at once if they were.
    async fn released(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock().answers != Answers::Held {
                return;
            }
            notified.await;
        }
    }

    /// The space's spec changed: its number is raised.
    pub fn raise(&self, space: SpaceId) -> i64 {
        let mut inner = self.lock();
        let wanted = inner.wanted.entry(space).or_default();
        *wanted += 1;
        *wanted
    }

    /// The instances started for the space's present number.
    pub fn current(&self, space: SpaceId) -> u32 {
        self.lock().current(space)
    }

    pub fn all(&self, space: SpaceId) -> u32 {
        self.lock().all(space)
    }

    /// What `node` has of the space, for any number.
    pub fn of(&self, node: &NodeId, space: SpaceId) -> u32 {
        self.lock()
            .entries
            .iter()
            .filter(|((s, n, ..), _)| *s == space && n == node.as_str())
            .map(|(_, count)| *count)
            .sum()
    }

    pub fn minimum(&self, space: SpaceId) -> u32 {
        self.lock().minimum.get(&space).copied().unwrap_or(0)
    }

    /// The most current entries the space had after any claim.
    pub fn peak(&self, space: SpaceId) -> u32 {
        self.lock().peak.get(&space).copied().unwrap_or(0)
    }

    pub fn asked(&self) -> Vec<Asked> {
        self.lock().asked.clone()
    }

    /// The row of `user` in `space`: whose their own instance is.
    pub fn bound_of(&self, space: SpaceId, user: UserId) -> Option<NodeId> {
        self.lock()
            .bound
            .get(&(space, user))
            .map(|(node, _)| node.clone())
    }

    /// How many claims the row of `user` in `space` has.
    pub fn bound_count(&self, space: SpaceId, user: UserId) -> u32 {
        self.lock()
            .bound
            .get(&(space, user))
            .map_or(0, |(_, count)| *count)
    }

    /// Puts the row of `user` in `space` on `node`, as a start on
    /// another node does.
    pub fn bind(&self, space: SpaceId, user: UserId, node: &NodeId) {
        self.lock().bound.insert((space, user), (node.clone(), 1));
    }

    /// Removes the entries of `node`, as the cleaning of a member that
    /// was declared gone does.
    pub fn clean(&self, node: &NodeId) {
        let mut inner = self.lock();
        inner.entries.retain(|(_, n, ..), _| n != node.as_str());
        // The rows of its users' own instances go with it.
        inner.bound.retain(|_, (n, _)| n != node);
    }
}

/// The port of one node.
#[derive(Clone)]
pub struct NodePlaces {
    pub id: NodeId,
    places: Places,
    starts: Arc<dyn Fn() -> usize + Send + Sync>,
    /// The backend's starts so far, at each claim.
    pub seen: Arc<Mutex<Vec<usize>>>,
}

impl NodePlaces {
    /// Waits as the `Places` is set to answer.
    async fn reached(&self) -> Result<()> {
        let answers = self.places.lock().answers;
        match answers {
            Answers::Yes => Ok(()),
            Answers::Fails => Err(Error::new(
                ErrorCode::StorageDatabaseUnavailable,
                "the test's places do not answer",
            )),
            Answers::Never => std::future::pending().await,
            Answers::Held => {
                let released = self.places.released();
                // The flag is read before the wait: a release that comes
                // between is not lost.
                released.await;
                Ok(())
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
impl Placement for NodePlaces {
    fn name_of<'a>(&'a self, node: NodeId) -> PortFuture<'a, Result<Option<String>>> {
        Box::pin(async move { Ok(Some(format!("name-of-{}", node.as_str()))) })
    }

    fn claim<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        limits: PlaceLimits,
        reason: ClaimReason,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<Claimed>> {
        // A claim that says nothing of how long the space has been short
        // is not spread.
        self.claim_after(space, version, wanted, limits, reason, user, u64::MAX)
    }

    fn claim_after<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        limits: PlaceLimits,
        reason: ClaimReason,
        user: Option<UserId>,
        short_for_ms: u64,
    ) -> PortFuture<'a, Result<Claimed>> {
        Box::pin(async move {
            self.seen.lock().unwrap().push((self.starts)());
            self.reached().await?;
            let mut inner = self.places.lock();
            if inner.claims == Claims::Fail {
                return Err(Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    "the test's places do not answer claims",
                ));
            }
            let row = inner.wanted.get(&space).copied().unwrap_or(0);
            // The user's row on another node is answered before there is
            // any question of room.
            let elsewhere = user.and_then(|user| {
                inner
                    .bound
                    .get(&(space, user))
                    .filter(|(other, _)| *other != self.id)
                    .map(|(other, _)| other.clone())
            });
            let answer = if inner.claims == Claims::Full {
                Claimed::Full
            } else if inner.claims == Claims::Held {
                Claimed::HeldBy(NodeId("the-holder".to_owned()))
            } else if inner.claims == Claims::UserElsewhere {
                Claimed::UserElsewhere(NodeId("the-other".to_owned()))
            } else if inner.claims == Claims::Stale || wanted != row {
                // The test says that every claim is stale, or the number
                // the claim was made for is not the row's.
                Claimed::Stale { wanted: row }
            } else if let Some(other) = elsewhere {
                Claimed::UserElsewhere(other)
            } else {
                inner.minimum.insert(space, limits.min);
                let (current, all) = (inner.current(space), inner.all(space));
                let within_twice = all < limits.max.saturating_mul(2);
                let room = match reason {
                    ClaimReason::Candidate => within_twice,
                    ClaimReason::Demand => within_twice && current < limits.max,
                    ClaimReason::Minimum => {
                        // C166: spread for 30 seconds, as the store's
                        // rules do among nodes that all can start.
                        let mine = inner.of_current(space, self.id.as_str());
                        let spread = short_for_ms < 30_000
                            && inner.nodes.iter().any(|node| {
                                node != self.id.as_str() && inner.of_current(space, node) < mine
                            });
                        within_twice && current < limits.max && current < limits.min && !spread
                    }
                };
                if room {
                    *inner
                        .entries
                        .entry((space, self.id.as_str().to_owned(), version, wanted))
                        .or_default() += 1;
                    if let Some(user) = user {
                        // The row is bound with the entry, and counted
                        // per claim.
                        let row = inner
                            .bound
                            .entry((space, user))
                            .or_insert((self.id.clone(), 0));
                        row.1 += 1;
                    }
                    let now = inner.current(space);
                    let peak = inner.peak.entry(space).or_default();
                    *peak = (*peak).max(now);
                    Claimed::Yes
                } else {
                    Claimed::Full
                }
            };
            inner.asked.push(Asked::Claim {
                node: self.id.clone(),
                wanted,
                reason,
                user,
                answer: answer.clone(),
            });
            Ok(answer)
        })
    }

    fn give_back<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<()>> {
        Box::pin(async move {
            self.reached().await?;
            let mut inner = self.places.lock();
            let key = (space, self.id.as_str().to_owned(), version, wanted);
            if let Some(count) = inner.entries.get_mut(&key) {
                *count -= 1;
                if *count == 0 {
                    inner.entries.remove(&key);
                }
            }
            if let Some(user) = user {
                inner.unbind_one(space, user, &self.id);
            }
            inner.asked.push(Asked::GiveBack {
                node: self.id.clone(),
                wanted,
                user,
            });
            Ok(())
        })
    }

    fn shrink<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        min: u32,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.reached().await?;
            let mut inner = self.places.lock();
            let row = inner.wanted.get(&space).copied().unwrap_or(0);
            if wanted == row {
                inner.minimum.insert(space, min);
            }
            let key = (space, self.id.as_str().to_owned(), version, wanted);
            let have = inner.entries.get(&key).copied().unwrap_or(0);
            let answer = if have == 0 {
                true
            } else if wanted == row && inner.current(space) - 1 < min {
                false
            } else {
                if have == 1 {
                    inner.entries.remove(&key);
                } else {
                    inner.entries.insert(key, have - 1);
                }
                if let Some(user) = user {
                    inner.unbind_one(space, user, &self.id);
                }
                true
            };
            inner.asked.push(Asked::Shrink {
                node: self.id.clone(),
                answer,
            });
            Ok(answer)
        })
    }

    fn restamp<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        from: i64,
        to: i64,
        max: u32,
    ) -> PortFuture<'a, Result<Restamped>> {
        Box::pin(async move {
            self.reached().await?;
            let mut inner = self.places.lock();
            let row = inner.wanted.get(&space).copied().unwrap_or(0);
            let answer = to == row;
            let mut left = 0;
            if answer && from != to {
                let node = self.id.as_str().to_owned();
                // What fits under the maximum is moved, as the store
                // does (C131(5)); the entries at the new number count.
                let at_to: u32 = inner
                    .entries
                    .iter()
                    .filter(|((s, _, _, w), _)| *s == space && *w == to)
                    .map(|(_, count)| *count)
                    .sum();
                let key = (space, node.clone(), version, from);
                let have = inner.entries.get(&key).copied().unwrap_or(0);
                let moved = have.min(max.saturating_sub(at_to));
                left = have - moved;
                if moved > 0 {
                    if left == 0 {
                        inner.entries.remove(&key);
                    } else {
                        inner.entries.insert(key, left);
                    }
                    *inner.entries.entry((space, node, version, to)).or_default() += moved;
                }
            }
            inner.asked.push(Asked::Restamp {
                from,
                to,
                answer,
                left,
            });
            Ok(if answer {
                Restamped::Moved { left }
            } else {
                Restamped::Stale
            })
        })
    }

    fn declare<'a>(&'a self, space: SpaceId, wanted: i64, min: u32) -> PortFuture<'a, Result<()>> {
        Box::pin(async move {
            self.reached().await?;
            let mut inner = self.places.lock();
            if inner.wanted.get(&space).copied().unwrap_or(0) == wanted {
                inner.minimum.insert(space, min);
            }
            inner.asked.push(Asked::Declare { wanted, min });
            Ok(())
        })
    }

    fn compare<'a>(
        &'a self,
        running: &'a [RunningPlaces],
        unseen: &'a openseat_types::ports::Unseen,
    ) -> PortFuture<'a, Result<Vec<Dropped>>> {
        Box::pin(async move {
            self.reached().await?;
            let mut inner = self.places.lock();
            let node = self.id.as_str().to_owned();
            let own: Vec<_> = inner
                .entries
                .keys()
                .filter(|(_, n, ..)| *n == node)
                .cloned()
                .collect();
            // As the store does: a space on no backend is kept too.
            let on = inner.on.clone();
            let kept = |space: SpaceId| {
                unseen.spaces.contains(&space)
                    || !unseen.backends.is_empty()
                        && on.get(&space).is_none_or(|on| unseen.backends.contains(on))
            };
            let own: Vec<_> = own.into_iter().filter(|key| !kept(key.0)).collect();
            let running: Vec<_> = running.iter().filter(|r| !kept(r.space)).collect();
            let runs = |space, version, wanted| {
                running
                    .iter()
                    .filter(|r| r.space == space && r.version == version && r.wanted == wanted)
                    .map(|r| r.count)
                    .sum::<u32>()
            };
            // The rows of the node's users are lowered to what it runs.
            let rows: Vec<_> = inner
                .bound
                .iter()
                .filter(|(_, (n, _))| n == &self.id)
                .map(|((space, user), (_, count))| (*space, *user, *count))
                .filter(|(space, ..)| !kept(*space))
                .collect();
            for (space, user, count) in rows {
                let run: u32 = running
                    .iter()
                    .filter(|r| r.space == space && r.user == Some(user))
                    .map(|r| r.count + r.unplaced)
                    .sum();
                if run == 0 {
                    inner.bound.remove(&(space, user));
                } else if count > run
                    && let Some(row) = inner.bound.get_mut(&(space, user))
                {
                    row.1 = run;
                }
            }
            // What is held and does not run is subtracted.
            for key in own {
                let run = runs(key.0, key.2, key.3);
                if run == 0 {
                    inner.entries.remove(&key);
                } else if let Some(count) = inner.entries.get_mut(&key) {
                    *count = (*count).min(run);
                }
            }
            // What runs without an entry is told, and nothing is added.
            let mut dropped = Vec::new();
            for r in running {
                let have = inner
                    .entries
                    .get(&(r.space, node.clone(), r.version, r.wanted))
                    .copied()
                    .unwrap_or(0);
                if r.count > have {
                    dropped.push(Dropped {
                        space: r.space,
                        version: r.version,
                        wanted: r.wanted,
                        lacking: r.count - have,
                    });
                }
            }
            inner.asked.push(Asked::Compare);
            Ok(dropped)
        })
    }
}

impl Hub {
    /// Makes the Hub a node of `places`: it asks there for the place of
    /// every instance. A stale claim builds the spec of `app` again with
    /// the row's number, as the Hub of a cluster does.
    pub fn join(&self, places: &Places, app: Option<(&App, &'static str)>) -> NodePlaces {
        // Most tests have nothing of an earlier start.
        self.d.nothing_to_adopt();
        self.join_before_adoption(places, app)
    }

    /// [`Hub::join`] of a Hub that does not know yet what runs.
    pub fn join_before_adoption(
        &self,
        places: &Places,
        app: Option<(&App, &'static str)>,
    ) -> NodePlaces {
        let fake = self.fake.clone();
        let node = places.node(Arc::new(move || {
            fake.calls()
                .iter()
                .filter(|c| matches!(c, Call::Start { .. }))
                .count()
        }));
        let d = self.d.clone();
        let app = app.map(|(app, hash)| (app.clone(), hash));
        self.d.place_with(
            Arc::new(node.clone()),
            Arc::new(move |space, wanted| {
                if let Some((app, hash)) = &app {
                    let mut spec = app.spec(hash);
                    spec.wanted = wanted;
                    drop(d.set_spec(space, spec, openseat_dispatch::Gate::ReadyFirst));
                }
            }),
        );
        node
    }
}
