//! An in-memory backend for the tests of other crates. Nothing is started;
//! a test scripts how each instance behaves and reads back what was called.

use crate::backend::unknown_instance;
use crate::backend::{
    Backend, BoxFuture, BoxStream, Capabilities, Capacity, Check, EnvironmentRef, EnvironmentSpec,
    Environments, Established, ExitReason, HubSocketPlace, InstanceRef, ListedInstance, LogSink,
    MadeVolume, Output, ProbeResult, Protection, ReplaceCheck, RunRef, Status, VolumeSupport,
    VolumeUse,
};
use crate::env::{ResolveRequest, Resolved};
use crate::error::unsupported;
use crate::logs::LogStream;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{BuildId, InstanceId, RunId, SpaceId, VolumeId};
use openseat_types::plan::EnvironmentPlan;
use openseat_types::spec::{
    InstanceMetadata, InstanceSpec, OutputTree, RunEnd, RunFinished, RunSpec, RunStatus,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

mod volumes;

/// How an instance of the fake backend behaves.
#[derive(Clone, Debug, PartialEq)]
pub enum Behaviour {
    /// The first `n` probes fail, later ones pass. `0`: ready at once.
    ReadyAfterProbes(u32),
    /// Every probe fails and the instance stays in `starting`.
    NeverReady,
    /// `start` succeeds and the instance has exited with this code by the
    /// time anyone looks.
    ExitsAtStart { code: i32 },
    /// `start` fails with this error.
    StartFails(Error),
}

/// How a run on the fake backend goes.
#[derive(Clone, Debug, PartialEq)]
pub enum RunBehaviour {
    /// The run has ended by the time anyone looks. If it ended with
    /// success and the spec has an output directory, `output` says what
    /// the run left there.
    Ends {
        end: RunEnd,
        exit_code: Option<i32>,
        output: FakeOutput,
    },
    /// The run goes on until a test ends it with
    /// [`FakeBackend::end_run`] or the Hub stops it.
    Hangs,
    /// The unit failed before the program was started.
    SetupFails(String),
    /// Neither a result nor a unit.
    Lost,
    /// `start_run` fails with this error.
    StartFails(Error),
    /// `start_run` fails with this error after the run was started, and
    /// the backend keeps its record of the start, with the run's end as
    /// lost, until the run is removed: as the `podman` kind does of a
    /// start that failed after its mark (C154(1)).
    StartFailsKept(Error),
    /// The run's unit starts, the kind's check after the start refuses the
    /// runtime with this reason, and the kind stops the unit (C146(4)):
    /// `start_run` answers the refusal marked as such, the run is held
    /// ended by the stop, and the refusal stands until a test start is
    /// seen (C149).
    StartedThenRefused(String),
    /// The kind refuses its runtime with this reason from now on, and
    /// refuses this start for it before anything is made (C149(2)): a
    /// start the Hub chose before it knew of the refusal.
    RefusedNotStarted(String),
}

impl RunBehaviour {
    /// A run that exits with code 0 and leaves these files.
    pub fn succeeds(files: &[(&str, &str)]) -> Self {
        Self::Ends {
            end: RunEnd::Success,
            exit_code: Some(0),
            output: FakeOutput::Files(
                files
                    .iter()
                    .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
                    .collect(),
            ),
        }
    }

    /// A run that exits with this code.
    pub fn fails(code: i32) -> Self {
        Self::Ends {
            end: RunEnd::Failed,
            exit_code: Some(code),
            output: FakeOutput::Files(Vec::new()),
        }
    }
}

/// What a run of the fake backend leaves in its output directory. The
/// files are really written, below the spec's `output_path`, when the run
/// is finished with `keep_output`.
#[derive(Clone, Debug, PartialEq)]
pub enum FakeOutput {
    /// Relative path and content of each file.
    Files(Vec<(String, String)>),
    Refused(String),
    TooLarge(String),
    /// The disk was full when the output was copied for the Hub.
    NoSpace(String),
}

struct FakeRun {
    spec: RunSpec,
    status: RunStatus,
    output: FakeOutput,
    finished: Option<RunFinished>,
}

/// One call made to the fake backend.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    Prepare {
        key: String,
    },
    Start {
        instance: InstanceId,
    },
    Stop {
        instance: InstanceId,
        grace: Duration,
    },
    List,
    Status {
        instance: InstanceId,
    },
    Probe {
        instance: InstanceId,
        path: String,
        /// The longest the request might take.
        timeout: Duration,
    },
    Connect {
        instance: InstanceId,
    },
    Logs {
        instance: InstanceId,
        from_offset: u64,
    },
    PrepareSpace {
        space: SpaceId,
    },
    RemoveSpace {
        space: SpaceId,
    },
    StartRun {
        run: RunId,
    },
    /// `retry_runtime` (C148(2), C149(1)).
    RetryRuntime,
    StopRun {
        run: RunId,
    },
    /// `move_run_deadline` (C91).
    MoveDeadline {
        run: RunId,
        deadline: Duration,
        grace: Duration,
    },
    /// `move_instance_deadline` (C75).
    MoveInstanceDeadline {
        instance: InstanceId,
        deadline: Duration,
        grace: Duration,
    },
    FinishRun {
        run: RunId,
        keep_output: bool,
    },
    RemoveRun {
        run: RunId,
    },
    SpaceDataEmpty {
        space: SpaceId,
    },
    HandOverSpace {
        space: SpaceId,
    },
    TakeSpace {
        space: SpaceId,
    },
    SpaceDataSize {
        space: SpaceId,
    },
    RoomForMove {
        bytes: u64,
    },
    CreateVolume {
        volume: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    },
    ResizeVolume {
        volume: VolumeId,
        quota: u64,
        hard: bool,
    },
    MeasureVolume {
        volume: VolumeId,
    },
    RemoveVolume {
        volume: VolumeId,
    },
    Establish,
    Housekeeping,
    /// `Environments::remove`.
    RemoveEnvironment {
        key: String,
    },
}

/// Serves one connection that a test opened with `connect`.
pub type Handler = Arc<dyn Fn(InstanceRef, UnixStream) -> BoxFuture<'static, ()> + Send + Sync>;

/// A handler that reads one request head and answers with a fixed status
/// and body, then closes.
pub fn http_handler(status: u16, body: &'static str) -> Handler {
    Arc::new(move |_instance, mut stream| {
        Box::pin(async move {
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            let answer = format!(
                "HTTP/1.1 {status} Fake\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
            let _ = stream.shutdown().await;
        })
    })
}

struct FakeInstance {
    spec: Option<InstanceSpec>,
    metadata: Option<InstanceMetadata>,
    behaviour: Behaviour,
    probes: u32,
    exited: Option<Status>,
    log: Vec<String>,
}

impl FakeInstance {
    fn status(&self) -> Status {
        if let Some(exited) = &self.exited {
            return exited.clone();
        }
        match self.behaviour {
            Behaviour::ReadyAfterProbes(n) if self.probes >= n => Status::Running,
            _ => Status::Starting,
        }
    }
}

/// What [`FakeBackend::prepare_with`] runs instead of the fake's answer.
pub type PrepareWith = Arc<
    dyn Fn(EnvironmentSpec, LogSink) -> BoxFuture<'static, Result<EnvironmentRef>> + Send + Sync,
>;

struct Inner {
    capabilities: Capabilities,
    /// What [`Backend::arms_new_instances`] answers.
    no_new_deadlines: bool,
    /// Set: `establish` fails with it, leaving every protection pending.
    establish_error: Option<Error>,
    /// A refusal of the runtime that stands until a test start is seen
    /// ([`Backend::runtime_refusal`], C149).
    runtime_refusal: Option<String>,
    /// The next start is let through as the test of the refusal
    /// ([`Backend::runtime_test`]).
    runtime_test: bool,
    /// Whether the check sees a test start.
    runtime_sees: bool,
    /// The sources of liveness are untried: the next start tests them,
    /// and this refusal stands from then on if it is not seen (C150(3)).
    runtime_untried: Option<String>,
    /// How many test starts of a run decide nothing (C150(4), (5)).
    runtime_undecided: usize,
    /// Declarations that replace the current ones once this many more
    /// reads have answered with the current ones.
    flip: Option<(usize, Capabilities)>,
    default_behaviour: Behaviour,
    queued: VecDeque<Behaviour>,
    instances: BTreeMap<InstanceId, FakeInstance>,
    calls: Vec<Call>,
    handler: Handler,
    prepare_error: Option<Error>,
    /// Paths whose probes fail whatever the instance does.
    failing_paths: Vec<String>,
    /// Paths whose probes are not answered until they are let go.
    held_paths: Vec<String>,
    prepared: Vec<EnvironmentSpec>,
    /// Trees whose build finished and that are not removed.
    built: Vec<String>,
    spaces: Vec<SpaceId>,
    run_behaviour: RunBehaviour,
    queued_runs: VecDeque<RunBehaviour>,
    runs: BTreeMap<RunId, FakeRun>,
    removed_runs: Vec<RunId>,
    /// `Environments::heal` with its key, in order, interleaved with the
    /// removals of environments as `Some("removed <key>")`.
    healed: Vec<Option<String>>,
    /// The keys whose putting right fails, and with what: at a `heal` of
    /// the key.
    failing_heals: HashMap<String, Error>,
    /// The operations a test can find no other trace of, by name, in
    /// order: `images` and `plan_on_image`.
    asked: Vec<&'static str>,
    /// What `able_to_build` and `refused_on_image` refuse with.
    unable: Option<Error>,
    /// What `images` answers (4.3-G).
    images: Vec<crate::backend::FoundImage>,
    /// What `attempts` and `check_report` answer (stage 6, 6.1-F).
    attempts: Option<Vec<openseat_types::helper_protocol::ProbeCheck>>,
    environment_look: std::result::Result<bool, std::io::ErrorKind>,
    check_report: crate::backend::KindReport,
    failing_removals: u32,
    /// Runs whose removal fails every time.
    stuck_removals: std::collections::HashSet<RunId>,
    /// Runs whose stop fails every time: the unit goes on.
    stuck_stops: std::collections::HashSet<RunId>,
    /// `start_run` waits while this is set, as a slow start of a unit does.
    held_starts: bool,
    /// Starts wait while this is set, as at the `podman` kind's gate
    /// before a container's start (C151).
    gate_held: bool,
    /// How many starts are waiting at the gate now.
    gate_waiting: usize,
    /// Counts [`FakeBackend::leave_gate`].
    gate_left: u64,
    /// Runs whose start waits at the gate, or was left there by a Hub
    /// that stopped (`true`): as the `podman` kind's, a note without the
    /// mark of the start, and a unit that was made and never started,
    /// each under the instance id of that start (C152(1), C153).
    made: HashMap<RunId, (InstanceId, bool)>,
    /// How many starts of runs wait in [`FakeBackend::hold_run_starts`].
    held_waiting: usize,
    /// Counts [`FakeBackend::leave_run_starts`].
    starts_left: u64,
    /// How many starts the gate refuses after their wait, as one whose
    /// wait ran out (C151(2)).
    gate_refuses: usize,
    /// The instance id of each start of a run that was asked for.
    started_as: Vec<(RunId, InstanceId)>,
    /// Whether a run with no record of its start was surely not started
    /// ([`Backend::start_record_lasts`]).
    start_record_lasts: bool,
    /// `stop_run` waits, once it is recorded, while this is set.
    held_stops: bool,
    /// `move_run_deadline` waits, once it is recorded, while this is set:
    /// a helper that has not answered yet.
    held_deadlines: bool,
    /// `move_run_deadline` answers with this error: a helper that refuses.
    failing_deadlines: Option<Error>,
    /// `prepare` waits while this is set, as a long build does.
    held_prepares: bool,
    /// What `prepare` does instead of its own answer, when set: for a test
    /// that builds through a real builder.
    prepare_with: Option<PrepareWith>,
    /// `finish_run` waits, once it is recorded, while this is set.
    held_finishes: bool,
    /// How many `finish_run` with `keep_output` still fail, as a fault of
    /// the Hub's side does (R3).
    failing_finishes: u32,
    /// What `run_status` answers instead of a status, while set.
    failing_status: Option<Error>,
    /// What `list` and `hub_socket_dirs` answer instead, while set.
    failing_list: Option<Error>,
    started_runs: Vec<RunSpec>,
    /// Where the Hub socket directories are: a directory of its own under
    /// the system's temporary directory, removed with the last clone.
    hub_root: HubRoot,
    /// Whether the three operations of a move are implemented.
    moves: bool,
    /// Whether `space_data_size` counts the space's files (`false`: it
    /// answers `None`, as the `systemd` kind does).
    counts_data: bool,
    /// The room this fake has for a move's copies, in bytes; `None`: no
    /// end.
    room: Option<u64>,
    /// What the three operations of a move fail with, while set.
    move_error: Option<Error>,
    /// What one operation of a move fails with, by its name, while set.
    move_errors: BTreeMap<&'static str, Error>,
    /// The move operations that wait, each for one space, until let go.
    paused: std::collections::BTreeSet<(&'static str, SpaceId)>,
    /// The paused operations a call waits in now.
    waiting_in: std::collections::BTreeSet<(&'static str, SpaceId)>,
    /// The files of each space's data directory that holds any. A space
    /// whose directory exists is in `spaces`.
    space_files: BTreeMap<SpaceId, Files>,
    /// The neutral form of handed-over spaces: what the Hub's user holds
    /// (C78). Shared with the fakes that a test lets move spaces between
    /// them, as backends of one Hub share its data directory.
    moving: Arc<Mutex<Neutral>>,
    /// The spaces whose next hand-over is cut off part-way, once.
    cut: std::collections::BTreeSet<SpaceId>,
    /// Hand-overs refused at their last check, after the walk (C119).
    refused_at_the_end: std::collections::BTreeSet<SpaceId>,
    unmovable: BTreeMap<SpaceId, String>,
    /// The spaces whose next take is cut off after its rename, once.
    cut_takes: std::collections::BTreeSet<SpaceId>,
    /// The spaces taken part-way here: the tree is the space's data
    /// directory, its top the space's user's, and the mark `taking` is
    /// there (C121), until a take finishes or a hand-over gives it back.
    taking: std::collections::BTreeSet<SpaceId>,
    /// How many more calls of an operation of a move answer `busy`, by
    /// operation and space: as the helper while a unit of the space's user
    /// stopped a moment ago is still known to systemd (C117).
    busy: BTreeMap<(&'static str, SpaceId), u32>,
    /// What removing a space's directory fails with, while set.
    remove_space_error: Option<Error>,
    /// What [`Backend::move_refusal`] was asked: the operation and the space.
    move_refusals: Vec<(String, SpaceId)>,
    /// What plans environments, when a test gave one.
    environments: Option<Arc<dyn Environments>>,
    volumes: volumes::Volumes,
}

/// The files of a data directory: name and text.
pub type Files = BTreeMap<String, String>;

/// The neutral form of the spaces handed over, as the helper keeps it in
/// `moving/<id>`.
#[derive(Default)]
struct Neutral {
    files: BTreeMap<SpaceId, Files>,
    /// The spaces whose hand-over was cut off part-way: the tree is in
    /// the neutral place, but its top is not the Hub's user's yet, so no
    /// backend takes it until a hand-over finishes it.
    half: std::collections::BTreeSet<SpaceId>,
}

/// A temporary directory that is removed when dropped.
struct HubRoot(PathBuf);

impl HubRoot {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!("openseat-fake-hub-{}-{n}", std::process::id())))
    }
}

impl Drop for HubRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The in-memory backend. Clones share one state, so a test can keep one
/// clone and give the other to the code under test.
#[derive(Clone)]
pub struct FakeBackend {
    inner: Arc<Mutex<Inner>>,
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeBackend {
    /// What the backend can do for volumes: everything, by default. Without
    /// volumes, every call on one and every start with one is refused.
    pub fn set_volume_support(&self, support: VolumeSupport) {
        self.lock().volumes.support = support;
    }

    /// What a volume that was made holds from now on.
    pub fn set_volume_use(&self, id: VolumeId, holds: VolumeUse) {
        if let Some(volume) = self.lock().volumes.made.get_mut(&id) {
            volume.holds = holds;
        }
    }

    /// Makes a call on volumes fail with this error, by its name
    /// (`create_volume`), until cleared with `None`.
    pub fn set_volume_error(&self, call: &'static str, error: Option<Error>) {
        let errors = &mut self.lock().volumes.errors;
        match error {
            Some(error) => errors.insert(call, error),
            None => errors.remove(call),
        };
    }

    /// Makes the next `times` calls of this name answer busy, as a helper
    /// does while another request works on the volume.
    pub fn busy_volume(&self, call: &'static str, times: u32) {
        self.lock().volumes.busy.insert(call, times);
    }

    /// Lets no creation of a volume go on, once it is recorded, while set:
    /// a helper that has not answered yet.
    pub fn hold_volume_creations(&self, hold: bool) {
        self.lock().volumes.held = hold;
    }

    /// Lets no call of this name (`measure_volume`, `volume_support`) go on
    /// once it is recorded, while set: a backend that hangs.
    pub fn hold_volume_call(&self, call: &'static str, hold: bool) {
        let held = &mut self.lock().volumes.held_calls;
        if hold {
            held.insert(call);
        } else {
            held.remove(call);
        }
    }

    async fn volume_call_held(&self, call: &'static str) {
        while self.lock().volumes.held_calls.contains(call) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// The quota of a volume that is there, and whether it is a hard one.
    pub fn volume(&self, id: VolumeId) -> Option<(u64, bool)> {
        let inner = self.lock();
        let volume = inner.volumes.made.get(&id)?;
        Some((volume.quota, volume.hard))
    }
}

impl FakeBackend {
    /// A backend that declares every protection as derived, whose instances
    /// are ready at once and answer every connection with `200 ok`.
    pub fn new() -> Self {
        let state = Established::Derived {
            from: "the fake backend starts nothing".to_owned(),
        };
        Self::with_capabilities(Capabilities::uniform("fake", &state))
    }

    pub fn with_capabilities(capabilities: Capabilities) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                capabilities,
                no_new_deadlines: false,
                default_behaviour: Behaviour::ReadyAfterProbes(0),
                queued: VecDeque::new(),
                instances: BTreeMap::new(),
                calls: Vec::new(),
                handler: http_handler(200, "ok"),
                prepare_error: None,
                failing_paths: Vec::new(),
                held_paths: Vec::new(),
                prepared: Vec::new(),
                built: Vec::new(),
                spaces: Vec::new(),
                run_behaviour: RunBehaviour::succeeds(&[("index.html", "<p>fake</p>")]),
                queued_runs: VecDeque::new(),
                runs: BTreeMap::new(),
                removed_runs: Vec::new(),
                healed: Vec::new(),
                failing_heals: HashMap::new(),
                prepare_with: None,
                asked: Vec::new(),
                unable: None,
                images: Vec::new(),
                attempts: None,
                environment_look: Ok(false),
                check_report: crate::backend::KindReport::default(),
                failing_removals: 0,
                stuck_removals: std::collections::HashSet::new(),
                stuck_stops: std::collections::HashSet::new(),
                held_starts: false,
                gate_held: false,
                gate_waiting: 0,
                gate_left: 0,
                made: HashMap::new(),
                held_waiting: 0,
                starts_left: 0,
                gate_refuses: 0,
                started_as: Vec::new(),
                start_record_lasts: false,
                held_stops: false,
                held_deadlines: false,
                failing_deadlines: None,
                held_prepares: false,
                held_finishes: false,
                failing_finishes: 0,
                failing_status: None,
                failing_list: None,
                started_runs: Vec::new(),
                hub_root: HubRoot::new(),
                moves: true,
                counts_data: true,
                room: None,
                move_error: None,
                move_errors: BTreeMap::new(),
                paused: std::collections::BTreeSet::new(),
                waiting_in: std::collections::BTreeSet::new(),
                space_files: BTreeMap::new(),
                moving: Arc::new(Mutex::new(Neutral::default())),
                cut: std::collections::BTreeSet::new(),
                refused_at_the_end: std::collections::BTreeSet::new(),
                unmovable: BTreeMap::new(),
                cut_takes: std::collections::BTreeSet::new(),
                taking: std::collections::BTreeSet::new(),
                busy: BTreeMap::new(),
                remove_space_error: None,
                move_refusals: Vec::new(),
                environments: None,
                volumes: volumes::Volumes::default(),
                establish_error: None,
                runtime_refusal: None,
                runtime_test: false,
                runtime_sees: false,
                runtime_untried: None,
                runtime_undecided: 0,
                flip: None,
            })),
        }
    }

    /// A fake that declares what a backend elsewhere would, as far as this
    /// stage accepts it: output read as a stream and a capacity of its own.
    /// It still runs on this node, listens on a Unix socket and uses
    /// directories, since anything else is refused.
    pub fn remote_like() -> Self {
        let fake = Self::new();
        fake.update_capabilities(|caps| {
            caps.kind = "remote-like".to_owned();
            caps.output = Output::Stream;
            caps.capacity = Capacity::Own;
        });
        fake
    }

    /// Changes any of the declarations in place.
    pub fn update_capabilities(&self, change: impl FnOnce(&mut Capabilities)) {
        change(&mut self.lock().capabilities);
    }

    /// Declares one protection's state, for instances and for builds; the
    /// runs' column takes the instances' state.
    pub fn set_protection(
        &self,
        protection: Protection,
        instances: Established,
        builds: Established,
    ) {
        self.update_capabilities(|caps| {
            if let Some(report) = caps
                .protections
                .iter_mut()
                .find(|r| r.protection == protection)
            {
                report.runs = instances.clone();
                report.instances = instances;
                report.builds = builds;
            }
        });
    }

    /// Declares `protection` as `established` for `work` alone, the other
    /// columns as they were (C139(2)). [`FakeBackend::set_protection`]
    /// gives the runs the instances' state.
    pub fn set_protection_for(
        &self,
        protection: Protection,
        work: crate::backend::Work,
        established: Established,
    ) {
        self.update_capabilities(|caps| {
            if let Some(report) = caps
                .protections
                .iter_mut()
                .find(|r| r.protection == protection)
            {
                *report.of_mut(work) = established;
            }
        });
    }

    /// Declares `next` from the read after the next `reads` reads of the
    /// declarations on: a probe that lands in the middle of what a caller
    /// does. `None` cancels one that has not happened.
    pub fn flip_after_reads(&self, reads: usize, next: Option<Capabilities>) {
        self.lock().flip = next.map(|next| (reads, next));
    }

    /// Makes `establish` fail with this error, as a host whose probe cannot
    /// run does: every protection is declared pending until it succeeds
    /// again. `None` lets it succeed, declaring what was set since.
    pub fn set_establish_error(&self, error: Option<Error>) {
        self.lock().establish_error = error;
    }

    /// The refusal of the runtime the backend answers from now on, as a
    /// kind whose check after a start refused it (C146(4)). As the
    /// `podman` kind's, it stands until a start let through as its test
    /// is seen (C149): `retry_runtime` lets one start through, and
    /// [`Self::set_runtime_sees`] says whether the check sees it.
    pub fn set_runtime_refusal(&self, refusal: Option<&str>) {
        let mut inner = self.lock();
        inner.runtime_refusal = refusal.map(str::to_owned);
        inner.runtime_test = false;
    }

    /// Whether the check sees a start let through as the test of a
    /// refusal of the runtime (it does not, by default).
    pub fn set_runtime_sees(&self, sees: bool) {
        self.lock().runtime_sees = sees;
    }

    /// The sources of liveness are untried, as at a Hub's start
    /// (C150(3)): the backend refuses nothing yet, and the next start
    /// tests them. When the check does not see it
    /// ([`Self::set_runtime_sees`]), the start is answered as the test
    /// that was not seen, and `why` is the refusal from then on.
    pub fn set_runtime_untried(&self, why: &str) {
        self.lock().runtime_untried = Some(why.to_owned());
    }

    /// The next `count` test starts of a run decide nothing, as a
    /// container that ended before it was tested: the run goes as its
    /// behaviour says, the refusal stands, and the test stays offered to
    /// the next start. A test start that fails before anything ran
    /// ([`RunBehaviour::StartFails`]) is not offered again until the
    /// next `retry_runtime` (C150(4)).
    pub fn set_runtime_undecided(&self, count: usize) {
        self.lock().runtime_undecided = count;
    }

    /// Whether the three operations of a move are implemented (they are
    /// by default). Without, they answer `Unsupported` as a real kind does.
    pub fn set_moves(&self, supported: bool) {
        self.lock().moves = supported;
    }

    /// Whether `space_data_size` counts the space's files (it does by
    /// default); without, it answers `None`, as a kind that cannot count
    /// does (4.3-K).
    pub fn set_counts_data(&self, counts: bool) {
        self.lock().counts_data = counts;
    }

    /// The room this fake has for a move's copies: a move of `bytes` needs
    /// twice that (the archive and the copy, K-15). `None`: no end.
    pub fn set_room_for_move(&self, room: Option<u64>) {
        self.lock().room = room;
    }

    /// Makes the three operations of a move fail with this error until
    /// cleared with `None`.
    pub fn set_move_error(&self, error: Option<Error>) {
        self.lock().move_error = error;
    }

    /// Makes one operation of a move (`space_data_empty`,
    /// `hand_over_space` or `take_space`) fail with this error until
    /// cleared with `None`. The operation then changes nothing.
    pub fn set_move_error_of(&self, operation: &'static str, error: Option<Error>) {
        let mut inner = self.lock();
        match error {
            Some(error) => {
                inner.move_errors.insert(operation, error);
            }
            None => {
                inner.move_errors.remove(operation);
            }
        }
    }

    /// Puts something into a space's data directory, which is made if
    /// needed, or empties it.
    pub fn set_space_data(&self, space: SpaceId, has_data: bool) {
        if has_data {
            self.write_space_file(space, "data", "something");
        } else {
            let mut inner = self.lock();
            inner.space_files.remove(&space);
        }
    }

    /// Writes a file into a space's data directory, as its content would;
    /// the directory is made if needed.
    pub fn write_space_file(&self, space: SpaceId, name: &str, text: &str) {
        let mut inner = self.lock();
        if !inner.spaces.contains(&space) {
            inner.spaces.push(space);
        }
        inner
            .space_files
            .entry(space)
            .or_default()
            .insert(name.to_owned(), text.to_owned());
    }

    /// The files of a space's data directory on this backend; `None` when
    /// it has no directory.
    pub fn space_files(&self, space: SpaceId) -> Option<Files> {
        let inner = self.lock();
        inner
            .spaces
            .contains(&space)
            .then(|| inner.space_files.get(&space).cloned().unwrap_or_default())
    }

    /// Whether the space's data was handed over and not taken back: it is
    /// in the neutral form, with the Hub's user.
    pub fn handed_over(&self, space: SpaceId) -> bool {
        self.moving_area()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .files
            .contains_key(&space)
    }

    /// Whether the space's hand-over was cut off part-way and not
    /// finished yet.
    pub fn half_handed_over(&self, space: SpaceId) -> bool {
        self.moving_area()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .half
            .contains(&space)
    }

    /// Cuts the next hand-over of the space off part-way, as a helper's
    /// walk stopped by its time limit or a restart: the tree goes to the
    /// neutral place, its top stays the space's user's, and the call fails
    /// with an error that says nothing about what changed. A second
    /// hand-over finishes it; a take refuses it until then. A call cut off
    /// waits at `hand_over_space_cut` while that is paused.
    pub fn cut_hand_over(&self, space: SpaceId) {
        self.lock().cut.insert(space);
    }

    /// The next hand-over of the space is refused at its last check, after
    /// its walk, as the helper's check that nothing of the user runs, made
    /// again before the account goes: a refusal after a change. A first
    /// hand-over (one not cut off) leaves the tree in the neutral place with
    /// its top still the space's user's and answers as the helper answers
    /// a refusal after its own rename: `failed`, an error of no known class
    /// (C121(6)); one that finds such a tree leaves it so and is refused. A
    /// later hand-over finishes it; a take refuses it until then.
    pub fn refuse_hand_over_at_the_end(&self, space: SpaceId) {
        self.lock().refused_at_the_end.insert(space);
    }

    /// Puts an entry the move's rules refuse (such as a pipe) in the
    /// space's tree here, until cleared with `None`: as the helper's walk,
    /// the hand-over refuses it before anything changes, and so does a
    /// take that would confirm the data here, since it walks the same tree
    /// by the same rules.
    pub fn set_unmovable(&self, space: SpaceId, entry: Option<&str>) {
        let mut inner = self.lock();
        match entry {
            Some(entry) => inner.unmovable.insert(space, entry.to_owned()),
            None => inner.unmovable.remove(&space),
        };
    }

    /// Cuts the next take of the space here off after its rename, as a
    /// helper whose walk was stopped (C121): the tree is the space's data
    /// directory, its top still the space's user's, the mark `taking` is
    /// there, and the call fails with an error that says nothing about
    /// what changed. A second take finishes it; a hand-over gives it back
    /// to the Hub's user. A call cut off waits at `take_space_cut` while
    /// that is paused.
    pub fn cut_take(&self, space: SpaceId) {
        self.lock().cut_takes.insert(space);
    }

    /// Whether a take of the space here was cut off and not finished or
    /// given back yet.
    pub fn half_taken(&self, space: SpaceId) -> bool {
        self.lock().taking.contains(&space)
    }

    /// Makes the next `times` calls of one operation of a move
    /// (`space_data_empty`, `hand_over_space` or `take_space`), or of
    /// `prepare_space` or `remove_space`, for `space`
    /// answer `busy` before they change anything, as the helper does while
    /// systemd still knows a unit of the space's user that was stopped a
    /// moment ago.
    pub fn busy_times(&self, operation: &'static str, space: SpaceId, times: u32) {
        self.lock().busy.insert((operation, space), times);
    }

    /// Makes removing a space's directory here fail with this error, as a
    /// helper that does not answer, until cleared with `None`.
    pub fn set_remove_space_error(&self, error: Option<Error>) {
        self.lock().remove_space_error = error;
    }

    /// The errors of a preparation or a removal that a move asked for
    /// and that passed [`Backend::move_refusal`]: the operation as it
    /// was named, and the space.
    pub fn move_refusals(&self) -> Vec<(String, SpaceId)> {
        self.lock().move_refusals.clone()
    }

    /// What the Hub's user holds of a handed-over space.
    pub fn handed_over_files(&self, space: SpaceId) -> Option<Files> {
        self.moving_area()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .files
            .get(&space)
            .cloned()
    }

    /// Lets `other` take what this fake hands over and the reverse: the
    /// two share the neutral form, as backends of one Hub do.
    pub fn share_moving_with(&self, other: &FakeBackend) {
        let area = Arc::clone(&self.lock().moving);
        other.lock().moving = area;
    }

    fn moving_area(&self) -> Arc<Mutex<Neutral>> {
        Arc::clone(&self.lock().moving)
    }

    /// What plans, checks and resolves environments for this fake, such
    /// as an `EnvBuilder`. Without one, planning fails.
    /// Declares images, as a kind with images does (4.3-G): `images`
    /// answers them and the capabilities name them as platforms.
    pub fn set_images(&self, images: Vec<crate::backend::FoundImage>) {
        let mut inner = self.lock();
        inner.capabilities.platforms = images.iter().map(|i| i.name.clone()).collect();
        inner.images = images;
    }

    /// From now on the backend cannot build any environment, as one whose
    /// helper is of an earlier release.
    pub fn set_unable_to_build(&self, why: Error) {
        self.lock().unable = Some(why);
    }

    /// What the kind says to `check` of its own, and the attempts it
    /// lists, as a kind that probes where it runs does (6.1-F).
    pub fn set_check_report(
        &self,
        report: crate::backend::KindReport,
        attempts: Option<Vec<openseat_types::helper_protocol::ProbeCheck>>,
    ) {
        let mut inner = self.lock();
        inner.check_report = report;
        inner.attempts = attempts;
    }

    pub fn set_environments(&self, environments: Arc<dyn Environments>) {
        self.lock().environments = Some(environments);
    }

    /// What a look for the environment of a start answers from now on:
    /// whether it is missing, or that the look failed.
    pub fn set_environment_look(&self, look: std::result::Result<bool, std::io::ErrorKind>) {
        self.lock().environment_look = look;
    }

    fn environments(&self) -> Option<Arc<dyn Environments>> {
        self.lock().environments.clone()
    }

    /// Makes one operation of a move (`space_data_empty`,
    /// `hand_over_space` or `take_space`) of `space` wait before it does
    /// anything, until let go with `false`: for a test that stops a Hub
    /// at that moment. `take_space_done` and `prepare_space_done` wait
    /// after a take or a `prepare_space` has done its work.
    pub fn pause_move_operation(&self, operation: &'static str, space: SpaceId, paused: bool) {
        let mut inner = self.lock();
        if paused {
            inner.paused.insert((operation, space));
        } else {
            inner.paused.remove(&(operation, space));
        }
    }

    /// Whether a call of `operation` for `space` waits now, paused.
    pub fn waits_in(&self, operation: &'static str, space: SpaceId) -> bool {
        self.lock().waiting_in.contains(&(operation, space))
    }

    /// What [`Backend::take_space`] does once it may go ahead.
    fn take_space_now(&self, space: SpaceId) -> Result<PathBuf> {
        let area = self.moving_area();
        let mut moving = area.lock().unwrap_or_else(|e| e.into_inner());
        let mut inner = self.lock();
        let here = inner.spaces.contains(&space);
        let empty_here = inner.space_files.get(&space).is_none_or(BTreeMap::is_empty);
        match (moving.files.contains_key(&space), here) {
            // As the helper: a top that is not the Hub's user's yet.
            (true, _) if moving.half.contains(&space) => Err(crate::error::refused(
                "`take_space`",
                "the neutral form of the space does not belong to the Hub's user; it was not \
                 handed over",
            )),
            (true, _) if !empty_here => Err(crate::error::refused(
                "`take_space`",
                "the space's data directory here is not empty",
            )),
            (true, _) => {
                let files = moving.files.remove(&space).unwrap_or_default();
                if !inner.spaces.contains(&space) {
                    inner.spaces.push(space);
                }
                inner.space_files.insert(space, files);
                // Cut off after the rename: the tree is here, not finished.
                if inner.cut_takes.remove(&space) {
                    inner.taking.insert(space);
                    return Err(Error::new(
                        ErrorCode::InstanceLost,
                        "the connection to the helper was lost while it took the space's data",
                    ));
                }
                Ok(fake_space_data(space))
            }
            // Taken before, or cut off after the rename: finished, or
            // confirmed, by a walk of the tree here.
            (false, true) => {
                if let Some(entry) = inner.unmovable.get(&space) {
                    return Err(crate::error::refused(
                        "`take_space`",
                        format!("`{entry}` is a pipe, which a move does not carry"),
                    ));
                }
                inner.taking.remove(&space);
                Ok(fake_space_data(space))
            }
            (false, false) => Err(crate::error::not_found(
                "`take_space`",
                "nothing of the space is handed over to take",
            )),
        }
    }

    async fn pause_point(&self, operation: &'static str, space: SpaceId) {
        loop {
            {
                let mut inner = self.lock();
                if !inner.paused.contains(&(operation, space)) {
                    inner.waiting_in.remove(&(operation, space));
                    return;
                }
                inner.waiting_in.insert((operation, space));
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// The error of a move operation, if it does not go ahead. As the
    /// helper does, every operation is refused while an instance or a run
    /// of the space runs here.
    fn move_refusal(&self, call: Call, operation: &'static str) -> Option<Error> {
        let mut inner = self.lock();
        let space = match &call {
            Call::SpaceDataEmpty { space }
            | Call::HandOverSpace { space }
            | Call::TakeSpace { space } => Some(*space),
            _ => None,
        };
        inner.calls.push(call);
        if !inner.moves {
            return Some(unsupported(operation));
        }
        if let Some(error) = inner
            .move_errors
            .get(operation)
            .cloned()
            .or_else(|| inner.move_error.clone())
        {
            return Some(error);
        }
        if let Some(space) = space
            && let Some(left) = inner.busy.get_mut(&(operation, space))
            && *left > 0
        {
            *left -= 1;
            return Some(crate::error::busy(
                "the space's data",
                format!("`{operation}`: a unit of the space's user is still stopping"),
            ));
        }
        let runs =
            space.is_some_and(|space| {
                inner.instances.values().any(|i| {
                    i.exited.is_none() && i.spec.as_ref().is_some_and(|s| s.space_id == space)
                }) || inner
                    .runs
                    .values()
                    .any(|r| r.spec.space_id == space && r.status == RunStatus::Running)
            });
        // As the helper: a refusal by a rule, before anything changed.
        runs.then(|| {
            crate::error::refused(
                format!("`{operation}`"),
                format!("`{operation}` is refused while a unit of the space runs"),
            )
        })
    }
    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic in another test thread must not hide this test's result.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes every probe of `path` fail, or pass again as the instance's
    /// behaviour says: for a health check or a warm-up request of its own
    /// path.
    pub fn fail_probes_of(&self, path: &str, fail: bool) {
        let mut inner = self.lock();
        inner.failing_paths.retain(|p| p != path);
        if fail {
            inner.failing_paths.push(path.to_owned());
        }
    }

    /// Leaves every probe of `path` unanswered, as an instance does that
    /// accepts the request and says nothing, until it is let go with
    /// `false`. A probe that is held looks again every millisecond.
    pub fn hold_probes_of(&self, path: &str, hold: bool) {
        let mut inner = self.lock();
        inner.held_paths.retain(|p| p != path);
        if hold {
            inner.held_paths.push(path.to_owned());
        }
    }

    /// How instances behave when nothing is queued.
    pub fn set_behaviour(&self, behaviour: Behaviour) {
        self.lock().default_behaviour = behaviour;
    }

    /// The behaviour of the next start that has none queued before it.
    pub fn push_behaviour(&self, behaviour: Behaviour) {
        self.lock().queued.push_back(behaviour);
    }

    /// What serves the connections `connect` opens.
    pub fn set_handler(&self, handler: Handler) {
        self.lock().handler = handler;
    }

    pub fn set_capabilities(&self, capabilities: Capabilities) {
        self.lock().capabilities = capabilities;
    }

    /// Whether an instance started now can be given a deadline
    /// ([`Backend::arms_new_instances`]).
    pub fn set_arms_new_instances(&self, arms: bool) {
        self.lock().no_new_deadlines = !arms;
    }

    /// Makes `prepare` fail with this error until cleared with `None`.
    pub fn set_prepare_error(&self, error: Option<Error>) {
        self.lock().prepare_error = error;
    }

    /// Ends a running instance, as if it had died by itself. Returns false
    /// when there is no such instance or it has exited already.
    pub fn kill(&self, instance: &InstanceRef, code: i32) -> bool {
        match self.lock().instances.get_mut(&instance.instance_id) {
            Some(found) if found.exited.is_none() => {
                found.exited = Some(Status::Exited {
                    code: Some(code),
                    reason: ExitReason::Exited,
                });
                true
            }
            _ => false,
        }
    }

    /// Puts an instance into the backend as if an earlier Hub process had
    /// started it. With `None` its metadata is unreadable.
    pub fn insert_existing(&self, instance: &InstanceRef, metadata: Option<InstanceMetadata>) {
        self.lock().instances.insert(
            instance.instance_id.clone(),
            FakeInstance {
                spec: None,
                metadata,
                behaviour: Behaviour::ReadyAfterProbes(0),
                probes: 0,
                exited: None,
                log: Vec::new(),
            },
        );
    }

    /// Adds a line to an instance's output.
    pub fn log(&self, instance: &InstanceRef, line: &str) {
        if let Some(found) = self.lock().instances.get_mut(&instance.instance_id) {
            found.log.push(line.to_owned());
        }
    }

    /// Every call so far, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }

    /// The specs of every instance started and not yet stopped.
    pub fn specs(&self) -> Vec<InstanceSpec> {
        let inner = self.lock();
        inner
            .instances
            .values()
            .filter_map(|i| i.spec.clone())
            .collect()
    }

    /// The environment specs given to `prepare`, including failed ones.
    pub fn prepared(&self) -> Vec<EnvironmentSpec> {
        self.lock().prepared.clone()
    }

    /// The spaces whose data directory exists.
    pub fn spaces(&self) -> Vec<SpaceId> {
        self.lock().spaces.clone()
    }

    /// The number of instances held, exited ones included.
    pub fn instance_count(&self) -> usize {
        self.lock().instances.len()
    }

    /// How runs go when nothing is queued.
    /// The next `count` removals of a run fail, as they do while the
    /// helper still works on the run.
    pub fn fail_run_removals(&self, count: u32) {
        self.lock().failing_removals = count;
    }

    /// The removal of this run fails every time from now on, as it does
    /// when the helper refuses the run for a reason that does not pass.
    pub fn fail_removals_of(&self, run: RunId) {
        self.lock().stuck_removals.insert(run);
    }

    /// The stop of this run fails every time from now on, and the run
    /// goes on, as a unit does that systemd could not be asked to stop.
    pub fn fail_stops_of(&self, run: RunId) {
        self.lock().stuck_stops.insert(run);
    }

    /// Holds every `start_run` before it does anything, until released:
    /// the moment between a run's row saying it runs and its unit existing.
    pub fn hold_run_starts(&self, hold: bool) {
        self.lock().held_starts = hold;
    }

    /// Holds every start of an instance or of a run at the gate, as the
    /// `podman` kind holds a start whose container is not started while
    /// another start tests the sources of liveness (C151): the start was
    /// asked for and nothing of it is started. Released, the starts go
    /// on.
    pub fn hold_gate(&self, hold: bool) {
        self.lock().gate_held = hold;
    }

    /// Ends [`Self::hold_run_starts`] for the starts asked from now on.
    /// Those that wait in it never go on, and nothing of them was made:
    /// they are the starts of a Hub that stopped.
    pub fn leave_run_starts(&self) {
        let mut inner = self.lock();
        inner.starts_left += 1;
        inner.held_starts = false;
    }

    /// How many starts of runs wait now in [`Self::hold_run_starts`]:
    /// each was asked of the backend, and has done nothing yet.
    pub fn run_starts_held(&self) -> usize {
        self.lock().held_waiting
    }

    /// Opens the gate for the starts asked from now on. The starts that
    /// wait at it never go on: they are those of a Hub that stopped
    /// while they waited. What each had made stays, as the `podman`
    /// kind's does: the record of a run's start, and its unit that was
    /// made and never started.
    pub fn leave_gate(&self) {
        let mut inner = self.lock();
        inner.gate_left += 1;
        inner.gate_held = false;
    }

    /// How many starts wait at the gate now.
    pub fn gate_waiting(&self) -> usize {
        self.lock().gate_waiting
    }

    /// The next `count` starts are refused at the gate, as starts whose
    /// wait there ran out (C151(2)): with the kind's refusal of its
    /// runtime, marked as one that left nothing started. The backend
    /// refuses nothing else for it.
    pub fn refuse_at_gate(&self, count: usize) {
        self.lock().gate_refuses = count;
    }

    /// The instance ids under which the starts of a run were asked for,
    /// in their order.
    pub fn started_as(&self, run: RunId) -> Vec<InstanceId> {
        self.lock()
            .started_as
            .iter()
            .filter(|(id, _)| *id == run)
            .map(|(_, instance)| instance.clone())
            .collect()
    }

    /// Whether the backend's record of a run's start lasts
    /// ([`Backend::start_record_lasts`]), as the `podman` kind's does
    /// (it does not, by default).
    pub fn set_start_record_lasts(&self, lasts: bool) {
        self.lock().start_record_lasts = lasts;
    }

    /// The gate of [`Self::hold_gate`] and [`Self::refuse_at_gate`].
    async fn gate(&self, run: Option<(RunId, &InstanceId)>) -> Result<()> {
        let left = self.lock().gate_left;
        if self.lock().gate_held {
            {
                let mut inner = self.lock();
                inner.gate_waiting += 1;
                if let Some((run, instance)) = run {
                    inner.made.insert(run, (instance.clone(), false));
                }
            }
            while self.lock().gate_held {
                tokio::task::yield_now().await;
            }
            let stopped = {
                let mut inner = self.lock();
                inner.gate_waiting -= 1;
                let stopped = inner.gate_left != left;
                if let Some((run, _)) = run {
                    if stopped {
                        if let Some(made) = inner.made.get_mut(&run) {
                            made.1 = true;
                        }
                    } else {
                        // It goes on, or is refused and what was made
                        // is deleted.
                        inner.made.remove(&run);
                    }
                }
                stopped
            };
            if stopped {
                // The Hub that asked stopped: its start never goes on.
                std::future::pending::<()>().await;
            }
        }
        let mut inner = self.lock();
        if inner.gate_refuses > 0 {
            inner.gate_refuses -= 1;
            return Err(crate::error::mark_waited_at_gate(Error::new(
                ErrorCode::BackendRuntimeRefused,
                "the test of the sources of liveness is under way on another start; this \
                 start waited for it and was not made",
            )));
        }
        Ok(())
    }

    /// Putting the key right fails with `error` from now on, at a `heal`
    /// of it, as when the earlier environment cannot be
    /// put back; `None` ends it.
    pub fn fail_heals_of(&self, key: &str, error: Option<Error>) {
        let mut inner = self.lock();
        match error {
            Some(error) => inner.failing_heals.insert(key.to_owned(), error),
            None => inner.failing_heals.remove(key),
        };
    }

    /// Holds every `stop_run` once it is recorded in [`FakeBackend::calls`],
    /// until released: a unit whose processes take long to end.
    pub fn hold_run_stops(&self, hold: bool) {
        self.lock().held_stops = hold;
    }

    /// Holds every `move_run_deadline` once it is recorded in
    /// [`FakeBackend::calls`], until released: a helper that has not
    /// answered yet.
    pub fn hold_deadlines(&self, hold: bool) {
        self.lock().held_deadlines = hold;
    }

    /// `move_run_deadline` answers with this error from now on; `None`
    /// ends it.
    pub fn fail_deadlines(&self, error: Option<Error>) {
        self.lock().failing_deadlines = error;
    }

    /// Every `prepare` from now on is `with`'s, for example a real
    /// builder's with a runner of the test's; `None` ends it.
    pub fn prepare_with(&self, with: Option<PrepareWith>) {
        self.lock().prepare_with = with;
    }

    /// Holds every `prepare` before it does anything, until released: a
    /// build under way.
    pub fn hold_prepares(&self, hold: bool) {
        self.lock().held_prepares = hold;
    }

    /// Holds every `finish_run` once it is recorded in [`FakeBackend::calls`],
    /// until released: the moment between the Hub reading how a run ended
    /// and storing it.
    pub fn hold_run_finishes(&self, hold: bool) {
        self.lock().held_finishes = hold;
    }

    /// The next `count` calls of `finish_run` that keep the output fail
    /// with an error of the Hub's side, the run's tree kept (R3).
    pub fn fail_run_finishes(&self, count: u32) {
        self.lock().failing_finishes = count;
    }

    /// What a run that is still held leaves in its output directory.
    /// Answers whether there was such a run.
    pub fn set_run_output(&self, run: RunId, output: FakeOutput) -> bool {
        match self.lock().runs.get_mut(&run) {
            Some(held) => {
                held.output = output;
                true
            }
            None => false,
        }
    }

    /// The stop of this run works again, after [`FakeBackend::fail_stops_of`].
    pub fn allow_stops_of(&self, run: RunId) {
        self.lock().stuck_stops.remove(&run);
    }

    /// `run_status` answers with this error from now on; `None` ends it.
    pub fn fail_run_status(&self, error: Option<Error>) {
        self.lock().failing_status = error;
    }

    /// `list` and `hub_socket_dirs` answer with this error from now on;
    /// `None` ends it.
    pub fn fail_list(&self, error: Option<Error>) {
        self.lock().failing_list = error;
    }

    pub fn set_run_behaviour(&self, behaviour: RunBehaviour) {
        self.lock().run_behaviour = behaviour;
    }

    /// How the next run goes. Queued behaviours are used first, in order.
    pub fn push_run_behaviour(&self, behaviour: RunBehaviour) {
        self.lock().queued_runs.push_back(behaviour);
    }

    /// Ends a run that is still going. Answers whether there was one.
    pub fn end_run(&self, run: RunId, end: RunEnd, exit_code: Option<i32>) -> bool {
        match self.lock().runs.get_mut(&run) {
            Some(held) if held.status == RunStatus::Running => {
                held.status = RunStatus::Ended { end, exit_code };
                true
            }
            _ => false,
        }
    }

    /// Ends a running run with the status given, as a backend of another
    /// release may answer it. `false` if it is not running.
    pub fn end_run_as(&self, run: RunId, status: RunStatus) -> bool {
        match self.lock().runs.get_mut(&run) {
            Some(held) if held.status == RunStatus::Running => {
                held.status = status;
                true
            }
            _ => false,
        }
    }

    /// Makes a run vanish as a restart of the host does: no result and
    /// no unit.
    pub fn lose_run(&self, run: RunId) -> bool {
        match self.lock().runs.get_mut(&run) {
            Some(held) => {
                held.status = RunStatus::Lost;
                true
            }
            None => false,
        }
    }

    /// The specs of every run that was started, in the order they were
    /// started.
    pub fn run_specs(&self) -> Vec<RunSpec> {
        self.lock().started_runs.clone()
    }

    /// The runs that have not ended.
    pub fn running_runs(&self) -> Vec<RunId> {
        self.lock()
            .runs
            .iter()
            .filter(|(_, r)| r.status == RunStatus::Running)
            .map(|(id, _)| *id)
            .collect()
    }

    /// The runs that were removed, in order.
    pub fn removed_runs(&self) -> Vec<RunId> {
        self.lock().removed_runs.clone()
    }

    /// What was put right of cut-off builds, in order: `Some(key)` for
    /// `Environments::heal`, and `Some("removed <key>")` for each removal
    /// of an environment.
    pub fn healed(&self) -> Vec<Option<String>> {
        self.lock().healed.clone()
    }

    /// The calls of `images` and `plan_on_image`, by name, in order: for a
    /// test that a wrapper forwards them.
    pub fn asked(&self) -> Vec<&'static str> {
        self.lock().asked.clone()
    }
}

fn write_fake_output(
    top: &std::path::Path,
    files: &[(String, String)],
) -> std::io::Result<(u64, u64)> {
    std::fs::create_dir_all(top)?;
    let mut size = 0u64;
    for (name, text) in files {
        let path = top.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, text)?;
        size += text.len() as u64;
    }
    Ok((size, files.len() as u64))
}

impl Backend for FakeBackend {
    fn capabilities(&self) -> Capabilities {
        let mut inner = self.lock();
        if let Some((reads, next)) = inner.flip.take() {
            if reads == 0 {
                inner.capabilities = next;
            } else {
                inner.flip = Some((reads - 1, next));
            }
        }
        inner.capabilities.clone()
    }

    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        while self.lock().held_prepares {
            tokio::task::yield_now().await;
        }
        let with = self.lock().prepare_with.clone();
        if let Some(with) = with {
            self.lock().calls.push(Call::Prepare {
                key: spec.key.clone(),
            });
            return with(spec, log).await;
        }
        // As the environment builder does, under the key's lock, before it
        // reads whether the environment is there and whole.
        if let Some(check) = &spec.taking_up {
            check.run().await?;
        }
        // As the environment builder does, right before a finished
        // environment built for another platform is built in its place.
        if let Some(check) = &spec.before_replacing
            && self
                .environments()
                .and_then(|environments| environments.platform_changed(&spec.key))
                == Some(true)
        {
            check.run().await?;
        }
        let mut inner = self.lock();
        inner.calls.push(Call::Prepare {
            key: spec.key.clone(),
        });
        let reused = inner.prepared.iter().any(|p| p.key == spec.key);
        // Without the checks, which hold their caller's state (a
        // deployer and its store) that a test's next Hub must not find
        // still held.
        inner.prepared.push(EnvironmentSpec {
            taking_up: None,
            before_replacing: None,
            ..spec.clone()
        });
        if let Some(error) = inner.prepare_error.clone() {
            log.line(&format!("fake build failed: {error}"));
            // As the builder does when the earlier environment cannot be
            // put back after a build in its place failed: the hold is
            // kept (C129(1)).
            if let (Some(heal), Some(hold)) = (
                inner.failing_heals.get(&spec.key).cloned(),
                spec.before_replacing
                    .as_ref()
                    .and_then(ReplaceCheck::take_hold),
            ) {
                hold.keep_failed(&heal);
            }
            return Err(error);
        }
        log.line("fake build finished");
        if !inner.built.contains(&spec.key) {
            inner.built.push(spec.key.clone());
        }
        Ok(EnvironmentRef {
            path: PathBuf::from("/fake/envs").join(&spec.key),
            key: spec.key,
            reused,
        })
    }

    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        self.lock().calls.push(Call::Start {
            instance: spec.instance_id.clone(),
        });
        self.gate(None).await?;
        let mut inner = self.lock();
        inner.volumes.may_mount(&spec.volumes)?;
        // As the `podman` kind's: a refusal of its runtime that stands is
        // made before anything was started (C148(1)), but for the one
        // start let through as its test (C149(1)), whose container is
        // removed when it is not seen.
        if let Some(why) = inner.runtime_untried.take() {
            inner.runtime_refusal = Some(why);
            inner.runtime_test = true;
        }
        if let Some(why) = inner.runtime_refusal.clone() {
            let test = std::mem::take(&mut inner.runtime_test);
            if test && inner.runtime_sees {
                inner.runtime_refusal = None;
            } else {
                let what = if test {
                    format!(
                        "{why}; the instance's container had started, and was stopped and \
                         removed"
                    )
                } else {
                    why
                };
                return Err(crate::error::mark_runtime_refused(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    what,
                )));
            }
        }
        if inner.instances.contains_key(&spec.instance_id) {
            return Err(Error::new(
                ErrorCode::InstanceLost,
                format!("instance `{}` exists already", spec.instance_id),
            ));
        }
        let behaviour = inner
            .queued
            .pop_front()
            .unwrap_or_else(|| inner.default_behaviour.clone());
        let exited = match &behaviour {
            Behaviour::StartFails(error) => return Err(error.clone()),
            Behaviour::ExitsAtStart { code } => Some(Status::Exited {
                code: Some(*code),
                reason: ExitReason::Exited,
            }),
            _ => None,
        };
        let instance = InstanceRef::new(spec.instance_id.clone());
        inner.instances.insert(
            spec.instance_id.clone(),
            FakeInstance {
                metadata: Some(spec.metadata.clone()),
                spec: Some(spec),
                behaviour,
                probes: 0,
                exited,
                log: Vec::new(),
            },
        );
        Ok(instance)
    }

    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        let mut inner = self.lock();
        inner.calls.push(Call::Stop {
            instance: instance.instance_id.clone(),
            grace,
        });
        inner.instances.remove(&instance.instance_id);
        let _ = crate::hub_dir::remove(&inner.hub_root.0, instance.instance_id.as_str());
        Ok(())
    }

    async fn hub_socket_dir(
        &self,
        _space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        let root = self.lock().hub_root.0.clone();
        let dir = crate::hub_dir::make(&root, instance.as_str()).map_err(|e| {
            Error::new(
                ErrorCode::InstanceLost,
                format!("cannot create a Hub socket directory: {e}"),
            )
        })?;
        Ok(HubSocketPlace::local(dir, crate::hub_dir::own_uid()))
    }

    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        let root = self.lock().hub_root.0.clone();
        let _ = crate::hub_dir::remove(&root, instance.as_str());
        Ok(())
    }

    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        let root = {
            let inner = self.lock();
            if let Some(error) = &inner.failing_list {
                return Err(error.clone());
            }
            inner.hub_root.0.clone()
        };
        Ok(crate::hub_dir::list(&root)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|name| name.parse().ok())
            .collect())
    }

    async fn list(&self) -> Result<Vec<ListedInstance>> {
        let mut inner = self.lock();
        inner.calls.push(Call::List);
        if let Some(error) = &inner.failing_list {
            return Err(error.clone());
        }
        Ok(inner
            .instances
            .iter()
            .map(|(id, found)| ListedInstance {
                instance: InstanceRef::new(id.clone()),
                metadata: found.metadata.clone(),
                status: found.status(),
            })
            .collect())
    }

    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        let mut inner = self.lock();
        inner.calls.push(Call::Status {
            instance: instance.instance_id.clone(),
        });
        inner
            .instances
            .get(&instance.instance_id)
            .map(FakeInstance::status)
            .ok_or_else(|| unknown_instance(instance))
    }

    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        self.lock().calls.push(Call::Probe {
            instance: instance.instance_id.clone(),
            path: check.path.clone(),
            timeout: check.timeout,
        });
        while self.lock().held_paths.contains(&check.path) {
            tokio::task::yield_now().await;
        }
        let mut inner = self.lock();
        let failing = inner.failing_paths.contains(&check.path);
        let Some(found) = inner.instances.get_mut(&instance.instance_id) else {
            return ProbeResult::Failed("no such instance".to_owned());
        };
        if found.exited.is_some() {
            return ProbeResult::Failed("the instance has exited".to_owned());
        }
        if failing {
            return ProbeResult::Failed(format!("`{}` answered 503", check.path));
        }
        found.probes += 1;
        match found.behaviour {
            Behaviour::ReadyAfterProbes(n) if found.probes > n => ProbeResult::Passed,
            _ => ProbeResult::Failed("the instance is not ready".to_owned()),
        }
    }

    async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
        let handler = {
            let mut inner = self.lock();
            inner.calls.push(Call::Connect {
                instance: instance.instance_id.clone(),
            });
            match inner.instances.get(&instance.instance_id) {
                None => return Err(unknown_instance(instance)),
                Some(found) if found.exited.is_some() => {
                    return Err(Error::new(
                        ErrorCode::InstanceLost,
                        format!("instance `{instance}` has exited and accepts no connection"),
                    ));
                }
                Some(_) => Arc::clone(&inner.handler),
            }
        };
        let (ours, theirs) = UnixStream::pair().map_err(|e| {
            Error::new(
                ErrorCode::InstanceLost,
                format!("cannot make a socket pair: {e}"),
            )
        })?;
        tokio::spawn(handler(instance.clone(), theirs));
        Ok(crate::backend::boxed(ours))
    }

    async fn logs(
        &self,
        instance: &InstanceRef,
        from_offset: u64,
        _follow: bool,
    ) -> Result<LogStream> {
        let mut inner = self.lock();
        inner.calls.push(Call::Logs {
            instance: instance.instance_id.clone(),
            from_offset,
        });
        let found = inner
            .instances
            .get(&instance.instance_id)
            .ok_or_else(|| unknown_instance(instance))?;
        // The fake has no writer to follow: the stream ends after what
        // exists, also when asked to follow.
        Ok(LogStream::from_lines(found.log.clone(), from_offset))
    }

    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        {
            let mut inner = self.lock();
            inner.calls.push(Call::PrepareSpace { space });
            // As the helper while a unit of the space's user is still
            // known (C121(5)).
            if let Some(left) = inner.busy.get_mut(&("prepare_space", space))
                && *left > 0
            {
                *left -= 1;
                return Err(crate::error::busy(
                    "the space's data",
                    "`prepare_space`: a unit of the space's user is still stopping",
                ));
            }
            // As the helper (C121): not while a take is not finished.
            if inner.taking.contains(&space) {
                return Err(crate::error::refused(
                    "`prepare_space`",
                    "a move of this space is not finished",
                ));
            }
            if !inner.spaces.contains(&space) {
                inner.spaces.push(space);
            }
        }
        self.pause_point("prepare_space_done", space).await;
        Ok(fake_space_data(space))
    }

    /// Removes the space's directory here. What was handed over is the
    /// Hub's, and stays.
    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        let mut inner = self.lock();
        inner.calls.push(Call::RemoveSpace { space });
        if let Some(error) = inner.remove_space_error.clone() {
            return Err(error);
        }
        if let Some(left) = inner.busy.get_mut(&("remove_space", space))
            && *left > 0
        {
            *left -= 1;
            return Err(crate::error::busy(
                "the space's data",
                "`remove_space`: a unit of the space's user is still stopping",
            ));
        }
        inner.taking.remove(&space);
        inner.spaces.retain(|s| *s != space);
        inner.space_files.remove(&space);
        Ok(())
    }

    async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        let left = self.lock().starts_left;
        if self.lock().held_starts {
            self.lock().held_waiting += 1;
            while self.lock().held_starts {
                tokio::task::yield_now().await;
            }
            self.lock().held_waiting -= 1;
            if self.lock().starts_left != left {
                // The Hub that asked stopped: its start never goes on.
                std::future::pending::<()>().await;
            }
        }
        {
            let mut inner = self.lock();
            inner.calls.push(Call::StartRun { run: spec.run_id });
            inner
                .started_as
                .push((spec.run_id, spec.instance_id.clone()));
            // As the `podman` kind's: a unit of an earlier start of the
            // run that was made and never started goes first.
            if inner
                .made
                .get(&spec.run_id)
                .is_some_and(|(instance, left)| *left && *instance != spec.instance_id)
            {
                inner.made.remove(&spec.run_id);
            }
        }
        self.gate(Some((spec.run_id, &spec.instance_id))).await?;
        let mut inner = self.lock();
        inner.volumes.may_mount(&spec.volumes)?;
        // As the `podman` kind's: what an earlier try of the run left,
        // its stopped unit, is removed first (C150(1)).
        if inner.runs.get(&spec.run_id).is_some_and(|held| {
            held.spec.instance_id != spec.instance_id && held.status != RunStatus::Running
        }) && let Some(held) = inner.runs.remove(&spec.run_id)
        {
            let _ = crate::hub_dir::remove(&inner.hub_root.0, held.spec.instance_id.as_str());
        }
        // The untried sources are tested by this start (C150(3)).
        let untried = inner.runtime_untried.take();
        if let Some(why) = &untried {
            inner.runtime_refusal = Some(why.clone());
            inner.runtime_test = true;
        }
        // Whether this start is a test that decides nothing.
        let mut undecided = false;
        if let Some(why) = inner.runtime_refusal.clone() {
            let test = std::mem::take(&mut inner.runtime_test);
            if test && inner.runtime_undecided > 0 {
                inner.runtime_undecided -= 1;
                undecided = true;
                if untried.is_some() {
                    inner.runtime_refusal = None;
                    inner.runtime_untried = untried;
                } else {
                    inner.runtime_test = true;
                }
            } else if test && inner.runtime_sees {
                inner.runtime_refusal = None;
            } else if test {
                // The test start that is not seen: started, and stopped
                // by the kind (C149(1)).
                inner.started_runs.push(spec.clone());
                inner.runs.insert(
                    spec.run_id,
                    FakeRun {
                        spec,
                        status: RunStatus::Ended {
                            end: RunEnd::Stopped,
                            exit_code: None,
                        },
                        output: FakeOutput::Files(Vec::new()),
                        finished: None,
                    },
                );
                return Err(crate::error::mark_test_refused(
                    Error::new(
                        ErrorCode::BackendRuntimeRefused,
                        format!("{why}; the run had started, and was stopped"),
                    ),
                    "fake",
                ));
            } else {
                return Err(crate::error::mark_runtime_refused(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    why,
                )));
            }
        }
        if inner.runs.contains_key(&spec.run_id) {
            return Err(Error::new(
                ErrorCode::RunLost,
                format!("run `{}` was started twice", spec.run_id),
            ));
        }
        let behaviour = inner
            .queued_runs
            .pop_front()
            .unwrap_or_else(|| inner.run_behaviour.clone());
        let (status, output) = match behaviour {
            RunBehaviour::StartFails(error) => {
                // A test start that failed before anything ran: the test
                // is offered again only by the next try (C150(4)).
                if undecided {
                    inner.runtime_test = false;
                }
                return Err(error);
            }
            RunBehaviour::RefusedNotStarted(why) => {
                inner.runtime_refusal = Some(why.clone());
                inner.runtime_test = false;
                return Err(crate::error::mark_runtime_refused(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    why,
                )));
            }
            RunBehaviour::StartFailsKept(error) => {
                inner.started_runs.push(spec.clone());
                inner.runs.insert(
                    spec.run_id,
                    FakeRun {
                        spec,
                        status: RunStatus::Lost,
                        output: FakeOutput::Files(Vec::new()),
                        finished: None,
                    },
                );
                return Err(error);
            }
            RunBehaviour::StartedThenRefused(why) => {
                inner.runtime_refusal = Some(why.clone());
                inner.started_runs.push(spec.clone());
                inner.runs.insert(
                    spec.run_id,
                    FakeRun {
                        spec,
                        status: RunStatus::Ended {
                            end: RunEnd::Stopped,
                            exit_code: None,
                        },
                        output: FakeOutput::Files(Vec::new()),
                        finished: None,
                    },
                );
                return Err(crate::error::mark_started_refused(
                    Error::new(
                        ErrorCode::BackendRuntimeRefused,
                        format!(
                            "the backend refuses its runtime and starts nothing: {why}; the run \
                             had started, and was stopped"
                        ),
                    ),
                    "fake",
                ));
            }
            RunBehaviour::Ends {
                end,
                exit_code,
                output,
            } => (RunStatus::Ended { end, exit_code }, output),
            // If a test ends it with success, it leaves one page.
            RunBehaviour::Hangs => (
                RunStatus::Running,
                FakeOutput::Files(vec![("index.html".to_owned(), "<p>fake</p>".to_owned())]),
            ),
            RunBehaviour::SetupFails(message) => (
                RunStatus::SetupFailed { message },
                FakeOutput::Files(Vec::new()),
            ),
            RunBehaviour::Lost => (RunStatus::Lost, FakeOutput::Files(Vec::new())),
        };
        let run = RunRef {
            run_id: spec.run_id,
            instance_id: spec.instance_id.clone(),
        };
        inner.started_runs.push(spec.clone());
        inner.runs.insert(
            spec.run_id,
            FakeRun {
                spec,
                status,
                output,
                finished: None,
            },
        );
        Ok(run)
    }

    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        let inner = self.lock();
        if let Some(error) = &inner.failing_status {
            return Err(error.clone());
        }
        if let Some(held) = inner.runs.get(&run.run_id) {
            return Ok(held.status.clone());
        }
        // As the `podman` kind's of a unit that was made and never
        // started (C152(1)).
        match inner.made.get(&run.run_id) {
            Some((_, false)) => Err(crate::error::busy("run", "the run is being started")),
            Some((_, true)) => Ok(RunStatus::SetupFailed {
                message: "the run's unit was made and never started".to_owned(),
            }),
            None => Ok(RunStatus::Lost),
        }
    }

    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        // As the `podman` kind's mark (C153): a run counts as started
        // from the moment its start passed the gate, and not before,
        // whatever was made for it by then.
        Some(self.lock().runs.contains_key(&run.run_id))
    }

    fn runtime_refusal(&self) -> Option<String> {
        self.lock().runtime_refusal.clone()
    }

    /// As the `podman` kind's with nothing running: the refusal stands,
    /// and the next start is let through as its test (C149(1)).
    async fn retry_runtime(&self) -> Result<()> {
        let mut inner = self.lock();
        inner.calls.push(Call::RetryRuntime);
        if inner.runtime_refusal.is_some() {
            inner.runtime_test = true;
        }
        Ok(())
    }

    fn start_record_lasts(&self) -> bool {
        self.lock().start_record_lasts
    }

    fn runtime_test(&self) -> bool {
        let inner = self.lock();
        inner.runtime_refusal.is_some() && inner.runtime_test
    }

    async fn move_run_deadline(
        &self,
        run: &RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<crate::backend::DeadlineSet> {
        use crate::backend::DeadlineSet;
        self.lock().calls.push(Call::MoveDeadline {
            run: run.run_id,
            deadline,
            grace,
        });
        while self.lock().held_deadlines {
            tokio::task::yield_now().await;
        }
        if let Some(error) = self.lock().failing_deadlines.clone() {
            return Err(error);
        }
        // As a real backend: a run that is not started yet, or is over,
        // has nothing to hold a deadline (C151(1)).
        let going = self
            .lock()
            .runs
            .get(&run.run_id)
            .is_some_and(|held| held.status == RunStatus::Running);
        Ok(if going {
            DeadlineSet::Armed
        } else {
            DeadlineSet::NotGoing
        })
    }

    fn arms_new_instances(&self) -> bool {
        !self.lock().no_new_deadlines
    }

    async fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<crate::backend::DeadlineSet> {
        use crate::backend::DeadlineSet;
        self.lock().calls.push(Call::MoveInstanceDeadline {
            instance: instance.instance_id.clone(),
            deadline,
            grace,
        });
        while self.lock().held_deadlines {
            tokio::task::yield_now().await;
        }
        if let Some(error) = self.lock().failing_deadlines.clone() {
            return Err(error);
        }
        // As a real backend: an instance that is not there, or has ended,
        // has nothing to hold a deadline.
        let going = self
            .lock()
            .instances
            .get(&instance.instance_id)
            .is_some_and(|held| held.exited.is_none());
        Ok(if going {
            DeadlineSet::Armed
        } else {
            DeadlineSet::NotGoing
        })
    }

    async fn stop_run(&self, run: &RunRef, _grace: Duration) -> Result<()> {
        self.lock().calls.push(Call::StopRun { run: run.run_id });
        while self.lock().held_stops {
            tokio::task::yield_now().await;
        }
        let mut inner = self.lock();
        if inner.stuck_stops.contains(&run.run_id) {
            return Err(Error::new(
                ErrorCode::InstanceLost,
                "scripted fault: the run's unit could not be stopped",
            ));
        }
        if let Some(held) = inner.runs.get_mut(&run.run_id)
            && held.status == RunStatus::Running
        {
            // What a unit ended by a stop request reports: stopped, with
            // no exit code of its own (C136(3)).
            held.status = RunStatus::Ended {
                end: RunEnd::Stopped,
                exit_code: None,
            };
        }
        Ok(())
    }

    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        self.lock().calls.push(Call::FinishRun {
            run: run.run_id,
            keep_output,
        });
        while self.lock().held_finishes {
            tokio::task::yield_now().await;
        }
        let mut inner = self.lock();
        if keep_output
            && inner.failing_finishes > 0
            && inner
                .runs
                .get(&run.run_id)
                .is_some_and(|held| held.finished.is_none() && held.status != RunStatus::Running)
        {
            inner.failing_finishes -= 1;
            return Err(Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                "the fake backend could not copy the run's output (a fault of the Hub's side); \
                 the run's output is kept in the fake's tree for the next try",
            ));
        }
        let Some(held) = inner.runs.get_mut(&run.run_id) else {
            return Ok(RunFinished {
                status: RunStatus::Lost,
                output: OutputTree::None,
            });
        };
        if let Some(finished) = &held.finished {
            return Ok(finished.clone());
        }
        if held.status == RunStatus::Running {
            return Err(Error::new(
                ErrorCode::RunLost,
                format!("run `{run}` is still running; a run is finished after it ended"),
            ));
        }
        let succeeded = matches!(
            held.status,
            RunStatus::Ended {
                end: RunEnd::Success,
                ..
            }
        );
        let output = match (&held.spec.output_path, &held.output) {
            (Some(path), output) if keep_output && succeeded => match output {
                FakeOutput::Files(files) => match write_fake_output(path, files) {
                    Ok((size, files)) => OutputTree::Accepted {
                        path: path.clone(),
                        size,
                        files,
                    },
                    Err(e) => {
                        return Err(Error::new(
                            ErrorCode::RunLost,
                            format!("the fake backend cannot write an output: {e}"),
                        ));
                    }
                },
                FakeOutput::Refused(reason) => OutputTree::Refused {
                    reason: reason.clone(),
                },
                FakeOutput::TooLarge(reason) => OutputTree::TooLarge {
                    reason: reason.clone(),
                },
                FakeOutput::NoSpace(reason) => OutputTree::NoSpace {
                    reason: reason.clone(),
                },
            },
            _ => OutputTree::None,
        };
        let finished = RunFinished {
            status: held.status.clone(),
            output,
        };
        held.finished = Some(finished.clone());
        Ok(finished)
    }

    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        let mut inner = self.lock();
        inner.calls.push(Call::RemoveRun { run: run.run_id });
        let _ = crate::hub_dir::remove(&inner.hub_root.0, run.instance_id.as_str());
        if inner
            .runs
            .get(&run.run_id)
            .is_some_and(|held| held.status == RunStatus::Running)
        {
            return Err(Error::new(
                ErrorCode::RunLost,
                format!("run `{run}` is still running; stop it first"),
            ));
        }
        if inner.stuck_removals.contains(&run.run_id) {
            return Err(Error::new(
                ErrorCode::RunLost,
                "this run was started under another instance id",
            ));
        }
        if inner.failing_removals > 0 {
            inner.failing_removals -= 1;
            return Err(Error::new(
                ErrorCode::RunLost,
                "another request is working on this run; ask again when it is done",
            ));
        }
        if inner.made.remove(&run.run_id).is_some() {
            inner.removed_runs.push(run.run_id);
        }
        if let Some(held) = inner.runs.remove(&run.run_id) {
            // As the kinds: the run's own trees go with it, the output
            // handed over among them; the Hub moved what it keeps first.
            for tree in [&held.spec.output_path, &held.spec.work_path]
                .into_iter()
                .flatten()
            {
                crate::runs::remove_tree(tree).map_err(|e| {
                    Error::new(
                        ErrorCode::RunLost,
                        format!("the fake backend cannot remove {}: {e}", tree.display()),
                    )
                })?;
            }
            inner.removed_runs.push(run.run_id);
        }
        Ok(())
    }

    /// Whether the space's data directory here is absent or holds no
    /// file.
    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        self.pause_point("space_data_empty", space).await;
        if let Some(error) = self.move_refusal(Call::SpaceDataEmpty { space }, "space_data_empty") {
            return Err(error);
        }
        // As the helper: a space whose move is not finished is not read
        // as empty.
        let neutral = self
            .moving_area()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .files
            .contains_key(&space);
        if neutral || self.half_taken(space) {
            return Err(crate::error::refused(
                "`space_data_empty`",
                "a move of this space is not finished",
            ));
        }
        Ok(self
            .lock()
            .space_files
            .get(&space)
            .is_none_or(BTreeMap::is_empty))
    }

    /// The directory's files go to the neutral form and the directory
    /// goes. Repeatable as C78 says: once handed over, a second call
    /// confirms. Refused when there is nothing to hand over, and when the
    /// neutral form holds the space already while its directory is here.
    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        self.pause_point("hand_over_space", space).await;
        if let Some(error) = self.move_refusal(Call::HandOverSpace { space }, "hand_over_space") {
            return Err(error);
        }
        let cut = {
            let area = self.moving_area();
            let mut moving = area.lock().unwrap_or_else(|e| e.into_inner());
            let mut inner = self.lock();
            let here = inner.spaces.contains(&space);
            match (here, moving.files.contains_key(&space)) {
                (true, false) if inner.unmovable.contains_key(&space) => {
                    return Err(crate::error::refused(
                        "`hand_over_space`",
                        format!(
                            "`{}` is a pipe, which a move does not carry",
                            inner.unmovable[&space]
                        ),
                    ));
                }
                (true, false) => {
                    let files = inner.space_files.remove(&space).unwrap_or_default();
                    inner.spaces.retain(|s| *s != space);
                    // A half-taken space is given back whole.
                    inner.taking.remove(&space);
                    moving.files.insert(space, files);
                    // Cut off part-way: the walk did not reach the top.
                    if inner.cut.remove(&space) {
                        moving.half.insert(space);
                        true
                    } else if inner.refused_at_the_end.remove(&space) {
                        // Refused after the walk: the top is still the
                        // user's. The tree was renamed by this call, so
                        // the helper answers `failed`, not refused
                        // (C121(6)): an error of no known class.
                        moving.half.insert(space);
                        return Err(Error::new(
                            ErrorCode::InstanceLost,
                            "the space's data was already renamed by this hand-over, which \
                             stopped: a process of the space's user runs. Asked again once that \
                             is resolved, the hand-over finishes",
                        ));
                    } else {
                        false
                    }
                }
                // Handed over before, or cut off: finished, or confirmed.
                (false, true) => {
                    if moving.half.contains(&space) && inner.refused_at_the_end.remove(&space) {
                        return Err(crate::error::refused(
                            "`hand_over_space`",
                            "a process of the space's user runs",
                        ));
                    }
                    moving.half.remove(&space);
                    false
                }
                (true, true) => {
                    return Err(crate::error::refused(
                        "`hand_over_space`",
                        "the space has a data directory here and is handed over already",
                    ));
                }
                (false, false) => {
                    return Err(crate::error::not_found(
                        "`hand_over_space`",
                        "the space has no data directory here to hand over",
                    ));
                }
            }
        };
        if cut {
            self.pause_point("hand_over_space_cut", space).await;
            return Err(Error::new(
                ErrorCode::InstanceLost,
                "the connection to the helper was lost while it handed the space's data over",
            ));
        }
        Ok(())
    }

    /// The neutral form becomes the space's data directory here, which
    /// must be absent or empty. Repeatable: once taken, a second call
    /// confirms.
    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        self.pause_point("take_space", space).await;
        if let Some(error) = self.move_refusal(Call::TakeSpace { space }, "take_space") {
            return Err(error);
        }
        let taken = self.take_space_now(space);
        if taken.is_ok() {
            self.pause_point("take_space_done", space).await;
        } else if self.half_taken(space) {
            self.pause_point("take_space_cut", space).await;
        }
        taken
    }

    /// The bytes of the space's files here, when it counts them; 0 for a
    /// space with no data directory.
    /// Asked while the space runs: only [`FakeBackend::set_moves`] and an
    /// error set for `space_data_size` by name change its answer.
    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        let mut inner = self.lock();
        inner.calls.push(Call::SpaceDataSize { space });
        if !inner.moves {
            return Err(unsupported("space_data_size"));
        }
        if let Some(error) = inner.move_errors.get("space_data_size").cloned() {
            return Err(error);
        }
        if !inner.counts_data {
            return Ok(None);
        }
        Ok(Some(inner.space_files.get(&space).map_or(0, |files| {
            files.values().map(|f| f.len() as u64).sum()
        })))
    }

    /// Changes nothing, and keeps that it was asked.
    fn move_refusal(&self, asked: &str, space: SpaceId, error: Error) -> Error {
        self.lock().move_refusals.push((asked.to_owned(), space));
        error
    }

    async fn volume_support(&self) -> VolumeSupport {
        self.volume_call_held("volume_support").await;
        self.lock().volumes.support.clone()
    }

    async fn create_volume(
        &self,
        volume: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> Result<MadeVolume> {
        self.lock().calls.push(Call::CreateVolume {
            volume,
            quota,
            hard,
            group,
        });
        while self.lock().volumes.held {
            tokio::task::yield_now().await;
        }
        let mut inner = self.lock();
        inner.volumes.create(volume, quota, hard, group)
    }

    async fn resize_volume(&self, volume: VolumeId, quota: u64, hard: bool) -> Result<()> {
        let mut inner = self.lock();
        inner.calls.push(Call::ResizeVolume {
            volume,
            quota,
            hard,
        });
        inner.volumes.resize(volume, quota, hard)
    }

    async fn measure_volume(&self, volume: VolumeId) -> Result<VolumeUse> {
        self.lock().calls.push(Call::MeasureVolume { volume });
        self.volume_call_held("measure_volume").await;
        self.lock().volumes.measure(volume)
    }

    async fn remove_volume(&self, volume: VolumeId) -> Result<bool> {
        let mut inner = self.lock();
        inner.calls.push(Call::RemoveVolume { volume });
        let used = inner.uses_volume(volume);
        inner.volumes.remove(volume, used)
    }

    /// Room for twice `bytes`, unless [`FakeBackend::set_room_for_move`]
    /// set less.
    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        let mut inner = self.lock();
        inner.calls.push(Call::RoomForMove { bytes });
        if !inner.moves {
            return Err(unsupported("room_for_move"));
        }
        if let Some(error) = inner.move_errors.get("room_for_move").cloned() {
            return Err(error);
        }
        match inner.room {
            Some(room) if bytes.saturating_mul(2) > room => Err(Error::new(
                ErrorCode::StorageNoSpace,
                format!(
                    "a move of {bytes} bytes needs {} bytes free for its copies, and the fake \
                     has {room}",
                    bytes.saturating_mul(2)
                ),
            )),
            _ => Ok(()),
        }
    }

    async fn establish(&self) -> Result<Capabilities> {
        let mut inner = self.lock();
        inner.calls.push(Call::Establish);
        if let Some(error) = inner.establish_error.clone() {
            // As a host whose helper does not answer: nothing is
            // established, every protection is pending.
            let mut caps = inner.capabilities.clone();
            for report in &mut caps.protections {
                report.instances = Established::pending("the probe could not run");
                report.builds = Established::pending("the probe could not run");
                report.runs = Established::pending("the probe could not run");
            }
            inner.capabilities = caps;
            return Err(error);
        }
        Ok(inner.capabilities.clone())
    }

    async fn housekeeping(&self) -> Result<()> {
        self.lock().calls.push(Call::Housekeeping);
        Ok(())
    }

    fn kind_version(&self) -> String {
        "fake".to_owned()
    }

    /// It probes nothing: nothing is kept.
    async fn establish_needed(&self, _last: Option<crate::LastEstablished>) -> bool {
        true
    }

    /// It probes nothing: what a test gave it, or nothing.
    fn attempts(&self) -> Option<Vec<openseat_types::helper_protocol::ProbeCheck>> {
        self.lock().attempts.clone()
    }

    async fn check_report(&self) -> crate::backend::KindReport {
        self.lock().check_report.clone()
    }

    /// What [`FakeBackend::set_images`] declared; none by default.
    async fn images(&self) -> Result<Vec<crate::backend::FoundImage>> {
        let mut inner = self.lock();
        inner.asked.push("images");
        Ok(inner.images.clone())
    }

    /// No notes.
    async fn unreadable_notes(&self) -> Vec<String> {
        self.lock().asked.push("unreadable_notes");
        Vec::new()
    }
}

fn fake_space_data(space: SpaceId) -> PathBuf {
    PathBuf::from("/fake/spaces")
        .join(space.to_string())
        .join("data")
}

impl Environments for FakeBackend {
    fn plan(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        match self.environments() {
            Some(environments) => environments.plan(plan, bundle_dir, space),
            None => Err(Error::new(
                ErrorCode::PlanToolUnavailable,
                "the fake backend plans no environment until a test gives it what does",
            )),
        }
    }

    fn plan_with_steps(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        crate::backend::plan_then_steps(self, plan, bundle_dir, space, steps, bundle)
    }

    fn plan_on_image(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
        image: &crate::backend::ImageUse,
    ) -> Result<EnvironmentSpec> {
        self.lock().asked.push("plan_on_image");
        match self.environments() {
            Some(environments) => {
                environments.plan_on_image(plan, bundle_dir, space, steps, bundle, image)
            }
            None => Err(crate::backend::no_images()),
        }
    }

    fn refused_on_image(
        &self,
        _: &EnvironmentPlan,
        _: &[openseat_types::plan::PlanStep],
    ) -> Result<()> {
        self.lock().unable.clone().map_or(Ok(()), Err)
    }

    fn able_to_build(&self, _: &EnvironmentPlan) -> BoxFuture<'_, Result<()>> {
        let unable = self.lock().unable.clone();
        Box::pin(async move { unable.map_or(Ok(()), Err) })
    }

    fn check_binary(
        &self,
        bundle_dir: &Path,
        path: &str,
        max: u64,
    ) -> Result<openseat_types::plan::CheckedBinary> {
        match self.environments() {
            Some(environments) => environments.check_binary(bundle_dir, path, max),
            None => Err(crate::env::uploaded_program_refused()),
        }
    }

    fn platform_changed(&self, key: &str) -> Option<bool> {
        match self.environments() {
            Some(environments) => environments.platform_changed(key),
            // A finished tree of this host's platform.
            None => self.lock().built.iter().any(|b| b == key).then_some(false),
        }
    }

    fn remove(&self, key: &str, still_unused: Option<ReplaceCheck>) -> BoxFuture<'_, Result<()>> {
        let without_environments = self.environments().is_none();
        let mut inner = self.lock();
        if without_environments {
            inner.built.retain(|b| b != key);
        }
        inner.calls.push(Call::RemoveEnvironment {
            key: key.to_owned(),
        });
        inner.healed.push(Some(format!("removed {key}")));
        drop(inner);
        let (environments, key) = (self.environments(), key.to_owned());
        Box::pin(async move {
            match environments {
                Some(environments) => environments.remove(&key, still_unused).await,
                None => match still_unused {
                    Some(check) => check.run().await,
                    None => Ok(()),
                },
            }
        })
    }

    fn resolve(&self, request: ResolveRequest, log: LogSink) -> BoxFuture<'_, Result<Resolved>> {
        let environments = self.environments();
        Box::pin(async move {
            match environments {
                Some(environments) => environments.resolve(request, log).await,
                None => Err(Error::new(
                    ErrorCode::ConnectResolveFailed,
                    "the fake backend cannot choose package versions",
                )),
            }
        })
    }

    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
        let environments = self.environments();
        Box::pin(async move {
            match environments {
                Some(environments) => environments.discard_resolution(id).await,
                None => Ok(()),
            }
        })
    }

    /// The fake makes no tree, so none is missing, but for what a test
    /// says ([`FakeBackend::set_environment_look`]).
    fn environment_missing(&self, _path: &Path) -> BoxFuture<'_, std::io::Result<bool>> {
        let look = self.lock().environment_look;
        Box::pin(async move { look.map_err(std::io::Error::from) })
    }

    fn heal(&self, key: &str) -> BoxFuture<'_, Result<()>> {
        let failing = {
            let mut inner = self.lock();
            inner.healed.push(Some(key.to_owned()));
            inner.failing_heals.get(key).cloned()
        };
        let (environments, key) = (self.environments(), key.to_owned());
        Box::pin(async move {
            if let Some(e) = failing {
                return Err(e);
            }
            match environments {
                Some(environments) => environments.heal(&key).await,
                None => Ok(()),
            }
        })
    }

    fn heal_bare(&self) -> BoxFuture<'_, Vec<(String, Error)>> {
        let failing: Vec<(String, Error)> = {
            let mut inner = self.lock();
            inner.healed.push(None);
            let mut failing: Vec<_> = inner
                .failing_heals
                .iter()
                .map(|(key, e)| (key.clone(), e.clone()))
                .collect();
            failing.sort_by(|a, b| a.0.cmp(&b.0));
            failing
        };
        let environments = self.environments();
        Box::pin(async move {
            let mut all = match environments {
                Some(environments) => environments.heal_bare().await,
                None => Vec::new(),
            };
            all.extend(failing);
            all
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{DynBackend, EnvKind, Interpreter, Protection};
    use crate::conformance::test_spec;
    use openseat_types::id::BuildId;

    fn check() -> Check {
        Check {
            path: "/".into(),
            expect_status: vec![200],
            timeout: Duration::from_secs(1),
        }
    }

    fn spec() -> InstanceSpec {
        test_spec(vec!["unused".into()], BTreeMap::new())
    }

    #[tokio::test]
    async fn an_instance_becomes_ready_after_the_scripted_number_of_probes() {
        let fake = FakeBackend::new();
        fake.push_behaviour(Behaviour::ReadyAfterProbes(2));
        let instance = Backend::start(&fake, spec()).await.unwrap();
        assert_eq!(
            Backend::status(&fake, &instance).await.unwrap(),
            Status::Starting
        );
        assert!(!Backend::probe(&fake, &instance, &check()).await.passed());
        assert!(!Backend::probe(&fake, &instance, &check()).await.passed());
        assert!(Backend::probe(&fake, &instance, &check()).await.passed());
        assert_eq!(
            Backend::status(&fake, &instance).await.unwrap(),
            Status::Running
        );
    }

    #[tokio::test]
    async fn the_scripted_failures_happen_in_order_and_then_the_default_applies() {
        let fake = FakeBackend::new();
        let refused = Error::new(ErrorCode::NodeAtCapacity, "no room");
        fake.push_behaviour(Behaviour::StartFails(refused.clone()));
        fake.push_behaviour(Behaviour::ExitsAtStart { code: 3 });
        fake.set_behaviour(Behaviour::NeverReady);

        assert_eq!(Backend::start(&fake, spec()).await.unwrap_err(), refused);
        assert_eq!(fake.instance_count(), 0);

        let exited = Backend::start(&fake, spec()).await.unwrap();
        assert_eq!(
            Backend::status(&fake, &exited).await.unwrap(),
            Status::Exited {
                code: Some(3),
                reason: ExitReason::Exited
            }
        );
        assert!(!Backend::probe(&fake, &exited, &check()).await.passed());
        assert!(Backend::connect(&fake, &exited).await.is_err());

        let stuck = Backend::start(&fake, spec()).await.unwrap();
        for _ in 0..5 {
            assert!(!Backend::probe(&fake, &stuck, &check()).await.passed());
        }
        assert_eq!(
            Backend::status(&fake, &stuck).await.unwrap(),
            Status::Starting
        );
    }

    #[tokio::test]
    async fn an_instance_dies_on_command_and_stop_removes_it() {
        let fake = FakeBackend::new();
        let instance = Backend::start(&fake, spec()).await.unwrap();
        assert!(fake.kill(&instance, 137));
        assert!(!fake.kill(&instance, 1), "it is dead already");
        assert!(Backend::status(&fake, &instance).await.unwrap().is_exited());
        assert_eq!(Backend::list(&fake).await.unwrap().len(), 1);
        Backend::stop(&fake, &instance, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(Backend::list(&fake).await.unwrap().is_empty());
        let err = Backend::status(&fake, &instance).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InstanceLost);
        // Stopping what is gone succeeds.
        Backend::stop(&fake, &instance, Duration::ZERO)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn connect_reaches_the_handler_and_calls_are_recorded() {
        let fake = FakeBackend::new();
        fake.set_handler(http_handler(418, "teapot"));
        let s = spec();
        let id = s.instance_id.clone();
        let instance = Backend::start(&fake, s).await.unwrap();
        let mut stream = Backend::connect(&fake, &instance).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 418 "), "{answer}");
        assert!(answer.ends_with("teapot"));
        assert_eq!(
            fake.calls(),
            vec![
                Call::Start {
                    instance: id.clone()
                },
                Call::Connect { instance: id }
            ]
        );
    }

    #[tokio::test]
    async fn it_works_behind_a_shared_object() {
        let fake = FakeBackend::new();
        let shared: Arc<dyn DynBackend> = Arc::new(fake.clone());
        let instance = shared.start(spec()).await.unwrap();
        fake.log(&instance, "hello");
        fake.log(&instance, "world");
        let lines = shared
            .logs(&instance, 0, false)
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(lines.len(), 2);
        let rest = shared
            .logs(&instance, lines[0].next_offset, true)
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(rest[0].text, "world");
        assert!(shared.probe(&instance, &check()).await.passed());
        assert!(shared.capabilities().has(Protection::PeerIsolation));
        let listed = shared.list().await.unwrap();
        assert_eq!(
            listed[0].metadata.as_ref().unwrap().instance_id,
            instance.instance_id
        );
    }

    #[tokio::test]
    async fn an_adopted_instance_can_have_unreadable_metadata() {
        let fake = FakeBackend::new();
        let orphan = InstanceRef::new(InstanceId::new());
        fake.insert_existing(&orphan, None);
        let listed = Backend::list(&fake).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].metadata.is_none());
        assert_eq!(listed[0].status, Status::Running);
    }

    #[tokio::test]
    async fn prepare_reports_reuse_and_scripted_failure() {
        let fake = FakeBackend::new();
        let env = EnvironmentSpec {
            steps: Vec::new(),
            bundle: None,
            before_replacing: None,
            taking_up: None,
            key: "ab".repeat(32),
            kind: EnvKind::PythonUvLock,
            lockfile: "/b/uv.lock".into(),
            interpreter: Interpreter {
                version: "3.13.1".into(),
                path: "/usr/bin/python3".into(),
            },
            build_id: BuildId::new(),
            space_id: SpaceId::new(),
            private_space_id: None,
            image: None,
            rust: None,
            prebuilt: None,
            elixir: None,
        };
        let (sink, lines) = LogSink::collect();
        let first = Backend::prepare(&fake, env.clone(), sink).await.unwrap();
        assert!(!first.reused);
        assert_eq!(lines.lock().unwrap().len(), 1);
        let second = Backend::prepare(&fake, env.clone(), LogSink::discard())
            .await
            .unwrap();
        assert!(second.reused);
        let failure = Error::new(ErrorCode::RestoreTimeout, "too slow");
        fake.set_prepare_error(Some(failure.clone()));
        let err = Backend::prepare(&fake, env, LogSink::discard()).await;
        assert_eq!(err.unwrap_err(), failure);
        assert_eq!(fake.prepared().len(), 3);
    }

    #[tokio::test]
    async fn the_fake_moves_a_space_and_can_be_made_to_refuse_as_a_real_kind_does() {
        let fake = FakeBackend::new();
        let space = SpaceId::new();
        assert!(crate::conformance::lifecycle::moves_a_space_or_refuses(&fake, space).await);
        let moved: Vec<Call> = fake
            .calls()
            .into_iter()
            .filter(|c| matches!(c, Call::HandOverSpace { .. } | Call::TakeSpace { .. }))
            .collect();
        assert_eq!(
            moved,
            [Call::HandOverSpace { space }, Call::TakeSpace { space }]
        );

        // Scripted: data in the directory, a hand-over that is left.
        let other = SpaceId::new();
        fake.set_space_data(other, true);
        assert!(!Backend::space_data_empty(&fake, other).await.unwrap());
        Backend::hand_over_space(&fake, other).await.unwrap();
        assert!(fake.handed_over(other));
        let failure = Error::new(ErrorCode::StorageNoSpace, "full");
        fake.set_move_error(Some(failure.clone()));
        assert_eq!(
            Backend::take_space(&fake, other).await.unwrap_err(),
            failure
        );
        fake.set_move_error(None);
        Backend::take_space(&fake, other).await.unwrap();
        assert!(!fake.handed_over(other));
        assert_eq!(
            fake.space_files(other).unwrap()["data"],
            "something",
            "the data came back"
        );

        fake.set_moves(false);
        assert!(!crate::conformance::lifecycle::moves_a_space_or_refuses(&fake, space).await);
    }

    #[tokio::test]
    async fn two_fakes_that_share_the_neutral_form_move_a_space_and_its_files() {
        let (a, b) = (FakeBackend::new(), FakeBackend::new());
        a.share_moving_with(&b);
        let space = SpaceId::new();
        a.write_space_file(space, "a.txt", "from a");
        // Nothing to take yet, and nothing of the space on `b`.
        assert!(Backend::take_space(&b, space).await.is_err());
        assert!(Backend::hand_over_space(&b, space).await.is_err());
        // Refused while an instance of the space runs on `a`.
        let mut spec = spec();
        spec.space_id = space;
        let running = Backend::start(&a, spec.clone()).await.unwrap();
        assert!(Backend::space_data_empty(&a, space).await.is_err());
        assert!(Backend::hand_over_space(&a, space).await.is_err());
        Backend::stop(&a, &running, Duration::ZERO).await.unwrap();
        assert!(!Backend::space_data_empty(&a, space).await.unwrap());

        Backend::hand_over_space(&a, space).await.unwrap();
        // Repeated after a stop: it confirms.
        Backend::hand_over_space(&a, space).await.unwrap();
        assert_eq!(a.space_files(space), None);
        assert!(b.handed_over(space));
        // One operation fails as scripted, and changes nothing.
        b.set_move_error_of(
            "take_space",
            Some(Error::new(ErrorCode::StorageNoSpace, "full")),
        );
        assert!(Backend::take_space(&b, space).await.is_err());
        assert!(b.handed_over(space));
        b.set_move_error_of("take_space", None);
        Backend::take_space(&b, space).await.unwrap();
        Backend::take_space(&b, space).await.unwrap();
        assert!(!a.handed_over(space));
        assert_eq!(b.space_files(space).unwrap()["a.txt"], "from a");
        // A directory that holds files takes nothing.
        b.write_space_file(space, "b.txt", "from b");
        Backend::hand_over_space(&b, space).await.unwrap();
        a.write_space_file(space, "stray", "x");
        assert!(Backend::take_space(&a, space).await.is_err());
        Backend::remove_space(&a, space).await.unwrap();
        Backend::take_space(&a, space).await.unwrap();
        assert_eq!(a.space_files(space).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn every_declaration_can_be_set_and_a_remote_like_fake_declares_its_own_budget() {
        let fake = FakeBackend::remote_like();
        let caps = Backend::capabilities(&fake);
        assert_eq!(caps.output, Output::Stream);
        assert_eq!(caps.capacity, Capacity::Own);
        assert!(
            crate::kinds::check_declarations(openseat_types::config::BackendKind::Process, &caps)
                .is_ok()
        );
        fake.update_capabilities(|caps| caps.testing_only = true);
        fake.set_protection(
            Protection::DistinctIdentity,
            Established::pending("not yet"),
            Established::Tested,
        );
        let caps = Backend::establish(&fake).await.unwrap();
        assert!(caps.testing_only);
        assert!(!caps.has(Protection::DistinctIdentity));
        assert!(!caps.unprotected(), "pending is not unprotected");
        Backend::housekeeping(&fake).await.unwrap();
        assert_eq!(fake.calls(), [Call::Establish, Call::Housekeeping]);
    }

    #[tokio::test]
    async fn the_fake_plans_environments_only_with_what_it_was_given() {
        let fake = FakeBackend::new();
        let plan = EnvironmentPlan::PythonUv {
            lockfile: "uv.lock".into(),
            python: None,
        };
        let err = Environments::plan(&fake, &plan, Path::new("/b"), SpaceId::new()).unwrap_err();
        assert_eq!(err.code, ErrorCode::PlanToolUnavailable);
        assert_eq!(Environments::platform_changed(&fake, "k"), None);
        Environments::remove(&fake, "k", None).await.unwrap();
        assert_eq!(fake.calls(), [Call::RemoveEnvironment { key: "k".into() }]);
    }

    #[tokio::test]
    async fn space_directories_are_tracked() {
        let fake = FakeBackend::new();
        let space = SpaceId::new();
        Backend::prepare_space(&fake, space).await.unwrap();
        Backend::prepare_space(&fake, space).await.unwrap();
        assert_eq!(fake.spaces(), vec![space]);
        Backend::remove_space(&fake, space).await.unwrap();
        assert!(fake.spaces().is_empty());
    }

    #[tokio::test]
    async fn runs_follow_their_script() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeBackend::new();
        let spec = |output: bool| {
            let run_id = RunId::new();
            RunSpec {
                run_id,
                instance_id: InstanceId::new(),
                space_id: SpaceId::new(),
                version_id: openseat_types::id::VersionId::new(),
                command: vec!["true".into()],
                env: BTreeMap::new(),
                workdir: "/".into(),
                bundle_path: "/".into(),
                env_path: None,
                interpreter_path: None,
                space_data_path: "/".into(),
                work_path: None,
                output_path: output.then(|| tmp.path().join(run_id.to_string())),
                tool_paths: Vec::new(),
                limits: openseat_types::spec::Limits {
                    cpu: 1.0,
                    memory: openseat_types::units::ByteSize::from_gib(1),
                    pids: 8,
                },
                network: openseat_types::settings::Network::Deny,
                loopback: false,
                timeout: openseat_types::units::Duration::from_secs(60),
                state: None,
                params_file: None,
                image: None,
                volumes: Vec::new(),
            }
        };
        // The default: success with an index page.
        let run = Backend::start_run(&fake, spec(true)).await.unwrap();
        let finished = Backend::finish_run(&fake, &run, true).await.unwrap();
        let OutputTree::Accepted { path, files, .. } = &finished.output else {
            panic!("{finished:?}");
        };
        assert_eq!(*files, 1);
        assert!(path.join("index.html").is_file());
        assert_eq!(
            Backend::finish_run(&fake, &run, true).await.unwrap(),
            finished
        );
        Backend::remove_run(&fake, &run).await.unwrap();
        assert_eq!(fake.removed_runs(), vec![run.run_id]);
        assert_eq!(
            Backend::run_status(&fake, &run).await.unwrap(),
            RunStatus::Lost
        );

        // A run that hangs is ended by a stop, and not as a success.
        fake.push_run_behaviour(RunBehaviour::Hangs);
        fake.push_run_behaviour(RunBehaviour::fails(2));
        let hanging = Backend::start_run(&fake, spec(true)).await.unwrap();
        assert_eq!(fake.running_runs(), vec![hanging.run_id]);
        assert!(Backend::finish_run(&fake, &hanging, true).await.is_err());
        assert!(Backend::remove_run(&fake, &hanging).await.is_err());
        Backend::stop_run(&fake, &hanging, Duration::ZERO)
            .await
            .unwrap();
        let finished = Backend::finish_run(&fake, &hanging, true).await.unwrap();
        assert_eq!(finished.output, OutputTree::None);
        let failing = Backend::start_run(&fake, spec(true)).await.unwrap();
        assert_eq!(
            Backend::run_status(&fake, &failing).await.unwrap(),
            RunStatus::Ended {
                end: RunEnd::Failed,
                exit_code: Some(2)
            }
        );
        fake.set_run_behaviour(RunBehaviour::Ends {
            end: RunEnd::Success,
            exit_code: Some(0),
            output: FakeOutput::Refused("a link".into()),
        });
        let refused = Backend::start_run(&fake, spec(true)).await.unwrap();
        assert_eq!(
            Backend::finish_run(&fake, &refused, true)
                .await
                .unwrap()
                .output,
            OutputTree::Refused {
                reason: "a link".into()
            }
        );
    }
}
